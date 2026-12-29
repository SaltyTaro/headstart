//! A layer of memory brought while a machine runs over it already: the sink
//! is told every page before the first comes, and what the machine waits for
//! comes ahead of the rest.

use std::collections::VecDeque;
use std::sync::Condvar;

use super::*;

/// The host module as a bring sees it, with a machine over the layer that
/// waits for pages.
#[derive(Default)]
pub(super) struct Running {
    /// The pages it was told, once it was.
    told: Mutex<Option<Vec<Pages>>>,
    /// Those it has from a storage server before.
    had: Vec<Pages>,
    /// The page the machine waits for once this many writes are in. It is asked
    /// for before the next is, however late a busy server comes to hear of it.
    pub(super) waits: Mutex<VecDeque<(usize, u64)>>,
    /// The page it waits for from the start, and asks for again until it is
    /// there: a fault does so every second, this one every few milliseconds.
    insists_on: Option<u64>,
    /// The page that is not laid before that one is.
    laid_after: Option<u64>,
    /// Every write: where, and how long.
    written: Mutex<Vec<(u64, u64)>>,
    came: Condvar,
    memory: Mutex<Vec<u8>>,
    finished: AtomicBool,
    /// Refuses every write past this many, with this error.
    refuses: Option<(usize, i32)>,
    /// How often the wait for what is asked is interrupted first.
    interrupts: AtomicU64,
    /// Once this many writes are in the layer is forgotten: whoever waits for
    /// what is asked hears of it.
    forgotten: Option<usize>,
}

impl Running {
    pub(super) fn over(size: u64) -> Self {
        Self {
            memory: Mutex::new(vec![0; size as usize]),
            ..Self::default()
        }
    }

    pub(super) fn was_told(&self) -> bool {
        self.told.lock().expect("sink").is_some()
    }

    pub(super) fn is_finished(&self) -> bool {
        self.finished.load(Ordering::SeqCst)
    }

    pub(super) fn holds(&self, memory: &[u8]) -> bool {
        *self.memory.lock().expect("sink") == memory
    }

    /// Whether it waits for a page, with so many writes in, that nobody heard
    /// of yet.
    fn asks(&self, writes: usize) -> bool {
        let waits = self.waits.lock().expect("sink");
        waits.front().is_some_and(|(after, _)| writes >= *after)
    }

    /// Whether the page it insists on is still to come.
    fn lacks_one(&self, written: &[(u64, u64)]) -> bool {
        self.insists_on.is_some_and(|at| {
            !written
                .iter()
                .any(|(from, len)| (*from..from + len).contains(&at))
        })
    }

    /// Which write had the byte at `at`, counted from 0.
    pub(super) fn turn_of(&self, at: u64) -> usize {
        self.written
            .lock()
            .expect("sink")
            .iter()
            .position(|(from, len)| (*from..from + len).contains(&at))
            .expect("the byte came")
    }

    pub(super) fn writes(&self) -> usize {
        self.written.lock().expect("sink").len()
    }

    pub(super) fn bytes_written(&self) -> u64 {
        self.written
            .lock()
            .expect("sink")
            .iter()
            .map(|(_, len)| len)
            .sum()
    }
}

impl PageSink for Running {
    fn write(&self, from: u64, data: &[u8]) -> std::io::Result<()> {
        assert!(
            self.told.lock().expect("sink").is_some(),
            "every page is told before the first comes"
        );
        let laid = from..from + data.len() as u64;
        let is_last = self.laid_after.is_some_and(|at| laid.contains(&at));
        let written = self.written.lock().expect("sink");
        let mut written = self
            .came
            .wait_timeout_while(written, Duration::from_secs(30), |written| {
                self.asks(written.len()) || is_last && self.lacks_one(written)
            })
            .expect("sink")
            .0;
        if let Some((most, error)) = self.refuses
            && written.len() >= most
        {
            return Err(std::io::Error::from_raw_os_error(error));
        }
        written.push((from, data.len() as u64));
        drop(written);
        self.memory.lock().expect("sink")[from as usize..from as usize + data.len()]
            .copy_from_slice(data);
        self.came.notify_all();
        Ok(())
    }

    fn finish(&self) -> std::io::Result<()> {
        self.finished.store(true, Ordering::SeqCst);
        self.came.notify_all();
        Ok(())
    }

    fn expect(&self, pages: &[Pages]) -> std::io::Result<bool> {
        *self.told.lock().expect("sink") = Some(pages.to_vec());
        Ok(true)
    }

    fn held(&self) -> std::io::Result<Vec<Pages>> {
        Ok(self.had.clone())
    }

    fn wanted(&self, within: Duration) -> std::io::Result<Vec<Pages>> {
        let interrupts = |left: u64| left.checked_sub(1);
        let (set, read) = (Ordering::SeqCst, Ordering::SeqCst);
        if self.interrupts.try_update(set, read, interrupts).is_ok() {
            return Err(std::io::Error::from_raw_os_error(libc::EINTR));
        }
        let written = self.written.lock().expect("sink");
        let within = match self.lacks_one(&written) {
            true => within.min(Duration::from_millis(5)),
            false => within,
        };
        let is_forgotten = |writes: usize| self.forgotten.is_some_and(|after| writes >= after);
        let (written, _) = self
            .came
            .wait_timeout_while(written, within, |written| {
                !self.finished.load(Ordering::SeqCst)
                    && !is_forgotten(written.len())
                    && !self.asks(written.len())
            })
            .expect("sink");
        if self.finished.load(Ordering::SeqCst) {
            return Err(std::io::ErrorKind::PermissionDenied.into());
        }
        if is_forgotten(written.len()) {
            return Err(std::io::Error::from_raw_os_error(libc::ESTALE));
        }
        let mut asked = Vec::new();
        let mut waits = self.waits.lock().expect("sink");
        while let Some((_, at)) = waits.pop_front_if(|(after, _)| written.len() >= *after) {
            asked.push(at);
        }
        self.came.notify_all();
        asked.extend(self.insists_on.filter(|_| self.lacks_one(&written)));
        let page = |at: u64| Pages {
            from: Bytes(at / 4096 * 4096),
            size: Bytes(4096),
        };
        Ok(asked.into_iter().map(page).collect())
    }
}

