//! How many pieces of layers of memory are on their way here at once, over all
//! the layers that machines run over already: as many as keep the pool busy,
//! and few more, since a page a machine comes to wait for is behind them.
//!
//! How many that is depends on the pool: how far away it is, how much it does
//! at once, what else it does. It shows in how long a piece takes. While the
//! pool could do with more, a piece takes as long as it would alone, however
//! many there are; from where the pool has all it can do a piece waits for
//! others too, and the longer the more there are. Where that is, is fitted to
//! what was last seen of so many and so many on their way: there are a few more
//! than that, and half as many now and then, or it could not be told. What was
//! found stands for the layers brought next.
//!
//! Some pieces take many times as long as the others whatever else is on its
//! way: an answer is slow, or a packet is lost and sent again only after a
//! while. So it is how long half of them take that says how the pool does, and
//! one that a machine needs is asked for once more when it is that late.
//!
//! What machines need at once goes first, whichever layers it is of: the rest
//! has what that leaves of the number, for as long as it is on its way and not
//! only until it was asked for. So does what is not known yet: a machine starts
//! only once each of its layers has said what is to come of it, and the newest,
//! which it needs first, may be the last to say so.
//!
//! And of what a machine needs, the very first goes ahead with little beside
//! it: pieces that are on their way together share it, and all of them come
//! late. Of the rest what machines used last goes first, the newest layers: they
//! use it again sooner than what they have not used for long.

use std::collections::{BTreeMap, VecDeque};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

/// Fewer than these keep no pool busy.
const LEAST: u64 = 2;
/// There are so many times as many as the pool needs to have all it can do: a
/// piece takes so many times as long as it would alone.
const LONGER: f64 = 1.25;
/// A number is judged by as many pieces as it is, by this many at least, and
/// over this long at least.
const JUDGED_BY: u64 = 16;
const JUDGED_FOR: Duration = Duration::from_millis(10);
/// How often a number is judged before half as many are tried again.
const STANDS: u32 = 8;
/// So many judgements are looked at together, and each counts for this part of
/// the one after it.
const SEEN: usize = 16;
const COUNTS: f64 = 0.85;
/// The pool is not what it was where a piece takes so many times as long as
/// the judgements before say, or so many times less.
const OTHERWISE: f64 = 2.0;
/// Two numbers explain what was seen as well as each other where what is left
/// unexplained differs by less than this part of how long a piece takes.
const AS_WELL: f64 = 0.01;
/// Whatever machines need at once, one piece in so many may be of the rest: a
/// machine that runs depends on the pool until all of its memory is here.
const REST_AT_LEAST: u64 = 8;
/// The rest is held back for so long at most while a layer has not said what is
/// to come of it: its pool may not answer.
const HELD_BACK: Duration = Duration::from_millis(250);
/// Of what a machine needs at once a bring asks for this part of the number at
/// first, and for one more with each piece that comes.
const OPENS: u64 = 4;
/// A piece is late once it has taken so many times as long as pieces do, and
/// so long at least; and after this long where nothing is known of them yet.
const LATE: f64 = 2.0;
const LATE_AT_LEAST: Duration = Duration::from_millis(25);
const LATE_AT_FIRST: Duration = Duration::from_millis(200);

/// What a bring has left to ask the pool for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Left {
    /// Its index is still on its way, and a machine waits for that to start.
    Unsaid,
    /// Pages a machine that starts needs at once.
    Needed,
    /// The rest, which nobody waits for.
    Rest,
    Nothing,
}

/// How long a piece took with so many on their way, in seconds: half of them
/// took less.
#[derive(Debug, Clone, Copy)]
struct Judged {
    number: u64,
    takes: f64,
}

/// How long a piece takes by how many are on their way: as long as `alone`, in
/// seconds, while they are no more than `enough` to give the pool all that it
/// can do, and from there on the longer the more there are.
#[derive(Debug, Clone, Copy)]
struct Bend {
    alone: f64,
    enough: f64,
}

impl Bend {
    fn takes(&self, number: u64) -> f64 {
        self.alone * (number as f64 / self.enough).max(1.0)
    }

