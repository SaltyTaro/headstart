use std::collections::BTreeMap;
use std::fs;
use std::mem::DropGuard;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, PoisonError, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use virtax_host_module::Pages;
use virtax_pool::Class;

use super::cluster::{AnyLayer, Asking, MemoryLayerName, PoolName, Segment, Told};
use super::engine::{Engine, InUse};
use super::format::{
    BLOCK, BLOCK_U64, MemoryHeader, MemoryIndex, PIECE, Saving, SavingPlace, SegmentKind, data_crc,
    tag,
};
use super::gathered;
use super::pace::{Left, Pace, Share};
use super::pieces::{LOOK_AGAIN, Pieces, Taker};
use super::pin::Said;
use super::place::{Behind, PoolPlace, Stream, flush_all};
use super::pool::{FilePool, PoolFailure, PoolIo};
use super::shared::Shared;
use super::store::escaped;
use super::turns::{Turn, Turns};
use super::{EngineError, PageSink, PageSource};

const IN_FLIGHT: usize = 16;
const BRING_IN_FLIGHT: u64 = 1024;
/// How long the module is waited on for what machines ask for, before the
/// bring is looked at: whether it goes on.
const WANTED_WITHIN: Duration = Duration::from_millis(100);
/// Writers handing a brought layer in to the host module: the module lays
/// each write's pages in one pass, and its rate grows up to eight of them.
const BRING_WRITERS: usize = 8;

/// Time summed into a counter many threads add to.
#[derive(Default)]
struct Spent(AtomicU64);

impl Spent {
    fn since(&self, at: Instant) {
        let nanos = u64::try_from(at.elapsed().as_nanos()).unwrap_or(u64::MAX);
        self.0.fetch_add(nanos, Ordering::Relaxed);
    }

    /// The time summed, shared out over `ways` threads that ran side by side.
    fn ms(&self, ways: usize) -> u64 {
        self.0.load(Ordering::Relaxed) / 1_000_000 / ways.max(1) as u64
    }
}

fn ms(spent: Duration) -> u64 {
    u64::try_from(spent.as_millis()).unwrap_or(u64::MAX)
}

/// A piece while its parts come, one from each segment it lies in: most lie
/// in one.
struct Gathering {
    parts: Vec<Option<Vec<u8>>>,
    failed: bool,
}

impl Gathering {
    fn of(parts: usize) -> Self {
        Self {
            parts: vec![None; parts],
            failed: false,
        }
    }

    /// The `nth` part came, or did not. Says what becomes of the piece, once:
    /// it is whole with its last part, and lost with the first that fails.
    /// The buffers it has no more use for go back to `pieces`.
    fn came(
        &mut self,
        nth: usize,
        read: Result<Vec<u8>, PoolFailure>,
        pieces: &Pieces,
    ) -> Option<Result<Vec<u8>, EngineError>> {
        match read {
            Ok(part) if self.failed => {
                pieces.give(part);
                None
            }
            Ok(part) => {
                self.parts[nth] = Some(part);
                if self.parts.iter().any(Option::is_none) {
                    return None;
                }
                let mut parts = self.parts.drain(..).flatten();
                let mut whole = parts.next().unwrap_or_default();
                for part in parts {
                    whole.extend_from_slice(&part);
                    pieces.give(part);
                }
                Some(Ok(whole))
            }
            Err(failure) => {
                pieces.lost();
                if std::mem::replace(&mut self.failed, true) {
                    return None;
                }
                for part in self.parts.drain(..).flatten() {
                    pieces.give(part);
                }
                Some(Err(failure.into()))
            }
        }
    }
}
const FLUSH_EVERY: u64 = 64 << 20;
const SAVING_EVERY: std::time::Duration = std::time::Duration::from_secs(1);

/// One save of a layer of memory, whose answer every order to save the same
/// layer meanwhile gets.
#[derive(Default)]
pub struct OneSave {
    answer: Mutex<Option<Result<(), String>>>,
    answered: Condvar,
}

impl OneSave {
    fn answer(&self, answer: Result<(), String>) {
        let mut held = self.answer.lock().unwrap_or_else(PoisonError::into_inner);
        held.get_or_insert(answer);
        drop(held);
        self.answered.notify_all();
    }

    fn wait(&self) -> Result<(), String> {
        let mut held = self.answer.lock().unwrap_or_else(PoisonError::into_inner);
        loop {
            if let Some(answer) = held.as_ref() {
                return answer.clone();
            }
            held = self
                .answered
                .wait(held)
                .unwrap_or_else(PoisonError::into_inner);
        }
    }
}

/// What the pool holds of a layer of memory.
enum InThePool {
    Nothing(Vec<PoolPlace>),
    Whole(Vec<PoolPlace>),
    Begun(BTreeMap<u32, PoolPlace>, Vec<PoolPlace>),
}
const MAX_INDEX: u64 = 1 << 30;
/// How much of a layer is read at once for its index, which is seldom longer:
/// a pool far away takes as long for a block of it.
const INDEX_AT_ONCE: u64 = 256 << 10;

struct Runs {
    pages: Vec<Pages>,
    starts: Vec<u64>,
    total: u64,
}

/// The runs of a layer by where their pages lie, each with where its data
/// starts: another order than that of the data where pages were gathered
/// ahead of the others ([`gathered`]).
struct ByPlace(Vec<(Pages, u64)>);

impl ByPlace {
    fn of(runs: &Runs) -> Self {
        let starts = runs.starts.iter().copied();
        let mut runs: Vec<(Pages, u64)> = runs.pages.iter().cloned().zip(starts).collect();
        runs.sort_unstable_by_key(|(run, _)| run.from.0);
        Self(runs)
    }

    fn pages(&self) -> Vec<Pages> {
        self.0.iter().map(|(run, _)| *run).collect()
    }

    /// The pieces that hold the pages of `asked`, each once.
    fn pieces_of(&self, asked: &Pages) -> Vec<u64> {
        let end = asked.from.0 + asked.size.0;
        let first = self
            .0
            .partition_point(|(run, _)| run.from.0 + run.size.0 <= asked.from.0);
        let mut pieces = Vec::new();
        for (run, start) in &self.0[first..] {
            if run.from.0 >= end {
                break;
            }
            let from = start + asked.from.0.saturating_sub(run.from.0);
            let to = start + run.size.0.min(end - run.from.0);
            pieces.extend(from / PIECE..=(to - 1) / PIECE);
        }
        pieces.sort_unstable();
        pieces.dedup();
        pieces
    }
}

impl Runs {
    fn new(pages: Vec<Pages>) -> Self {
        let mut starts = Vec::with_capacity(pages.len());
        let mut total = 0;
        for run in &pages {
            starts.push(total);
            total += run.size.0;
        }
        Self {
            pages,
            starts,
            total,
        }
    }

    fn parts(&self, from: u64, len: u64) -> Vec<(u64, usize, usize)> {
        let mut parts = Vec::new();
        let end = from + len;
        let first = self
            .starts
            .partition_point(|start| *start <= from)
            .saturating_sub(1);
        for index in first..self.pages.len() {
            let start = self.starts[index];
            if start >= end {
                break;
            }
            let run_end = start + self.pages[index].size.0;
            let lo = from.max(start);
            let hi = end.min(run_end);
            if lo < hi {
                parts.push((
                    self.pages[index].from.0 + (lo - start),
                    (lo - from) as usize,
                    (hi - lo) as usize,
                ));
            }
        }
        parts
    }

    fn piece_len(&self, piece: u64) -> u64 {
        PIECE.min(self.total - piece * PIECE)
    }

