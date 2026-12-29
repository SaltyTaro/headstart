//! How often a start waits for a pool far away, which takes tens of
//! milliseconds for every answer, however little is asked: what can be asked
//! for together is, and what a machine needs to start waits for nothing else.

use super::*;

/// A pool far away. It answers all that was asked of it at once, when nothing
/// more was asked for a while, and counts how often it did: the rounds that
/// whoever asks waits for.
struct Far {
    pool: Arc<dyn PoolIo>,
    asked: Mutex<Vec<Held>>,
    rounds: AtomicU64,
}

impl Far {
    fn over(pool: Arc<dyn PoolIo>) -> Arc<Self> {
        let far = Arc::new(Self {
            pool,
            asked: Mutex::default(),
            rounds: AtomicU64::new(0),
        });
        let answers = Arc::downgrade(&far);
        thread::spawn(move || {
            let mut before = 0;
            while let Some(far) = answers.upgrade() {
                before = far.answers(before);
                drop(far);
                thread::sleep(Duration::from_millis(40));
            }
        });
        far
    }

    /// Answers what is asked, unless more was since there were `before`; says
    /// how much there is.
    fn answers(&self, before: usize) -> usize {
        let mut asked = self.asked.lock().expect("asked");
        if asked.is_empty() || asked.len() != before {
            return asked.len();
        }
        let answered = std::mem::take(&mut *asked);
        drop(asked);
        self.rounds.fetch_add(1, Ordering::SeqCst);
        for answer in answered {
            answer();
        }
        0
    }

    fn rounds(&self) -> u64 {
        self.rounds.load(Ordering::SeqCst)
    }
}

impl Through for Far {
    fn inner(&self) -> &dyn PoolIo {
        &*self.pool
    }

    fn writes_in_flight(&self) -> u64 {
        64 * MIB
    }

    fn read(&self, at: u64, into: &mut [u8]) -> Result<(), PoolFailure> {
        let (sent, came) = std::sync::mpsc::channel();
        Through::read_then(
            self,
            at,
            into.len(),
            Box::new(move |read| {
                let _ = sent.send(read);
            }),
        );
        into.copy_from_slice(&came.recv().expect("an answer")?);
        Ok(())
    }

    fn read_then(&self, at: u64, len: usize, done: ReadDone) {
        let pool = Arc::clone(&self.pool);
        let answer = Box::new(move || pool.read_then(at, len, done));
        self.asked.lock().expect("asked").push(answer);
    }
}

through!(Far);

/// The disk of a machine that was hibernated forty times is open after one
/// round: the headers of its layers and their maps come together, and of all
/// layers at once.
#[test]
fn a_long_chain_is_opened_from_a_pool_far_away_in_one_round() {
    let place = Place::small();
    {
        let engine = place.worker("worker-0");
        warm_ahead::dropped_chain(&place, &engine, "v", 40);
    }
    let far = Far::over(place.base());
    let engine = place.worker_on("worker-0", Arc::clone(&far) as Arc<dyn PoolIo>);
    let before = far.rounds();
    let disk = engine.warm(&VolumeName::from("v")).expect("a warm");
    assert_eq!(far.rounds() - before, 1);
    warm_ahead::reads_its_first_block(&disk, 40);
}

/// What lies behind the header of a segment does not read, as a bad block of a
/// disk does not. The layer has nothing there, and opens all the same.
#[test]
fn a_header_reads_alone_where_what_lies_behind_it_does_not() {
    let place = Place::small();
    {
        let engine = place.worker("worker-0");
        warm_ahead::dropped_chain(&place, &engine, "v", 3);
    }
    let segments = place.record.state.lock().expect("record").segments.clone();
    let places: Vec<u64> = segments
        .iter()
        .filter(|segment| matches!(segment.layer(), Some(AnyLayer::Disk(_))))
        .map(|segment| segment.at)
        .collect();
    assert!(places.len() >= 3, "{places:?}");
    // It fails once, or for good: where a map begins it is read again then.
    for (at, fails) in places.iter().flat_map(|at| [(at, 1), (at, u64::MAX)]) {
        let bad = at + 5 * 4096;
        let pool = Arc::new(ahead::Failing {
            pool: place.base(),
            of: (bad, bad + 4096),
            fails: AtomicU64::new(fails),
        });
        let engine = place.worker_on("worker-0", Arc::clone(&pool) as Arc<dyn PoolIo>);
        let disk = engine.warm(&VolumeName::from("v")).expect("a warm");
        // The disk's own reads come later, a chunk at a time.
        let left = pool.fails.swap(0, Ordering::SeqCst);
        assert!(left < fails, "it was read");
        warm_ahead::reads_its_first_block(&disk, 3);
        let _ = engine.stop();
    }
}