    /// The one that best explains what was `seen`, the oldest first.
    fn of(seen: &VecDeque<Judged>) -> Option<Self> {
        let numbers = || seen.iter().map(|judged| judged.number as f64);
        let (least, most) = (numbers().reduce(f64::min)?, numbers().reduce(f64::max)?);
        // If so many were enough: how far off what was seen is, the parts of it
        // squared and summed, and how long a piece takes alone.
        let explains = |enough: f64| {
            let (mut counted, mut sum, mut squares) = (0.0, 0.0, 0.0);
            let mut counts = 1.0;
            for judged in seen.iter().rev() {
                let alone = (judged.takes / (judged.number as f64 / enough).max(1.0)).ln();
                counted += counts;
                sum += counts * alone;
                squares += counts * alone * alone;
                counts *= COUNTS;
            }
            let mean = sum / counted;
            ((squares / counted - mean * mean).max(0.0), mean.exp())
        };
        // From one to the next is a tenth, about.
        let tried = || {
            let steps = (8.0 * (most / least).log2()).ceil() as i32;
            (0..=steps).map(move |step| (least * (f64::from(step) / 8.0).exp2()).min(most))
        };
        let best = tried().map(|enough| explains(enough).0).reduce(f64::min)?;
        let enough = tried()
            .filter(|enough| explains(*enough).0 <= best + AS_WELL * AS_WELL)
            .reduce(f64::max)?;
        let (_, alone) = explains(enough);
        Some(Self { alone, enough })
    }
}

#[derive(Debug)]
struct State {
    upto: u64,
    /// How many pieces may be on their way.
    number: u64,
    /// What came of the last numbers, the oldest first.
    seen: VecDeque<Judged>,
    /// How many times the number is judged before half of it is tried.
    stands: u32,
    /// The pieces still to come that were asked for before the number was
    /// what it is: they say nothing of it.
    before: u64,
    since: Instant,
    /// How long each took that came since.
    took: Vec<Duration>,
    /// How long a piece took when that was last judged.
    takes: Option<Duration>,
    /// How many brings have not said what is to come, and since when the
    /// newest of them has not.
    unsaid: u64,
    unsaid_since: Instant,
    /// How many wait for the first they asked for of what machines need.
    opening: u64,
    /// How many have pieces to ask for that machines need at once, and how
    /// many have the rest alone, by how many layers lie over theirs.
    needing: u64,
    resting: BTreeMap<usize, u64>,
    /// How many pieces that machines need at once are on their way, and how
    /// many of the rest.
    needed: u64,
    rest: u64,
}

impl State {
    /// How many brings have anything left to ask for.
    fn asking(&self) -> u64 {
        self.needing + self.resting.values().sum::<u64>()
    }

    /// How many there are with this `left`, and so many layers `over` theirs.
    fn with(&mut self, left: Left, over: usize) -> Option<&mut u64> {
        match left {
            Left::Unsaid => Some(&mut self.unsaid),
            Left::Needed => Some(&mut self.needing),
            Left::Rest => Some(self.resting.entry(over).or_default()),
            Left::Nothing => None,
        }
    }

    /// Judges the number anew, by the pieces asked for from now on: `before`
    /// are still to come of those asked for until now.
    fn begins(&mut self, before: u64, now: Instant) {
        self.before = before;
        self.since = now;
        self.took.clear();
    }

    fn came(&mut self, now: Instant, took: Duration) {
        // Fewer are on their way than may be, and say nothing of the number.
        if self.unsaid > 0 || 4 * (self.needed + self.rest + 1) < 3 * self.number {
            self.begins(self.number, now);
            return;
        }
        if self.before > 0 {
            self.before -= 1;
            self.since = now;
            return;
        }
        self.took.push(took);
        let came = self.took.len();
        let over = now.saturating_duration_since(self.since);
        if (came as u64) < self.number.max(JUDGED_BY) || over < JUDGED_FOR {
            return;
        }
        let (_, takes, _) = self.took.select_nth_unstable(came / 2);
        self.takes = Some(*takes);
        let judged = Judged {
            number: self.number,
            takes: takes.as_secs_f64(),
        };
        self.number = self.goes_on(judged).clamp(LEAST.min(self.upto), self.upto);
        tracing::debug!(
            number = judged.number,
            takes_ms = judged.takes * 1e3,
            comes_a_second = came as f64 / over.as_secs_f64(),
            now = self.number,
            "how many pieces are on their way at once was judged"
        );
        // Nor do those say anything that are asked for at once where there may
        // be more: they do not find as many before them.
        self.begins(judged.number.max(self.number), now);
    }