    /// The pieces all of whose pages are among `held`, runs in order and
    /// apart, each as long as it can be.
    fn pieces_held(&self, held: &[Pages]) -> Vec<u64> {
        let is_held = |from: u64, len: u64| {
            let after = held.partition_point(|run| run.from.0 <= from);
            held[..after]
                .last()
                .is_some_and(|run| from + len <= run.from.0 + run.size.0)
        };
        if held.is_empty() {
            return Vec::new();
        }
        (0..self.total.div_ceil(PIECE))
            .filter(|piece| {
                self.parts(piece * PIECE, self.piece_len(*piece))
                    .iter()
                    .all(|(from, _, len)| is_held(*from, *len as u64))
            })
            .collect()
    }
}

/// How long machines waited for pieces of a layer while it was brought.
#[derive(Default)]
struct Waits {
    pieces: u64,
    all: Duration,
    longest: Duration,
}

impl Waits {
    fn add(&mut self, waited: Duration) {
        self.pieces += 1;
        self.all += waited;
        self.longest = self.longest.max(waited);
    }
}

/// How many times one piece is asked for in all, before it is lost.
const MOST_ASKED: u8 = 3;

/// Of the pieces on their way that a machine needs, one in so many may be
/// asked for again before anyone waits for it, and two at least: where more
/// of them are late it is the pool that is slow, not they, and asking for all
/// of them again would leave it with three times as much to do.
const AGAIN_AT_ONCE: usize = 8;

/// A piece asked of the pool, until every answer to that came.
struct OnItsWay {
    since: Instant,
    /// When it was asked for last.
    asked_at: Instant,
    /// Since when a machine waits for it, if one does.
    waited_for: Option<Instant>,
    /// A machine most likely needs it soon.
    needed: bool,
    /// Asked for as work nobody waits on alone, which others go ahead of.
    behind: bool,
    /// How many answers are still to come, and how often it was asked for.
    asked: u8,
    times: u8,
    /// It is in the layer.
    here: bool,
}

impl OnItsWay {
    /// Whether a machine lacks it, and needs it at once.
    fn is_needed(&self) -> bool {
        !self.here && (self.needed || self.waited_for.is_some())
    }

    /// Whether a machine lacks it that waits for it, or most likely will: one
    /// that only lies near such a piece is not worth asking for twice.
    fn is_missed(&self) -> bool {
        self.is_needed() && (self.waited_for.is_some() || !self.behind)
    }

    /// It was asked for once more, ahead of what nobody waits on.
    fn is_asked_again(&mut self, now: Instant) {
        self.asked += 1;
        self.times += 1;
        self.asked_at = now;
        self.behind = false;
    }
}

/// A bring as it begins: when, the pace of where it comes from, and its part
/// of that, if a machine is to start over the layer before all of it is here.
struct Begun<'a> {
    at: Instant,
    pace: &'a Pace,
    share: Option<Share<'a>>,
}

/// What the reading of a layer hears of as it goes on.
enum Heard {
    /// A segment of the layer is there, by its ordinal; with the first bytes
    /// of the layer, where they were read with the segment's header.
    Found(u32, PoolPlace, Vec<u8>),
    /// All of its segments were looked for.
    FoundAll(Result<(), EngineError>),
    /// A piece asked of the pool is in the layer, or failed.
    Landed(u64, Result<(), EngineError>),
    /// Machines that run over the layer already wait for pages of these.
    Wanted(Vec<Pages>),
    /// The host module has let go of the layer: nobody needs it any more.
    Gone(std::io::Error),
}

/// A layer of memory that is to be brought: its index, and where its segments
/// are.
struct Located {
    header: MemoryHeader,
    index: MemoryIndex,
    places: BTreeMap<u32, PoolPlace>,
    /// Whether all of its segments were looked for: else those still found
    /// are heard of.
    all: bool,
}

/// Whether it is a piece that did not come from the pool as it was saved,
/// while others may.
fn is_the_pools(error: &EngineError) -> bool {
    matches!(error, EngineError::Pool(_) | EngineError::Corrupt(..))
}

/// What handing in to the module refused: a layer forgotten meanwhile is
/// said as that.
fn not_handed(layer: &MemoryLayerName, what: String, source: std::io::Error) -> EngineError {
    match source.raw_os_error() {
        Some(libc::ESTALE) => EngineError::Forgotten(layer.clone()),
        _ => EngineError::Io { what, source },
    }
}

/// Whether machines ask for nothing more of a layer that says so: it is
/// whole or forgotten, or its module does not say what is asked for.
fn nothing_more_is_wanted(error: &std::io::Error) -> bool {
    error.kind() == std::io::ErrorKind::Unsupported
        || matches!(
            error.raw_os_error(),
            Some(libc::ESTALE | libc::EPERM | libc::ENOTTY | libc::EINVAL)
        )
}

fn check_pages(layer: &MemoryLayerName, pages: &[Pages]) -> Result<(), EngineError> {
    let mut sorted: Vec<&Pages> = pages.iter().collect();
    sorted.sort_by_key(|run| run.from.0);
    let mut end = 0;
    for run in sorted {
        if !run.from.0.is_multiple_of(BLOCK_U64)
            || !run.size.0.is_multiple_of(BLOCK_U64)
            || run.size.0 == 0
            || run.from.0 < end
        {
            return Err(EngineError::Invalid(format!(
                "layer of memory {layer} gives pages that are not whole, apart and in place: {} bytes at {}",
                run.size.0, run.from.0
            )));
        }
        end = run.from.0 + run.size.0;
    }
    Ok(())
}

impl Engine {
    fn saving_path(&self, layer: &MemoryLayerName) -> std::path::PathBuf {
        self.shared.memory_root.join(escaped(layer.as_str()))
    }