/// Waits until that is so, for a while at most: what a test finds wrong it says
/// once the bring it began can end.
fn once(is_so: impl Fn() -> bool) {
    let since = Instant::now();
    while !is_so() && since.elapsed() < Duration::from_secs(20) {
        thread::sleep(Duration::from_millis(2));
    }
}

/// A layer whose pages leave holes between them, saved by one worker.
pub(super) fn saved(
    place: &Place,
    name: &str,
    size: u64,
) -> (MemoryLayerName, Vec<Pages>, Vec<u8>) {
    let layer = MemoryLayerName::try_from(name).expect("a name");
    let pages: Vec<Pages> = [
        (0, 3 * 4096),
        (MIB + 4096, size / 2),
        (size / 2 + 3 * MIB, size / 3),
    ]
    .map(|(from, len)| Pages {
        from: Bytes(from),
        size: Bytes(len / 4096 * 4096),
    })
    .to_vec();
    let mut memory = pattern(67, size as usize);
    let mut end = 0;
    for run in &pages {
        memory[end..run.from.0 as usize].fill(0);
        end = (run.from.0 + run.size.0) as usize;
    }
    memory[end..].fill(0);
    let source = Source {
        pages: pages.clone(),
        memory: memory.clone(),
        fail_after: None,
        reads: AtomicU64::new(0),
    };
    place
        .worker("worker-0")
        .save_memory(&layer, &source)
        .expect("save");
    (layer, pages, memory)
}

#[test]
fn what_a_machine_waits_for_comes_ahead_of_the_rest_of_its_memory() {
    let place = Place::small();
    let size = 96 * MIB;
    let (layer, pages, memory) = saved(&place, "point-ahead", size);
    // Few pieces, so that few are on their way when the machine asks.
    let bringer = place.worker_with("worker-1", place.base(), 4);
    let sink = Running::over(size);
    let (late, later) = (size / 2 + 20 * MIB, size / 2);
    sink.waits
        .lock()
        .expect("sink")
        .extend([(0, late), (30, later)]);
    bringer.bring_memory(&layer, &sink).expect("bring");
    assert_eq!(
        sink.told.lock().expect("sink").as_ref(),
        Some(&pages),
        "it is told every page, and no other"
    );
    assert!(sink.finished.load(Ordering::SeqCst));
    assert!(
        *sink.memory.lock().expect("sink") == memory,
        "all of it came"
    );
    let all: u64 = pages.iter().map(|run| run.size.0).sum();
    let came = sink.bytes_written();
    assert!(came < all + all / 8, "hardly a page came twice: {came}");
    // In order the first would be the write of about piece 65, and the second
    // of piece 47.
    let (first, second) = (sink.turn_of(late), sink.turn_of(later));
    assert!(
        first <= 14,
        "the page waited for from the start is write {first}"
    );
    assert!(
        (30..=44).contains(&second),
        "the page waited for after 30 writes is write {second}"
    );
}

/// What a machine touches next lies mostly near what it waited for: that comes
/// ahead of the rest too, behind what is waited for.
#[test]
fn what_lies_around_a_page_waited_for_comes_ahead_of_the_rest() {
    let place = Place::small();
    let size = 160 * MIB;
    let (layer, pages, memory) = saved(&place, "point-around", size);
    let bringer = place.worker_with("worker-1", place.base(), 4);
    let sink = Running::over(size);
    let last = pages.last().expect("a run");
    let end = last.from.0 + last.size.0 - 4096;
    sink.waits
        .lock()
        .expect("sink")
        .extend([(0, end), (20, 10 * MIB)]);
    bringer.bring_memory(&layer, &sink).expect("bring");
    assert!(sink.holds(&memory), "all of it came");
    let all: u64 = pages.iter().map(|run| run.size.0).sum();
    let came = sink.bytes_written();
    assert!(came < all + all / 8, "hardly a page came twice: {came}");
    let turn = |at: u64| sink.turn_of(at);
    assert!(
        turn(end) <= 14,
        "the page waited for from the start is write {}",
        turn(end)
    );
    assert!(
        turn(10 * MIB) <= 34,
        "the one waited for later is write {}",
        turn(10 * MIB)
    );
    // Around the first are the last 65 MiB, the nearest first; around the
    // other what is there up to its 74 MiB.
    for (sooner, later) in [
        (end - 8 * MIB, end - 40 * MIB),
        (end - 8 * MIB, 40 * MIB),
        (20 * MIB, 40 * MIB),
        (20 * MIB, end - 40 * MIB),
    ] {
        let (first, second) = (turn(sooner), turn(later));
        assert!(
            first < second,
            "{sooner} came as write {first}, {later} as {second}"
        );
    }
}

