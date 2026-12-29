use std::collections::BTreeMap;
use std::sync::{Condvar, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use bytes::Bytes;

/// How long a wait for a piece lasts before what was lent is looked at again
/// and the caller may see whether it is to stop.
pub const LOOK_AGAIN: Duration = Duration::from_millis(10);

/// How many pieces may be made past the most for what a machine waits on.
pub const AHEAD: usize = 32;

/// The pieces the engine moves memory in: at most `most` buffers of `size`
/// bytes, made when first needed and reused after. Taking one when none is
/// free and no more may be made waits until one comes back.
pub struct Pieces {
    size: usize,
    most: usize,
    held: Mutex<Held>,
    returned: Condvar,
}

#[derive(Default)]
struct Held {
    free: Vec<Vec<u8>>,
    lent: Vec<Bytes>,
    made: usize,
    out: usize,
    most_out: usize,
    /// How many wait in [`Pieces::take`].
    waiting: usize,
    /// Those that take many at once without waiting, by their numbers.
    many: BTreeMap<u64, Many>,
    next: u64,
}

/// One that takes many pieces at once, as it last asked.
#[derive(Default)]
struct Many {
    holds: usize,
    /// It asked for more than there were.
    lacks: bool,
}

impl Held {
    /// How many pieces one of those that need them has, when all lack some.
    fn share(&self, most: usize) -> usize {
        most / (self.many.len() + self.waiting).max(1)
    }

    /// Whether another lacks pieces that has less than its share.
    fn others_lack(&self, but: u64, most: usize) -> bool {
        let share = self.share(most);
        let mut others = self.many.iter().filter(|(other, _)| **other != but);
        self.waiting > 0 || others.any(|(_, many)| many.lacks && many.holds < share)
    }
}

impl Pieces {
    pub fn new(most: usize, size: usize) -> Self {
        assert!(most > 0, "a pool of pieces holds at least one");
        Self {
            size,
            most,
            held: Mutex::default(),
            returned: Condvar::new(),
        }
    }

    /// How many pieces there may be.
    pub fn most(&self) -> usize {
        self.most
    }

    fn held(&self) -> MutexGuard<'_, Held> {
        self.held.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// A piece of `len` bytes, at most the pool's size: a free one, one made
    /// now if fewer than `most` exist, or else the first that comes back.
    /// `None` only once `stopped` says so.
    pub fn take(&self, len: usize, stopped: &dyn Fn() -> bool) -> Option<Vec<u8>> {
        assert!(len <= self.size, "a piece is at most {} bytes", self.size);
        let mut held = self.held();
        loop {
            reclaim(&mut held);
            if let Some(mut piece) = held.free.pop() {
                held.out += 1;
                held.most_out = held.most_out.max(held.out);
                piece.resize(len, 0);
                return Some(piece);
            }
            if held.made < self.most {
                held.made += 1;
                held.out += 1;
                held.most_out = held.most_out.max(held.out);
                return Some(vec![0; len]);
            }
            if stopped() {
                return None;
            }
            held.waiting += 1;
            held = self
                .returned
                .wait_timeout(held, LOOK_AGAIN)
                .unwrap_or_else(PoisonError::into_inner)
                .0;
            held.waiting -= 1;
        }
    }

    /// One that takes many pieces at once and waits for none ([`Taker`]).
    pub fn taker(&self) -> Taker<'_> {
        let mut held = self.held();
        held.next += 1;
        let number = held.next;
        held.many.insert(number, Many::default());
        Taker {
            pieces: self,
            number,
        }
    }

    /// Takes `piece` back for the next taker; one made past the most is let
    /// go of.
    pub fn give(&self, mut piece: Vec<u8>) {
        piece.resize(self.size, 0);
        let mut held = self.held();
        held.out -= 1;
        match held.made > self.most {
            true => held.made -= 1,
            false => held.free.push(piece),
        }
        drop(held);
        self.returned.notify_one();
    }

    /// Takes `piece` back once whoever it was lent to has let go of it, as a
    /// write lets go of its bytes when it is done.
    pub fn lend(&self, piece: Bytes) {
        let mut held = self.held();
        held.out -= 1;
        held.lent.push(piece);
        reclaim(&mut held);
        drop(held);
        self.returned.notify_one();
    }

    /// Wakes a taker to look again at what was lent.
    pub fn nudge(&self) {
        self.returned.notify_all();
    }

    /// Counts out a piece that will not come back, as a failed read drops its
    /// buffer, so that one more may be made in its place.
    pub fn lost(&self) {
        let mut held = self.held();
        held.out -= 1;
        held.made -= 1;
        drop(held);
        self.returned.notify_one();
    }

    /// How many pieces exist now, and the most that were ever out at once.
    pub fn counts(&self) -> (usize, usize) {
        let held = self.held();
        (held.made, held.most_out)
    }
}

