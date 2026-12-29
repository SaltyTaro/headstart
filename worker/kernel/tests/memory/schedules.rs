//! Schedules drawn at random. A few small machines run beside each other while
//! they are frozen, copied, merged, put away, unmapped, given back and removed,
//! and while others start over copies of their layers that are still to come,
//! from storage servers that die half way. A plain model says what every page
//! of every machine has to be, and whatever is read is held against it.
//!
//! A failure names its seed. `VIRTAX_TRY_SEED=N` begins with that one, and
//! `VIRTAX_TRY_SCHEDULES=N` runs so many (threads run as they like, so a seed
//! draws the same schedule again, not the same moments).

use std::collections::{BTreeMap, BTreeSet};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, RwLock, RwLockReadGuard, RwLockWriteGuard};
use std::time::{Duration, Instant};

use virtax_host_module::{Control, Incoming, MemoryLayerName, PAGE, Pages, RegionName, Storage};
use virtax_machine::Bytes;

use crate::away::{File, put_away, stop_putting_away};
use crate::coming::runs;
use crate::common::{layer, mapped, own, threads};
use crate::mapping::{Address, Beside, Mapping};
use crate::together::{Random, under};

const PAGES: u64 = 768;
const MIB: u64 = 1 << 20;
/// A page is written a cell at a time, so that a copy of it that lost the
/// other cells shows.
const CELLS: usize = 4;
const WORDS: usize = PAGE as usize / 8 / CELLS;
/// What a page has, cell by cell.
type Cells = [Cell; CELLS];

/// Which write each word of a cell is of, counted over the whole schedule; 0
/// for none, which is zeros. A cell is written from its first word on, so one
/// that is frozen in the middle of a write has the words of that and, behind
/// them, those of what was there before: as so many words from the end.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Cell {
    write: u32,
    before: [(u16, u32); 3],
}

impl Cell {
    fn whole(write: u32) -> Self {
        Self {
            write,
            ..Self::default()
        }
    }

    fn write_of(&self, at: usize) -> u32 {
        let left = WORDS - at;
        let mut before = self.before.iter().rev();
        before
            .find(|(last, _)| left <= usize::from(*last))
            .map_or(self.write, |(_, write)| *write)
    }

    /// The cell whose words are of these writes; None if no run of writes one
    /// after another, each cut short, leaves such a one.
    fn of(writes: &[u32]) -> Option<Self> {
        let mut cell = Self::whole(writes[0]);
        let mut cuts = cell.before.iter_mut();
        for at in 1..WORDS {
            if writes[at] != writes[at - 1] {
                *cuts.next()? = (u16::try_from(WORDS - at).ok()?, writes[at]);
            }
        }
        writes.is_sorted_by(|one, next| one >= next).then_some(cell)
    }
}

const STEPS: u64 = 40;
/// The machines of one schedule at most, and the layers under one of them.
const MACHINES: usize = 5;
const DEPTH: usize = 12;
/// Whatever takes longer than this hangs.
const PATIENCE: Duration = Duration::from_secs(60);

/// What each word of a cell says.
fn word(write: u32, page: u64, cell: usize) -> u64 {
    match write {
        0 => 0,
        _ => (u64::from(write) << 32) | (page << 8) | cell as u64,
    }
}

fn bytes(page: u64, cells: &Cells) -> Vec<u8> {
    let words = |cell: usize| (0..WORDS).map(move |at| word(cells[cell].write_of(at), page, cell));
    (0..CELLS)
        .flat_map(words)
        .flat_map(u64::to_ne_bytes)
        .collect()
}

/// What `bytes` has in place of `cells`, if it has anything else.
fn other(page: u64, cells: &Cells, bytes: &[u8]) -> Option<String> {
    let (words, _) = bytes.as_chunks::<8>();
    words.iter().enumerate().find_map(|(at, found)| {
        let (cell, found) = (at / WORDS, u64::from_ne_bytes(*found));
        let write = cells[cell].write_of(at % WORDS);
        (found != word(write, page, cell)).then(|| {
            format!(
                "page {page}, cell {cell}: write {} is expected, and there is {} (of page {}, cell {})",
                write,
                found >> 32,
                (found >> 8) & 0xff_ffff,
                found & 0xff
            )
        })
    })
}

fn locked<T>(lock: &Mutex<T>) -> MutexGuard<'_, T> {
    lock.lock().expect("no thread of the test panics")
}

fn shared<T>(lock: &RwLock<T>) -> RwLockReadGuard<'_, T> {
    lock.read().expect("no thread of the test panics")
}

fn alone<T>(lock: &RwLock<T>) -> RwLockWriteGuard<'_, T> {
    lock.write().expect("no thread of the test panics")
}

