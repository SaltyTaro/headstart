//! What a machine touches first when it starts, gathered at the front of the
//! newest layer of its memory as that is saved: wherever in its memory these
//! pages lie, and in whichever layer, they are the first few megabytes a
//! machine that starts over the layer is brought.
//!
//! No two starts touch the very same pages: a kernel gives out others of its
//! free pages, and looks at others of its records. They mostly lie near those
//! touched before, so what lies around these can be gathered with them.
//!
//! The layers under it keep their pages. One of theirs that is gathered into
//! this layer has the contents a machine over this layer saw there before, so
//! it sees what it did.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::io;

use virtax_host_module::{PAGE, Pages};
use virtax_machine::Bytes;

use super::PageSource;

/// The pages touched that are gathered at most: the first 256 MiB. The host
/// module keeps as many of a large machine's, and fewer of a smaller one's.
const TOUCHED_MOST: usize = 64 << 10;

/// Past so many of them, those that a small layer under has are left there, or
/// each layer would have them once more, and a machine that hibernates often
/// bring them as often: most of a small one was gathered the last time, and
/// all of it is here soon, whatever goes first. 64 MiB.
const TOUCHED_AGAIN: usize = 16 << 10;

/// The others of their blocks gathered at most, and never more of them than of
/// those touched, so that a short run does not leave a large layer: 32 MiB,
/// those around the pages touched first.
const AROUND_MOST: usize = 8 << 10;

/// So many pages touched one after another are put in the order of their
/// places, not of their touching: they come together anyway, and pages that
/// lie side by side take one run of the index.
const SIDE_BY_SIDE: usize = 2048;

/// The pages of its own that a machine touched past those that are kept in
/// order go behind the rest of them; but no more than this go behind the first
/// [`SIDE_BY_SIDE`] alone. Then they are what it wrote last, before it was
/// stopped: it goes on from there as it starts.
const WRITTEN_LAST_MOST: usize = 2048;

/// The block of pages that is gathered with a page of it touched, for a pool
/// that is far away (a bucket): a page that lacks takes tens of milliseconds
/// from there, whatever comes with it.
pub const BLOCK_FAR: u64 = 16;

/// Of 64 pages that lie side by side, a bit for each.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Have {
    /// The layer has these.
    pub has: u64,
    /// It does not say of these whether it has them.
    pub unsaid: u64,
}

/// A layer under the one that is saved.
pub trait Beneath {
    /// Which of the 64 pages from the `first` on, a multiple of 64, the layer
    /// has.
    fn have(&self, first: u64) -> io::Result<Have>;
    /// Reads pages that the layer has.
    fn read(&self, from: u64, into: &mut [u8]) -> io::Result<()>;
}

/// A layer as it is saved, with what a machine touches first ahead of the
/// rest of its pages.
pub struct Gathered<'a> {
    own: &'a dyn PageSource,
    under: Vec<Box<dyn Beneath>>,
    pages: Vec<Pages>,
    /// The runs that a layer under has, by where they start: where each ends,
    /// and which of `under` it is.
    lifted: BTreeMap<u64, (u64, usize)>,
}

fn run(from: u64, end: u64) -> Pages {
    Pages {
        from: Bytes(from * PAGE),
        size: Bytes((end - from) * PAGE),
    }
}

/// Whether a run of `pages`, in order and apart, has the page `page`.
fn holds(pages: &[Pages], page: u64) -> bool {
    let from = page * PAGE;
    let after = pages.partition_point(|run| run.from.0 <= from);
    pages[..after]
        .last()
        .is_some_and(|run| from < run.from.0 + run.size.0)
}