    fn working_on<'a>(
        &'a self,
        layer: &'a MemoryLayerName,
        work: InUse,
    ) -> Result<DropGuard<&'a MemoryLayerName, impl FnOnce(&'a MemoryLayerName) + 'a>, EngineError>
    {
        self.memory_work
            .lock()
            .map_err(|_| EngineError::Stopped)?
            .insert(layer.clone(), work);
        Ok(DropGuard::new(layer, |layer| {
            self.memory_work
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .remove(layer);
        }))
    }

    pub(super) fn forget_memory(
        &self,
        layer: &MemoryLayerName,
    ) -> Result<Option<InUse>, EngineError> {
        let work = self.memory_work.lock().map_err(|_| EngineError::Stopped)?;
        if let Some(by) = work.get(layer) {
            return Ok(Some(*by));
        }
        let saving = self.saving_path(layer);
        for path in [saving.with_extension("new"), saving] {
            match fs::remove_file(&path) {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(source) => {
                    return Err(EngineError::Io {
                        what: format!("removing {}", path.display()),
                        source,
                    });
                }
            }
        }
        Ok(None)
    }

    fn saving(&self, layer: &MemoryLayerName, sum: u32) -> Option<(u64, BTreeMap<u32, PoolPlace>)> {
        let record = fs::read(self.saving_path(layer)).ok()?;
        let saving = Saving::decode(&record).ok()?;
        if saving.tag != tag(layer.as_str()) || saving.pages != sum {
            return None;
        }
        let mut places = BTreeMap::new();
        for (ordinal, place) in saving.places.iter().enumerate() {
            let segment = Segment {
                on: PoolName::from(place.pool.as_str()),
                at: place.at,
                usage: super::cluster::Use::Free,
            };
            places.insert(
                u32::try_from(ordinal).ok()?,
                self.shared.pools.place(&segment).ok()?,
            );
        }
        Some((saving.done, places))
    }

    fn save_saving(
        &self,
        layer: &MemoryLayerName,
        sum: u32,
        done: u64,
        places: &BTreeMap<u32, PoolPlace>,
    ) -> Result<(), EngineError> {
        let record = Saving {
            tag: tag(layer.as_str()),
            pages: sum,
            done,
            places: places
                .values()
                .map(|place| SavingPlace {
                    pool: place.name.to_string(),
                    at: place.at,
                })
                .collect(),
        };
        let path = self.saving_path(layer);
        let temporary = path.with_extension("new");
        fs::write(&temporary, record.encode())
            .and_then(|()| fs::rename(&temporary, &path))
            .map_err(|source| EngineError::Io {
                what: format!("recording how far layer of memory {layer} is saved"),
                source,
            })
    }

    /// How many pages lie together in what is gathered ([`gathered`]) as a
    /// layer is saved into this engine's pools.
    pub fn gathered_block(&self) -> u64 {
        match self.shared.pools.are_far() {
            true => gathered::BLOCK_FAR,
            false => 1,
        }
    }

    /// Saves `layer` into the pool once: a layer that is whole there already
    /// is not written again, and orders to save a layer that is being saved
    /// get that save's answer.
    pub fn save_memory(
        &self,
        layer: &MemoryLayerName,
        source: &dyn PageSource,
    ) -> Result<(), EngineError> {
        let (one, first) = {
            let mut saves = self.saves.lock().map_err(|_| EngineError::Stopped)?;
            match saves.get(layer) {
                Some(one) => (Arc::clone(one), false),
                None => {
                    let one = Arc::new(OneSave::default());
                    saves.insert(layer.clone(), Arc::clone(&one));
                    (one, true)
                }
            }
        };
        if !first {
            tracing::info!(%layer, "a layer of memory is being saved already; this order gets that save's answer");
            return one.wait().map_err(EngineError::Invalid);
        }
        let _answered = DropGuard::new((), |()| {
            self.saves
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .remove(layer);
            one.answer(Err(format!("the save of {layer} stopped")));
        });
        let saved = self.save_memory_alone(layer, source);
        one.answer(saved.as_ref().map(|_| ()).map_err(ToString::to_string));
        saved
    }

    fn save_memory_alone(
        &self,
        layer: &MemoryLayerName,
        source: &dyn PageSource,
    ) -> Result<(), EngineError> {
        let _saving = self.working_on(layer, InUse::Saved)?;
        let begun = match self.in_the_pool(layer)? {
            InThePool::Whole(strays) => {
                tracing::info!(%layer, "a layer of memory is whole in the pool already; it is not saved again");
                let any = AnyLayer::Memory(layer.clone());
                self.give_back_unused(&any, &strays);
                self.shared.kept_gone_before(&any, "whole")?;
                self.shared.tell(Told::Whole {
                    layer: any,
                    of: None,
                });
                return Ok(());
            }
            InThePool::Begun(places, strays) => (places, strays),
            InThePool::Nothing(strays) => (BTreeMap::new(), strays),
        };
        let (begun, mut strays) = begun;
        let mut tries = 0;
        loop {
            match self.save_memory_once(layer, source, &begun, &mut strays) {
                Err(EngineError::Pool(failure)) if tries < 3 => {
                    tracing::warn!(%layer, %failure, "saving a layer of memory failed; carrying on from what is safe");
                    tries += 1;
                }
                saved => return saved,
            }
        }
    }

    fn in_the_pool(&self, layer: &MemoryLayerName) -> Result<InThePool, EngineError> {
        let segments = match self.shared.cluster.layer_to_write(layer) {
            Ok(segments) => segments,
            Err(Asking::No(_)) => return Ok(InThePool::Nothing(Vec::new())),
            Err(Asking::Unanswered(why)) => return Err(EngineError::Unanswered(why)),
        };
        let found = self
            .shared
            .find(&AnyLayer::Memory(layer.clone()), &segments)?;
        let strays = found.stray_places(&self.shared.pools)?;
        if !strays.is_empty() {
            tracing::warn!(%layer, places = ?strays, "places granted to the layer of memory hold no header of it; it writes them as its own");
        }
        let places = found.memory;
        if places.is_empty() {
            return Ok(InThePool::Nothing(strays));
        }
        Ok(match self.whole_index(layer, &places) {
            Ok(_) => InThePool::Whole(strays),
            Err(EngineError::NotWhole(_)) => InThePool::Begun(places, strays),
            Err(error) => return Err(error),
        })
    }

    fn stream(&self) -> Stream {
        Stream {
            segment: self.shared.segment,
        }
    }

    /// How much of a layer's first segment is read at once for its index.
    fn index_at_once(&self) -> usize {
        INDEX_AT_ONCE.min(self.stream().room()) as usize
    }

    /// The index of `layer` in the pool, once it and every segment its data
    /// lies in are there.
    fn whole_index(
        &self,
        layer: &MemoryLayerName,
        places: &BTreeMap<u32, PoolPlace>,
    ) -> Result<(MemoryHeader, MemoryIndex), EngineError> {
        let begins = self.begins(layer, places)?;
        let header = Self::memory_header(layer, &begins)?;
        let index = self.index_of(layer, &header, places, begins)?;
        match self.lacks_a_segment(&header, &index, places) {
            true => Err(EngineError::NotWhole(AnyLayer::Memory(layer.clone()))),
            false => Ok((header, index)),
        }
    }

    /// The first bytes of `layer` in the pool, its index most often whole
    /// among them.
    fn begins(
        &self,
        layer: &MemoryLayerName,
        places: &BTreeMap<u32, PoolPlace>,
    ) -> Result<Vec<u8>, EngineError> {
        if !places.contains_key(&0) {
            return Err(EngineError::NotWhole(AnyLayer::Memory(layer.clone())));
        }
        let mut begins = vec![0; self.index_at_once()];
        if let Err(error) = self.stream().read(places, 0, &mut begins) {
            // What lies past a short layer may not read where that does.
            tracing::warn!(%layer, %error, "a layer of memory does not read with what lies behind it: its header is read alone");
            begins.truncate(BLOCK);
            self.stream().read(places, 0, &mut begins)?;
        }
        Ok(begins)
    }

    /// The header of `layer`, which begins with `begins`.
    fn memory_header(layer: &MemoryLayerName, begins: &[u8]) -> Result<MemoryHeader, EngineError> {
        let head = begins.get(..BLOCK).unwrap_or_default();
        MemoryIndex::decode_header(head)
            .ok()
            .filter(|header| header.tag == tag(layer.as_str()))
            .filter(|header| {
                header.index_bytes() + BLOCK_U64 <= header.data_at && header.data_at <= MAX_INDEX
            })
            .ok_or_else(|| EngineError::NotWhole(AnyLayer::Memory(layer.clone())))
    }

    /// The index of `layer`, which begins with `begins`: what of it lies past
    /// them is read from `places`. One that the pool does not give now may be
    /// whole there all the same.
    fn index_of(
        &self,
        layer: &MemoryLayerName,
        header: &MemoryHeader,
        places: &BTreeMap<u32, PoolPlace>,
        mut begins: Vec<u8>,
    ) -> Result<MemoryIndex, EngineError> {
        let not_whole = || EngineError::NotWhole(AnyLayer::Memory(layer.clone()));
        let read = begins.len();
        begins.resize(header.data_at as usize, 0);
        if let Some(rest) = begins.get_mut(read..).filter(|rest| !rest.is_empty()) {
            self.stream()
                .read(places, read as u64, rest)
                .map_err(|error| match error {
                    EngineError::Pool(_) => error,
                    _ => not_whole(),
                })?;
        }
        MemoryIndex::decode(header, &begins[BLOCK..]).map_err(|_| not_whole())
    }

    /// Whether a segment that a layer's data lies in is not among `places`.
    fn lacks_a_segment(
        &self,
        header: &MemoryHeader,
        index: &MemoryIndex,
        places: &BTreeMap<u32, PoolPlace>,
    ) -> bool {
        let total: u64 = index.pages.iter().map(|run| run.size.0).sum();
        let spans = self.stream().spans(header.data_at, total);
        let last = spans.last().map(|span| span.0);
        last.is_some_and(|last| (0..=last).any(|ordinal| !places.contains_key(&ordinal)))
    }

    /// `layer`, located by what is `heard` of its segments, of which the
    /// cluster names `named`: as soon as those its index is in are found,
    /// while the others are still looked for.
    fn located(
        &self,
        layer: &MemoryLayerName,
        named: usize,
        heard: &mpsc::Receiver<Heard>,
    ) -> Result<Located, EngineError> {
        let not_whole = || EngineError::NotWhole(AnyLayer::Memory(layer.clone()));
        let mut places = BTreeMap::new();
        let mut begins = None;
        let mut all = false;
        while !all {
            match heard.recv().map_err(|_| not_whole())? {
                Heard::Found(ordinal, place, read) => {
                    places.insert(ordinal, place);
                    if ordinal != 0 {
                        continue;
                    }
                    let read = match read.is_empty() {
                        true => self.begins(layer, &places)?,
                        false => read,
                    };
                    let within = Self::memory_header(layer, &read)?.data_at <= self.stream().room();
                    begins = Some(read);
                    if within {
                        break;
                    }
                }
                Heard::FoundAll(found) => {
                    found?;
                    all = true;
                }
                Heard::Landed(..) | Heard::Wanted(_) | Heard::Gone(_) => {}
            }
        }
        let begins = begins.ok_or_else(not_whole)?;
        let header = Self::memory_header(layer, &begins)?;
        let index = self.index_of(layer, &header, &places, begins)?;
        // A layer the cluster names too few places for lacks some whatever is
        // found in them: no machine starts over it.
        let total: u64 = index.pages.iter().map(|run| run.size.0).sum();
        let needs = self.stream().segments_for(header.data_at + total);
        let named = u32::try_from(named).unwrap_or(u32::MAX);
        if named < needs || all && self.lacks_a_segment(&header, &index, &places) {
            return Err(not_whole());
        }
        Ok(Located {
            header,
            index,
            places,
            all,
        })
    }

    /// One try of a save. Whatever way it ends, every write it issued has
    /// answered first: the layer's places are given back only after it (by
    /// the cluster once this storage server no longer tells the layer kept,
    /// or by the worker for a point no one finishes), and nothing of the try
    /// reaches the pool then.
    fn save_memory_once(
        &self,
        layer: &MemoryLayerName,
        source: &dyn PageSource,
        begun: &BTreeMap<u32, PoolPlace>,
        strays: &mut Vec<PoolPlace>,
    ) -> Result<(), EngineError> {
        let started = Instant::now();
        let pages = source.pages();
        check_pages(layer, &pages)?;
        let sum = Saving::pages_sum(&pages);
        let runs = Runs::new(pages);
        let data_at = MemoryIndex::data_at(&runs.pages);
        let layout = Stream {
            segment: self.shared.segment,
        };
        let any = AnyLayer::Memory(layer.clone());
        let resumed = self.saving(layer, sum);
        let anew = resumed.is_none();
        let knows_all = anew && begun.is_empty();
        let (mut done, mut places) = resumed.unwrap_or_else(|| (0, begun.clone()));
        done = done.min(runs.total) / PIECE * PIECE;
        for ordinal in 0..layout.segments_for(data_at + runs.total) {
            if let std::collections::btree_map::Entry::Vacant(vacant) = places.entry(ordinal) {
                let place = match strays.pop() {
                    Some(stray) => {
                        match self.shared.pools.retake(
                            stray.clone(),
                            SegmentKind::Memory,
                            ordinal,
                            &any,
                        ) {
                            Ok(place) => place,
                            Err(error) => {
                                strays.push(stray);
                                return Err(error);
                            }
                        }
                    }
                    None => {
                        let segment = self.shared.segment_written_once(any.clone())?;
                        let granted = self.shared.pools.place(&segment)?;
                        match self
                            .shared
                            .take(segment, SegmentKind::Memory, ordinal, &any)
                        {
                            Ok(place) => place,
                            Err(error) => {
                                strays.push(granted);
                                return Err(error);
                            }
                        }
                    }
                };
                vacant.insert(place);
                self.save_saving(layer, sum, done, &places)?;
            }
        }
        // What was saved in another order is written over from here on: the
        // record of that must not be gone on from again.
        if anew {
            self.save_saving(layer, sum, 0, &places)?;
        }
        let pieces = runs.total.div_ceil(PIECE);
        let mut crcs = vec![0u32; pieces as usize];
        let resumed = done / PIECE;
        let pieces_held = &self.shared.pieces;
        let stopped = || self.shared.is_stopped();
        if resumed > 0 {
            let mut buffer = pieces_held
                .take(PIECE as usize, &stopped)
                .ok_or(EngineError::Stopped)?;
            let mut summed = Ok(());
            for piece in 0..resumed {
                let len = runs.piece_len(piece) as usize;
                summed = layout.read(&places, data_at + piece * PIECE, &mut buffer[..len]);
                if summed.is_err() {
                    break;
                }
                crcs[piece as usize] = data_crc(&buffer[..len]);
            }
            pieces_held.give(buffer);
            summed?;
        }
        // As much in flight, and between flushes, as the pools the layer is
        // written to want: a pool far away (a bucket) wants more than a disk.
        let wanted = places
            .values()
            .map(|place| place.pool.writes_in_flight())
            .min()
            .unwrap_or(IN_FLIGHT as u64 * PIECE);
        let in_flight_most = usize::try_from(wanted / PIECE)
            .unwrap_or(usize::MAX)
            .max(IN_FLIGHT);
        let flush_every = wanted.max(FLUSH_EVERY);
        let (sender, receiver) = mpsc::channel();
        let mut in_flight = 0usize;
        let mut since_flush = 0u64;
        let (mut module, mut pool, mut buffers) = (Duration::ZERO, Duration::ZERO, Duration::ZERO);
        let mut mark = self.shared.pools.mark();
        let saving = |saved: u64| Told::Saving {
            layer: layer.clone(),
            saved: saved.min(runs.total),
            of: runs.total,
        };
        self.shared.tell(saving(resumed * PIECE));
        let mut told_at = Instant::now();
        // Every write issued is answered before the try returns, whatever
        // way it ends: nothing of it is on its way once it has.
        let mut written = || -> Result<(), EngineError> {
            for piece in resumed..pieces {
                let len = runs.piece_len(piece);
                let waited = Instant::now();
                let mut data = pieces_held
                    .take(len as usize, &stopped)
                    .ok_or(EngineError::Stopped)?;
                buffers += waited.elapsed();
                let reading = Instant::now();
                let read = runs.parts(piece * PIECE, len).into_iter().try_for_each(
                    |(from, offset, part)| {
                        source
                            .read(from, &mut data[offset..offset + part])
                            .map_err(|source| EngineError::Io {
                                what: format!(
                                    "reading {part} bytes at {from} of layer of memory {layer}"
                                ),
                                source,
                            })
                    },
                );
                module += reading.elapsed();
                if let Err(error) = read {
                    pieces_held.give(data);
                    return Err(error);
                }
                crcs[piece as usize] = data_crc(&data);
                let data = bytes::Bytes::from(data);
                let mut offset = 0usize;
                let mut issued = Ok(());
                for (ordinal, within, span) in layout.spans(data_at + piece * PIECE, len) {
                    let Some(place) = places.get(&ordinal) else {
                        issued = Err(EngineError::Invalid(format!(
                            "no segment {ordinal} for {any}"
                        )));
                        break;
                    };
                    let (sender, shared) = (sender.clone(), Arc::clone(&self.shared));
                    place.pool.write_bytes_then(
                        place.at + within,
                        data.slice(offset..offset + span as usize),
                        Box::new(move |written| {
                            let _ = sender.send(written);
                            shared.pieces.nudge();
                        }),
                    );
                    offset += span as usize;
                    in_flight += 1;
                }
                pieces_held.lend(data);
                issued?;
                let waited = Instant::now();
                while in_flight >= in_flight_most {
                    one_answer(&receiver, &mut in_flight)?;
                }
                pool += waited.elapsed();
                if told_at.elapsed() >= SAVING_EVERY {
                    told_at = Instant::now();
                    self.shared
                        .tell(saving((piece + 1).saturating_sub(in_flight as u64) * PIECE));
                }
                since_flush += len;
                if since_flush >= flush_every {
                    let waited = Instant::now();
                    while in_flight > 0 {
                        one_answer(&receiver, &mut in_flight)?;
                    }
                    flush_all(&places.values().collect::<Vec<_>>(), mark)?;
                    pool += waited.elapsed();
                    mark = self.shared.pools.mark();
                    since_flush = 0;
                    self.save_saving(layer, sum, (piece + 1) * PIECE, &places)?;
                }
                if self.shared.is_stopped() {
                    return Err(EngineError::Stopped);
                }
            }
            let waited = Instant::now();
            while in_flight > 0 {
                one_answer(&receiver, &mut in_flight)?;
            }
            flush_all(&places.values().collect::<Vec<_>>(), mark)?;
            pool += waited.elapsed();
            Ok(())
        };
        if let Err(error) = written() {
            let _ = super::place::every_answer(&receiver, in_flight);
            return Err(error);
        }
        let mark = self.shared.pools.mark();
        let index = MemoryIndex {
            tag: tag(layer.as_str()),
            pages: runs.pages.clone(),
            crcs,
        };
        layout.write(&places, 0, &index.encode(), SegmentKind::Memory)?;
        flush_all(&places.values().collect::<Vec<_>>(), mark)?;
        if let Err(error) = fs::remove_file(self.saving_path(layer)) {
            tracing::warn!(%layer, %error, "the record of a saved layer of memory was not removed");
        }
        tracing::info!(
            %layer,
            bytes = runs.total,
            runs = runs.pages.len(),
            resumed_at = resumed * PIECE,
            took = ?started.elapsed(),
            module_read_ms = ms(module),
            pool_wait_ms = ms(pool),
            buffers_wait_ms = ms(buffers),
            "a layer of memory is whole in the pool"
        );
        let asked = match self.shared.cluster.layer_to_write(layer) {
            Ok(segments) => Some(segments),
            Err(error) => {
                tracing::warn!(%layer, %error, "the places held for a saved layer of memory are not known again: only those its save did not use are given back");
                None
            }
        };
        self.give_back_unwritten(&any, asked, &places, &std::mem::take(strays));
        let of = knows_all.then(|| {
            places
                .values()
                .map(|place| (place.name.clone(), place.at))
                .collect()
        });
        self.shared.kept_gone_before(&any, "whole")?;
        self.shared.tell(Told::Whole { layer: any, of });
        Ok(())
    }

    pub fn bring_memory(
        &self,
        layer: &MemoryLayerName,
        sink: &dyn PageSink,
    ) -> Result<(), EngineError> {
        let _bringing = self.working_on(layer, InUse::Brought)?;
        let started = Instant::now();
        if let Some((places, (header, index))) = self.local_memory(layer) {
            let located = Located {
                header,
                index,
                places,
                all: true,
            };
            let told = mpsc::channel();
            let begun = self.begun(self.shared.pace(None), sink, started);
            match self.bring_from(layer, sink, located, told, "this worker's disk", begun) {
                Ok(()) => return Ok(()),
                // What the copy reads wrong, the pool may read right: a wake
                // the pool can serve never fails for the copy. What the
                // module refuses (an Io) it would refuse from the pool too.
                Err(
                    error @ (EngineError::Corrupt(..)
                    | EngineError::Pool(_)
                    | EngineError::NotWhole(_)),
                ) => {
                    tracing::warn!(%layer, %error, "a pinned layer of memory's copy here does not read right: it is let go of and fetched again, and the layer is brought from the pool");
                    self.copy_failed(layer);
                }
                Err(error) => return Err(error),
            }
        }
        let segments = self.shared.cluster.layer(layer)?;
        let pool = segments.first().map(|segment| &segment.on);
        let begun = self.begun(self.shared.pace(pool), sink, started);
        let (says, heard) = mpsc::channel();
        let segments = &segments;
        // Its index, and what machines wait for, go ahead of where the rest of
        // it lies.
        let behind = Behind {
            bytes: self.index_at_once(),
            others_later: sink.ahead(),
        };
        thread::scope(|scope| {
            let finds = says.clone();
            scope.spawn(move || {
                // Heard of however this ends: the bring waits for it.
                let panicked = DropGuard::new(finds.clone(), |finds| {
                    let _ = finds.send(Heard::FoundAll(Err(EngineError::Invalid(
                        "looking for its segments broke off".to_owned(),
                    ))));
                });
                let found = self.shared.find_saying(
                    &AnyLayer::Memory(layer.clone()),
                    segments,
                    behind,
                    &mut |header, place, behind| {
                        if header.kind == SegmentKind::Memory {
                            let begins = match header.ordinal {
                                0 => behind.to_vec(),
                                _ => Vec::new(),
                            };
                            let _ = finds.send(Heard::Found(header.ordinal, place.clone(), begins));
                        }
                    },
                );
                DropGuard::dismiss(panicked);
                let _ = finds.send(Heard::FoundAll(found.map(|_| ())));
            });
            let any = AnyLayer::Memory(layer.clone());
            let named = segments
                .iter()
                .filter(|segment| segment.layer() == Some(&any));
            let located = self.located(layer, named.count(), &heard)?;
            self.bring_from(layer, sink, located, (says, heard), "the pool", begun)
        })
    }

    /// Everything else that is brought leaves room for the index of a layer a
    /// machine is to start over, from here on until that is read.
    fn begun<'a>(&self, pace: &'a Pace, sink: &dyn PageSink, at: Instant) -> Begun<'a> {
        let unsaid = || pace.share(sink.layers_over(), Left::Unsaid, at);
        Begun {
            at,
            pace,
            share: sink.ahead().then(unsaid),
        }
    }

    /// Brings `layer`, as it is `located`, into `sink`: from the pool, or
    /// from the copy a pin keeps here. What more is found of its segments is
    /// heard of in `told`.
    ///
    /// The sink is told every page of the layer first. If it takes that, a
    /// machine may run over the layer from then on, and the pieces its faults
    /// wait for are read ahead of the rest, which goes on beside them. What
    /// fails to come then holds up no more than who needs it: everything else
    /// comes, and only then has the bring failed.
    fn bring_from(
        &self,
        layer: &MemoryLayerName,
        sink: &dyn PageSink,
        located: Located,
        told: (mpsc::Sender<Heard>, mpsc::Receiver<Heard>),
        from: &str,
        begun: Begun<'_>,
    ) -> Result<(), EngineError> {
        let Begun {
            at: started,
            pace,
            share,
        } = begun;
        let any = AnyLayer::Memory(layer.clone());
        let Located {
            header,
            index,
            places,
            all: mut all_found,
        } = located;
        let lacks_a_segment =
            |places: &BTreeMap<u32, PoolPlace>| self.lacks_a_segment(&header, &index, places);
        let runs = Runs::new(index.pages.clone());
        let by_place = ByPlace::of(&runs);
        let pieces = runs.total.div_ceil(PIECE);
        let mut turns = Turns::new(pieces);
        let telling =
            |source| not_handed(layer, format!("telling what is to come of {any}"), source);
        let ahead = sink.expect(&by_place.pages()).map_err(telling)?;
        let told_ms = ms(started.elapsed());
        let mut had = 0u64;
        if ahead {
            for piece in runs.pieces_held(&sink.held().map_err(telling)?) {
                turns.begin(piece);
                had += runs.piece_len(piece);
            }
        }
        if ahead && sink.layers_over() == 0 {
            for piece in 0..gathered::front(&runs.pages).div_ceil(PIECE) {
                turns.expect(piece);
            }
        }
        let left = |turns: &mut Turns| match turns.next() {
            Some(turn) if turn.is_needed() => Left::Needed,
            Some(_) => Left::Rest,
            None => Left::Nothing,
        };
        // What a machine comes to wait for is behind what is on its way.
        let mut share = match ahead {
            true => {
                let now = Instant::now();
                let mut share = share.unwrap_or_else(|| {
                    let over = sink.layers_over();
                    pace.share(over, Left::Unsaid, now)
                });
                share.has(left(&mut turns), 0, 0, now);
                Some(share)
            }
            false => {
                drop(share);
                None
            }
        };
        let (arrived, pending) = mpsc::channel::<Arrived>();
        let pending = Mutex::new(pending);
        let taker = self.shared.pieces.taker();
        let mut reading = Reading {
            layout: self.stream(),
            places,
            data_at: header.data_at,
            runs: &runs,
            shared: &self.shared,
            taker: &taker,
            arrived,
            put_off: BTreeMap::new(),
        };
        let crcs = &index.crcs;
        let (runs, any, shared) = (&runs, &any, &self.shared);
        let (said, heard) = told;
        let (pool, module, buffers) = (Spent::default(), Spent::default(), Spent::default());
        let (pool, module) = (&pool, &module);
        // Set once the bring has failed: nothing more is written, and it ends
        // as soon as what was issued is in.
        let given_up = &AtomicBool::new(false);
        let over = &AtomicBool::new(false);
        let mut waits = Waits::default();
        let (mut likely, mut around, mut again) = (0u64, 0u64, 0u64);
        let brought = thread::scope(|scope| {
            for _ in 0..BRING_WRITERS {
                let said = said.clone();
                let pending = &pending;
                scope.spawn(move || {
                    loop {
                        let waited = Instant::now();
                        let next = pending
                            .lock()
                            .unwrap_or_else(PoisonError::into_inner)
                            .recv();
                        pool.since(waited);
                        let Ok((piece, outcome)) = next else {
                            return;
                        };
                        let handing = Instant::now();
                        let written = outcome.and_then(|data| {
                            if given_up.load(Ordering::Acquire) {
                                shared.pieces.give(data);
                                return Ok(());
                            }
                            let handed = if data_crc(&data) == crcs[piece as usize] {
                                runs.parts(piece * PIECE, data.len() as u64)
                                    .into_iter()
                                    .try_for_each(|(from, offset, part)| {
                                        sink.write(from, &data[offset..offset + part]).map_err(
                                            |source| {
                                                let what = format!(
                                                    "handing in {part} bytes at {from} of {any}"
                                                );
                                                not_handed(layer, what, source)
                                            },
                                        )
                                    })
                            } else {
                                Err(EngineError::Corrupt(
                                    any.clone(),
                                    format!("its piece {piece} does not match its checksum"),
                                ))
                            };
                            shared.pieces.give(data);
                            handed
                        });
                        module.since(handing);
                        if said.send(Heard::Landed(piece, written)).is_err() {
                            return;
                        }
                    }
                });
            }
            if ahead {
                let said = said.clone();
                scope.spawn(move || {
                    // Let go at once by the layer's end, whole or forgotten.
                    while !over.load(Ordering::Acquire) {
                        match sink.wanted(WANTED_WITHIN) {
                            Ok(asked) if asked.is_empty() => {}
                            Ok(asked) => {
                                if said.send(Heard::Wanted(asked)).is_err() {
                                    return;
                                }
                            }
                            Err(error) if nothing_more_is_wanted(&error) => {
                                if error.raw_os_error() == Some(libc::ESTALE) {
                                    let _ = said.send(Heard::Gone(error));
                                }
                                return;
                            }
                            // A signal, say, or no memory for the moment: a
                            // machine waits all the same.
                            Err(error) => {
                                tracing::debug!(%any, %error, "what machines wait for is asked again");
                                thread::sleep(LOOK_AGAIN);
                            }
                        }
                    }
                });
            }
            drop(said);
            let mut on_its_way: BTreeMap<u64, OnItsWay> = BTreeMap::new();
            // Since when a machine waits for a piece that is still to be asked
            // for.
            let mut wanted: BTreeMap<u64, Instant> = BTreeMap::new();
            let mut failure = None;
            // What did not come where all else is to: a segment, and pieces,
            // each until it comes after all.
            let mut lacks = None;
            let mut lost: BTreeMap<u64, EngineError> = BTreeMap::new();
            // What asks for the pieces waits for nothing but the answers that
            // it hears of all together: a wait for one thing, a buffer say,
            // would hold up all else that machines wait for.
            loop {
                if shared.is_stopped() {
                    failure.get_or_insert(EngineError::Stopped);
                }
                if failure.is_some() {
                    given_up.store(true, Ordering::Release);
                }
                let fails = failure.is_some();
                let tells = |share: &mut Option<Share>,
                             turns: &mut Turns,
                             on_its_way: &BTreeMap<u64, OnItsWay>| {
                    if let Some(share) = share {
                        let left = match fails {
                            false => left(turns),
                            true => Left::Nothing,
                        };
                        // What is here takes no room, though another answer
                        // for it is still out.
                        let (mut needed, mut rest) = (0, 0);
                        for coming in on_its_way.values().filter(|coming| !coming.here) {
                            match coming.is_needed() {
                                true => needed += 1,
                                false => rest += 1,
                            }
                        }
                        share.has(left, needed, rest, Instant::now());
                    }
                };
                tells(&mut share, &mut turns, &on_its_way);
                let (mut starved, mut has_room) = (false, true);
                while failure.is_none()
                    && let Some(turn) = turns.next()
                {
                    let waited = matches!(turn, Turn::Waited(_));
                    has_room = waited
                        || match &share {
                            Some(share) => share.has_room(turn.is_needed(), Instant::now()),
                            None => (on_its_way.len() as u64) < BRING_IN_FLIGHT,
                        };
                    if !has_room {
                        break;
                    }
                    let piece = turn.piece();
                    let Some(parts) = reading.parts_or_put_off(piece) else {
                        turns.put_off(piece);
                        continue;
                    };
                    let Some(into) = reading.buffers(on_its_way.len(), &parts, waited) else {
                        starved = true;
                        break;
                    };
                    turns.begin(piece);
                    // Nobody waits for the rest once a machine may run.
                    let class = match turn {
                        Turn::Near(_) | Turn::Rest(_) if ahead => Class::Background,
                        Turn::Waited(_) | Turn::First(_) | Turn::Near(_) | Turn::Rest(_) => {
                            Class::Waited
                        }
                    };
                    reading.ask(piece, parts, into, class);
                    likely += u64::from(matches!(turn, Turn::First(_)));
                    around += u64::from(matches!(turn, Turn::Near(_)));
                    let now = Instant::now();
                    on_its_way.insert(
                        piece,
                        OnItsWay {
                            since: now,
                            asked_at: now,
                            waited_for: wanted.remove(&piece),
                            needed: turn.is_needed(),
                            behind: class == Class::Background,
                            asked: 1,
                            times: 1,
                            here: false,
                        },
                    );
                    tells(&mut share, &mut turns, &on_its_way);
                }
                tells(&mut share, &mut turns, &on_its_way);
                let asks_more = failure.is_none() && turns.next().is_some();
                if on_its_way.is_empty() && !asks_more && all_found {
                    break;
                }
                let waiting = Instant::now();
                // Buffers and room that others have come back without a word
                // here.
                let mut looks_in = match starved || !has_room {
                    true => LOOK_AGAIN,
                    false => WANTED_WITHIN,
                };
                // What makes one piece late is most often its own, an answer
                // that is slow or a packet that was lost: asked for once more,
                // it comes as soon as any.
                if failure.is_none()
                    && let Some(late) = share.as_ref().map(Share::late)
                {
                    let on_the_way = on_its_way.len();
                    let many = |which: fn(&OnItsWay) -> bool| {
                        on_its_way.values().filter(|coming| which(coming)).count()
                    };
                    let may_be_again = (many(OnItsWay::is_needed) / AGAIN_AT_ONCE).max(2);
                    // One that is here counts no more, however long the other
                    // answer for it takes.
                    let mut are_again = many(|coming| {
                        !coming.here && coming.times > 1 && coming.waited_for.is_none()
                    });
                    for (piece, coming) in &mut on_its_way {
                        if !coming.is_missed() || coming.times >= MOST_ASKED {
                            continue;
                        }
                        let is_waited_for = coming.waited_for.is_some();
                        let left = late.saturating_sub(waiting - coming.asked_at);
                        if !left.is_zero() {
                            looks_in = looks_in.min(left);
                        } else if (is_waited_for || coming.times > 1 || are_again < may_be_again)
                            && let Ok(parts) = reading.parts(*piece)
                            && let Some(into) = reading.buffers(on_the_way, &parts, is_waited_for)
                        {
                            are_again += usize::from(!is_waited_for && coming.times == 1);
                            coming.is_asked_again(waiting);
                            again += 1;
                            reading.ask(*piece, parts, into, Class::Waited);
                        }
                    }
                }
                let next = heard.recv_timeout(looks_in);
                if starved {
                    buffers.since(waiting);
                }
                for next in next.into_iter().chain(heard.try_iter()) {
                    match next {
                        Heard::Found(ordinal, place, _) => {
                            for piece in reading.found(ordinal, place) {
                                turns.again(piece);
                            }
                        }
                        Heard::FoundAll(found) => {
                            all_found = true;
                            let found =
                                found.and_then(|()| match lacks_a_segment(&reading.places) {
                                    true => Err(EngineError::NotWhole(any.clone())),
                                    false => Ok(()),
                                });
                            if let Err(error) = found {
                                match ahead {
                                    true => lacks.get_or_insert(error),
                                    false => failure.get_or_insert(error),
                                };
                            }
                        }
                        Heard::Landed(piece, landed) => {
                            let now = Instant::now();
                            let Some(coming) = on_its_way.get_mut(&piece) else {
                                continue;
                            };
                            if let Some(share) = &mut share
                                && landed.is_ok()
                                && !coming.here
                            {
                                share.came(now, now - coming.since);
                            }
                            coming.asked -= 1;
                            match landed {
                                Ok(()) if coming.here => {}
                                Ok(()) => {
                                    coming.here = true;
                                    lost.remove(&piece);
                                    if let Some(waited_for) = coming.waited_for {
                                        let waited = now - waited_for;
                                        waits.add(waited);
                                        crate::metered::waited_for_memory(waited);
                                        tracing::debug!(%layer, piece, ?waited, on_its_way = ?(now - coming.since), "a piece came that a machine waited for");
                                    }
                                }
                                // Asked for twice, it is here or may still come.
                                Err(error) if coming.here || coming.asked > 0 => {
                                    tracing::info!(%layer, piece, %error, "one of two reads of a piece failed");
                                }
                                // Whoever waits for it asks again, as does
                                // the bring that comes after this one.
                                Err(error) if ahead && is_the_pools(&error) => {
                                    tracing::warn!(%layer, piece, %error, "a piece did not come: the others do");
                                    turns.lose(piece);
                                    if let Some(since) = coming.waited_for {
                                        wanted.insert(piece, since);
                                    }
                                    lost.insert(piece, error);
                                }
                                Err(error) => {
                                    failure.get_or_insert(error);
                                }
                            }
                            if coming.asked == 0 {
                                on_its_way.remove(&piece);
                            }
                        }
                        Heard::Gone(error) => {
                            let what = format!("bringing {any}");
                            failure.get_or_insert(not_handed(layer, what, error));
                        }
                        Heard::Wanted(asked) => {
                            let on_the_way = on_its_way.len();
                            for piece in asked.iter().flat_map(|asked| by_place.pieces_of(asked)) {
                                turns.look_around(piece);
                                let Some(coming) = on_its_way.get_mut(&piece) else {
                                    if turns.want(piece) {
                                        wanted.entry(piece).or_insert_with(Instant::now);
                                    }
                                    continue;
                                };
                                if coming.here {
                                    continue;
                                }
                                coming.waited_for.get_or_insert_with(Instant::now);
                                // In a line with what nobody waits on, it is
                                // asked for once more, ahead of that.
                                if coming.behind
                                    && coming.times < MOST_ASKED
                                    && failure.is_none()
                                    && let Ok(parts) = reading.parts(piece)
                                    && let Some(into) = reading.buffers(on_the_way, &parts, true)
                                {
                                    coming.is_asked_again(Instant::now());
                                    again += 1;
                                    reading.ask(piece, parts, into, Class::Waited);
                                }
                            }
                        }
                    }
                }
            }
            over.store(true, Ordering::Release);
            drop(reading);
            let lost = || lost.into_values().next();
            if let Some(failure) = failure.or(lacks).or_else(lost) {
                return Err(failure);
            }
            let finishing = Instant::now();
            sink.finish()
                .map_err(|source| not_handed(layer, format!("finishing {any}"), source))?;
            Ok(finishing.elapsed())
        });
        let finishing = brought?;
        tracing::info!(
            %layer,
            bytes = runs.total,
            took = ?started.elapsed(),
            pool_wait_ms = pool.ms(BRING_WRITERS),
            module_write_ms = module.ms(BRING_WRITERS),
            buffers_wait_ms = buffers.ms(1),
            finish_ms = ms(finishing),
            from,
            ahead,
            told_ms,
            first_pieces = likely,
            near_pieces = around,
            waited_pieces = waits.pieces,
            waited_ms = ms(waits.all),
            longest_wait_ms = ms(waits.longest),
            asked_again = again,
            in_flight = share.as_ref().map_or(BRING_IN_FLIGHT, Share::pace),
            had_bytes = had,
            "a layer of memory was brought"
        );
        Ok(())
    }
}