    /// How many are to be on their way next, after what came of a number.
    fn goes_on(&mut self, judged: Judged) -> u64 {
        let is_otherwise = Bend::of(&self.seen).is_some_and(|bend| {
            let as_long = judged.takes / bend.takes(judged.number);
            !(1.0 / OTHERWISE..OTHERWISE).contains(&as_long)
        });
        if is_otherwise {
            self.seen.clear();
        }
        if self.seen.len() == SEEN {
            self.seen.pop_front();
        }
        self.seen.push_back(judged);
        let numbers = || self.seen.iter().map(|judged| judged.number);
        let (Some(least), Some(most), Some(bend)) =
            (numbers().min(), numbers().max(), Bend::of(&self.seen))
        else {
            return judged.number;
        };
        // Half as many, or twice as many where that would be too few.
        let other = match judged.number / 2 >= LEAST.min(self.upto) {
            true => judged.number / 2,
            false => judged.number * 2,
        };
        // Numbers so near each other tell nothing.
        if 2 * most < 3 * least {
            return other;
        }
        // It lies past all that were tried, or before them.
        if bend.enough >= most as f64 {
            return most * 3 / 2 + 1;
        }
        if bend.enough <= least as f64 {
            return least * 3 / 4;
        }
        if self.stands == 0 {
            self.stands = STANDS;
            return other;
        }
        self.stands -= 1;
        (bend.enough * LONGER).round() as u64
    }
}

/// The pace of a storage server, which all its brings to machines that run
/// already share.
#[derive(Debug)]
pub(super) struct Pace(Mutex<State>);

impl Pace {
    /// Begins with `first` pieces on their way, and never has more than
    /// `upto`.
    pub(super) fn new(first: u64, upto: u64) -> Self {
        let upto = upto.max(1);
        Self(Mutex::new(State {
            upto,
            number: first.clamp(LEAST.min(upto), upto),
            seen: VecDeque::with_capacity(SEEN),
            stands: STANDS,
            before: 0,
            since: Instant::now(),
            took: Vec::new(),
            takes: None,
            unsaid: 0,
            unsaid_since: Instant::now(),
            opening: 0,
            needing: 0,
            resting: BTreeMap::new(),
            needed: 0,
            rest: 0,
        }))
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// One more bring, which has `left` to ask for, of a layer that so many of
    /// its machine's lie `over`.
    pub(super) fn share(&self, over: usize, left: Left, now: Instant) -> Share<'_> {
        let mut share = Share {
            pace: self,
            over,
            left: Left::Nothing,
            needed: 0,
            rest: 0,
            opens: self.state().number.div_ceil(OPENS),
            came: 0,
            opening: false,
        };
        share.has(left, 0, 0, now);
        share
    }
}

/// One bring's part of the pace, given back once it is over.
#[derive(Debug)]
pub(super) struct Share<'a> {
    pace: &'a Pace,
    over: usize,
    left: Left,
    /// How many of its pieces on their way a machine needs at once, and how
    /// many are of the rest.
    needed: u64,
    rest: u64,
    /// How many it may ask for before any came, of those a machine needs, and
    /// how many of its pieces came.
    opens: u64,
    came: u64,
    /// Whether it is counted among those that wait for the first.
    opening: bool,
}

impl Share<'_> {
    /// Whether the bring may ask for one more piece: one that a machine needs
    /// at once, or one of the rest.
    pub(super) fn has_room(&self, needed: bool, now: Instant) -> bool {
        let state = self.pace.state();
        let number = state.number;
        if needed {
            // Its part, and what the others leave of theirs.
            let has_part =
                state.needed < number || self.needed < number.div_ceil(state.needing.max(1));
            return has_part && self.needed < self.opens + self.came;
        }
        // One at least, however many of the others are on their way.
        if self.rest == 0 {
            return true;
        }
        let held_back = state.unsaid + state.opening > 0 && now < state.unsaid_since + HELD_BACK;
        let left = match held_back {
            true => 0,
            false => number.saturating_sub(state.needed),
        };
        let left = left.max(number / REST_AT_LEAST);
        let newer = state
            .resting
            .range(..self.over)
            .any(|(_, brings)| *brings > 0);
        let beside = state.resting.get(&self.over).copied().unwrap_or_default();
        // All of it together: those that began before others have more than
        // their part until that is here.
        !newer && state.rest < left && self.rest < left.div_ceil(beside.max(1))
    }

    /// How many pieces the brings together may have on their way.
    pub(super) fn pace(&self) -> u64 {
        self.pace.state().number
    }

    /// How long after it was asked for a piece is late.
    pub(super) fn late(&self) -> Duration {
        let takes = self.pace.state().takes;
        takes.map_or(LATE_AT_FIRST, |takes| {
            takes.mul_f64(LATE).max(LATE_AT_LEAST)
        })
    }

    /// The bring has `left` to ask for from now on. Of its pieces on their way
    /// `needed` are ones that a machine needs at once, and `rest` are not.
    pub(super) fn has(&mut self, left: Left, needed: u64, rest: u64, now: Instant) {
        let opening = self.came < self.opens && (left == Left::Needed || needed > 0);
        if (left, needed, rest, opening) == (self.left, self.needed, self.rest, self.opening) {
            return;
        }
        let mut state = self.pace.state();
        state.opening = state.opening + u64::from(opening) - u64::from(self.opening);
        let none = state.asking() == 0;
        state.needed = state.needed - self.needed + needed;
        state.rest = state.rest - self.rest + rest;
        if let Some(brings) = state.with(self.left, self.over) {
            *brings -= 1;
        }
        if let Some(brings) = state.with(left, self.over) {
            *brings += 1;
        }
        if left == Left::Unsaid {
            state.unsaid_since = now;
        }
        (self.left, self.needed, self.rest, self.opening) = (left, needed, rest, opening);
        // The first pieces after a while find the way here empty.
        if none && state.asking() > 0 {
            let number = state.number;
            state.begins(number, now);
        }
    }

    /// One of the bring's pieces came, and `took` as long.
    pub(super) fn came(&mut self, now: Instant, took: Duration) {
        self.came += 1;
        let mut state = self.pace.state();
        // With nothing left to ask for, fewer are on their way than may be.
        if state.asking() > 0 {
            state.came(now, took);
        }
    }
}