impl<'a> Gathered<'a> {
    /// `own` with the pages of `first` ahead, by their numbers in the order
    /// they were touched in, each with the others of its block of `block`
    /// pages: its own, and those it lacks from the first of `under` that has
    /// them. `under` is every layer beneath it, the next one first, and the
    /// first `small` of them have little in them; it may end early, and what
    /// lies further down is not gathered.
    pub fn new(
        own: &'a dyn PageSource,
        under: Vec<Box<dyn Beneath>>,
        small: usize,
        first: &[u32],
        block: u64,
    ) -> Self {
        let mut pages = own.pages();
        let mut ordered = pages.clone();
        ordered.sort_unstable_by_key(|run| run.from.0);
        let front = Self::found(&ordered, &under, small, first, block);
        let mut lifted = BTreeMap::new();
        if !front.is_empty() {
            pages = Self::laid_out(&ordered, &front, &mut lifted);
        }
        Self {
            own,
            under,
            pages,
            lifted,
        }
    }

    /// The pages of `first` that a layer has, and others of their blocks, each
    /// with which of `under` it is, or none for `own`: in the order of their
    /// touching by the chunk.
    fn found(
        own: &[Pages],
        under: &[Box<dyn Beneath>],
        small: usize,
        first: &[u32],
        block: u64,
    ) -> Vec<(u64, Option<usize>)> {
        let mut asked = vec![HashMap::new(); under.len()];
        let mut have = |nth: usize, page: u64| -> Have {
            let from = page - page % 64;
            *asked[nth].entry(from).or_insert_with(|| {
                under[nth].have(from).unwrap_or_else(|error| {
                    tracing::info!(from, %error, "a layer under the one that is saved does not say what it has there: nothing is gathered from there");
                    Have { has: 0, unsaid: u64::MAX }
                })
            })
        };
        let mut lies_in = |page: u64| -> Option<Option<usize>> {
            if holds(own, page) {
                return Some(None);
            }
            let bit = 1 << (page % 64);
            for nth in 0..under.len() {
                let have = have(nth, page);
                if have.has & bit != 0 {
                    return Some(Some(nth));
                }
                // Whether it has the page is not known, so neither is which
                // layer's the machine sees there.
                if have.unsaid & bit != 0 {
                    return None;
                }
            }
            None
        };
        let mut touched = HashMap::with_capacity(first.len().min(TOUCHED_MOST));
        let mut order = Vec::with_capacity(first.len().min(TOUCHED_MOST));
        for page in first.iter().map(|page| u64::from(*page)) {
            if order.len() == TOUCHED_MOST {
                break;
            }
            if !touched.contains_key(&page)
                && let Some(layer) = lies_in(page)
                && (order.len() < TOUCHED_AGAIN || layer.is_none_or(|nth| nth >= small))
            {
                touched.insert(page, layer);
                order.push(page);
            }
        }
        let mut room = order.len().min(AROUND_MOST);
        let mut seen = HashSet::new();
        let mut front = Vec::with_capacity(order.len() + room);
        for of in order.iter().map(|page| page / block) {
            if !seen.insert(of) {
                continue;
            }
            for page in of * block..(of + 1) * block {
                if let Some(layer) = touched.get(&page) {
                    front.push((page, *layer));
                } else if room > 0
                    && let Some(layer) = lies_in(page)
                {
                    front.push((page, layer));
                    room -= 1;
                }
            }
        }
        for together in front.chunks_mut(SIDE_BY_SIDE) {
            together.sort_unstable();
        }
        front
    }