/// So does the header of a layer of memory that ends before what is read with
/// its header does.
#[test]
fn a_layer_of_memory_s_header_reads_alone_where_what_lies_behind_it_does_not() {
    const SIZE: usize = 8 * 4096;
    let place = Place::small();
    let layer = MemoryLayerName::try_from("point-short").expect("a name");
    let memory = pattern(71, SIZE);
    let source = Source {
        pages: vec![Pages {
            from: Bytes(0),
            size: Bytes(SIZE as u64),
        }],
        memory: memory.clone(),
        fail_after: None,
        reads: AtomicU64::new(0),
    };
    let saver = place.worker("worker-0");
    saver.save_memory(&layer, &source).expect("a save");
    let any = AnyLayer::Memory(layer.clone());
    let segments = place.record.state.lock().expect("record").segments.clone();
    let mut mine = segments.iter().filter(|held| held.layer() == Some(&any));
    let begins = mine.next().expect("its segment").at;
    assert_eq!(mine.next(), None, "it has one");
    // The first 256 KiB are read at once.
    let bad = begins + 192 * 1024;
    for fails in [1, u64::MAX] {
        let pool = Arc::new(ahead::Failing {
            pool: place.base(),
            of: (bad, bad + 4096),
            fails: AtomicU64::new(fails),
        });
        let bringer = place.worker_on("worker-1", Arc::clone(&pool) as Arc<dyn PoolIo>);
        let sink = ahead::Running::over(SIZE as u64);
        bringer.bring_memory(&layer, &sink).expect("a bring");
        assert!(pool.fails.load(Ordering::SeqCst) < fails, "it was read");
        assert!(sink.is_finished() && sink.holds(&memory));
        let _ = bringer.stop();
    }
}

/// A layer that is whole in the pool is not taken for one begun, and written
/// anew over itself, where the pool gives its header but not its index.
#[test]
fn a_whole_layer_of_memory_whose_index_does_not_read_is_not_saved_over() {
    const SIZE: usize = 8 * 4096;
    let place = Place::small();
    let layer = MemoryLayerName::try_from("point-whole").expect("a name");
    let source = Source {
        pages: vec![Pages {
            from: Bytes(0),
            size: Bytes(SIZE as u64),
        }],
        memory: pattern(73, SIZE),
        fail_after: None,
        reads: AtomicU64::new(0),
    };
    let saver = place.worker("worker-0");
    saver.save_memory(&layer, &source).expect("a save");
    let read = source.reads.load(Ordering::SeqCst);
    let any = AnyLayer::Memory(layer.clone());
    let segments = place.record.state.lock().expect("record").segments.clone();
    let mut mine = segments.iter().filter(|held| held.layer() == Some(&any));
    // Behind the segment's own header and the layer's.
    let index = mine.next().expect("its segment").at + 2 * 4096;
    // Once with all that is read at once, and once by itself.
    let pool = Arc::new(ahead::Failing {
        pool: place.base(),
        of: (index, index + 4096),
        fails: AtomicU64::new(2),
    });
    let again = place.worker_on("worker-0", Arc::clone(&pool) as Arc<dyn PoolIo>);
    let saved = again.save_memory(&layer, &source);
    assert!(matches!(saved, Err(EngineError::Pool(_))), "{saved:?}");
    assert_eq!(pool.fails.load(Ordering::SeqCst), 0, "it was read twice");
    again.save_memory(&layer, &source).expect("it is whole");
    assert_eq!(
        source.reads.load(Ordering::SeqCst),
        read,
        "nothing is saved"
    );
    let _ = again.stop();
}