impl Drop for Share<'_> {
    fn drop(&mut self) {
        let mut state = self.pace.state();
        state.needed -= self.needed;
        state.rest -= self.rest;
        state.opening -= u64::from(self.opening);
        if let Some(brings) = state.with(self.left, self.over) {
            *brings -= 1;
        }
    }
}

#[cfg(test)]
mod tests {
    use std::cmp::Reverse;
    use std::collections::BinaryHeap;

    use super::*;

    /// Draws how long a piece takes that waits for no other, in seconds.
    type Alone = fn(&mut u64) -> f64;

    /// A pool whose every piece takes as long as `alone` draws and then its
    /// turn on the one way here, which carries `rate` of them a second; it
    /// works on `at_once` at a time. Pieces are known by whose bring's they
    /// are, and time is in seconds.
    struct Pool {
        alone: Alone,
        at_once: usize,
        rate: f64,
        seed: u64,
        working: usize,
        /// Whose pieces it has yet to begin with, and when they were asked for.
        waiting: VecDeque<(usize, u64)>,
        /// When a piece is ready for the way here, and when one has come.
        next: BinaryHeap<Reverse<(u64, Next, usize, u64)>>,
        way_free: f64,
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
    enum Next {
        Ready,
        Came,
    }

    /// Between 0 and 1, splitmix64.
    fn unit(seed: &mut u64) -> f64 {
        *seed = seed.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = *seed;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        ((z ^ (z >> 31)) >> 11) as f64 / (1u64 << 53) as f64
    }

    /// The first byte of a bucket: 20 ms at the median, 80 ms for one in a
    /// hundred.
    fn bucket(seed: &mut u64) -> f64 {
        let normal =
            (-2.0 * (1.0 - unit(seed)).ln()).sqrt() * (std::f64::consts::TAU * unit(seed)).cos();
        0.020 * (4.0f64.ln() / 2.326 * normal).exp()
    }

    /// As a bucket's, but one in fifty has a packet lost at the end of it,
    /// which is sent again only after 200 ms, or after 600 where that is lost
    /// too.
    fn some_far_behind(seed: &mut u64) -> f64 {
        let lost = unit(seed);
        let again = if lost < 0.005 { 0.6 } else { 0.2 };
        bucket(seed) + if lost < 0.02 { again } else { 0.0 }
    }

    impl Pool {
        fn new(alone: Alone, at_once: usize, rate: f64) -> Self {
            Self {
                alone,
                at_once,
                rate,
                seed: 7,
                working: 0,
                waiting: VecDeque::new(),
                next: BinaryHeap::new(),
                way_free: 0.0,
            }
        }

        fn is_next(&mut self, at: f64, next: Next, bring: usize, asked: u64) {
            let at = (at * 1e9) as u64;
            self.next.push(Reverse((at, next, bring, asked)));
        }

        fn ask(&mut self, now: f64, bring: usize) {
            self.has(now, bring, (now * 1e9) as u64);
        }

        fn has(&mut self, now: f64, bring: usize, asked: u64) {
            if self.working == self.at_once {
                self.waiting.push_back((bring, asked));
                return;
            }
            self.working += 1;
            let alone = (self.alone)(&mut self.seed);
            self.is_next(now + alone, Next::Ready, bring, asked);
        }

