//! The order in which a machine first touched its memory.

use std::collections::BTreeSet;
use std::sync::Barrier;
use std::sync::atomic::{AtomicU64, Ordering};

use virtax_host_module::{Control, NoSuchRegion, PAGE, Region, RegionName};

use crate::common::{forgotten, freeze, frozen_layer, mapped, removed};
use crate::mapping::Mapping;
use crate::together::under;

fn trail(control: &Control, region: &Region) -> Vec<u32> {
    control
        .trail(&region.name)
        .expect("the test machine can do this")
        .expect("the region is there")
}

/// The machine reads `page`.
fn read(mapping: &Mapping, page: u64) {
    std::hint::black_box(mapping.page(page)[0]);
}

/// Each page is told once, where it was first touched, read or written, and
/// stays there through a freeze; a region made since has a trail of its own.
#[test]
#[ignore = "needs root and the host module loaded"]
fn a_region_tells_the_order_its_machine_first_touched_it_in() {
    let run = std::process::id();
    let control = crate::common::open().expect("the test machine can do this");
    let pages = 1024;
    let (region, mapping) = mapped(&control, pages, &[], &format!("trail-{run}"));
    assert_eq!(trail(&control, &region), Vec::<u32>::new(), "untouched");
    for page in [700, 5, 130] {
        mapping.write(page, 1);
    }
    read(&mapping, 6);
    read(&mapping, 700);
    // Read first, and written later.
    mapping.write(6, 1);
    read(&mapping, 64);
    assert_eq!(trail(&control, &region), [700, 5, 130, 6, 64]);
    let (pages_noted, places) = control
        .noted(&region.name)
        .expect("the test machine can do this")
        .expect("the region is there");
    assert_eq!((pages_noted.len(), places), (5, 6), "page 6 takes two");
    let region = freeze(&control, &region);
    mapping.write(5, 2);
    mapping.write(1023, 2);
    assert_eq!(trail(&control, &region), [700, 5, 130, 6, 64, 1023]);
    let under = frozen_layer(&region);
    let (woken, seen) = mapped(
        &control,
        pages,
        std::slice::from_ref(&under),
        &format!("trail-woken-{run}"),
    );
    assert_eq!(trail(&control, &woken), Vec::<u32>::new(), "one of its own");
    read(&seen, 130);
    read(&seen, 5);
    assert_eq!(trail(&control, &woken), [130, 5]);
    let afresh = |unmap: bool| {
        control
            .restart_trail(&woken.name, unmap)
            .expect("the test machine can do this")
            .expect("the region is there");
        assert_eq!(trail(&control, &woken), Vec::<u32>::new(), "afresh");
    };
    afresh(true);
    read(&seen, 700);
    read(&seen, 5);
    assert_eq!(
        trail(&control, &woken),
        [700, 5],
        "what was mapped before is touched anew"
    );
    afresh(false);
    read(&seen, 5);
    read(&seen, 130);
    assert_eq!(
        trail(&control, &woken),
        [130],
        "left mapped, what was touched before is touched unseen"
    );
    let missing = RegionName::try_from(format!("missing-{run}")).expect("a name");
    assert_eq!(
        control
            .trail(&missing)
            .expect("the test machine can do this"),
        Err(NoSuchRegion { region: missing })
    );
    removed(&control, vec![(region, mapping), (woken, seen)]);
    forgotten(&control, [&under]);
}

/// Threads that touch the same memory in orders of their own leave each page
/// in the trail once, and no more pages than are kept, the first of them.
#[test]
#[ignore = "needs root and the host module loaded"]
fn a_trail_names_each_page_once_and_ends_at_the_first_that_are_kept() {
    const KEPT: usize = 16 << 10;
    let run = std::process::id();
    let control = crate::common::open().expect("the test machine can do this");
    let pages = KEPT as u64 + 2048;
    let (region, mapping) = mapped(&control, pages, &[], &format!("trail-threads-{run}"));
    let touch = |upto: u64| {
        std::thread::scope(|scope| {
            for thread in 0..8u64 {
                let address = mapping.address();
                scope.spawn(move || {
                    // Each its own order; the first touches all of them.
                    let step = [1, 3, 5, 7, 11, 13, 17, 19][thread as usize];
                    for n in 0..upto {
                        address.write((n * step + thread) % upto, thread as u8);
                    }
                });
            }
        });
    };
    // Threads that fault on a page at once are each in the trail, so that it
    // has fewer pages than places.
    touch(1024 - 1);
    let first = trail(&control, &region);
    let once: BTreeSet<u32> = first.iter().copied().collect();
    assert_eq!(first.len(), 1023);
    assert_eq!(once, (0..1023).collect());
    touch(pages - 1);
    let all = trail(&control, &region);
    assert!(
        (KEPT / 2..=KEPT).contains(&all.len()),
        "{} pages of {KEPT} places",
        all.len()
    );
    assert_eq!(all[..1023], first, "those touched first stay the first");
    let once: BTreeSet<u32> = all.iter().copied().collect();
    assert_eq!(once.len(), all.len(), "each once");
    touch(pages - 1);
    assert_eq!(trail(&control, &region), all, "it is full");
    removed(&control, vec![(region, mapping)]);
}