/// What machines wait for is heard of though a signal, or the like, broke off
/// the wait for it.
#[test]
fn a_wait_for_what_is_asked_that_breaks_off_is_begun_again() {
    let place = Place::small();
    let size = 96 * MIB;
    let (layer, _, memory) = saved(&place, "point-interrupted", size);
    let bringer = place.worker_with("worker-1", Failing::never(place.base()), 4);
    let sink = Running {
        interrupts: AtomicU64::new(3),
        ..Running::over(size)
    };
    let late = size / 2 + 20 * MIB;
    sink.waits.lock().expect("sink").push_back((10, late));
    bringer.bring_memory(&layer, &sink).expect("bring");
    assert_eq!(sink.interrupts.load(Ordering::SeqCst), 0);
    let turn = sink.turn_of(late);
    assert!(turn <= 30, "the page waited for is write {turn}");
    assert!(sink.holds(&memory), "all of it came");
}

/// A pool that takes a while for every read, and fails those of one stretch,
/// at once, so many times.
pub(super) struct Failing {
    pub(super) pool: Arc<dyn PoolIo>,
    pub(super) of: (u64, u64),
    pub(super) fails: AtomicU64,
}

impl Failing {
    fn never(pool: Arc<dyn PoolIo>) -> Arc<dyn PoolIo> {
        Arc::new(Self {
            pool,
            of: (0, 0),
            fails: AtomicU64::new(0),
        })
    }
}

impl Through for Failing {
    fn inner(&self) -> &dyn PoolIo {
        &*self.pool
    }

    fn read_then(&self, at: u64, len: usize, done: ReadDone) {
        let (from, to) = self.of;
        let (set, read) = (Ordering::SeqCst, Ordering::SeqCst);
        let left = |left: u64| left.checked_sub(1);
        if at < to && from < at + len as u64 && self.fails.try_update(set, read, left).is_ok() {
            done(Err(PoolFailure("it does not read".to_owned())));
            return;
        }
        let pool = Arc::clone(&self.pool);
        thread::spawn(move || {
            thread::sleep(Duration::from_millis(5));
            pool.read_then(at, len, done);
        });
    }
}

through!(Failing);

/// Where in the pool each page of a layer lies, by what is in it.
fn places(place: &Place, layer: &MemoryLayerName) -> HashMap<Vec<u8>, u64> {
    let any = AnyLayer::Memory(layer.clone());
    let segments = place.record.state.lock().expect("record").segments.clone();
    let mine = segments
        .iter()
        .filter(|segment| segment.layer() == Some(&any));
    let mut found = HashMap::new();
    for segment in mine {
        let mut data = vec![0; place.segment as usize];
        place.base().read(segment.at, &mut data).expect("a read");
        for (nth, page) in data.chunks(4096).enumerate() {
            let at = segment.at + nth as u64 * 4096;
            found.entry(page.to_vec()).or_insert(at);
        }
    }
    found
}

/// Where in the pool the byte at `at` of a layer's memory lies.
fn place_of(place: &Place, layer: &MemoryLayerName, memory: &[u8], at: u64) -> u64 {
    let wanted = &memory[at as usize..at as usize + 4096];
    places(place, layer)[wanted]
}

/// A pool that keeps what it is asked to read, in order.
struct Listening {
    pool: Arc<dyn PoolIo>,
    asked: Mutex<Vec<(u64, u64)>>,
}

impl Through for Listening {
    fn inner(&self) -> &dyn PoolIo {
        &*self.pool
    }

    fn read_then(&self, at: u64, len: usize, done: ReadDone) {
        self.asked.lock().expect("reads").push((at, len as u64));
        self.pool.read_then(at, len, done);
    }
}

through!(Listening);

/// One piece of a layer does not read. A machine that runs over it gets every
/// other page, those it waits for ahead; only then does the bring fail, and
/// the layer is not whole. Where the piece reads again once the machine asks
/// for it again, all of it came.
#[test]
fn a_piece_that_does_not_come_holds_up_no_other() {
    for (fails, comes) in [(u64::MAX, false), (2, true)] {
        let place = Place::small();
        let size = 60 * MIB;
        let (layer, pages, memory) = saved(&place, "point-failing", size);
        let bad = pages[1].from.0 + 8 * MIB;
        let from = place_of(&place, &layer, &memory, bad);
        let pool = Arc::new(Failing {
            pool: place.base(),
            of: (from, from + 4096),
            fails: AtomicU64::new(fails),
        });
        let bringer = place.worker_with("worker-1", Arc::clone(&pool) as Arc<dyn PoolIo>, 4);
        // It waits for the piece from the start, asks for it again and again,
        // and comes to need another page meanwhile. Where the piece is to come
        // the last one waits for that, or it might be over before.
        let sink = Running {
            insists_on: Some(bad),
            laid_after: comes.then_some(pages[2].from.0 + pages[2].size.0 - 4096),
            ..Running::over(size)
        };
        let late = pages[2].from.0 + 10 * MIB;
        sink.waits.lock().expect("sink").push_back((10, late));
        let brought = bringer.bring_memory(&layer, &sink);
        let all: u64 = pages.iter().map(|run| run.size.0).sum();
        let turn = sink.turn_of(late);
        assert!(turn <= 26, "the page waited for is write {turn}");
        assert_eq!(brought.is_ok(), comes, "{brought:?}");
        assert_eq!(sink.is_finished(), comes);
        match comes {
            true => assert!(sink.holds(&memory), "all of it came"),
            false => {
                assert!(matches!(brought, Err(EngineError::Pool(_))), "{brought:?}");
                assert_eq!(sink.bytes_written(), all - MIB, "all but the one piece");
            }
        }
        let _ = bringer.stop();
    }
}