/// A layer under machines: what it has, once it is whole.
struct Under {
    name: MemoryLayerName,
    pages: Arc<BTreeMap<u64, Cells>>,
    whole: Arc<AtomicBool>,
}

struct Machine {
    region: RegionName,
    mapping: Mapping,
    /// The same memory mapped once more, as the storage server has it.
    beside: Beside,
    /// The layers under its own, the lowest first. Whoever touches its memory
    /// holds this, so that whoever takes it alone holds the machine still.
    under: RwLock<Vec<Arc<Under>>>,
    /// Held to give pages back, and alone while it is frozen as it runs: what
    /// a page given back reads as depends on which of the two came first.
    steady: RwLock<()>,
    /// What its own layer has. A page's lock is held while it is touched.
    own: Vec<RwLock<Option<Cells>>>,
    /// The pages written or given back since the module was last asked.
    written: Mutex<BTreeSet<u64>>,
}

// SAFETY: the two mappings live as long as the machine, which is taken away only once no thread has it any more; their pages are read and written
// through volatile accesses alone, each under its lock.
unsafe impl Sync for Machine {}

// SAFETY: as for Sync: an address is no thread's own.
unsafe impl Send for Machine {}

impl Machine {
    fn over(control: &Control, under: Vec<Arc<Under>>, name: &str) -> Self {
        let layers: Vec<MemoryLayerName> = under.iter().map(|layer| layer.name.clone()).collect();
        let (region, mapping) = mapped(control, PAGES, &layers, name);
        Self {
            region: region.name,
            beside: mapping.beside(),
            mapping,
            under: RwLock::new(under),
            steady: RwLock::default(),
            own: (0..PAGES).map(|_| RwLock::new(None)).collect(),
            written: Mutex::default(),
        }
    }

    fn sees(under: &[Arc<Under>], page: u64, own: Option<Cells>) -> Cells {
        own.or_else(|| {
            let mut layers = under.iter().rev();
            layers.find_map(|layer| layer.pages.get(&page).copied())
        })
        .unwrap_or_default()
    }

    fn address(&self, random: &mut Random) -> Address {
        match random.below(3) {
            0 => self.beside.address(),
            _ => self.mapping.address(),
        }
    }
}

struct Schedule<'a> {
    seed: u64,
    control: &'a Control,
    storage: &'a Storage,
    machines: RwLock<Vec<Arc<Machine>>>,
    /// Every layer under a machine that the module still has.
    layers: Mutex<Vec<Arc<Under>>>,
    writes: AtomicU32,
    names: AtomicU64,
    ends: AtomicBool,
    wrong: Mutex<Vec<String>>,
    done: &'a Done,
}

/// How often each thing was done, over all schedules.
#[derive(Default)]
struct Done {
    read: AtomicU64,
    written: AtomicU64,
    given_back: AtomicU64,
    frozen: AtomicU64,
    started: AtomicU64,
    came: AtomicU64,
    merged: AtomicU64,
    died: AtomicU64,
    forgotten: AtomicU64,
    unmapped: AtomicU64,
}

fn one(count: &AtomicU64) {
    count.fetch_add(1, Ordering::Relaxed);
}

/// Has the kernel read the page of this process, by the way another process
/// would (`remotely`), or as it copies what a program writes.
fn read_by_kernel(address: &Address, page: u64, remotely: bool) -> std::io::Result<Vec<u8>> {
    let from = address.0.wrapping_add((page * PAGE) as usize);
    let mut into = vec![0u8; PAGE as usize];
    let done = if remotely {
        let local = libc::iovec {
            iov_base: into.as_mut_ptr().cast(),
            iov_len: into.len(),
        };
        let remote = libc::iovec {
            iov_base: from.cast(),
            iov_len: into.len(),
        };
        // SAFETY: both name a page's bytes, one of the vector, one of the live mapping.
        unsafe {
            libc::process_vm_readv(libc::getpid(), &raw const local, 1, &raw const remote, 1, 0)
        }
    } else {
        let mut ends = [0; 2];
        // SAFETY: pipe2 fills the two descriptors, which are then this function's own; the page is of the live mapping, and a pipe takes 64 KiB before a write waits.
        unsafe {
            if libc::pipe2(ends.as_mut_ptr(), libc::O_CLOEXEC) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            let ends = ends.map(|end| OwnedFd::from_raw_fd(end));
            let wrote = libc::write(ends[1].as_raw_fd(), from.cast(), into.len());
            if wrote == PAGE as isize {
                libc::read(ends[0].as_raw_fd(), into.as_mut_ptr().cast(), into.len())
            } else {
                wrote
            }
        }
    };
    match done {
        done if done == PAGE as isize => Ok(into),
        _ => Err(std::io::Error::last_os_error()),
    }
}