    /// The runs of `front`, and those of `own` that are not among them, in
    /// order: after them, or after the first of them where they are few.
    fn laid_out(
        own: &[Pages],
        front: &[(u64, Option<usize>)],
        lifted: &mut BTreeMap<u64, (u64, usize)>,
    ) -> Vec<Pages> {
        let mut gathered = |front: &[(u64, Option<usize>)]| {
            let side_by_side = front.chunk_by(|a, b| b.0 == a.0 + 1 && a.1 == b.1);
            let runs = side_by_side.map(|together| {
                let (from, layer) = together[0];
                let run = run(from, from + together.len() as u64);
                if let Some(layer) = layer {
                    lifted.insert(run.from.0, (run.from.0 + run.size.0, layer));
                }
                run
            });
            runs.collect::<Vec<Pages>>()
        };
        let mut ahead: Vec<u64> = front
            .iter()
            .filter(|(_, layer)| layer.is_none())
            .map(|(page, _)| *page)
            .collect();
        ahead.sort_unstable();
        let mut ahead = ahead.into_iter().peekable();
        let mut others = Vec::new();
        for pages in own {
            let mut from = pages.from.0 / PAGE;
            let end = from + pages.size.0 / PAGE;
            while let Some(page) = ahead.next_if(|page| *page < end) {
                if from < page {
                    others.push(run(from, page));
                }
                from = page + 1;
            }
            if from < end {
                others.push(run(from, end));
            }
        }
        let many: u64 = others.iter().map(|run| run.size.0 / PAGE).sum();
        let first = match (1..=WRITTEN_LAST_MOST as u64).contains(&many) {
            true => SIDE_BY_SIDE.min(front.len()),
            false => front.len(),
        };
        let (first, later) = front.split_at(first);
        [gathered(first), others, gathered(later)].concat()
    }
}

impl PageSource for Gathered<'_> {
    fn pages(&self) -> Vec<Pages> {
        self.pages.clone()
    }

    /// Reads pages of one run, as whatever is read of a layer lies in one.
    fn read(&self, from: u64, into: &mut [u8]) -> io::Result<()> {
        let lifted = self.lifted.range(..=from).next_back();
        match lifted.filter(|(_, (end, _))| from < *end) {
            Some((_, (_, layer))) => self.under[*layer].read(from, into),
            None => self.own.read(from, into),
        }
    }
}