/// A larger machine works with more of its memory, and more of what it touches
/// first is kept.
#[test]
#[ignore = "needs root and the host module loaded"]
fn a_trail_is_longer_the_more_memory_a_machine_has() {
    const GIB: u64 = (1 << 30) / PAGE;
    let run = std::process::id();
    let control = crate::common::open().expect("the test machine can do this");
    for (gib, kept) in [(2, 16 << 10), (4, 32 << 10), (16, 64 << 10)] {
        let name = format!("trail-long-{run}-{gib}");
        let (region, mapping) = mapped(&control, gib * GIB, &[], &name);
        // None of them is written: the machine sees zeros, and nothing is taken.
        let address = mapping.address();
        (0..kept + 100).for_each(|page| assert_eq!(address.written(page), 0));
        let expected: Vec<u32> = (0..kept as u32).collect();
        assert_eq!(trail(&control, &region), expected, "of {gib} GiB");
        removed(&control, vec![(region, mapping)]);
    }
}

/// All of a machine's memory is unmapped, for its trail to start afresh, while
/// it writes there and a storage server's thread reads the same pages through a
/// mapping of its own. The thread sees each write once that is said, and never
/// the page that lay there before, though the processor it runs on may remember
/// where that was: it is told to forget only once many pages are unmapped.
#[test]
#[ignore = "needs root and the host module loaded"]
fn what_is_written_while_a_trail_starts_afresh_is_seen_through_every_mapping() {
    /// About as many as are unmapped before processors are told, those of them
    /// that are written, and how many of these the reader looks ahead.
    const PAGES: u64 = 8192;
    const WRITTEN: u64 = 1024;
    const NEXT: u64 = 64;
    const ROUNDS: u8 = 30;
    let run = std::process::id();
    let control = crate::common::open().expect("the test machine can do this");
    let mut stale = Vec::new();
    for nth in 0..4 {
        let name = format!("trail-seen-{run}-{nth}");
        let (mut region, mapping) = mapped(&control, PAGES, &[], &name);
        let beside = mapping.beside();
        let (machine, server) = (mapping.address(), beside.address());
        (0..PAGES).for_each(|page| machine.write(page, 0));
        for round in 1..=ROUNDS {
            // Every page lies in a layer below now.
            region = freeze(&control, &region);
            let (together, said) = (Barrier::new(3), AtomicU64::new(0));
            std::thread::scope(|scope| {
                scope.spawn(|| {
                    together.wait();
                    control
                        .restart_trail(&region.name, true)
                        .expect("the test machine can do this")
                        .expect("the region is there");
                });
                scope.spawn(|| {
                    together.wait();
                    for page in 0..WRITTEN {
                        machine.write(page, round);
                        said.store(page + 1, Ordering::Release);
                    }
                });
                (0..WRITTEN).for_each(|page| assert_eq!(server.written(page), round - 1));
                // The rest is mapped too, to be unmapped after them.
                (WRITTEN..PAGES).for_each(|page| _ = server.written(page));
                together.wait();
                let mut at = 0;
                while at < WRITTEN {
                    // Read all the time until they are written, so that the
                    // processor remembers them.
                    (at..WRITTEN.min(at + NEXT)).for_each(|page| _ = server.written(page));
                    let upto = said.load(Ordering::Acquire);
                    let pages = (at..upto).filter(|page| server.written(*page) != round);
                    stale.extend(pages.map(|page| (nth, round, page)));
                    at = upto;
                }
            });
        }
        drop(beside);
        let under = under(&region);
        removed(&control, vec![(region, mapping)]);
        forgotten(&control, under.iter().rev());
    }
    assert!(
        stale.is_empty(),
        "{} writes were not seen, such as {:?}",
        stale.len(),
        &stale[..stale.len().min(8)]
    );
}