/// One that takes many pieces at once, as a layer brought from a bucket does,
/// and has other things to hear of than a piece that comes back: it looks, and
/// looks again later. All that take so, and all that wait for a piece, have an
/// equal share while they lack any: who looks more often has no more.
pub struct Taker<'a> {
    pieces: &'a Pieces,
    number: u64,
}

impl Taker<'_> {
    /// A piece as long as each of `lens`, with no wait: all of them, or none
    /// when fewer are free and no more may be made, or when they are another's
    /// share. Whoever needs several and waited for them one at a time would
    /// keep from others what they wait for. It `holds` so many now.
    pub fn try_take(&self, holds: usize, lens: &[usize]) -> Option<Vec<Vec<u8>>> {
        let pieces = self.pieces;
        let mut held = pieces.held();
        // One that holds none has what it needs at once, though that be more
        // than its share: two that waited for each other's would never end.
        let share = held.share(pieces.most).max(lens.len());
        let past_share = holds + lens.len() > share;
        if past_share && held.others_lack(self.number, pieces.most) {
            self.asked(&mut held, holds, true);
            return None;
        }
        self.take_of(held, holds, lens, pieces.most)
    }

    /// As [`Self::try_take`], for what a machine waits on: up to [`AHEAD`]
    /// pieces past the most may be made for it, so that it does not wait for
    /// those of work nobody waits on to come back.
    pub fn try_take_ahead(&self, holds: usize, lens: &[usize]) -> Option<Vec<Vec<u8>>> {
        let held = self.pieces.held();
        self.take_of(held, holds, lens, self.pieces.most + AHEAD)
    }

    fn asked(&self, held: &mut Held, holds: usize, lacks: bool) {
        if let Some(many) = held.many.get_mut(&self.number) {
            *many = Many { holds, lacks };
        }
    }

    fn take_of(
        &self,
        mut held: MutexGuard<'_, Held>,
        holds: usize,
        lens: &[usize],
        most: usize,
    ) -> Option<Vec<Vec<u8>>> {
        reclaim(&mut held);
        if held.free.len() + most.saturating_sub(held.made) < lens.len() {
            self.asked(&mut held, holds, true);
            return None;
        }
        self.asked(&mut held, holds + lens.len(), false);
        let from = held.free.len().saturating_sub(lens.len());
        let mut taken = held.free.split_off(from);
        held.made += lens.len() - taken.len();
        held.out += lens.len();
        held.most_out = held.most_out.max(held.out);
        drop(held);
        // Made with nobody waiting for the lock: it takes a while.
        taken.resize_with(lens.len(), Vec::new);
        for (piece, len) in taken.iter_mut().zip(lens) {
            assert!(*len <= self.pieces.size, "past a piece's size");
            match piece.capacity() {
                0 => *piece = vec![0; *len],
                _ => piece.resize(*len, 0),
            }
        }
        Some(taken)
    }
}

impl Drop for Taker<'_> {
    fn drop(&mut self) {
        self.pieces.held().many.remove(&self.number);
    }
}