impl<'a> Schedule<'a> {
    fn name(&self) -> String {
        let nth = self.names.fetch_add(1, Ordering::Relaxed);
        format!("drawn-{}-{}-{nth}", std::process::id(), self.seed)
    }

    fn wrong(&self, what: String) {
        locked(&self.wrong).push(what);
        self.ends.store(true, Ordering::Release);
    }

    /// Reads a page in one of the ways there are, and holds it against the
    /// model.
    fn read(&self, machine: &Machine, page: u64, random: &mut Random) {
        let under = shared(&machine.under);
        let own = shared(&machine.own[page as usize]);
        let cells = Machine::sees(&under, page, *own);
        let address = machine.address(random);
        let coming = under
            .iter()
            .any(|layer| !layer.whole.load(Ordering::Acquire));
        let way = random.below(20);
        let found = match way {
            0 | 1 => read_by_kernel(&address, page, way == 0),
            2 => {
                let mut into = vec![0u8; PAGE as usize];
                let one_page = runs(&[(page, 1)]).remove(0);
                match self.control.read(&machine.region, one_page, &mut into) {
                    Ok(Ok(_)) => Ok(into),
                    Ok(Err(missing)) => Err(std::io::Error::other(missing)),
                    // What is still to come is not waited for there.
                    Err(error) if coming && error.raw_os_error() == Some(libc::EBUSY) => return,
                    Err(error) => Err(error),
                }
            }
            _ => {
                let from = address.0.wrapping_add((page * PAGE) as usize).cast::<u64>();
                // SAFETY: the words of a page of the live mapping.
                let read = |at: usize| unsafe { from.add(at).read_volatile() };
                Ok((0..WORDS * CELLS)
                    .flat_map(|at| read(at).to_ne_bytes())
                    .collect())
            }
        };
        one(&self.done.read);
        match found {
            Err(error) => self.wrong(format!(
                "page {page} of {:?}, way {way}: {error}",
                machine.region
            )),
            Ok(found) => {
                if let Some(other) = other(page, &cells, &found) {
                    self.wrong(format!("{:?}, way {way}: {other}", machine.region));
                }
            }
        }
    }

    fn write(&self, machine: &Machine, page: u64, random: &mut Random) {
        let under = shared(&machine.under);
        let mut own = alone(&machine.own[page as usize]);
        let mut cells = Machine::sees(&under, page, *own);
        let address = machine.address(random);
        let from = address.0.wrapping_add((page * PAGE) as usize).cast::<u64>();
        let which = random.below(CELLS as u64 + 1) as usize;
        for cell in (0..CELLS).filter(|cell| which == CELLS || which == *cell) {
            let write = self.writes.fetch_add(1, Ordering::Relaxed) + 1;
            cells[cell] = Cell::whole(write);
            for at in cell * WORDS..(cell + 1) * WORDS {
                // SAFETY: a word of a page of the live, writable mapping, whose lock is held.
                unsafe { from.add(at).write_volatile(word(write, page, cell)) };
            }
        }
        *own = Some(cells);
        locked(&machine.written).insert(page);
        one(&self.done.written);
    }

    /// Gives a few pages back, as a guest's balloon does: they read as what
    /// lies below them then.
    fn give_back(&self, machine: &Machine, first: u64, random: &mut Random) {
        let _steady = shared(&machine.steady);
        let _under = shared(&machine.under);
        let count = (1 + random.below(16)).min(PAGES - first);
        let mut own: Vec<_> = (first..first + count)
            .map(|page| (page, alone(&machine.own[page as usize])))
            .collect();
        let had = own.iter().filter(|(_, own)| own.is_some()).count() as u64;
        match machine.mapping.memory.release(first, count) {
            // One copied up as it was only looked at may be there too.
            Ok(released) if released >= had => {}
            answer => self.wrong(format!("{had} pages are given back: {answer:?}")),
        }
        for (page, own) in &mut own {
            if own.take().is_some() {
                locked(&machine.written).insert(*page);
            }
        }
        self.done.given_back.fetch_add(had, Ordering::Relaxed);
    }

    /// Has pages mapped ahead of their use, as the storage server does before
    /// it copies to or from them.
    fn populate(&self, machine: &Machine, first: u64, random: &mut Random) {
        const READ: libc::c_int = 22;
        const WRITE: libc::c_int = 23;
        let _under = shared(&machine.under);
        let count = (1 + random.below(8)).min(PAGES - first);
        let _own: Vec<_> = (first..first + count)
            .map(|page| shared(&machine.own[page as usize]))
            .collect();
        let from = machine
            .address(random)
            .0
            .wrapping_add((first * PAGE) as usize);
        let how = [READ, WRITE][random.below(2) as usize];
        // SAFETY: pages of the live mapping, whose contents this does not change.
        if unsafe { libc::madvise(from.cast(), (count * PAGE) as usize, how) } != 0 {
            let error = std::io::Error::last_os_error();
            self.wrong(format!(
                "{count} pages from {first} on are not had: {error}"
            ));
        }
    }