/// A piece whose bytes are not those that were saved is never handed in, and
/// the rest of the layer is.
#[test]
fn a_piece_that_reads_wrong_is_not_handed_in() {
    let place = Place::small();
    let size = 60 * MIB;
    let (layer, pages, memory) = saved(&place, "point-wrong", size);
    let bad = pages[1].from.0 + 8 * MIB;
    let from = place_of(&place, &layer, &memory, bad);
    let mut wrong = memory[bad as usize..bad as usize + 4096].to_vec();
    wrong[100] = !wrong[100];
    place.base().write(from, &wrong).expect("a write");
    let bringer = place.worker("worker-1");
    let sink = Running::over(size);
    sink.waits.lock().expect("sink").push_back((0, bad));
    let brought = bringer.bring_memory(&layer, &sink);
    assert!(
        matches!(brought, Err(EngineError::Corrupt(..))),
        "{brought:?}"
    );
    assert!(!sink.is_finished());
    let written = sink.written.lock().expect("sink");
    assert!(
        !written
            .iter()
            .any(|(from, len)| (*from..from + len).contains(&bad))
    );
    let all: u64 = pages.iter().map(|run| run.size.0).sum();
    assert_eq!(written.iter().map(|(_, len)| len).sum::<u64>(), all - MIB);
}

/// A layer under another, some pages of which are read.
struct Lower {
    pages: Vec<Pages>,
    memory: Vec<u8>,
}

impl Beneath for Lower {
    fn have(&self, first: u64) -> std::io::Result<Have> {
        let has = |page: u64| {
            let mut pages = self.pages.iter();
            pages.any(|run| (run.from.0..run.from.0 + run.size.0).contains(&(page * 4096)))
        };
        Ok(Have {
            has: (0..64).map(|nth| u64::from(has(first + nth)) << nth).sum(),
            unsaid: 0,
        })
    }

    fn read(&self, from: u64, into: &mut [u8]) -> std::io::Result<()> {
        into.copy_from_slice(&self.memory[from as usize..from as usize + into.len()]);
        Ok(())
    }
}

/// What a machine touched first is saved at the front of its newest layer,
/// wherever it lies and whichever layer has it. A machine that starts from
/// the layer is told of every page in order; those are asked for before any
/// other, and all of it has come in the end.
#[test]
fn what_a_machine_touched_first_is_at_the_front_of_its_newest_layer() {
    let place = Place::small();
    let size = 96 * MIB;
    let run = |from: u64, size: u64| Pages {
        from: Bytes(from),
        size: Bytes(size),
    };
    let mut memory = pattern(71, size as usize);
    let own = vec![run(10 * MIB, 30 * MIB), run(50 * MIB, 20 * MIB)];
    let lower = Lower {
        pages: vec![run(0, 45 * MIB), run(80 * MIB, 8 * MIB)],
        memory: pattern(72, size as usize),
    };
    // A page in every 200 KiB, from the end: of each layer, and of neither.
    let touched: Vec<u32> = (0..size / 4096)
        .rev()
        .step_by(50)
        .map(|page| page as u32)
        .collect();
    let holds = |pages: &[Pages], at: u64| {
        let mut pages = pages.iter();
        pages.any(|run| (run.from.0..run.from.0 + run.size.0).contains(&at))
    };
    let mut front = 0;
    for at in touched.iter().map(|page| u64::from(*page) * 4096) {
        let (upper, under) = (holds(&own, at), holds(&lower.pages, at));
        if !upper && under {
            let page = at as usize..at as usize + 4096;
            memory[page.clone()].copy_from_slice(&lower.memory[page]);
        }
        front += usize::from(upper || under);
    }
    let source = Source {
        pages: own.clone(),
        memory: memory.clone(),
        fail_after: None,
        reads: AtomicU64::new(0),
    };
    let layer = MemoryLayerName::try_from("point-gathered").expect("a name");
    let gathered = Gathered::new(&source, vec![Box::new(lower)], 0, &touched, 1);
    place
        .worker("worker-0")
        .save_memory(&layer, &gathered)
        .expect("save");

    let pool = Arc::new(Listening {
        pool: place.base(),
        asked: Mutex::default(),
    });
    let bringer = place.worker_with("worker-1", Arc::clone(&pool) as Arc<dyn PoolIo>, 4);
    let sink = Running::over(size);
    bringer.bring_memory(&layer, &sink).expect("bring");
    let told = sink
        .told
        .lock()
        .expect("sink")
        .clone()
        .expect("it was told");
    assert!(told.is_sorted_by_key(|run| run.from.0));
    let total: u64 = told.iter().map(|run| run.size.0).sum();
    let lifted = total - own.iter().map(|run| run.size.0).sum::<u64>();
    assert!(lifted > 0 && lifted < front as u64 * 4096);
    assert_eq!(sink.bytes_written(), total, "each page once");
    assert!(sink.is_finished());
    let brought = sink.memory.lock().expect("sink");
    for at in (0..size).step_by(4096) {
        let page = at as usize..at as usize + 4096;
        match holds(&told, at) {
            true => assert!(brought[page.clone()] == memory[page], "page at {at}"),
            false => assert!(brought[page].iter().all(|byte| *byte == 0)),
        }
    }
    drop(brought);
    // Of 65 MiB, the 2 MiB it touched first are in the first pieces asked for:
    // past the headers of its segments, with which some of what lies behind
    // them is read.
    let places = places(&place, &layer);
    let asked = pool.asked.lock().expect("reads");
    let pieces: Vec<&(u64, u64)> = asked
        .iter()
        .filter(|(at, _)| at % place.segment != 0)
        .collect();
    let turn = |at: u64| {
        let lies = places[&memory[at as usize..at as usize + 4096]];
        let mut pieces = pieces.iter();
        pieces.position(|(from, len)| (*from..from + len).contains(&lies))
    };
    let first: BTreeSet<usize> = touched
        .iter()
        .map(|page| u64::from(*page) * 4096)
        .filter(|at| holds(&told, *at))
        .filter_map(turn)
        .collect();
    let others = (0..size)
        .step_by(4096)
        .filter(|at| holds(&told, *at))
        .filter_map(turn)
        .filter(|turn| !first.contains(turn));
    let last = *first.last().expect("some of them");
    let next = others.min().expect("some others");
    assert!(last < next, "one touched is in {last}, others in {next}");
    let few = (front as u64 * 4096).div_ceil(MIB) + 2;
    assert!(first.len() as u64 <= few, "they are in {first:?}");
}