fn reclaim(held: &mut Held) {
    let lent = std::mem::take(&mut held.lent);
    for piece in lent {
        match piece.try_into_mut() {
            Ok(piece) => held.free.push(Vec::from(piece)),
            Err(piece) => held.lent.push(piece),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::thread;

    use super::*;

    const SIZE: usize = 4096;

    #[test]
    fn what_a_machine_waits_on_takes_past_the_most_and_what_is_made_for_it_goes() {
        let pieces = Pieces::new(2, SIZE);
        let taker = pieces.taker();
        let all = |take: &dyn Fn() -> Option<Vec<Vec<u8>>>| -> Vec<Vec<u8>> {
            std::iter::from_fn(take).flatten().collect()
        };
        let taken = all(&|| taker.try_take(0, &[SIZE]));
        assert_eq!(taken.len(), 2, "no wait, and none past the most");
        let ahead = all(&|| taker.try_take_ahead(2, &[7]));
        assert_eq!(ahead.len(), AHEAD);
        assert!(ahead.iter().all(|piece| piece.len() == 7));
        assert!(taker.try_take_ahead(2 + AHEAD, &[7]).is_none());
        for piece in taken.into_iter().chain(ahead) {
            pieces.give(piece);
        }
        assert_eq!(
            pieces.counts().0,
            2,
            "what was made past the most is let go"
        );
        assert!(taker.try_take(0, &[SIZE]).is_some());
    }

    /// One that has all the pieces, and takes each again as soon as it comes
    /// back, beside one that begins later and looks once in a while.
    #[test]
    fn those_that_take_many_at_once_come_to_have_as_many_each() {
        let pieces = Pieces::new(12, SIZE);
        let (first, second) = (pieces.taker(), pieces.taker());
        let mut has: [Vec<Vec<u8>>; 3] = Default::default();
        let takes = |taker: &Taker<'_>, has: &mut Vec<Vec<u8>>| {
            while let Some(taken) = taker.try_take(has.len(), &[SIZE]) {
                has.extend(taken);
            }
        };
        takes(&first, &mut has[0]);
        assert_eq!(has[0].len(), 12, "nobody else needs any");
        takes(&second, &mut has[1]);
        assert!(has[1].is_empty(), "there are none left");
        for turn in 0..60 {
            if let Some(piece) = has[0].pop() {
                pieces.give(piece);
            }
            takes(&first, &mut has[0]);
            if turn % 5 == 4 {
                takes(&second, &mut has[1]);
            }
        }
        assert_eq!([has[0].len(), has[1].len()], [6, 6]);
        // A third that needs few has them; what it leaves is the others'.
        let third = pieces.taker();
        assert!(third.try_take(0, &[SIZE, SIZE]).is_none());
        for turn in 0..60 {
            let from = &mut has[turn % 2];
            pieces.give(from.pop().expect("it has some"));
            if has[2].is_empty()
                && let Some(taken) = third.try_take(0, &[SIZE, SIZE])
            {
                has[2].extend(taken);
            }
            let (one, taker) = match turn % 2 {
                0 => (0, &first),
                _ => (1, &second),
            };
            takes(taker, &mut has[one]);
        }
        assert_eq!(has[2].len(), 2);
        assert_eq!(has[0].len() + has[1].len(), 10, "none is left unused");
        drop(third);
        for piece in has.into_iter().flatten() {
            pieces.give(piece);
        }
        drop(second);
        let mut alone = Vec::new();
        takes(&first, &mut alone);
        assert_eq!(alone.len(), 12, "those that are gone have no share");
    }

    /// Who waits for one piece gets one, though another takes whatever comes
    /// back at once.
    #[test]
    fn one_that_waits_for_a_piece_gets_one_beside_one_that_takes_many() {
        let pieces = Pieces::new(4, SIZE);
        let taker = pieces.taker();
        let mut has: Vec<Vec<u8>> = Vec::new();
        while let Some(taken) = taker.try_take(has.len(), &[SIZE]) {
            has.extend(taken);
        }
        assert_eq!(has.len(), 4);
        thread::scope(|scope| {
            let waits = scope.spawn(|| pieces.take(SIZE, &|| false));
            let until = std::time::Instant::now() + Duration::from_secs(20);
            while !waits.is_finished() {
                assert!(std::time::Instant::now() < until, "it gets none");
                if let Some(piece) = has.pop() {
                    pieces.give(piece);
                }
                while let Some(taken) = taker.try_take(has.len(), &[SIZE]) {
                    has.extend(taken);
                }
            }
            assert!(waits.join().expect("no panic").is_some());
        });
    }

    /// Several that each need more pieces at once than their share is, and
    /// were refused while there were none: they have them one after another.
    #[test]
    fn those_that_need_more_at_once_than_their_share_do_not_wait_for_each_other() {
        let pieces = Pieces::new(3, SIZE);
        let takers = [pieces.taker(), pieces.taker(), pieces.taker()];
        let all: Vec<_> = (0..3).map(|_| pieces.take(SIZE, &|| false)).collect();
        for taker in &takers {
            assert!(taker.try_take(0, &[SIZE, SIZE]).is_none(), "none is left");
        }
        all.into_iter()
            .flatten()
            .for_each(|piece| pieces.give(piece));
        for taker in takers {
            let taken = taker.try_take(0, &[SIZE, SIZE]).expect("there are two");
            taken.into_iter().for_each(|piece| pieces.give(piece));
        }
    }

    #[test]
    fn several_pieces_are_taken_at_once_or_none_is() {
        let pieces = Pieces::new(3, SIZE);
        let taker = pieces.taker();
        let one = pieces.take(SIZE, &|| false).expect("a piece");
        assert!(taker.try_take(0, &[1, 2, 3]).is_none(), "one is out");
        assert_eq!(pieces.counts(), (1, 1), "and none was kept or made for it");
        pieces.give(one);
        let taken = taker.try_take(0, &[1, 2, 3]).expect("all three");
        let lens: Vec<usize> = taken.iter().map(Vec::len).collect();
        assert_eq!(lens, [1, 2, 3]);
        assert!(taker.try_take(3, &[1]).is_none());
        assert_eq!(pieces.counts(), (3, 3));
    }

    #[test]
    fn far_more_pieces_than_the_pool_holds_are_moved_and_none_is_made_past_it() {
        let pieces = Arc::new(Pieces::new(4, SIZE));
        let moved = Arc::new(AtomicUsize::new(0));
        let workers: Vec<_> = (0..8)
            .map(|worker| {
                let (pieces, moved) = (Arc::clone(&pieces), Arc::clone(&moved));
                thread::spawn(move || {
                    for round in 0..250 {
                        let mut piece = pieces.take(SIZE, &|| false).expect("a piece");
                        piece.fill(u8::try_from((worker + round) % 251).unwrap());
                        thread::yield_now();
                        moved.fetch_add(1, Ordering::Relaxed);
                        pieces.give(piece);
                    }
                })
            })
            .collect();
        for worker in workers {
            worker.join().unwrap();
        }
        assert_eq!(moved.load(Ordering::Relaxed), 2000);
        let (made, most_out) = pieces.counts();
        assert!(made <= 4, "{made} pieces were made for a pool of 4");
        assert!(most_out <= 4, "{most_out} pieces were out at once");
    }

    #[test]
    fn a_lent_piece_comes_back_once_its_borrower_lets_go_and_is_the_same_buffer() {
        let pieces = Pieces::new(1, SIZE);
        let piece = pieces.take(SIZE, &|| false).expect("a piece");
        let at = piece.as_ptr();
        let lent = Bytes::from(piece);
        let borrowed = lent.slice(..100);
        pieces.lend(lent);
        let later = thread::spawn(move || {
            thread::sleep(Duration::from_millis(50));
            drop(borrowed);
        });
        let again = pieces
            .take(SIZE, &|| false)
            .expect("the lent piece comes back");
        later.join().unwrap();
        assert_eq!(again.as_ptr(), at, "the same buffer is reused");
        assert_eq!(pieces.counts().0, 1);
    }

    #[test]
    fn a_piece_is_as_long_as_asked_whatever_length_it_was_lent_or_given_back_at() {
        let pieces = Pieces::new(1, SIZE);
        let short = pieces.take(100, &|| false).expect("a piece");
        assert_eq!(short.len(), 100);
        pieces.lend(Bytes::from(short));
        let whole = pieces
            .take(SIZE, &|| false)
            .expect("the lent piece comes back");
        assert_eq!(whole.len(), SIZE, "a piece lent short is taken again whole");
        pieces.give(whole);
        assert_eq!(pieces.take(10, &|| false).expect("a piece").len(), 10);
    }

    #[test]
    fn taking_from_an_empty_pool_waits_and_a_stop_ends_the_wait() {
        let pieces = Pieces::new(1, SIZE);
        let held = pieces.take(SIZE, &|| false).expect("a piece");
        assert_eq!(pieces.take(SIZE, &|| true), None);
        pieces.give(held);
        assert!(pieces.take(SIZE, &|| false).is_some());
    }

    #[test]
    fn a_lost_piece_is_made_again_without_going_past_the_pool() {
        let pieces = Pieces::new(2, SIZE);
        let first = pieces.take(SIZE, &|| false).expect("a piece");
        let _second = pieces.take(SIZE, &|| false).expect("a piece");
        drop(first);
        pieces.lost();
        let _third = pieces
            .take(SIZE, &|| false)
            .expect("one is made in place of the lost one");
        assert_eq!(pieces.counts().0, 2);
        assert_eq!(pieces.take(SIZE, &|| true), None, "no third piece is made");
    }
}