    /// What a machine's processors and the storage server do to its memory.
    fn run(&self, mut random: Random, since: &AtomicU64, began: Instant) {
        while !self.ends.load(Ordering::Acquire) {
            let machine = {
                let machines = shared(&self.machines);
                Arc::clone(&machines[random.below(machines.len() as u64) as usize])
            };
            // Half of the time among a few pages, so that threads meet there.
            let page = match random.below(2) {
                0 => random.below(24) * 5,
                _ => random.below(PAGES),
            };
            since.store(began.elapsed().as_millis() as u64 + 1, Ordering::Release);
            match random.below(100) {
                0..62 => self.read(&machine, page, &mut random),
                62..94 => self.write(&machine, page, &mut random),
                94..97 => self.populate(&machine, page, &mut random),
                _ => self.give_back(&machine, page, &mut random),
            }
            since.store(0, Ordering::Release);
        }
    }

    /// The pages of a layer that is whole, held against what it should have.
    /// None when the module has gone wrong with it.
    fn saved(&self, name: &MemoryLayerName) -> Option<BTreeMap<u64, Vec<u8>>> {
        let read = || -> std::io::Result<BTreeMap<u64, Vec<u8>>> {
            let layer = self
                .storage
                .outgoing(name)?
                .map_err(std::io::Error::other)?;
            let mut pages = BTreeMap::new();
            for run in layer.pages()? {
                let mut bytes = vec![0; run.size.0 as usize];
                layer.read(run.from.0, &mut bytes)?;
                for (nth, page) in bytes.chunks(PAGE as usize).enumerate() {
                    pages.insert(run.from.0 / PAGE + nth as u64, page.to_vec());
                }
            }
            Ok(pages)
        };
        read()
            .map_err(|error| self.wrong(format!("{name:?} is not read out: {error}")))
            .ok()
    }

    /// Freezes a machine that is held `still`, or that runs meanwhile: then a
    /// page written at that moment may be in the frozen layer as it was before
    /// or after, or in between, and what it is there is taken from the layer
    /// itself. The machine sees each write whole all the same.
    fn freeze(&self, machine: &Machine, still: bool) {
        let _steady = alone(&machine.steady);
        let held = still.then(|| alone(&machine.under));
        if held
            .as_ref()
            .map_or_else(|| shared(&machine.under).len(), |under| under.len())
            >= DEPTH
        {
            return;
        }
        let own_now =
            || -> Vec<Option<Cells>> { machine.own.iter().map(|own| *shared(own)).collect() };
        let before = own_now();
        let frozen = match self.control.freeze(&machine.region, &own()) {
            Ok(Ok(region)) => under(&region)
                .pop()
                .expect("a frozen region has a layer under it"),
            answer => return self.wrong(format!("{:?} is not frozen: {answer:?}", machine.region)),
        };
        one(&self.done.frozen);
        let mut chain = held.unwrap_or_else(|| alone(&machine.under));
        let after = own_now();
        let Some(saved) = self.saved(&frozen) else {
            return;
        };
        let mut pages = BTreeMap::new();
        for page in 0..PAGES {
            let (was, is) = (before[page as usize], after[page as usize]);
            let (low, high) = (
                Machine::sees(&chain, page, was),
                Machine::sees(&chain, page, is),
            );
            // It may also have a page that was only copied up, unchanged.
            let Some(bytes) = saved.get(&page) else {
                if was.is_some() {
                    self.wrong(format!(
                        "page {page} is not in the layer frozen of {:?}",
                        machine.region
                    ));
                }
                continue;
            };
            let (words, _) = bytes.as_chunks::<8>();
            let mut cells = Cells::default();
            for (cell, words) in words.chunks(WORDS).enumerate() {
                let writes = words.iter().map(|word| u64::from_ne_bytes(*word) >> 32);
                let writes: Vec<u32> = writes.map(|write| write as u32).collect();
                match Cell::of(&writes) {
                    Some(found) => cells[cell] = found,
                    None => self.wrong(format!(
                        "page {page}, cell {cell} in the layer frozen of {:?} is mixed of the writes {writes:?}",
                        machine.region
                    )),
                }
            }
            if let Some(other) = other(page, &cells, bytes) {
                self.wrong(format!(
                    "in the layer frozen of {:?}: {other}",
                    machine.region
                ));
            }
            let between = |at: usize| {
                let write_of = |cells: &Cells| cells[at / WORDS].write_of(at % WORDS);
                (write_of(&low)..=write_of(&high)).contains(&write_of(&cells))
            };
            if !(0..WORDS * CELLS).all(between) {
                self.wrong(format!(
                    "page {page} in the layer frozen of {:?} has the writes {cells:?}: they were {low:?} before, and are {high:?}",
                    machine.region
                ));
            }
            pages.insert(page, cells);
        }
        // What was written since is in the new layer of its own; what was not
        // is seen in the frozen one.
        for (page, own) in machine.own.iter().enumerate() {
            let mut own = alone(own);
            if own.is_some() && *own == pages.get(&(page as u64)).copied() {
                *own = None;
            }
        }
        let layer = Arc::new(Under {
            name: frozen,
            pages: Arc::new(pages),
            whole: Arc::new(AtomicBool::new(true)),
        });
        locked(&self.layers).push(Arc::clone(&layer));
        chain.push(layer);
    }