/// A piece read from the pool, or why it was not.
type Arrived = (u64, Result<Vec<u8>, EngineError>);

/// Where the pieces of a layer of memory are read from.
struct Reading<'a> {
    layout: Stream,
    places: BTreeMap<u32, PoolPlace>,
    data_at: u64,
    runs: &'a Runs,
    shared: &'a Arc<Shared>,
    taker: &'a Taker<'a>,
    /// Where each piece goes once it is in, or has failed.
    arrived: mpsc::Sender<Arrived>,
    /// Pieces that cannot be read yet, by the first segment they lie in that
    /// is still looked for. Nothing is held for them.
    put_off: BTreeMap<u32, Vec<u64>>,
}

/// What of a piece lies in one segment, and where in the pool that is.
struct Part {
    place: PoolPlace,
    at: u64,
    len: usize,
}

impl Reading<'_> {
    /// The parts of `piece`; or the first segment it lies in that is still
    /// looked for.
    fn parts(&self, piece: u64) -> Result<Vec<Part>, u32> {
        let from = self.data_at + piece * PIECE;
        let spans = self.layout.spans(from, self.runs.piece_len(piece));
        let part = |(ordinal, within, len)| match self.places.get(&ordinal) {
            Some(place) => Ok(Part {
                at: place.at + within,
                place: place.clone(),
                len: len as usize,
            }),
            None => Err(ordinal),
        };
        spans.into_iter().map(part).collect()
    }

    /// As [`Self::parts`]; a piece that has none yet is put off until the
    /// segment it lacks is found.
    fn parts_or_put_off(&mut self, piece: u64) -> Option<Vec<Part>> {
        self.parts(piece)
            .map_err(|lacks| self.put_off.entry(lacks).or_default().push(piece))
            .ok()
    }

    /// Segment `ordinal` of the layer is at `place`. Says which pieces were
    /// put off until that is known.
    fn found(&mut self, ordinal: u32, place: PoolPlace) -> Vec<u64> {
        self.places.insert(ordinal, place);
        self.put_off.remove(&ordinal).unwrap_or_default()
    }

    /// A buffer for each of `parts`, if there are that many, with so many
    /// pieces on their way already: no wait for one while others are held.
    fn buffers(&self, on_the_way: usize, parts: &[Part], waited: bool) -> Option<Vec<Vec<u8>>> {
        let lens: Vec<usize> = parts.iter().map(|part| part.len).collect();
        match waited {
            true => self.taker.try_take_ahead(on_the_way, &lens),
            false => self.taker.try_take(on_the_way, &lens),
        }
    }

    /// Asks the pool for `parts` of `piece`, each to be read into its buffer.
    fn ask(&self, piece: u64, parts: Vec<Part>, into: Vec<Vec<u8>>, class: Class) {
        match class {
            Class::Waited => self.issue(piece, parts, into),
            Class::Background => virtax_pool::in_background(|| self.issue(piece, parts, into)),
        }
    }

    fn issue(&self, piece: u64, parts: Vec<Part>, into: Vec<Vec<u8>>) {
        let gathering = Arc::new(Mutex::new(Gathering::of(parts.len())));
        for (nth, (part, into)) in parts.into_iter().zip(into).enumerate() {
            let (arrived, shared) = (self.arrived.clone(), Arc::clone(self.shared));
            let gathering = Arc::clone(&gathering);
            part.place.pool.read_into_then(
                part.at,
                into,
                Box::new(move |read| {
                    let mut held = gathering.lock().unwrap_or_else(PoisonError::into_inner);
                    let whole = held.came(nth, read, &shared.pieces);
                    drop(held);
                    if let Some(outcome) = whole {
                        let _ = arrived.send((piece, outcome));
                    }
                }),
            );
        }
    }
}