/// A save that broke off is gone on from only by one that writes the same
/// pages in the same order. One in another order, which breaks off too before
/// any of it is safe, has written over what the first had saved.
#[test]
fn a_save_does_not_go_on_from_what_one_in_another_order_wrote_over() {
    const HALF: u64 = 80 * MIB;
    let place = Place::small();
    let layer = MemoryLayerName::try_from("point-in-two-orders").expect("a name");
    let memory = pattern(31, 2 * HALF as usize);
    let half = |from: u64| Pages {
        from: Bytes(from),
        size: Bytes(HALF),
    };
    let (order, other) = ([half(0), half(HALF)], [half(HALF), half(0)]);
    let saver = place.worker("worker-0");
    let save = |pages: &[Pages], fail_after| {
        let source = Source {
            pages: pages.to_vec(),
            memory: memory.clone(),
            fail_after,
            reads: AtomicU64::new(0),
        };
        saver.save_memory(&layer, &source)
    };
    save(&order, Some(100 * MIB)).expect_err("it breaks off, and most is safe");
    save(&other, Some(20 * MIB)).expect_err("it breaks off, and nothing is");
    save(&order, None).expect("a save");
    brought_whole(&place.worker("worker-1"), &layer, &memory);
}

/// A pool that holds back the headers read alone, of segments a layer is
/// unlikely to begin in, until it is told to let them go; or until so long
/// after that whoever needs them first has shown it waits for them.
struct HoldsHeaders {
    pool: Arc<dyn PoolIo>,
    held: Mutex<Option<Vec<Held>>>,
}

impl HoldsHeaders {
    fn over(pool: Arc<dyn PoolIo>) -> Arc<Self> {
        Arc::new(Self {
            pool,
            held: Mutex::new(Some(Vec::new())),
        })
    }

    /// Lets go of what is held, and holds nothing more; says how many it held.
    fn let_go(&self) -> usize {
        let held = self.held.lock().expect("held").take().unwrap_or_default();
        let many = held.len();
        for answer in held {
            answer();
        }
        many
    }
}

impl Through for HoldsHeaders {
    fn inner(&self) -> &dyn PoolIo {
        &*self.pool
    }

    fn read_then(&self, at: u64, len: usize, done: ReadDone) {
        let pool = Arc::clone(&self.pool);
        let answer: Held = Box::new(move || pool.read_then(at, len, done));
        match self.held.lock().expect("held").as_mut() {
            Some(held) if len == 4096 => held.push(answer),
            _ => answer(),
        }
    }
}

through!(HoldsHeaders);

/// A sink that has the pool let go of the headers once it is told what the
/// layer will have.
struct Told {
    sink: ahead::Running,
    pool: Arc<HoldsHeaders>,
    held: AtomicU64,
}

impl PageSink for Told {
    fn write(&self, from: u64, data: &[u8]) -> std::io::Result<()> {
        self.sink.write(from, data)
    }

    fn finish(&self) -> std::io::Result<()> {
        self.sink.finish()
    }

    fn expect(&self, pages: &[Pages]) -> std::io::Result<bool> {
        let told = self.sink.expect(pages);
        self.held.store(self.pool.let_go() as u64, Ordering::SeqCst);
        told
    }

    fn wanted(&self, within: Duration) -> std::io::Result<Vec<Pages>> {
        self.sink.wanted(within)
    }
}

/// What became of one of the layer's segments, the sixth.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Sixth {
    There,
    /// The cluster names no place for it.
    NotNamed,
    /// Its place holds nothing of it.
    Empty,
}

/// Worker 1 brings the layer from a pool that holds the headers of most of
/// its segments back until the sink is told.
fn brought_with_headers_held(sixth: Sixth) -> (Result<(), EngineError>, Told, Vec<u8>) {
    let place = Place::small();
    let size = 60 * MIB;
    let (layer, _, memory) = ahead::saved(&place, "point-early", size);
    let any = AnyLayer::Memory(layer.clone());
    {
        let mut state = place.record.state.lock().expect("record");
        let mine = |segment: &Segment| segment.layer() == Some(&any);
        let found = state.segments.iter().filter(|segment| mine(segment)).nth(5);
        let at = found.expect("it has more segments").at;
        match sixth {
            Sixth::There => {}
            Sixth::NotNamed => state
                .segments
                .retain(|segment| segment.at != at || !mine(segment)),
            Sixth::Empty => place.base().write(at, &[0; 4096]).expect("a write"),
        }
    }
    let pool = HoldsHeaders::over(place.base());
    let bringer = place.worker_on("worker-1", Arc::clone(&pool) as Arc<dyn PoolIo>);
    let sink = Told {
        sink: ahead::Running::over(size),
        pool: Arc::clone(&pool),
        held: AtomicU64::new(0),
    };
    let brought = thread::scope(|scope| {
        let bring = scope.spawn(|| bringer.bring_memory(&layer, &sink));
        let since = Instant::now();
        while !bring.is_finished() && since.elapsed() < Duration::from_secs(10) {
            thread::sleep(Duration::from_millis(5));
        }
        // One that waits for them would wait for ever.
        pool.let_go();
        bring.join().expect("the bring ends")
    });
    (brought, sink, memory)
}