    /// Hands a layer in as storage servers do, one after another where one
    /// dies: what faults ask for first, two pieces side by side, now and then
    /// one twice.
    fn hand_in(
        &self,
        name: &MemoryLayerName,
        pages: &BTreeMap<u64, Cells>,
        whole: &AtomicBool,
        mut random: Random,
    ) {
        let piece = [1, 4, 16, 32][random.below(4) as usize];
        let mut dies = random.below(3);
        loop {
            let Some(incoming) = self.opened(name, pages) else {
                return;
            };
            let there: BTreeSet<u64> = match incoming.pages() {
                Ok(runs) => pages_of(&runs).collect(),
                Err(error) => return self.wrong(format!("what {name:?} has is not told: {error}")),
            };
            let mut left: Vec<u64> = pages
                .keys()
                .filter(|page| !there.contains(page))
                .map(|page| page / piece)
                .collect::<BTreeSet<_>>()
                .into_iter()
                .collect();
            if random.below(2) == 0 {
                for at in (1..left.len()).rev() {
                    left.swap(at, random.below(at as u64 + 1) as usize);
                }
            }
            let ends_after = match dies {
                0 => usize::MAX,
                _ => random.below(left.len() as u64 + 1) as usize,
            };
            let pause = [0, 50, 400, 1500][random.below(4) as usize];
            let seeds = [random.below(u64::MAX), random.below(u64::MAX)];
            let (left, handed) = (&Mutex::new(left), &AtomicU64::new(0));
            let gone = &AtomicBool::new(false);
            std::thread::scope(|scope| {
                for seed in seeds {
                    let incoming = &incoming;
                    scope.spawn(move || {
                        let mut random = Random(seed | 1);
                        while !gone.load(Ordering::Acquire)
                            && handed.load(Ordering::Acquire) < ends_after as u64
                        {
                            let Some(next) = self.next(incoming, left, piece, gone) else {
                                return;
                            };
                            let which = next * piece..(next + 1) * piece;
                            for _ in 0..1 + u64::from(random.below(8) == 0) {
                                self.lay(incoming, pages.range(which.clone()), gone);
                            }
                            handed.fetch_add(1, Ordering::AcqRel);
                            if pause != 0 {
                                std::thread::sleep(Duration::from_micros(random.below(pause)));
                            }
                        }
                    });
                }
            });
            if gone.load(Ordering::Acquire) {
                return;
            }
            if locked(left).is_empty() && dies == 0 {
                match incoming.make_whole() {
                    Ok(()) => {
                        whole.store(true, Ordering::Release);
                        one(&self.done.came);
                    }
                    Err(error) if is_forgotten(&error) => {}
                    Err(error) => self.wrong(format!("{name:?} is not whole: {error}")),
                }
                return;
            }
            dies = dies.saturating_sub(1);
            one(&self.done.died);
            drop(incoming);
            std::thread::sleep(Duration::from_micros(random.below(5000)));
        }
    }

    /// Opens a layer to hand it in, its pages told; None once it is forgotten.
    fn opened(&self, name: &MemoryLayerName, pages: &BTreeMap<u64, Cells>) -> Option<Incoming> {
        let incoming = match self.storage.incoming(name) {
            Ok(Ok(incoming)) => incoming,
            Ok(Err(_)) => return None,
            Err(error) => {
                self.wrong(format!("{name:?} is not opened: {error}"));
                return None;
            }
        };
        let told: Vec<(u64, u64)> = pages.keys().map(|page| (*page, 1)).collect();
        match incoming.expect(&runs(&told)) {
            Ok(()) => Some(incoming),
            Err(error) => {
                if !is_forgotten(&error) {
                    self.wrong(format!("{name:?} is not told: {error}"));
                }
                None
            }
        }
    }

