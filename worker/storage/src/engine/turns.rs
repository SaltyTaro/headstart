//! Which piece of a layer of memory is read next, while a machine may run
//! over the layer already: the pieces its faults wait for, then those it most
//! likely touches first, then those around one it came to wait for, the nearest
//! first, then the rest in order.

use std::collections::{BTreeSet, VecDeque};

/// How many pieces on either side of one that a machine waits for go ahead of
/// the rest. What a machine touches lies in a few places of its memory: where it
/// lacks a page it soon lacks others. They are read before the rest, not beside
/// it, so that reading many costs nothing.
const AROUND: u64 = 64;

/// A piece whose turn it is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Turn {
    /// A machine waits for a page of it.
    Waited(u64),
    /// A machine most likely needs it soon.
    First(u64),
    /// It lies near one that a machine came to wait for.
    Near(u64),
    Rest(u64),
}

impl Turn {
    /// Whether a machine needs it at once, or most likely soon.
    pub(super) const fn is_needed(self) -> bool {
        !matches!(self, Self::Rest(_))
    }

    pub(super) const fn piece(self) -> u64 {
        match self {
            Self::Waited(piece) | Self::First(piece) | Self::Near(piece) | Self::Rest(piece) => {
                piece
            }
        }
    }
}

pub(super) struct Turns {
    pieces: u64,
    /// A bit for each piece read, on its way, or not to be read at all.
    begun: Vec<u64>,
    /// A bit for each piece put off.
    off: Vec<u64>,
    /// A bit for each piece that did not come.
    lost: Vec<u64>,
    waited: VecDeque<u64>,
    /// A bit for each piece ever put in `waited`.
    wanted: Vec<u64>,
    first: VecDeque<u64>,
    /// Pieces near those waited for, each by how near it is.
    near: BTreeSet<(u64, u64)>,
    /// A bit for each piece whose neighbours were put in `near`.
    looked_around: Vec<u64>,
    /// No piece before this one is left.
    from: u64,
}

/// Sets a piece's bit; says whether it was not set.
fn set(bits: &mut [u64], piece: u64) -> bool {
    let word = &mut bits[(piece / 64) as usize];
    let was = *word;
    *word |= 1 << (piece % 64);
    *word != was
}

fn clear(bits: &mut [u64], piece: u64) {
    bits[(piece / 64) as usize] &= !(1 << (piece % 64));
}

fn is_set(bits: &[u64], piece: u64) -> bool {
    bits[(piece / 64) as usize] & 1 << (piece % 64) != 0
}

impl Turns {
    pub(super) fn new(pieces: u64) -> Self {
        let words = usize::try_from(pieces.div_ceil(64)).unwrap_or(usize::MAX);
        Self {
            pieces,
            begun: vec![0; words],
            off: vec![0; words],
            lost: vec![0; words],
            waited: VecDeque::new(),
            wanted: vec![0; words],
            first: VecDeque::new(),
            near: BTreeSet::new(),
            looked_around: vec![0; words],
            from: 0,
        }
    }

    /// Takes `piece` out: it is begun, or the layer has it already. Says
    /// whether it was still to be read.
    pub(super) fn begin(&mut self, piece: u64) -> bool {
        set(&mut self.begun, piece)
    }

    /// `piece` cannot be read yet: it has no turn until [`Self::again`], and
    /// then the one it would have had.
    pub(super) fn put_off(&mut self, piece: u64) {
        set(&mut self.off, piece);
    }

    /// `piece`, which was put off, can be read now.
    pub(super) fn again(&mut self, piece: u64) {
        clear(&mut self.off, piece);
        self.from = self.from.min(piece);
    }

    /// `piece` was begun and did not come: it is read again only once a
    /// machine waits for it.
    pub(super) fn lose(&mut self, piece: u64) {
        set(&mut self.lost, piece);
        clear(&mut self.begun, piece);
        clear(&mut self.wanted, piece);
    }

    /// A machine waits for a page of `piece`: it goes ahead of the rest,
    /// behind those asked for before it. Says whether it was not among them,
    /// and is still to be read.
    pub(super) fn want(&mut self, piece: u64) -> bool {
        let new =
            piece < self.pieces && !is_set(&self.begun, piece) && set(&mut self.wanted, piece);
        if new {
            clear(&mut self.lost, piece);
            self.waited.push_back(piece);
        }
        new
    }