/// How many bytes of a layer that was saved with its `pages` in this order lie
/// ahead of those that are in order: what was gathered and written last, or
/// nothing.
pub fn front(pages: &[Pages]) -> u64 {
    let bytes = |runs: &[Pages]| runs.iter().map(|run| run.size.0).sum::<u64>();
    let is_back = |two: &[Pages]| two[1].from.0 < two[0].from.0;
    let Some(last) = pages.windows(2).rposition(is_back) else {
        return 0;
    };
    let (ahead, in_order) = pages.split_at(last + 1);
    // So few are the last of those too.
    match bytes(in_order) <= SIDE_BY_SIDE as u64 * PAGE {
        true => bytes(pages),
        false => bytes(ahead),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A layer: its pages by number, each full of one byte.
    #[derive(Clone, Default)]
    struct Layer {
        pages: BTreeMap<u64, u8>,
        /// It says of no page past this one whether it has it.
        silent_past: Option<u64>,
    }

    impl Layer {
        fn of(pages: &[(u64, u8)]) -> Self {
            Self {
                pages: pages.iter().copied().collect(),
                silent_past: None,
            }
        }

        fn copied(&self, from: u64, into: &mut [u8]) -> io::Result<()> {
            for (nth, page) in into.chunks_mut(PAGE as usize).enumerate() {
                let found = self.pages.get(&(from / PAGE + nth as u64));
                page.fill(*found.ok_or(io::ErrorKind::NotFound)?);
            }
            Ok(())
        }
    }

    impl PageSource for Layer {
        fn pages(&self) -> Vec<Pages> {
            let pages: Vec<u64> = self.pages.keys().copied().collect();
            let runs = pages.chunk_by(|a, b| *b == a + 1);
            runs.map(|side| run(side[0], side[0] + side.len() as u64))
                .collect()
        }

        fn read(&self, from: u64, into: &mut [u8]) -> io::Result<()> {
            self.copied(from, into)
        }
    }

    impl Beneath for Layer {
        fn have(&self, first: u64) -> io::Result<Have> {
            assert_eq!(first % 64, 0);
            let mut have = Have::default();
            for nth in 0..64 {
                let page = first + nth;
                match self.silent_past {
                    Some(last) if page > last => have.unsaid |= 1 << nth,
                    _ => have.has |= u64::from(self.pages.contains_key(&page)) << nth,
                }
            }
            Ok(have)
        }

        fn read(&self, from: u64, into: &mut [u8]) -> io::Result<()> {
            self.copied(from, into)
        }
    }

    fn beneath(layers: &[&Layer]) -> Vec<Box<dyn Beneath>> {
        let boxed = |layer: &&Layer| Box::new((*layer).clone()) as Box<dyn Beneath>;
        layers.iter().map(boxed).collect()
    }

    /// The pages of what is saved in their order, each with its contents.
    fn saved(source: &dyn PageSource) -> Vec<(u64, u8)> {
        let mut saved = Vec::new();
        for run in source.pages() {
            let mut data = vec![0; run.size.0 as usize];
            source.read(run.from.0, &mut data).expect("a read");
            for (nth, page) in data.chunks(PAGE as usize).enumerate() {
                assert!(page.iter().all(|byte| *byte == page[0]));
                saved.push((run.from.0 / PAGE + nth as u64, page[0]));
            }
        }
        saved
    }

    #[test]
    fn what_is_touched_first_is_ahead_whichever_layer_has_it() {
        let own = Layer::of(&[(1, 10), (2, 11), (3, 12), (9, 13)]);
        let next = Layer::of(&[(2, 20), (5, 21), (6, 22)]);
        let last = Layer::of(&[(0, 30), (5, 31), (7, 32)]);
        let gathered = Gathered::new(&own, beneath(&[&next, &last]), 0, &[7, 5, 2, 7, 4, 6], 1);
        assert_eq!(
            saved(&gathered),
            [
                // Touched together, in their order; of page 4 no layer has any.
                (2, 11),
                (5, 21),
                (6, 22),
                (7, 32),
                (1, 10),
                (3, 12),
                (9, 13)
            ]
        );
        assert_eq!(front(&gathered.pages()), 7 * PAGE);
    }

    #[test]
    fn a_layer_nothing_of_was_touched_is_saved_as_it_is() {
        let own = Layer::of(&[(1, 10), (2, 11), (9, 13)]);
        let under = Layer::of(&[(3, 20)]);
        for first in [&[][..], &[4, 5]] {
            let gathered = Gathered::new(&own, beneath(&[&under]), 0, first, 1);
            assert_eq!(gathered.pages(), own.pages());
            assert_eq!(front(&gathered.pages()), 0);
        }
    }

    /// Of a page a layer does not speak of, a layer further down may have
    /// older contents than the machine sees.
    #[test]
    fn a_page_a_layer_under_does_not_speak_of_is_not_gathered() {
        let own = Layer::of(&[(1, 10)]);
        let mut next = Layer::of(&[(4, 20), (6, 21)]);
        next.silent_past = Some(5);
        let last = Layer::of(&[(4, 30), (5, 31), (6, 32)]);
        let gathered = Gathered::new(&own, beneath(&[&next, &last]), 0, &[6, 5, 4], 1);
        assert_eq!(saved(&gathered), [(4, 20), (5, 31), (1, 10)]);
        // Nor is anything where it answers nothing at all.
        struct Silent;
        impl Beneath for Silent {
            fn have(&self, _: u64) -> io::Result<Have> {
                Err(io::ErrorKind::TimedOut.into())
            }
            fn read(&self, _: u64, _: &mut [u8]) -> io::Result<()> {
                Err(io::ErrorKind::TimedOut.into())
            }
        }
        let under = vec![Box::new(Silent) as Box<dyn Beneath>, Box::new(last)];
        let gathered = Gathered::new(&own, under, 0, &[6, 1, 5, 4], 1);
        assert_eq!(saved(&gathered), [(1, 10)]);
    }

    /// What lies around a page touched is gathered with it: those of the same
    /// block, whichever layer has them.
    #[test]
    fn the_block_of_a_page_touched_is_gathered_with_it() {
        let own = Layer::of(&[(1, 10), (9, 11), (16, 12), (40, 13)]);
        let under = Layer::of(&[(3, 20), (9, 21), (15, 22), (17, 23), (33, 24), (47, 25)]);
        let gathered = Gathered::new(&own, beneath(&[&under]), 0, &[9, 33, 40, 34], 16);
        assert_eq!(
            saved(&gathered),
            [
                // No more of the others than were touched: three of four.
                (1, 10),
                (3, 20),
                (9, 11),
                (15, 22),
                (33, 24),
                (40, 13),
                (16, 12)
            ]
        );
        assert_eq!(front(&gathered.pages()), 7 * PAGE);
        // Of five touched all of the three blocks, in their order, whatever was
        // touched first: the layer has nothing else, so no part of it is ahead.
        let gathered = Gathered::new(&own, beneath(&[&under]), 0, &[47, 1, 9, 17, 40], 16);
        let pages: Vec<u64> = saved(&gathered).iter().map(|(page, _)| *page).collect();
        assert_eq!(pages, [1, 3, 9, 15, 16, 17, 33, 40, 47]);
        assert_eq!(front(&gathered.pages()), 0);
    }

    /// Most of what a small layer has was gathered there the last time. Past
    /// the pages touched first it is left there, and what a large one has is
    /// gathered still.
    #[test]
    fn of_a_small_layer_only_what_is_touched_first_is_gathered_once_more() {
        const FIRST: u64 = TOUCHED_AGAIN as u64;
        let own = Layer::of(&[(FIRST + 1, 3)]);
        let pages = |from: u64, end: u64| (from..end).map(|page| (page, 1)).collect::<Vec<_>>();
        let small = Layer::of(&pages(0, FIRST + 9));
        let large = Layer::of(&pages(0, FIRST + 99));
        let touched: Vec<u32> = (0..FIRST as u32 + 99).collect();
        let ahead = |small_ones: usize| {
            let under = beneath(&[&small, &large]);
            let gathered = Gathered::new(&own, under, small_ones, &touched, 1);
            let pages = gathered.pages().into_iter();
            let runs = pages.map(|run| (run.from.0 / PAGE, (run.from.0 + run.size.0) / PAGE));
            runs.collect::<Vec<_>>()
        };
        let all = [
            (0, FIRST + 1),
            (FIRST + 1, FIRST + 2),
            (FIRST + 2, FIRST + 9),
            (FIRST + 9, FIRST + 99),
        ];
        assert_eq!(ahead(0), all);
        // The page of its own is ahead as before.
        assert_eq!(ahead(1), [(0, FIRST), all[1], all[3]]);
        assert_eq!(ahead(2), [(0, FIRST), all[1]]);
    }

    #[test]
    fn no_more_is_gathered_than_is_read_at_once_when_a_machine_starts() {
        let pages: Vec<(u64, u8)> = (0..TOUCHED_MOST as u64 + 100)
            .map(|page| (page * 2, 1))
            .collect();
        let under = Layer::of(&pages);
        let own = Layer::of(&[(1, 2)]);
        let first: Vec<u32> = pages.iter().rev().map(|(page, _)| *page as u32).collect();
        let gathered = Gathered::new(&own, beneath(&[&under]), 0, &first, 1);
        // With the one that it wrote itself.
        let most = TOUCHED_MOST as u64 + 1;
        assert_eq!(front(&gathered.pages()), most * PAGE);
        // The first chunk touched is the first there, though it lies last.
        let start = gathered.pages()[0].from.0 / PAGE;
        assert_eq!(start, 2 * (TOUCHED_MOST + 100 - SIDE_BY_SIDE) as u64);
        // One page of each block touched: the others of the first of them.
        let first: Vec<u32> = first.into_iter().step_by(8).collect();
        assert!(first.len() > AROUND_MOST);
        let gathered = Gathered::new(&own, beneath(&[&under]), 0, &first, 16);
        let front = front(&gathered.pages());
        assert_eq!(front, (first.len() + AROUND_MOST + 1) as u64 * PAGE);
        let last = gathered.pages()[0].from.0 / PAGE + 15;
        assert!(last > 2 * (TOUCHED_MOST + 100 - 2 * SIDE_BY_SIDE) as u64);
    }

    /// The few pages that a machine wrote past those it touched first go behind
    /// the first of these, and many of them behind them all.
    #[test]
    fn what_was_written_last_goes_right_behind_what_is_touched_first() {
        let touched: Vec<u32> = (0..3 * SIDE_BY_SIDE as u32).rev().collect();
        let few = WRITTEN_LAST_MOST as u64;
        for (last, behind) in [(1, 1), (few, 1), (few + 1, 3)] {
            let pages = (0..touched.len() as u64).chain(100_000..100_000 + last);
            let own = Layer::of(&pages.map(|page| (page, 1)).collect::<Vec<_>>());
            let gathered = Gathered::new(&own, Vec::new(), 0, &touched, 1);
            let saved = saved(&gathered);
            let at = saved.iter().position(|(page, _)| *page == 100_000);
            assert_eq!(at, Some(behind * SIDE_BY_SIDE), "{last} written last");
            assert_eq!(saved.len(), touched.len() + last as usize);
            // Many of them go on in the order of the last that are gathered,
            // which are not told apart from them.
            let ahead = front(&gathered.pages()) / PAGE;
            let expected = match behind {
                1 => saved.len(),
                _ => touched.len() - SIDE_BY_SIDE,
            };
            assert_eq!(ahead, expected as u64, "{last} written last");
        }
    }

    /// Layers and touches drawn at random: every page of the layer is saved
    /// once, every page touched that any layer has is ahead of the others, and
    /// each has what a machine over the layers sees there.
    #[test]
    fn whatever_is_gathered_a_machine_sees_what_it_saw() {
        let mut drawn = 0x5eed_u64;
        let mut draw = |below: u64| {
            drawn = drawn
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1);
            (drawn >> 33) % below
        };
        for round in 0..300 {
            let layers: Vec<Layer> = (0..=draw(4))
                .map(|layer| {
                    let many = draw(60);
                    let pages: Vec<(u64, u8)> = (0..many)
                        .map(|_| (draw(80), (layer * 60 + draw(60)) as u8))
                        .collect();
                    Layer::of(&pages)
                })
                .collect();
            let first: Vec<u32> = (0..draw(120) >> draw(6)).map(|_| draw(90) as u32).collect();
            let block = [1, 4, 16][draw(3) as usize];
            let (own, under) = layers.split_first().expect("a layer");
            let under = beneath(&under.iter().collect::<Vec<_>>());
            let gathered = Gathered::new(own, under, 0, &first, block);
            let saved = saved(&gathered);
            let sees = |page: u64| {
                layers
                    .iter()
                    .find_map(|layer| layer.pages.get(&page).copied())
            };
            let seen = |pages: Vec<u64>| -> HashSet<u64> {
                pages
                    .into_iter()
                    .filter(|page| sees(*page).is_some())
                    .collect()
            };
            let touched = seen(first.iter().map(|page| u64::from(*page)).collect());
            let blocks = touched.iter().map(|page| page / block * block);
            let around = seen(blocks.flat_map(|from| from..from + block).collect());
            let ahead = around.len().min(2 * touched.len());
            let once: HashSet<u64> = saved.iter().map(|(page, _)| *page).collect();
            assert_eq!(once.len(), saved.len(), "round {round}: each page once");
            for (nth, (page, contents)) in saved.iter().enumerate() {
                assert_eq!(Some(*contents), sees(*page), "round {round}, page {page}");
                assert!(
                    around.contains(page) || nth >= ahead,
                    "round {round}, page {page}"
                );
                assert!(
                    !touched.contains(page) || nth < ahead,
                    "round {round}, page {page}"
                );
            }
            let more: HashSet<u64> = saved[..ahead].iter().map(|(page, _)| *page).collect();
            let wanted: HashSet<u64> = own.pages.keys().copied().chain(more).collect();
            assert_eq!(
                once, wanted,
                "round {round}: its own pages and those gathered"
            );
        }
    }
}