    /// The piece to hand in next: one that a fault waits for, if there is one.
    fn next(
        &self,
        incoming: &Incoming,
        left: &Mutex<Vec<u64>>,
        piece: u64,
        gone: &AtomicBool,
    ) -> Option<u64> {
        let wanted = match incoming.wanted(Duration::ZERO) {
            Ok(wanted) => wanted,
            Err(error) => {
                if !is_forgotten(&error) {
                    self.wrong(format!("what is wanted is not told: {error}"));
                }
                gone.store(true, Ordering::Release);
                return None;
            }
        };
        let mut left = locked(left);
        for page in wanted {
            if let Some(at) = left.iter().position(|next| *next == page / piece) {
                let first = left.remove(at);
                left.push(first);
            }
        }
        left.pop()
    }

    fn lay<'p>(
        &self,
        incoming: &Incoming,
        pages: impl Iterator<Item = (&'p u64, &'p Cells)>,
        gone: &AtomicBool,
    ) {
        // Pages side by side go in together.
        let mut together: Vec<(u64, Vec<u8>)> = Vec::new();
        for (page, cells) in pages {
            let bytes = bytes(*page, cells);
            match together.last_mut() {
                Some((first, had)) if *first + had.len() as u64 / PAGE == *page => {
                    had.extend(bytes)
                }
                _ => together.push((*page, bytes)),
            }
        }
        for (first, bytes) in together {
            if let Err(error) = incoming.write(first * PAGE, &bytes) {
                if !is_forgotten(&error) {
                    self.wrong(format!("page {first} on is not taken: {error}"));
                }
                return gone.store(true, Ordering::Release);
            }
        }
    }

    /// Starts a machine over the layers of another: over the very same, or
    /// over copies of some of them that are still to come, as on a server that
    /// never had them.
    fn start<'s>(
        &'s self,
        scope: &'s std::thread::Scope<'s, '_>,
        of: &Machine,
        random: &mut Random,
    ) {
        let mut chain = shared(&of.under).clone();
        if chain.is_empty() {
            return;
        }
        if random.below(4) != 0 {
            for layer in &mut chain {
                if layer.pages.is_empty() || random.below(3) == 0 {
                    continue;
                }
                let copy = Arc::new(Under {
                    name: self::layer(&self.name()),
                    pages: Arc::clone(&layer.pages),
                    whole: Arc::default(),
                });
                match self.control.receive(&copy.name, Bytes(PAGES * PAGE)) {
                    Ok(Ok(_)) => {}
                    answer => return self.wrong(format!("no layer is received: {answer:?}")),
                }
                locked(&self.layers).push(Arc::clone(&copy));
                // A region goes over it once its pages are told.
                if self.opened(&copy.name, &copy.pages).is_none() {
                    return self.wrong(format!("{:?} is not told", copy.name));
                }
                let (name, pages, whole) = (
                    copy.name.clone(),
                    Arc::clone(&copy.pages),
                    Arc::clone(&copy.whole),
                );
                let random = Random(random.below(u64::MAX) | 1);
                scope.spawn(move || self.hand_in(&name, &pages, &whole, random));
                *layer = copy;
            }
        }
        let machine = Machine::over(self.control, chain, &self.name());
        alone(&self.machines).push(Arc::new(machine));
        one(&self.done.started);
    }

    /// Makes one layer of a few under the machine, which runs on.
    fn merge(&self, machine: &Machine, random: &mut Random) {
        let chain = shared(&machine.under).clone();
        let first = random.below(chain.len() as u64 + 1) as usize;
        let whole = |layer: &&Arc<Under>| layer.whole.load(Ordering::Acquire);
        let merged: Vec<Arc<Under>> = chain[first..].iter().take_while(whole).cloned().collect();
        if merged.len() < 2 {
            return;
        }
        let names: Vec<MemoryLayerName> = merged.iter().map(|layer| layer.name.clone()).collect();
        let name = layer(&self.name());
        match self.control.merge(&machine.region, &names, &name) {
            Ok(Ok(_)) => {}
            answer => return self.wrong(format!("{names:?} are not merged: {answer:?}")),
        }
        let mut pages = BTreeMap::new();
        for layer in &merged {
            pages.extend(layer.pages.iter().map(|(page, cells)| (*page, *cells)));
        }
        let layer = Arc::new(Under {
            name,
            pages: Arc::new(pages),
            whole: Arc::new(AtomicBool::new(true)),
        });
        locked(&self.layers).push(Arc::clone(&layer));
        alone(&machine.under).splice(first..first + merged.len(), [layer]);
        one(&self.done.merged);
    }

    /// Every page written since it was last asked is told, with the machine
    /// held still.
    fn ask_what_was_written(&self, machine: &Machine) {
        let _still = alone(&machine.under);
        match self.control.written(&machine.region, Bytes(PAGES * PAGE)) {
            Ok(Ok(told)) => {
                let told: BTreeSet<u64> = pages_of(&told).collect();
                let mut written = locked(&machine.written);
                if let Some(page) = written.iter().find(|page| !told.contains(page)) {
                    self.wrong(format!(
                        "page {page} of {:?} is not told as written",
                        machine.region
                    ));
                }
                written.clear();
            }
            answer => self.wrong(format!("{answer:?} in place of what was written")),
        }
    }

    fn follow_the_trail(&self, machine: &Machine, random: &mut Random) {
        let answer = match random.below(3) {
            0 => self.control.trail(&machine.region).map(|told| {
                told.map(|trail| {
                    let once: BTreeSet<&u32> = trail.iter().collect();
                    if once.len() != trail.len()
                        || trail.iter().any(|page| u64::from(*page) >= PAGES)
                    {
                        self.wrong(format!("the trail of {:?} is {trail:?}", machine.region));
                    }
                })
            }),
            way => {
                one(&self.done.unmapped);
                self.control.restart_trail(&machine.region, way == 1)
            }
        };
        if !matches!(answer, Ok(Ok(()))) {
            self.wrong(format!("{answer:?} in place of a trail"));
        }
    }

    /// Takes a machine away once nobody touches it any more.
    fn remove(&self, machine: Arc<Machine>) {
        let deadline = Instant::now() + PATIENCE;
        let mut machine = machine;
        let machine = loop {
            match Arc::try_unwrap(machine) {
                Ok(machine) => break machine,
                Err(_) if Instant::now() > deadline => {
                    return self.wrong(String::from("a machine is touched for ever"));
                }
                Err(still) => machine = still,
            }
            std::thread::sleep(Duration::from_micros(200));
        };
        let Machine {
            region,
            mapping,
            beside,
            ..
        } = machine;
        drop((beside, mapping));
        match self.control.remove(&region) {
            Ok(Ok(_)) => {}
            answer => self.wrong(format!("{region:?} is not removed: {answer:?}")),
        }
    }

    /// Forgets the layers no machine lies on any more, also those still to
    /// come.
    fn forget(&self) {
        locked(&self.layers).retain(|layer| {
            if Arc::strong_count(layer) > 1 {
                return true;
            }
            match self.control.forget(&layer.name) {
                Ok(Ok(_)) => one(&self.done.forgotten),
                answer => self.wrong(format!("{:?} is not forgotten: {answer:?}", layer.name)),
            }
            false
        });
    }

    /// One step of the schedule.
    fn step<'s>(&'s self, scope: &'s std::thread::Scope<'s, '_>, random: &mut Random) {
        let (many, machine) = {
            let machines = shared(&self.machines);
            let nth = random.below(machines.len() as u64) as usize;
            (machines.len(), Arc::clone(&machines[nth]))
        };
        match random.below(12) {
            0..4 => self.freeze(&machine, random.below(3) == 0),
            4..7 if many < MACHINES => self.start(scope, &machine, random),
            7 | 8 => self.merge(&machine, random),
            9 => self.ask_what_was_written(&machine),
            10 => self.follow_the_trail(&machine, random),
            _ if many > 1 => {
                alone(&self.machines).retain(|one| !Arc::ptr_eq(one, &machine));
                self.remove(machine);
                self.forget();
            }
            _ => {}
        }
    }

    /// Reads every page of every machine and of every layer, and takes all of
    /// it out of the module.
    fn ended(&self) {
        let mut random = Random(self.seed | 1);
        for machine in shared(&self.machines).iter() {
            for page in 0..PAGES {
                self.read(machine, page, &mut random);
            }
        }
        for layer in locked(&self.layers).iter() {
            let Some(saved) = self.saved(&layer.name) else {
                continue;
            };
            if !saved.keys().eq(layer.pages.keys()) {
                self.wrong(format!("{:?} has other pages than it should", layer.name));
            }
            for (page, bytes) in &saved {
                let cells = layer.pages.get(page).copied().unwrap_or_default();
                if let Some(other) = other(*page, &cells, bytes) {
                    self.wrong(format!("{:?}: {other}", layer.name));
                }
            }
        }
        let machines = std::mem::take(&mut *alone(&self.machines));
        for machine in machines {
            self.remove(machine);
        }
        self.forget();
    }
}