/// How much of a pinned layer of memory is read from the pool at once.
const COPIED_AT_ONCE: u64 = 16 << 20;

impl Engine {
    pub(super) fn pinned_memory_file(&self, layer: &MemoryLayerName) -> std::path::PathBuf {
        self.pinned_memory_dir().join(escaped(layer.as_str()))
    }

    /// The copy of pinned `layer` read wrong: it is let go of, and the pin
    /// fetches it again.
    fn copy_failed(&self, layer: &MemoryLayerName) {
        self.unpin_memory(layer);
        self.pins.again(&AnyLayer::Memory(layer.clone()));
    }

    /// The copy a pin keeps on this worker of `layer`, when it is pinned and
    /// the copy is whole: its places, each segment of the pool whole in the
    /// copy at its ordinal's place, and its index. A copy is only ever there whole: it is written
    /// aside and renamed into place.
    fn local_memory(
        &self,
        layer: &MemoryLayerName,
    ) -> Option<(BTreeMap<u32, PoolPlace>, (MemoryHeader, MemoryIndex))> {
        if !self.pins.holds(&AnyLayer::Memory(layer.clone())) {
            return None;
        }
        // Opened as it is, for reading only: a copy removed meanwhile is not
        // made again, empty, in its place.
        let opened = FilePool::open_to_read(&self.pinned_memory_file(layer), 512).ok()?;
        let len = opened.size();
        let pool: Arc<dyn PoolIo> = Arc::new(opened);
        let name = PoolName::from("pinned");
        let segment = self.shared.segment;
        let places: BTreeMap<u32, PoolPlace> = (0..len.div_ceil(segment))
            .filter_map(|ordinal| {
                Some((
                    u32::try_from(ordinal).ok()?,
                    PoolPlace::local(Arc::clone(&pool), name.clone(), ordinal * segment),
                ))
            })
            .collect();
        match self.whole_index(layer, &places) {
            Ok(index) => Some((places, index)),
            Err(error) => {
                tracing::warn!(%layer, %error, "a pinned layer of memory's copy here does not read whole: it is read from the pool");
                None
            }
        }
    }