/// Two layers of the same size that nobody runs over yet, from a pool that
/// takes a while, the second ordered a little later: neither has the buffers
/// for itself.
#[test]
fn layers_brought_beside_each_other_come_about_as_fast() {
    let place = Place::small();
    let size = 90 * MIB;
    let names = ["point-one", "point-two"];
    let layers = names.map(|name| saved(&place, name, size).0);
    let bringer = place.worker_with("worker-1", Failing::never(place.base()), 8);
    let sinks = [Counting::default(), Counting::default()];
    let came = |nth: usize| sinks[nth].0.load(Ordering::SeqCst);
    let begins = |nth: usize| {
        while came(nth) == 0 {
            thread::sleep(Duration::from_micros(200));
        }
    };
    let (before, second) = thread::scope(|scope| {
        let first = scope.spawn(|| {
            bringer.bring_memory(&layers[0], &sinks[0]).expect("bring");
            came(1)
        });
        begins(0);
        scope.spawn(|| bringer.bring_memory(&layers[1], &sinks[1]).expect("bring"));
        begins(1);
        (came(0), first.join().expect("the first ends"))
    });
    let all = came(0);
    assert_eq!(all, came(1));
    let first = all - before;
    assert!(
        first * 4 >= all,
        "the second begins while much of the first is still to come: {first} of {all} bytes"
    );
    // As many on average, and half as many at times, with so few buffers.
    assert!(
        second * 5 >= first * 2,
        "beside {first} bytes of the first came {second} of the second"
    );
}

/// A sink that is not told ahead, and counts what comes.
#[derive(Default)]
struct Counting(AtomicU64);

impl PageSink for Counting {
    fn write(&self, _: u64, data: &[u8]) -> std::io::Result<()> {
        self.0.fetch_add(data.len() as u64, Ordering::SeqCst);
        Ok(())
    }

    fn finish(&self) -> std::io::Result<()> {
        Ok(())
    }
}

/// A pool whose line of background reads does not move until it is let go.
struct Jammed {
    pool: Arc<dyn PoolIo>,
    line: Mutex<Option<Vec<Held>>>,
}

impl Through for Jammed {
    fn inner(&self) -> &dyn PoolIo {
        &*self.pool
    }

    fn read_then(&self, at: u64, len: usize, done: ReadDone) {
        let pool = Arc::clone(&self.pool);
        let answer: Held = Box::new(move || pool.read_then(at, len, done));
        match self.line.lock().expect("line").as_mut() {
            Some(line) if virtax_pool::class() == virtax_pool::Class::Background => {
                line.push(answer);
            }
            _ => answer(),
        }
    }
}

through!(Jammed);

/// A page whose piece is on its way already, in a line with what nobody waits
/// on, is asked for once more when a machine comes to wait for it, and comes
/// ahead of the line; what the line brings of it later changes nothing.
#[test]
fn a_piece_in_the_background_line_is_asked_for_again_once_a_machine_waits_for_it() {
    let place = Place::small();
    let size = 40 * MIB;
    let (layer, pages, memory) = saved(&place, "point-jammed", size);
    let pool = Arc::new(Jammed {
        pool: place.base(),
        line: Mutex::new(Some(Vec::new())),
    });
    let bringer = place.worker_on("worker-1", Arc::clone(&pool) as Arc<dyn PoolIo>);
    let sink = Running::over(size);
    let at = pages[1].from.0 + MIB;
    sink.waits.lock().expect("sink").push_back((0, at));
    thread::scope(|scope| {
        let bring = scope.spawn(|| bringer.bring_memory(&layer, &sink));
        once(|| sink.bytes_written() > 0);
        // Whether or not it came: a bring that waits for the line ends too.
        let came = sink.written.lock().expect("sink").clone();
        let line = pool.line.lock().expect("line").take().unwrap_or_default();
        assert!(!line.is_empty(), "the rest is in the line");
        line.into_iter().for_each(|answer| answer());
        bring.join().expect("the bring ends").expect("a bring");
        assert!(
            came.iter()
                .any(|(from, len)| (*from..from + len).contains(&at)),
            "it came while the line stood: {came:?}"
        );
    });
    assert!(sink.is_finished());
    assert!(sink.holds(&memory), "all of it came");
}