fn pages_of(runs: &[Pages]) -> impl Iterator<Item = u64> {
    runs.iter()
        .flat_map(|run| run.from.0 / PAGE..(run.from.0 + run.size.0) / PAGE)
}

/// Whether the module refuses what is handed in as the layer is forgotten.
fn is_forgotten(error: &std::io::Error) -> bool {
    error.raw_os_error() == Some(libc::ESTALE)
}

/// Runs the schedule of `seed`; what went wrong in it.
fn drawn(seed: u64, control: &Control, storage: &Storage, done: &Done) -> Vec<String> {
    let mut random = Random(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1);
    let schedule = Schedule {
        seed,
        control,
        storage,
        machines: RwLock::default(),
        layers: Mutex::default(),
        writes: AtomicU32::new(0),
        names: AtomicU64::new(0),
        ends: AtomicBool::new(false),
        wrong: Mutex::default(),
        done,
    };
    let first = Machine::over(control, Vec::new(), &schedule.name());
    for page in (0..PAGES).filter(|page| page % 7 != 3) {
        schedule.write(&first, page, &mut random);
    }
    alone(&schedule.machines).push(Arc::new(first));
    let began = Instant::now();
    let since: [AtomicU64; 5] = Default::default();
    let over = AtomicBool::new(false);
    std::thread::scope(|watched| {
        // A thread that hangs in a fault cannot be ended: the process is.
        watched.spawn(|| {
            while !over.load(Ordering::Acquire) {
                std::thread::sleep(Duration::from_millis(20));
                let now = began.elapsed().as_millis() as u64;
                let longest = since.iter().map(|since| since.load(Ordering::Acquire));
                let longest = longest.filter(|since| *since != 0).min().unwrap_or(now);
                if now.saturating_sub(longest) > PATIENCE.as_millis() as u64 {
                    eprintln!(
                        "virtax-try: seed {seed}: something hangs: {:?}",
                        locked(&schedule.wrong)
                    );
                    std::process::abort();
                }
            }
        });
        std::thread::scope(|scope| {
            for since in &since[1..] {
                let random = Random(random.below(u64::MAX) | 1);
                scope.spawn(|| schedule.run(random, since, began));
            }
            let mut step = 0;
            while step < STEPS && !schedule.ends.load(Ordering::Acquire) {
                since[0].store(began.elapsed().as_millis() as u64 + 1, Ordering::Release);
                schedule.step(scope, &mut random);
                since[0].store(0, Ordering::Release);
                std::thread::sleep(Duration::from_micros(random.below(2000)));
                step += 1;
            }
            schedule.ends.store(true, Ordering::Release);
        });
        schedule.ended();
        over.store(true, Ordering::Release);
    });
    let wrong = locked(&schedule.wrong);
    wrong
        .iter()
        .map(|what| format!("seed {seed}: {what}"))
        .collect()
}

