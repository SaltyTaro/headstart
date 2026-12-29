//! A page put away that is brought back at the very moment another looks for
//! it: whoever looks finds it, in memory or put away, and never takes it for
//! a page the layer does not have. What lies below it, which a machine would
//! see then, is another byte here.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use virtax_host_module::{Control, MemoryLayerName, PAGE, Region, Under};
use virtax_machine::Bytes;

use crate::away::{File, put_away, stop_putting_away};
use crate::common::{forgotten, freeze, layer, mapped, removed};
use crate::mapping::{Address, Mapping};

const MIB: u64 = 1 << 20;
/// Pages are brought back this many at a time, where their slots lie so.
const TOGETHER: u64 = 64;
const MICRO: Duration = Duration::from_micros(1);
const OLD: u8 = 1;
const NEW: u8 = 2;

/// Threads that go on step by step, each step begun by all at once.
struct Steps {
    threads: u64,
    arrived: AtomicU64,
}

impl Steps {
    fn begin(&self, step: u64) {
        self.arrived.fetch_add(1, Ordering::AcqRel);
        while self.arrived.load(Ordering::Acquire) < (step + 1) * self.threads {
            std::hint::spin_loop();
        }
    }
}

pub(crate) struct Random(pub(crate) u64);

impl Random {
    pub(crate) fn below(&mut self, most: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0 % most
    }

    /// Spins for up to `most`, less than one sleeps at least.
    fn wait_below(&mut self, most: Duration) {
        let nanos = u64::try_from(most.as_nanos()).expect("the test machine can do this");
        let until = Instant::now() + Duration::from_nanos(self.below(nanos));
        while Instant::now() < until {
            std::hint::spin_loop();
        }
    }
}

/// The byte `Mapping::write` writes.
fn seen(address: &Address, index: u64) -> u8 {
    let offset = usize::try_from(index * PAGE).expect("the test machine can do this") + 100;
    // SAFETY: a byte inside the live mapping.
    unsafe { address.0.add(offset).read_volatile() }
}

/// The layers under the region, bottom to top.
pub(crate) fn under(region: &Region) -> Vec<MemoryLayerName> {
    let layers = region.chain.under.iter().map(|under| match under {
        Under::Shared(layer) | Under::Provided(layer) => layer.clone(),
    });
    layers.collect()
}

/// A machine over two layers of `pages` that both have every page, the upper
/// one's `NEW`.
fn layered(control: &Control, pages: u64, name: &str) -> (Region, Mapping) {
    let (mut region, mapping) = mapped(control, pages, &[], name);
    for byte in [OLD, NEW] {
        for index in 0..pages {
            mapping.write(index, byte);
        }
        region = freeze(control, &region);
    }
    (region, mapping)
}