/// A pool that keeps the first answers of those a machine waits for, as a lost
/// packet or a slow server does, until they are let go.
struct HeldUp {
    pool: Arc<dyn PoolIo>,
    left: AtomicU64,
    held: Mutex<Vec<Held>>,
}

impl Through for HeldUp {
    fn inner(&self) -> &dyn PoolIo {
        &*self.pool
    }

    fn read_then(&self, at: u64, len: usize, done: ReadDone) {
        let pool = Arc::clone(&self.pool);
        let answer: Held = Box::new(move || pool.read_then(at, len, done));
        let is_waited_for = virtax_pool::class() == virtax_pool::Class::Waited;
        // The index is read so too, in less.
        let holds = is_waited_for
            && len as u64 > MIB / 2
            && self
                .left
                .try_update(Ordering::SeqCst, Ordering::SeqCst, |left| {
                    left.checked_sub(1)
                })
                .is_ok();
        match holds {
            true => self.held.lock().expect("held").push(answer),
            false => answer(),
        }
    }
}

through!(HeldUp);

/// Which piece's answer is held up is chance: a machine that waits for it has it
/// soon after it is late, as it is asked for once more, however long the first
/// answer takes. That changes nothing when it comes.
#[test]
fn a_piece_a_machine_waits_for_that_is_late_is_asked_for_once_more() {
    let place = Place::small();
    let size = 96 * MIB;
    let (layer, pages, memory) = saved(&place, "point-held-up", size);
    let pool = Arc::new(HeldUp {
        pool: place.base(),
        left: AtomicU64::new(1),
        held: Mutex::new(Vec::new()),
    });
    let bringer = place.worker_on("worker-1", Arc::clone(&pool) as Arc<dyn PoolIo>);
    let sink = Running::over(size);
    let at = pages[2].from.0 + 20 * MIB;
    sink.waits.lock().expect("sink").push_back((0, at));
    let total: u64 = pages.iter().map(|run| run.size.0).sum();
    thread::scope(|scope| {
        let bring = scope.spawn(|| bringer.bring_memory(&layer, &sink));
        once(|| sink.bytes_written() >= total);
        // Whether or not it came: a bring that waits for the first answer ends
        // too.
        let came = sink.bytes_written();
        let held = std::mem::take(&mut *pool.held.lock().expect("held"));
        assert_eq!(held.len(), 1, "an answer was held up");
        held.into_iter().for_each(|answer| answer());
        bring.join().expect("the bring ends").expect("a bring");
        assert_eq!(came, total, "all of it came with that answer held up");
    });
    assert!(sink.is_finished());
    assert!(sink.holds(&memory), "all of it came");
}

/// A pool that fails the reads of one stretch, each only after a while.
struct FailsLate {
    pool: Arc<dyn PoolIo>,
    of: (u64, u64),
    reads: AtomicU64,
}

impl Through for FailsLate {
    fn inner(&self) -> &dyn PoolIo {
        &*self.pool
    }

    fn read_then(&self, at: u64, len: usize, done: ReadDone) {
        let (from, to) = self.of;
        // Many reads on it works again: a bring that never gives up ends too.
        if at < to && from < at + len as u64 && self.reads.fetch_add(1, Ordering::SeqCst) < 20 {
            thread::spawn(move || {
                thread::sleep(Duration::from_millis(700));
                done(Err(PoolFailure("it does not read".to_owned())));
            });
            return;
        }
        self.pool.read_then(at, len, done);
    }
}

through!(FailsLate);

/// A piece whose reads fail, each only long after it was late, is lost with
/// the last of three: it is not asked for again and again for as long as the
/// pool is out, and whoever ordered the bring hears that it failed.
#[test]
fn a_piece_whose_reads_fail_late_is_lost_with_the_last_of_them() {
    let place = Place::small();
    let size = 60 * MIB;
    let (layer, pages, memory) = saved(&place, "point-fails-late", size);
    let bad = pages[1].from.0 + 8 * MIB;
    let from = place_of(&place, &layer, &memory, bad);
    let pool = Arc::new(FailsLate {
        pool: place.base(),
        of: (from, from + 4096),
        reads: AtomicU64::new(0),
    });
    let bringer = place.worker_on("worker-1", Arc::clone(&pool) as Arc<dyn PoolIo>);
    let sink = Running::over(size);
    sink.waits.lock().expect("sink").push_back((0, bad));
    let brought = bringer.bring_memory(&layer, &sink);
    assert!(matches!(brought, Err(EngineError::Pool(_))), "{brought:?}");
    assert_eq!(
        pool.reads.load(Ordering::SeqCst),
        3,
        "asked for three times"
    );
    let all: u64 = pages.iter().map(|run| run.size.0).sum();
    assert_eq!(sink.bytes_written(), all - MIB, "all but the one piece");
}

/// A pool that answers so many reads of pieces, and holds the answers of all
/// after them until they are let go: it is slow, whichever piece it is.
struct Stalls {
    pool: Arc<dyn PoolIo>,
    answers: AtomicU64,
    held: Mutex<Vec<(u64, Held)>>,
}

impl Through for Stalls {
    fn inner(&self) -> &dyn PoolIo {
        &*self.pool
    }