    /// Whether pinned `layer` is whole on this worker.
    pub(super) fn pinned_memory_here(&self, layer: &MemoryLayerName) -> bool {
        self.local_memory(layer).is_some()
    }

    /// Brings pinned `layer` from the pool to this worker's disk, unless the
    /// disk is tight; answers how far it is.
    pub(super) fn bring_pinned_memory(&self, layer: &MemoryLayerName) -> Said {
        if self.pinned_memory_here(layer) {
            return Said::WHOLE;
        }
        match self.copy_pinned_memory(layer) {
            Ok(said) => said,
            Err(error) => {
                tracing::info!(%layer, %error, "a pinned layer of memory did not come");
                Said::COMING
            }
        }
    }

    fn copy_pinned_memory(&self, layer: &MemoryLayerName) -> Result<Said, EngineError> {
        let any = AnyLayer::Memory(layer.clone());
        let segments = self.shared.cluster.layer(layer)?;
        let places = self.shared.find(&any, &segments)?.memory;
        self.whole_index(layer, &places)?;
        let segment = self.shared.segment;
        let len = places
            .keys()
            .next_back()
            .map_or(0, |last| (u64::from(*last) + 1) * segment);
        if !self.room_for(COPIED_AT_ONCE.min(len)) {
            return Ok(Said {
                whole: false,
                lacks: len,
            });
        }
        let file = self.pinned_memory_file(layer);
        let io = |what: &str| {
            let what = format!("{what} the pinned copy of {any} at {}", file.display());
            move |source| EngineError::Io { what, source }
        };
        let directory = file.parent().unwrap_or(&file).to_owned();
        std::fs::create_dir_all(&directory).map_err(io("making the directory of"))?;
        let making = directory.join(format!(".{}.making", escaped(layer.as_str())));
        let copied = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .open(&making)
            .map_err(io("starting"))?;
        let written = (|| {
            let mut buffer = Vec::new();
            for (ordinal, place) in &places {
                let mut within = 0;
                while within < segment {
                    let step = COPIED_AT_ONCE.min(segment - within);
                    if self.shared.is_stopped() || !self.pins.holds(&any) || !self.room_for(step) {
                        return Ok(false);
                    }
                    buffer.resize(usize::try_from(step).unwrap_or(0), 0);
                    virtax_pool::in_background(|| place.pool.read(place.at + within, &mut buffer))?;
                    std::os::unix::fs::FileExt::write_all_at(
                        &copied,
                        &buffer,
                        u64::from(*ordinal) * segment + within,
                    )
                    .map_err(io("writing"))?;
                    within += step;
                }
            }
            copied.set_len(len).map_err(io("sizing"))?;
            copied.sync_all().map_err(io("syncing"))?;
            std::fs::rename(&making, &file).map_err(io("putting in place"))?;
            crate::durable::synced(&file);
            Ok::<bool, EngineError>(true)
        })();
        if !matches!(written, Ok(true)) {
            let _ = std::fs::remove_file(&making);
        }
        if !written? {
            return Ok(Said::COMING);
        }
        if !self.pins.holds(&any) {
            self.unpin_memory(layer);
            return Ok(Said::COMING);
        }
        if !self.pinned_memory_here(layer) {
            self.unpin_memory(layer);
            return Ok(Said::COMING);
        }
        tracing::info!(%layer, bytes = len, "a pinned layer of memory is whole on this worker");
        Ok(Said::WHOLE)
    }

    /// Lets go of the copy a pin kept here of `layer`. A bring reading it
    /// goes on: its file is gone only once the bring closes it.
    pub(super) fn unpin_memory(&self, layer: &MemoryLayerName) {
        let file = self.pinned_memory_file(layer);
        match std::fs::remove_file(&file) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                tracing::warn!(%layer, file = %file.display(), %error, "an unpinned layer of memory's copy was not removed")
            }
        }
    }
}

/// Takes the answer of one write of a save on its way: counted as answered
/// before its failure is said, so that what is left to drain is right.
fn one_answer(
    receiver: &mpsc::Receiver<Result<(), super::pool::PoolFailure>>,
    in_flight: &mut usize,
) -> Result<(), EngineError> {
    let answer = receiver.recv();
    *in_flight -= 1;
    match answer {
        Ok(answered) => answered.map_err(EngineError::from),
        Err(_) => {
            *in_flight = 0;
            Err(EngineError::Stopped)
        }
    }
}