/// A machine may start over its memory as soon as the index is read, while
/// where the other segments lie is still being looked for.
#[test]
fn memory_is_told_ahead_before_its_other_segments_are_found() {
    let (brought, sink, memory) = brought_with_headers_held(Sixth::There);
    brought.expect("a bring");
    let held = sink.held.load(Ordering::SeqCst);
    assert!(
        held >= 5,
        "{held} headers were not read yet when it was told"
    );
    assert!(sink.sink.is_finished());
    assert!(sink.sink.holds(&memory), "all of it came");
}

/// What lies in the segments that are found comes while the others are still
/// looked for. For what lies in those, no buffer is kept meanwhile: a piece in
/// two segments needs two, and a bring that keeps the few there are would wait
/// for them for ever. A page a machine waits for there comes first of it all
/// once it can.
#[test]
fn a_bring_keeps_no_buffer_for_what_it_cannot_read_yet() {
    const BUFFERS: usize = 3;
    let place = Place::small();
    let size = 60 * MIB;
    let (layer, pages, memory) = ahead::saved(&place, "point-few", size);
    let pool = HoldsHeaders::over(place.base());
    let bringer = place.worker_with("worker-1", Arc::clone(&pool) as Arc<dyn PoolIo>, BUFFERS);
    let sink = ahead::Running::over(size);
    let waited_for = pages[1].from.0 + 20 * MIB;
    let waits = [(0, waited_for)];
    sink.waits.lock().expect("sink").extend(waits);
    let (brought, before) = thread::scope(|scope| {
        let bring = scope.spawn(|| bringer.bring_memory(&layer, &sink));
        let (mut writes, mut since) = (0, Instant::now());
        while writes == 0 && since.elapsed() < Duration::from_secs(10)
            || since.elapsed() < Duration::from_millis(300)
        {
            if sink.writes() != writes {
                (writes, since) = (sink.writes(), Instant::now());
            }
            thread::sleep(Duration::from_millis(5));
        }
        let before = (writes, sink.bytes_written());
        pool.let_go();
        let since = Instant::now();
        while !bring.is_finished() && since.elapsed() < Duration::from_secs(10) {
            thread::sleep(Duration::from_millis(5));
        }
        // One that would never end does by this.
        if !bring.is_finished() {
            let _ = bringer.stop();
        }
        (bring.join().expect("the bring ends"), before)
    });
    brought.expect("a bring");
    assert!(sink.is_finished());
    assert!(sink.holds(&memory), "all of it came");
    let (writes, bytes) = before;
    assert!(
        bytes >= 8 * MIB,
        "{bytes} bytes came of the four segments that were found"
    );
    // The segments are found one after another, so a few pieces of others may
    // come before it. In order it would be about 13 writes later.
    let turn = sink.turn_of(waited_for);
    assert!(
        (writes..=writes + 2 * BUFFERS).contains(&turn),
        "the page waited for is write {turn}, and {writes} were before its segment was found"
    );
}

/// A segment that is not there, found out only once the machine may run, does
/// not keep the others from it. The bring says in the end that the layer is
/// not whole, and never makes it so.
#[test]
fn a_segment_that_is_not_there_lacks_alone() {
    let (brought, sink, memory) = brought_with_headers_held(Sixth::Empty);
    assert!(
        matches!(brought, Err(EngineError::NotWhole(_))),
        "{brought:?}"
    );
    assert!(sink.sink.was_told());
    assert!(!sink.sink.is_finished());
    let (came, all) = (sink.sink.bytes_written(), 50 * MIB + 3 * 4096);
    assert!(memory.len() as u64 > all);
    // A segment has room for 4 MiB, and may have parts of two pieces more.
    assert!(
        (all - 6 * MIB..=all - 3 * MIB).contains(&came),
        "{came} of {all} bytes came"
    );
}

/// Where the cluster names too few places for all of a layer, no machine
/// starts over it.
#[test]
fn a_layer_with_too_few_places_is_never_told_ahead() {
    let (brought, sink, _) = brought_with_headers_held(Sixth::NotNamed);
    assert!(
        matches!(brought, Err(EngineError::NotWhole(_))),
        "{brought:?}"
    );
    assert!(!sink.sink.was_told());
    assert_eq!(sink.sink.bytes_written(), 0);
}