    fn read_then(&self, at: u64, len: usize, done: ReadDone) {
        let pool = Arc::clone(&self.pool);
        let answer: Held = Box::new(move || pool.read_then(at, len, done));
        let (set, read) = (Ordering::SeqCst, Ordering::SeqCst);
        let left = |left: u64| left.checked_sub(1);
        let mut held = self.held.lock().expect("held");
        // Its index is read so too, in less.
        if len as u64 <= MIB / 2 || self.answers.try_update(set, read, left).is_ok() {
            drop(held);
            answer();
        } else {
            held.push((at, answer));
        }
    }
}

through!(Stalls);

impl Stalls {
    fn after(pool: Arc<dyn PoolIo>, answers: u64) -> Arc<Self> {
        Arc::new(Self {
            pool,
            answers: AtomicU64::new(answers),
            held: Mutex::new(Vec::new()),
        })
    }

    /// Answers from now on, and all it held; says which those were.
    fn lets_go(&self) -> Vec<u64> {
        let mut held = self.held.lock().expect("held");
        self.answers.store(u64::MAX, Ordering::SeqCst);
        let (at, answers): (Vec<u64>, Vec<Held>) = std::mem::take(&mut *held).into_iter().unzip();
        drop(held);
        answers.into_iter().for_each(|answer| answer());
        at
    }
}

/// A layer of so many bytes whose machine touched most of them last time: it
/// is likely to need them soon, and waits for none.
fn touched_before(place: &Place, name: &str, size: u64) -> (MemoryLayerName, Vec<u8>) {
    let memory = pattern(73, size as usize);
    let source = Source {
        pages: vec![Pages {
            from: Bytes(0),
            size: Bytes(size),
        }],
        memory: memory.clone(),
        fail_after: None,
        reads: AtomicU64::new(0),
    };
    let touched: Vec<u32> = (0..60 * MIB / 4096)
        .map(|page| (page + 5000) as u32)
        .collect();
    let layer = MemoryLayerName::try_from(name).expect("a name");
    let gathered = Gathered::new(&source, Vec::new(), 0, &touched, 1);
    let saver = place.worker("worker-0");
    saver.save_memory(&layer, &gathered).expect("save");
    (layer, memory)
}

/// Where the whole pool is slow all pieces are late, and asking for each of
/// them again would leave it with three times as much to do: of those a
/// machine most likely needs, and does not wait for yet, few are.
#[test]
fn a_pool_that_is_slow_is_not_asked_for_everything_again() {
    let place = Place::small();
    let size = 96 * MIB;
    let (layer, memory) = touched_before(&place, "point-slow", size);
    let pool = Stalls::after(place.base(), 30);
    let bringer = place.worker_on("worker-1", Arc::clone(&pool) as Arc<dyn PoolIo>);
    let sink = Running::over(size);
    thread::scope(|scope| {
        let bring = scope.spawn(|| bringer.bring_memory(&layer, &sink));
        // One is late, and then long enough for each to be, and late again.
        once(|| {
            let held = pool.held.lock().expect("held");
            let pieces: BTreeSet<u64> = held.iter().map(|(at, _)| *at).collect();
            pieces.len() < held.len()
        });
        thread::sleep(Duration::from_millis(600));
        let mut asked = pool.lets_go();
        asked.sort_unstable();
        let reads = asked.len();
        asked.dedup();
        let pieces = asked.len();
        // Of three, asking for each three times would be too many by two.
        assert!(pieces >= 3, "{pieces} pieces were on their way");
        assert!(
            reads > pieces && reads <= pieces + 2 * (pieces / 8).max(2),
            "{reads} reads of {pieces} pieces"
        );
        bring.join().expect("the bring ends").expect("a bring");
    });
    assert!(sink.is_finished());
    assert!(sink.holds(&memory), "all of it came");
}

/// So many pieces come only once they are asked for again, and what was asked
/// for then not at all.
const STRAGGLE: usize = 12;

/// Where a piece lies, and its first answer while that is held.
type AskedFor = (u64, Option<Held>);

/// A pool that does so to the first pieces it is asked for, and loses the answer
/// for the one after them, until it is told to let go of what it holds.
struct Straggles {
    pool: Arc<dyn PoolIo>,
    /// The pieces asked for; none once it has let go.
    pieces: Mutex<Option<Vec<AskedFor>>>,
    held: Mutex<Vec<Held>>,
}

impl Through for Straggles {
    fn inner(&self) -> &dyn PoolIo {
        &*self.pool
    }

    fn read_then(&self, at: u64, len: usize, done: ReadDone) {
        let pool = Arc::clone(&self.pool);
        let answer: Held = Box::new(move || pool.read_then(at, len, done));
        let mut pieces = self.pieces.lock().expect("pieces");
        // The index is read so too, in less.
        let answers = match pieces.as_mut().filter(|_| len as u64 > MIB / 2) {
            None => Some(answer),
            Some(pieces) => match pieces.iter().position(|(before, _)| *before == at) {
                None if pieces.len() < STRAGGLE => {
                    pieces.push((at, Some(answer)));
                    None
                }
                None if pieces.len() == STRAGGLE => {
                    pieces.push((at, None));
                    self.held.lock().expect("held").push(answer);
                    None
                }
                Some(nth) if nth < STRAGGLE => {
                    self.held.lock().expect("held").push(answer);
                    pieces[nth].1.take()
                }
                _ => Some(answer),
            },
        };
        drop(pieces);
        if let Some(answer) = answers {
            answer();
        }
    }
}