fn asked(name: &str) -> Option<u64> {
    std::env::var(name).ok()?.parse().ok()
}

#[test]
#[ignore = "needs root and the host module loaded"]
fn machines_see_what_a_plain_copy_has_whatever_is_done_at_once() {
    let control = crate::common::open().unwrap();
    let storage = Storage::open().unwrap();
    let file = File::made("drawn", 1024 * MIB);
    let putting = put_away(&control, &file, 4 * MIB);
    let (first, many) = (
        asked("VIRTAX_TRY_SEED").unwrap_or(1),
        asked("VIRTAX_TRY_SCHEDULES").unwrap_or(120),
    );
    let (next, done) = (&AtomicU64::new(first), &Done::default());
    let wrong = &Mutex::new(Vec::new());
    let began = Instant::now();
    std::thread::scope(|scope| {
        for _ in 0..(threads() / 2).clamp(1, 8) {
            let (control, storage, file) = (&control, &storage, &file);
            scope.spawn(move || {
                while locked(wrong).is_empty() {
                    let seed = next.fetch_add(1, Ordering::Relaxed);
                    if seed >= first + many {
                        return;
                    }
                    // How much is kept in memory changes under all of them.
                    let keep = [1, 2, 6, 1024][(seed % 4) as usize] * MIB;
                    control
                        .put_away(Some(&file.host()), Some(Bytes(keep)))
                        .unwrap();
                    let found = drawn(seed, control, storage, done);
                    locked(wrong).extend(found);
                }
            });
        }
    });
    drop(putting);
    stop_putting_away(&control);
    let count = |count: &AtomicU64| count.load(Ordering::Relaxed);
    println!(
        "virtax-try: {} schedules in {:.0?}: {} reads and {} writes, {} pages given back, {} machines started and {} frozen, {} layers came from {} storage servers that died, {} merges, {} layers forgotten, {} times all was unmapped",
        next.load(Ordering::Relaxed).min(first + many) - first,
        began.elapsed(),
        count(&done.read),
        count(&done.written),
        count(&done.given_back),
        count(&done.started),
        count(&done.frozen),
        count(&done.came),
        count(&done.died),
        count(&done.merged),
        count(&done.forgotten),
        count(&done.unmapped),
    );
    let wrong = locked(wrong);
    assert!(
        wrong.is_empty(),
        "{}",
        wrong
            .iter()
            .take(12)
            .cloned()
            .collect::<Vec<_>>()
            .join("\n")
    );
}