    /// A machine came to wait for a page of `piece`, on its way or not: those
    /// around it go ahead of the rest.
    pub(super) fn look_around(&mut self, piece: u64) {
        if piece >= self.pieces || !set(&mut self.looked_around, piece) {
            return;
        }
        for far in 1..=AROUND {
            for near in [piece.checked_sub(far), piece.checked_add(far)]
                .into_iter()
                .flatten()
            {
                if near < self.pieces && !is_set(&self.begun, near) {
                    self.near.insert((far, near));
                }
            }
        }
    }

    /// `piece` goes ahead of the rest, behind those put there before it.
    pub(super) fn expect(&mut self, piece: u64) {
        if piece < self.pieces && self.first.back() != Some(&piece) {
            self.first.push_back(piece);
        }
    }

    /// Whose turn it is, if any piece is left that can be read. It keeps its
    /// turn until it is begun, so that one there is no room for yet is not
    /// lost.
    pub(super) fn next(&mut self) -> Option<Turn> {
        let Self {
            begun, off, lost, ..
        } = self;
        // In turn no more: on its way or here, or lost.
        let is_past = |piece: u64| is_set(begun, piece) || is_set(lost, piece);
        let front = |line: &mut VecDeque<u64>| {
            while line.pop_front_if(|piece| is_past(*piece)).is_some() {}
            let to_be_had = |piece: &u64| !is_past(*piece) && !is_set(off, *piece);
            line.iter().copied().find(to_be_had)
        };
        if let Some(piece) = front(&mut self.waited) {
            return Some(Turn::Waited(piece));
        }
        if let Some(piece) = front(&mut self.first) {
            return Some(Turn::First(piece));
        }
        while self.near.first().is_some_and(|(_, piece)| is_past(*piece)) {
            self.near.pop_first();
        }
        let mut near = self.near.iter().map(|(_, piece)| *piece);
        if let Some(piece) = near.find(|piece| !is_past(*piece) && !is_set(off, *piece)) {
            return Some(Turn::Near(piece));
        }
        while self.from < self.pieces && (is_past(self.from) || is_set(off, self.from)) {
            self.from += 1;
        }
        (self.from < self.pieces).then_some(Turn::Rest(self.from))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn order(turns: &mut Turns, most: usize) -> Vec<u64> {
        std::iter::from_fn(|| {
            let piece = turns.next()?.piece();
            assert!(turns.begin(piece));
            Some(piece)
        })
        .take(most)
        .collect()
    }

    #[test]
    fn every_piece_has_one_turn_and_those_waited_for_go_first() {
        let mut turns = Turns::new(130);
        assert_eq!(order(&mut turns, 2), [0, 1]);
        turns.want(100);
        turns.want(7);
        turns.want(100);
        turns.want(1);
        turns.want(130);
        assert_eq!(turns.next(), Some(Turn::Waited(100)));
        assert_eq!(turns.next(), Some(Turn::Waited(100)), "until it is begun");
        assert_eq!(order(&mut turns, 4), [100, 7, 2, 3]);
        let rest = order(&mut turns, usize::MAX);
        assert_eq!(rest.len(), 130 - 6);
        assert!(!rest.contains(&7) && !rest.contains(&100));
        assert!(rest.is_sorted());
        assert_eq!(turns.next(), None);
        turns.want(5);
        assert_eq!(turns.next(), None, "all of it is on its way");
    }

    #[test]
    fn what_is_likely_touched_first_goes_behind_what_is_waited_for_and_ahead_of_the_rest() {
        let mut turns = Turns::new(20);
        for piece in [9, 9, 4, 12, 9, 25, 0] {
            turns.expect(piece);
        }
        assert_eq!(turns.next(), Some(Turn::First(9)));
        assert_eq!(order(&mut turns, 1), [9]);
        turns.want(15);
        turns.want(12);
        assert_eq!(turns.next(), Some(Turn::Waited(15)));
        assert_eq!(order(&mut turns, 5), [15, 12, 4, 0, 1]);
        assert_eq!(order(&mut turns, usize::MAX).len(), 20 - 6);
    }

    /// The nearest first, whichever of those waited for they are near, and
    /// behind what a machine most likely touches.
    #[test]
    fn what_lies_around_a_piece_waited_for_goes_ahead_of_the_rest() {
        let mut turns = Turns::new(1000);
        turns.expect(3);
        assert!(turns.want(200));
        turns.look_around(200);
        // One on its way already, at the layer's end.
        assert!(turns.begin(998));
        turns.look_around(998);
        turns.look_around(998);
        turns.look_around(1000);
        assert_eq!(order(&mut turns, 1), [200]);
        assert_eq!(turns.next(), Some(Turn::First(3)));
        assert_eq!(order(&mut turns, 1), [3]);
        assert_eq!(turns.next(), Some(Turn::Near(199)));
        turns.put_off(201);
        assert_eq!(order(&mut turns, 5), [199, 997, 999, 198, 202]);
        turns.again(201);
        assert_eq!(turns.next(), Some(Turn::Near(201)));
        assert_eq!(order(&mut turns, 2), [201, 996]);
        let around = order(&mut turns, 3 * AROUND as usize + 1 - 7);
        let near = |piece: &u64| piece.abs_diff(200) <= AROUND || piece.abs_diff(998) <= AROUND;
        assert!(around.iter().all(near), "{around:?}");
        assert_eq!(turns.next(), Some(Turn::Rest(0)));
        assert_eq!(
            order(&mut turns, usize::MAX).len(),
            1000 - 3 - 3 * AROUND as usize - 1
        );
    }

    #[test]
    fn a_piece_put_off_has_the_turn_it_would_have_had_once_it_can_be_read() {
        let mut turns = Turns::new(12);
        for piece in [6, 7, 8] {
            turns.expect(piece);
        }
        for piece in [0, 6, 7, 3] {
            turns.put_off(piece);
        }
        assert_eq!(order(&mut turns, 3), [8, 1, 2]);
        // A machine comes to wait for one that is put off, and for another.
        assert!(turns.want(3));
        assert!(!turns.want(3), "it is among those waited for");
        assert!(turns.want(10));
        assert_eq!(order(&mut turns, 2), [10, 4]);
        for piece in [7, 0, 3, 6] {
            turns.again(piece);
        }
        assert_eq!(turns.next(), Some(Turn::Waited(3)));
        assert_eq!(order(&mut turns, usize::MAX), [3, 6, 7, 0, 5, 9, 11]);
        assert_eq!(turns.next(), None);
    }

    #[test]
    fn there_is_no_turn_while_all_that_is_left_is_put_off() {
        let mut turns = Turns::new(70);
        assert_eq!(order(&mut turns, 68).len(), 68);
        turns.put_off(68);
        turns.put_off(69);
        assert_eq!(turns.next(), None);
        turns.again(69);
        assert_eq!(order(&mut turns, usize::MAX), [69]);
        turns.again(68);
        assert_eq!(order(&mut turns, usize::MAX), [68]);
    }

    #[test]
    fn a_piece_the_layer_has_already_has_no_turn() {
        let mut turns = Turns::new(5);
        for piece in [0, 1, 3] {
            assert!(turns.begin(piece));
        }
        assert!(!turns.begin(3), "it was not to be read any more");
        assert_eq!(order(&mut turns, usize::MAX), [2, 4]);
    }

    #[test]
    fn a_piece_that_did_not_come_has_a_turn_again_once_a_machine_waits_for_it() {
        let mut turns = Turns::new(6);
        turns.expect(4);
        turns.want(2);
        assert_eq!(order(&mut turns, 3), [2, 4, 0]);
        for piece in [2, 4, 0] {
            turns.lose(piece);
        }
        assert_eq!(order(&mut turns, usize::MAX), [1, 3, 5], "not by itself");
        assert!(turns.want(4));
        assert!(!turns.want(4), "it is among those waited for");
        assert!(turns.want(2));
        assert_eq!(turns.next(), Some(Turn::Waited(4)));
        assert_eq!(order(&mut turns, usize::MAX), [4, 2]);
        turns.lose(4);
        assert_eq!(turns.next(), None);
        assert!(turns.want(4), "as often as it is lost");
        assert_eq!(order(&mut turns, usize::MAX), [4]);
    }

    #[test]
    fn a_layer_with_no_pages_has_no_turns() {
        assert_eq!(Turns::new(0).next(), None);
    }
}