        /// The next piece to come: when, whose, and how long it took.
        fn comes(&mut self) -> (f64, usize, Duration) {
            loop {
                let Reverse((at, next, bring, asked)) = self.next.pop().expect("one is asked for");
                let now = at as f64 / 1e9;
                match next {
                    Next::Ready => {
                        self.way_free = self.way_free.max(now) + 1.0 / self.rate;
                        self.is_next(self.way_free, Next::Came, bring, asked);
                    }
                    Next::Came => {
                        self.working -= 1;
                        if let Some((bring, asked)) = self.waiting.pop_front() {
                            self.has(now, bring, asked);
                        }
                        return (now, bring, Duration::from_nanos(at - asked));
                    }
                }
            }
        }
    }

    struct Ran {
        /// How many pieces came a second, in the last half of the time.
        gave: f64,
        /// The mean of how many were on their way then.
        on_their_way: f64,
        /// How many of them were each bring's.
        each: Vec<u64>,
    }

    /// Brings that have `left` to ask of `pool`, for `seconds`.
    fn ran(pace: &Pace, pool: &mut Pool, left: &[Left], from: f64, seconds: f64) -> Ran {
        let zero = Instant::now();
        let at = |now: f64| zero + Duration::from_secs_f64(now);
        let mut shares: Vec<Share<'_>> = left
            .iter()
            .map(|left| pace.share(0, *left, at(from)))
            .collect();
        let needed = |bring: usize| left[bring] == Left::Needed;
        let has = |share: &mut Share<'_>, bring: usize, many: u64, now: f64| {
            let (needs, rest) = match needed(bring) {
                true => (many, 0),
                false => (0, many),
            };
            share.has(left[bring], needs, rest, at(now));
        };
        let mut on_their_way = vec![0u64; left.len()];
        let (mut now, mut came) = (from, 0u64);
        let (mut each, mut sum) = (vec![0u64; left.len()], 0u64);
        let half = from + seconds / 2.0;
        while now < from + seconds {
            for (bring, share) in shares.iter_mut().enumerate() {
                while left[bring] != Left::Nothing && share.has_room(needed(bring), at(now)) {
                    pool.ask(now, bring);
                    on_their_way[bring] += 1;
                    has(share, bring, on_their_way[bring], now);
                }
            }
            let (bring, took);
            (now, bring, took) = pool.comes();
            on_their_way[bring] -= 1;
            has(&mut shares[bring], bring, on_their_way[bring], now);
            shares[bring].came(at(now), took);
            if now >= half {
                came += 1;
                each[bring] += 1;
                sum += on_their_way.iter().sum::<u64>() + 1;
            }
        }
        // What is still on its way comes, for the next that asks.
        while on_their_way.iter().any(|left| *left > 0) {
            let (_, bring, _) = pool.comes();
            on_their_way[bring] -= 1;
        }
        Ran {
            gave: came as f64 / (now - half),
            on_their_way: sum as f64 / came as f64,
            each,
        }
    }