fn put_away_until(control: &Control, at_least: u64) {
    let deadline = Instant::now() + Duration::from_secs(60);
    while control
        .held()
        .expect("the test machine can do this")
        .put_away
        .0
        < at_least
    {
        assert!(Instant::now() < deadline, "pages are put away");
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// Machines over the same layers that need the same page at about the same
/// moment, as copies of one machine do, each time after it was put away. They
/// come to it up to about as long apart as it takes to bring it back.
#[test]
#[ignore = "needs root and the host module loaded"]
fn machines_that_bring_a_page_back_at_once_all_see_it() {
    const PAGES: u64 = 16 << 10;
    const MACHINES: u64 = 3;
    const STEPS: u64 = 30_000;
    let run = std::process::id();
    let control = crate::common::open().unwrap();
    let file = File::made("together", 512 * MIB);
    let (made, first) = layered(&control, PAGES, &format!("together-{run}"));
    let layers = under(&made);
    let machines: Vec<(Region, Mapping)> = (0..MACHINES)
        .map(|nth| mapped(&control, PAGES, &layers, &format!("together-{run}-{nth}")))
        .collect();
    let putting = put_away(&control, &file, 16 * MIB);
    let steps = Steps {
        threads: MACHINES,
        arrived: AtomicU64::new(0),
    };
    let (steps, wrong) = (&steps, &AtomicU64::new(0));
    std::thread::scope(|scope| {
        for (nth, (_, mapping)) in (1..).zip(&machines) {
            let address = mapping.address();
            scope.spawn(move || {
                let mut random = Random(nth * 0x9e37_79b9);
                let mut takes = 100 * MICRO;
                for step in 0..STEPS {
                    // Another run each step, and all of them before one again.
                    let lap = step / (PAGES / TOGETHER);
                    let page = step * TOGETHER % PAGES + lap % TOGETHER;
                    steps.begin(step);
                    random.wait_below((2 * takes).clamp(MICRO, 1000 * MICRO));
                    let began = Instant::now();
                    if seen(&address, page) != NEW {
                        wrong.fetch_add(1, Ordering::Relaxed);
                    }
                    // How long bringing it back takes, for one that does.
                    let took = began.elapsed();
                    if took > 10 * MICRO {
                        takes = (takes * 15 + took) / 16;
                    }
                }
                println!("virtax-try: a page is brought back in {takes:?}");
            });
        }
    });
    let wrong = wrong.load(Ordering::Relaxed);
    println!(
        "virtax-try: {wrong} of {} pages were not the machine's",
        STEPS * MACHINES
    );
    removed(&control, machines);
    removed(&control, vec![(made, first)]);
    forgotten(&control, &layers);
    drop(putting);
    stop_putting_away(&control);
    assert_eq!(wrong, 0, "each sees the page its layer has");
}

/// A machine that reads its memory while its layers are merged, and brings
/// back the very pages the merge comes to: the merged layer has them all.
#[test]
#[ignore = "needs root and the host module loaded"]
fn a_merge_beside_a_machine_that_brings_pages_back_loses_none() {
    const PAGES: u64 = 16 << 10;
    const ROUNDS: u64 = 30;
    let run = std::process::id();
    let control = crate::common::open().unwrap();
    let file = File::made("merged", 512 * MIB);
    let mut wrong = 0;
    for round in 0..ROUNDS {
        let (made, mapping) = layered(&control, PAGES, &format!("merging-{run}-{round}"));
        let layers = under(&made);
        // All of it is put away; then there is room, so that nothing waits.
        let putting = put_away(&control, &file, 0);
        put_away_until(&control, 2 * PAGES * PAGE);
        control
            .put_away(Some(&file.host()), Some(Bytes(256 * MIB)))
            .unwrap();
        let merged = layer(&format!("merged-{run}-{round}"));
        let over = &AtomicBool::new(false);
        std::thread::scope(|scope| {
            for nth in 0..2u64 {
                let address = mapping.address();
                scope.spawn(move || {
                    let mut random = Random((round * 2 + nth + 1) * 0x9e37_79b9);
                    for page in (0..PAGES).step_by(TOGETHER as usize) {
                        if over.load(Ordering::Relaxed) {
                            return;
                        }
                        random.wait_below(30 * MICRO);
                        seen(&address, page);
                    }
                });
            }
            let after = control.merge(&made.name, &layers, &merged);
            over.store(true, Ordering::Relaxed);
            after.unwrap().expect("the layers lie one on the other");
        });
        // The machine's own pages may still be mapped as they were: one that
        // starts over the merged layer sees what that has.
        let (woken, sees) = mapped(
            &control,
            PAGES,
            std::slice::from_ref(&merged),
            &format!("merged-{run}-{round}"),
        );
        let address = sees.address();
        wrong += (0..PAGES)
            .filter(|page| seen(&address, *page) != NEW)
            .count();
        removed(&control, vec![(made, mapping), (woken, sees)]);
        forgotten(&control, &layers);
        forgotten(&control, [&merged]);
        drop(putting);
        stop_putting_away(&control);
    }
    println!(
        "virtax-try: {wrong} of {} pages are not in the merged layer as they were",
        ROUNDS * PAGES
    );
    assert_eq!(wrong, 0, "the merged layer has each page of the layers");
}