impl Straggles {
    /// Answers all that it is asked from now on; gives what it held.
    fn lets_go(&self) -> Vec<Held> {
        let mut pieces = self.pieces.lock().expect("pieces");
        let first = pieces.take().into_iter().flatten();
        let mut held = std::mem::take(&mut *self.held.lock().expect("held"));
        held.extend(first.filter_map(|(_, first)| first));
        held
    }
}

through!(Straggles);

/// Few pieces are asked for again at a time before anyone waits for them, and few
/// are on their way at all. One that is here is none of either, though another
/// answer for it is still out: or such answers would keep all else from coming.
#[test]
fn answers_still_out_for_what_is_here_hold_up_nothing_else() {
    let place = Place::small();
    let size = 96 * MIB;
    let (layer, memory) = touched_before(&place, "point-straggles", size);
    let pool = Arc::new(Straggles {
        pool: place.base(),
        pieces: Mutex::new(Some(Vec::new())),
        held: Mutex::new(Vec::new()),
    });
    let bringer = place.worker_on("worker-1", Arc::clone(&pool) as Arc<dyn PoolIo>);
    let sink = Running::over(size);
    thread::scope(|scope| {
        let bring = scope.spawn(|| bringer.bring_memory(&layer, &sink));
        once(|| sink.bytes_written() >= size);
        let came = sink.bytes_written();
        let held = pool.lets_go();
        let out = held.len();
        held.into_iter().for_each(|answer| answer());
        bring.join().expect("the bring ends").expect("a bring");
        assert!(came >= size, "{came} bytes came with {out} answers out");
        assert!(out > STRAGGLE, "only {out} answers were out");
    });
    assert!(sink.is_finished());
    assert!(sink.holds(&memory), "all of it came");
}

/// A machine that is stopped while nothing of its memory comes takes the
/// layer with it: the bring hears of that where it waits for what machines
/// ask for, and ends once what it had asked the pool for is in.
#[test]
fn a_layer_forgotten_while_nothing_comes_ends_the_bring() {
    let place = Place::small();
    let size = 96 * MIB;
    let (layer, _, _) = saved(&place, "point-gone", size);
    let pool = Stalls::after(place.base(), 0);
    let bringer = place.worker_on("worker-1", Arc::clone(&pool) as Arc<dyn PoolIo>);
    let sink = Running {
        forgotten: Some(0),
        ..Running::over(size)
    };
    thread::scope(|scope| {
        let bring = scope.spawn(|| bringer.bring_memory(&layer, &sink));
        once(|| !pool.held.lock().expect("held").is_empty());
        thread::sleep(Duration::from_millis(300));
        assert!(!pool.lets_go().is_empty(), "some were still to come");
        let failed = bring.join().expect("the bring ends").unwrap_err();
        assert!(
            matches!(&failed, EngineError::Forgotten(of) if *of == layer),
            "{failed}"
        );
    });
    assert!(sink.bytes_written() < size / 2, "most was never handed in");
    assert!(!sink.is_finished());
}

#[test]
fn a_bring_carries_on_from_what_the_layer_has() {
    let place = Place::small();
    let size = 60 * MIB;
    let (layer, pages, memory) = saved(&place, "point-had", size);
    let bringer = place.worker_with("worker-1", place.base(), 4);
    let had = Pages {
        from: pages[1].from,
        size: Bytes(20 * MIB),
    };
    let sink = Running {
        had: vec![pages[0], had],
        ..Running::over(size)
    };
    bringer.bring_memory(&layer, &sink).expect("bring");
    assert!(sink.finished.load(Ordering::SeqCst));
    let total: u64 = pages.iter().map(|run| run.size.0).sum();
    let came = sink.bytes_written();
    // A piece some of whose pages it lacks comes whole.
    let lacked = total - pages[0].size.0 - had.size.0;
    assert!(
        (lacked..lacked + 2 * MIB).contains(&came),
        "{came} bytes came for the {lacked} it lacked"
    );
    let brought = sink.memory.lock().expect("sink");
    let from = (had.from.0 + had.size.0) as usize;
    assert!(brought[from..] == memory[from..], "the rest of it came");
}

#[test]
fn a_layer_the_module_has_all_of_is_finished_with_nothing_read_again() {
    let place = Place::small();
    let size = 20 * MIB;
    let (layer, pages, _) = saved(&place, "point-all", size);
    let sink = Running {
        had: pages,
        ..Running::over(size)
    };
    place
        .worker("worker-1")
        .bring_memory(&layer, &sink)
        .expect("bring");
    assert_eq!(sink.bytes_written(), 0);
    assert!(sink.finished.load(Ordering::SeqCst));
}

/// A layer forgotten while it comes ends the bring at once, said as what it
/// is, with most of the layer never read; any other refusal fails it too.
#[test]
fn a_layer_forgotten_while_it_comes_ends_the_bring() {
    let place = Place::small();
    let size = 96 * MIB;
    let (layer, _, _) = saved(&place, "point-forgotten", size);
    for (error, forgotten) in [(libc::ESTALE, true), (libc::EFBIG, false)] {
        let sink = Running {
            refuses: Some((5, error)),
            ..Running::over(size)
        };
        let bringer = place.worker_with("worker-1", place.base(), 4);
        let failed = bringer.bring_memory(&layer, &sink).unwrap_err();
        assert_eq!(
            matches!(&failed, EngineError::Forgotten(of) if *of == layer),
            forgotten,
            "{failed}"
        );
        assert!(!sink.finished.load(Ordering::SeqCst), "it is not whole");
        assert_eq!(sink.written.lock().expect("sink").len(), 5);
        let _ = bringer.stop();
    }
}