    /// Every kind of pool: its name, the pool, what it gives a second at most,
    /// and how few on their way make it give that.
    fn pools() -> [(&'static str, Pool, f64, f64); 6] {
        [
            (
                "a disk of 1 GB/s",
                Pool::new(|_| 0.000_1, 8, 1000.0),
                1000.0,
                1.1,
            ),
            (
                "one of 10 GB/s over a network",
                Pool::new(|_| 0.000_3, 64, 10_000.0),
                10_000.0,
                4.0,
            ),
            (
                "eight threads that copy",
                Pool::new(|_| 0.000_5, 8, 1e6),
                16_000.0,
                8.0,
            ),
            (
                "a bucket, at 5 GB/s",
                Pool::new(bucket, 1024, 5000.0),
                5000.0,
                125.0,
            ),
            (
                "a bucket that takes few at once",
                Pool::new(bucket, 32, 5000.0),
                1300.0,
                32.0,
            ),
            (
                "a bucket at 2 GB/s, some of it far behind",
                Pool::new(some_far_behind, 1024, 2000.0),
                2000.0,
                60.0,
            ),
        ]
    }

    #[test]
    fn any_pool_gives_nearly_all_it_can_with_little_more_on_the_way_than_that_takes() {
        for first in [2, 8, 128] {
            for (name, mut pool, most, enough) in pools() {
                let pace = Pace::new(first, 256);
                let ran = ran(&pace, &mut pool, &[Left::Rest], 0.0, 4.0);
                assert!(
                    ran.gave >= most * 0.85,
                    "{name}, from {first}: {:.0} of {most} a second, {:.1} on their way",
                    ran.gave,
                    ran.on_their_way
                );
                assert!(
                    ran.on_their_way <= enough * 1.8 + 2.0,
                    "{name}, from {first}: {:.1} on their way, and {enough} do",
                    ran.on_their_way
                );
            }
        }
    }

    #[test]
    fn what_was_found_of_a_pool_stands_for_the_next_bring() {
        let pace = Pace::new(8, 256);
        let mut pool = Pool::new(bucket, 1024, 5000.0);
        ran(&pace, &mut pool, &[Left::Rest], 0.0, 3.0);
        let state = pace.state();
        let has = (state.asking(), state.needed, state.rest);
        assert_eq!(has, (0, 0, 0), "a bring that is over has no part");
        drop(state);
        let next = ran(&pace, &mut pool, &[Left::Needed], 10.0, 0.4);
        assert!(next.gave >= 3500.0, "{:.0} a second at once", next.gave);
    }

    /// Machines that wake one after another on a server just started: each
    /// needs its first pieces most while little is known of the pool, and is
    /// here before much is.
    #[test]
    fn short_brings_find_the_number_and_never_far_too_many() {
        let ten_gigabits = 1192.0;
        let kinds: [(Alone, f64); 2] = [(bucket, 0.024), (some_far_behind, 0.030)];
        for (alone, takes) in kinds {
            let enough = ten_gigabits * takes;
            for (first, seed) in [2, 32, 64]
                .into_iter()
                .flat_map(|first| (1..9).map(move |seed| (first, seed)))
            {
                let pace = Pace::new(first, 256);
                let mut pool = Pool::new(alone, 1024, ten_gigabits);
                pool.seed = seed;
                for nth in 0..12 {
                    let from = f64::from(nth) * 2.0;
                    ran(&pace, &mut pool, &[Left::Rest], from, 0.5);
                    let number = pace.state().number as f64;
                    assert!(number <= enough * 2.5, "{number} after {nth}, from {first}");
                }
                let last = ran(&pace, &mut pool, &[Left::Rest], 24.0, 0.5);
                assert!(
                    last.gave >= ten_gigabits * 0.75,
                    "{:.0} a second",
                    last.gave
                );
            }
        }
    }

    #[test]
    fn a_piece_is_late_after_twice_as_long_as_pieces_take() {
        let pace = Pace::new(16, 256);
        let now = Instant::now();
        assert_eq!(pace.share(0, Left::Rest, now).late(), LATE_AT_FIRST);
        let mut pool = Pool::new(some_far_behind, 1024, 2000.0);
        ran(&pace, &mut pool, &[Left::Rest], 0.0, 2.0);
        let late = pace.share(0, Left::Rest, now).late();
        // Alone one takes 20 ms at the median, and a little longer as it is.
        let of_a_bucket = Duration::from_millis(38)..Duration::from_millis(80);
        assert!(of_a_bucket.contains(&late), "{late:?}");
        let mut disk = Pool::new(|_| 0.000_1, 8, 1000.0);
        ran(&pace, &mut disk, &[Left::Rest], 10.0, 2.0);
        assert_eq!(pace.share(0, Left::Rest, now).late(), LATE_AT_LEAST);
    }

    /// Each piece takes longer all at once, and the pool still gives as many a
    /// second to who has more on their way: it is not taken for one that has
    /// too many.
    #[test]
    fn a_pool_that_becomes_slower_by_itself_is_given_more_to_do() {
        let farther: [(Alone, f64); 4] = [
            (|_| 0.017, 0.017),
            (|_| 0.022, 0.022),
            (|_| 0.028, 0.028),
            (|_| 0.060, 0.060),
        ];
        for (alone, takes) in farther {
            let pace = Pace::new(8, 256);
            let mut near = Pool::new(|_| 0.010, 1024, 2000.0);
            ran(&pace, &mut near, &[Left::Rest], 0.0, 3.0);
            let mut far = Pool::new(alone, 1024, 2000.0);
            let ran = ran(&pace, &mut far, &[Left::Rest], 10.0, 2.0);
            assert!(ran.gave >= 1700.0, "{takes}: {:.0} a second", ran.gave);
            let most = 2000.0 * takes * 2.0;
            assert!(ran.on_their_way <= most, "{takes}: {:.1}", ran.on_their_way);
        }
    }

    #[test]
    fn a_pool_that_changes_is_followed() {
        let pace = Pace::new(8, 256);
        let mut fast = Pool::new(bucket, 1024, 5000.0);
        ran(&pace, &mut fast, &[Left::Rest], 0.0, 3.0);
        let mut slow = Pool::new(|_| 0.000_1, 8, 500.0);
        let slowed = ran(&pace, &mut slow, &[Left::Rest], 10.0, 6.0);
        assert!(
            slowed.gave >= 450.0 && slowed.on_their_way < 4.0,
            "{:.0} a second, {:.1} on their way",
            slowed.gave,
            slowed.on_their_way
        );
        let again = ran(&pace, &mut fast, &[Left::Rest], 20.0, 4.0);
        assert!(again.gave >= 4000.0, "{:.0} a second again", again.gave);
    }

    /// Brings beside one another have as much each, together what one alone
    /// would, and one with what a machine needs at once goes ahead of others.
    #[test]
    fn brings_share_one_pace() {
        let mut pool = Pool::new(|_| 0.000_1, 8, 1000.0);
        let pace = Pace::new(8, 256);
        let three = ran(&pace, &mut pool, &[Left::Rest; 3], 0.0, 3.0);
        assert!(three.gave >= 850.0, "{:.0} a second", three.gave);
        assert!(three.on_their_way < 8.0, "{:.1}", three.on_their_way);
        let (least, most) = (three.each.iter().min(), three.each.iter().max());
        assert!(least.unwrap() * 2 >= *most.unwrap(), "{:?}", three.each);
        let mut pool = Pool::new(bucket, 1024, 5000.0);
        let pace = Pace::new(128, 256);
        let two = ran(&pace, &mut pool, &[Left::Rest, Left::Needed], 0.0, 3.0);
        assert!(two.each[1] >= two.each[0] * 5, "{:?}", two.each);
        assert!(two.gave >= 4000.0, "{:.0} a second", two.gave);
        let none = ran(&pace, &mut pool, &[Left::Rest, Left::Nothing], 10.0, 1.0);
        assert_eq!(none.each[1], 0, "one with nothing left asks for nothing");
        assert!(none.gave >= 4000.0, "and leaves the others all of it");
    }

    /// How many pieces of the rest a bring that has none on its way may ask
    /// for, one after another.
    fn many(share: &mut Share<'_>, now: Instant) -> u64 {
        let (left, needed) = (share.left, share.needed);
        let mut rest = share.rest;
        while share.has_room(false, now) {
            rest += 1;
            share.has(left, needed, rest, now);
        }
        rest
    }

    #[test]
    fn at_least_one_piece_of_every_bring_is_on_its_way() {
        let pace = Pace::new(1, 1);
        let now = Instant::now();
        let mut shares: Vec<Share<'_>> = (0..5).map(|_| pace.share(0, Left::Rest, now)).collect();
        assert!(shares.iter_mut().all(|share| many(share, now) == 1));
        let mut needs = [
            pace.share(0, Left::Needed, now),
            pace.share(0, Left::Needed, now),
        ];
        for share in &mut needs {
            assert!(share.has_room(true, now));
            share.has(Left::Needed, 1, 0, now);
            assert!(!share.has_room(true, now));
        }
        for share in &mut shares {
            share.has(Left::Rest, 0, 0, now);
            assert!(share.has_room(false, now));
        }
    }

    /// Of the rest that of the newest layers goes first, and those as new as
    /// each other share it; an older one has a single piece on its way.
    #[test]
    fn of_the_rest_what_was_used_last_goes_first() {
        let pace = Pace::new(64, 64);
        let now = Instant::now();
        let mut old = pace.share(3, Left::Rest, now);
        let mut newer = [1, 1].map(|over| pace.share(over, Left::Rest, now));
        assert_eq!(many(&mut old, now), 1);
        let each = newer.each_mut().map(|share| many(share, now));
        assert_eq!(each, [32, 31]);
        for share in &mut newer {
            // All of it is asked for.
            share.has(Left::Nothing, 0, 8, now);
        }
        assert_eq!(many(&mut old, now), 48);
        newer[0].has(Left::Rest, 0, 8, now);
        assert!(!old.has_room(false, now));
    }

    /// What a machine needs is ahead of the rest of every bring until it is
    /// here, not only until it was asked for.
    #[test]
    fn the_rest_has_what_the_pieces_machines_need_leave() {
        let pace = Pace::new(128, 128);
        let now = Instant::now();
        let mut rest = [
            pace.share(0, Left::Rest, now),
            pace.share(0, Left::Rest, now),
        ];
        let mut each = || {
            let each = rest.each_mut().map(|share| many(share, now));
            for share in &mut rest {
                share.has(Left::Rest, 0, 0, now);
            }
            each
        };
        assert_eq!(each(), [64, 64]);
        let mut needs = pace.share(0, Left::Needed, now);
        for _ in 0..128 {
            needs.came(now, Duration::from_millis(1));
        }
        needs.has(Left::Needed, 96, 0, now);
        assert_eq!(each(), [16, 16]);
        assert!(needs.has_room(true, now));
        // All of it is asked for, and on its way.
        needs.has(Left::Nothing, 120, 0, now);
        assert_eq!(each(), [8, 8], "an eighth of them at least");
        needs.has(Left::Nothing, 128, 0, now);
        let more = pace.share(0, Left::Needed, now);
        assert!(
            more.has_room(true, now),
            "a machine that starts beside it has its part"
        );
        drop(more);
        needs.has(Left::Nothing, 10, 0, now);
        assert_eq!(each(), [59, 59]);
        drop(needs);
        assert_eq!(each(), [64, 64]);
    }

    /// Brings that begin one after another, as the layers of one machine do,
    /// have no more on their way than one alone: what the first asked for
    /// before the others were there counts.
    #[test]
    fn brings_that_begin_one_after_another_have_no_more_together_than_one_alone() {
        let pace = Pace::new(64, 64);
        let now = Instant::now();
        let mut shares = Vec::new();
        for _ in 0..8 {
            let mut share = pace.share(0, Left::Rest, now);
            many(&mut share, now);
            shares.push(share);
        }
        let each: Vec<u64> = shares.iter().map(|share| share.rest).collect();
        assert_eq!(each, [64, 1, 1, 1, 1, 1, 1, 1]);
        // As the first one's come the others have their part.
        shares[0].has(Left::Rest, 0, 5, now);
        for share in &mut shares[1..] {
            many(share, now);
        }
        assert!(shares[1..].iter().all(|share| share.rest == 8));
        assert_eq!(many(&mut shares[0], now), 8);
    }

    /// While a layer has not said what is to come of it the rest is held back,
    /// though not for ever; and nothing is learned of the pool meanwhile.
    #[test]
    fn the_rest_is_held_back_until_every_layer_said_what_is_to_come() {
        let pace = Pace::new(64, 64);
        let now = Instant::now();
        let mut unsaid = pace.share(0, Left::Unsaid, now);
        let mut rest = pace.share(0, Left::Rest, now);
        assert_eq!(many(&mut rest, now), 8);
        for _ in 0..1000 {
            rest.came(now + Duration::from_secs(1), Duration::from_secs(1));
        }
        assert_eq!(rest.pace(), 64);
        assert!(!rest.has_room(false, now + HELD_BACK / 2));
        assert!(rest.has_room(false, now + HELD_BACK), "it may never say it");
        unsaid.has(Left::Needed, 16, 0, now);
        assert_eq!(many(&mut rest, now), 8, "nor before the first is here");
        for _ in 0..16 {
            unsaid.came(now, Duration::from_millis(1));
        }
        unsaid.has(Left::Needed, 16, 0, now);
        assert_eq!(many(&mut rest, now), 48);
    }

    /// The pieces that a machine needs first come with few beside them, and one
    /// more is asked for with each that is here, until the number is full.
    #[test]
    fn what_a_machine_needs_first_comes_with_little_beside_it() {
        let pace = Pace::new(64, 64);
        let now = Instant::now();
        let mut rest = pace.share(0, Left::Rest, now);
        let mut needs = pace.share(0, Left::Needed, now);
        let asks = |needs: &mut Share<'_>| {
            while needs.has_room(true, now) {
                needs.has(Left::Needed, needs.needed + 1, 0, now);
            }
            needs.needed
        };
        let comes = |needs: &mut Share<'_>, pieces: u64| {
            for _ in 0..pieces {
                needs.came(now, Duration::from_millis(30));
                needs.has(Left::Needed, needs.needed - 1, 0, now);
            }
        };
        assert_eq!((asks(&mut needs), many(&mut rest, now)), (16, 8));
        comes(&mut needs, 1);
        assert_eq!((asks(&mut needs), many(&mut rest, now)), (17, 8));
        comes(&mut needs, 15);
        assert_eq!(asks(&mut needs), 32);
        assert_eq!(many(&mut rest, now), 32, "the rest has what that leaves");
        comes(&mut needs, 32);
        assert_eq!(asks(&mut needs), 64, "and no more than the number");
    }
}
