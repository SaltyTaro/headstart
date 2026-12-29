//! Machines that start before all of their memory is here: when they start,
//! what is done of a bring that fails or is cut while they run, and what
//! waits until all of it has come.

use super::*;

/// Hibernates `machine`, which runs here, and answers the layers its memory
/// is in then, none of them here any more.
pub(super) async fn hibernated(bench: &Bench, machine: &str) -> Vec<MemoryLayerName> {
    wanted(bench, machine, Phase::Hibernated).await;
    want(&bench.local, phase_of(machine, Phase::Hibernated)).await;
    let state = bench.local.state();
    let from = state.machines[&MachineId::from(machine)]
        .from
        .clone()
        .expect("a hibernated machine starts from its point");
    let layers: Vec<MemoryLayerName> = state.points[&from].memory().cloned().collect();
    assert!(!layers.is_empty(), "its point names its memory");
    let module = bench.memory.0.lock().unwrap();
    assert!(
        layers.iter().all(|layer| !module.layers.contains(layer)),
        "a hibernated machine's memory is in the pool alone"
    );
    layers
}

pub(super) async fn wanted(bench: &Bench, machine: &str, phase: Phase) {
    want(
        &bench.local,
        Want::Want {
            machine: machine.into(),
            phase,
        },
    )
    .await;
}

/// A machine with an init that has begun, so that what it touched as it booted
/// is forgotten.
pub(super) async fn booted(bench: &Bench, machine: &str) {
    bench.create(machine, "10.64.0.3").await;
    let id = MachineId::from(machine);
    bench
        .local
        .change(|state| {
            let found = state.machines.get_mut(&id).expect("it is made");
            found.begin = Some(begin_of(machine, &[]));
        })
        .unwrap();
    want(&bench.local, phase_of(machine, Phase::Running)).await;
    soon("its boot is forgotten", || {
        bench.memory.0.lock().unwrap().afresh.len() == 1
    })
    .await;
}

/// A machine that ran here and is hibernated, whose layers the storage
/// server from now on says coming, and here only once the test does.
async fn to_wake(bench: &Bench, machine: &str) -> Vec<MemoryLayerName> {
    bench.create(machine, "10.64.0.3").await;
    want(&bench.local, phase_of(machine, Phase::Running)).await;
    let layers = hibernated(bench, machine).await;
    comes_slowly(bench, &layers);
    layers
}

fn comes_slowly(bench: &Bench, layers: &[MemoryLayerName]) {
    bench.here.lock().unwrap().says_coming = true;
    bench
        .memory
        .0
        .lock()
        .unwrap()
        .coming
        .extend(layers.iter().cloned());
}

/// All of `layer` has come.
async fn came(bench: &Bench, layer: &MemoryLayerName) {
    bench.memory.0.lock().unwrap().coming.remove(layer);
    say(
        bench,
        wire::told::Told::Here(wire::TellHere {
            layer: layer.0.clone(),
        }),
    )
    .await;
}

/// The bring of `layer` fails for `why`.
async fn failed(bench: &Bench, layer: &MemoryLayerName, why: &str) {
    say(
        bench,
        wire::told::Told::Failed(wire::TellFailed {
            order: Some(wire::Ordered {
                order: Some(wire::ordered::Order::Bring(wire::OrderBring {
                    layers: vec![layer.0.clone()],
                    ahead: true,
                })),
                trace: None,
            }),
            why: why.to_owned(),
            ..Default::default()
        }),
    )
    .await;
}

async fn say(bench: &Bench, said: wire::told::Told) {
    let talking = bench.here.lock().unwrap().talking.clone();
    talking
        .expect("the worker talks with the storage server")
        .send(told(said))
        .await
        .expect("the worker hears the storage server");
}

pub(super) async fn soon(what: &str, done: impl Fn() -> bool) {
    tokio::time::timeout(Duration::from_secs(10), async {
        while !done() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("{what}"));
}

fn brings_of(bench: &Bench, layer: &MemoryLayerName) -> usize {
    let here = bench.here.lock().unwrap();
    here.brings
        .iter()
        .filter(|brought| **brought == layer.0)
        .count()
}

fn listed_here(bench: &Bench, layer: &MemoryLayerName) -> bool {
    bench
        .local
        .state()
        .memory
        .get(layer)
        .is_some_and(|found| found.here.contains(&NodeName::from("worker-0")))
}

fn nothing_on_the_way(bench: &Bench) -> bool {
    bench.shared.on_the_way().is_empty()
}

fn says_why(machine: &str) -> Option<String> {
    waiting::reason(&machine.into(), waiting::Source::Memory)
}

/// A woken machine runs once its memory is known to be coming, with none of
/// it here; what came since is then seen in.
#[tokio::test]
async fn a_woken_machine_runs_while_its_memory_comes() {
    let bench = Bench::new().await;
    let layers = to_wake(&bench, "m-ahead").await;
    wanted(&bench, "m-ahead", Phase::Running).await;
    want(&bench.local, phase_of("m-ahead", Phase::Running)).await;
    assert!(
        layers.iter().all(|layer| !listed_here(&bench, layer)),
        "it runs with its memory still on its way"
    );
    assert_eq!(
        bench.shared.on_the_way(),
        layers.iter().cloned().collect(),
        "what is on its way is watched"
    );
    for layer in &layers {
        came(&bench, layer).await;
    }
    soon("the machine's memory is seen in", || {
        nothing_on_the_way(&bench)
    })
    .await;
    assert!(layers.iter().all(|layer| listed_here(&bench, layer)));
    assert!(layers.iter().all(|layer| brings_of(&bench, layer) == 1));
    assert_eq!(says_why("m-ahead"), None);
    bench.end().await;
}

/// What a machine touched first since it last started goes ahead as its memory
/// is saved, from the layers under the new one too, the next one first. Its
/// layers are ordered brought in one order, the newest last, as that has what
/// goes ahead of the rest.
#[tokio::test]
async fn what_a_machine_touched_first_is_saved_ahead_in_its_newest_layer() {
    let bench = Bench::new().await;
    let touches = |trail: &[u32]| bench.memory.0.lock().unwrap().trail = trail.to_vec();
    touches(&[40, 0, 7]);
    let mut layers = to_wake(&bench, "m-touched").await;
    let mut saved = vec![(vec![40, 0, 7], Vec::new())];
    assert_eq!(bench.here.lock().unwrap().touched, saved);
    // It touches less the next time; then a host module of a build before says
    // nothing of it.
    for then in [vec![3], Vec::new()] {
        wanted(&bench, "m-touched", Phase::Running).await;
        want(&bench.local, phase_of("m-touched", Phase::Running)).await;
        let names: Vec<String> = layers.iter().map(|layer| layer.0.clone()).collect();
        let brought = bench.here.lock().unwrap().brought.clone();
        assert_eq!(brought.last(), Some(&names), "the lowest first");
        for layer in &layers {
            came(&bench, layer).await;
        }
        touches(&then);
        let now = hibernated(&bench, "m-touched").await;
        assert_eq!(
            now.len(),
            layers.len() + 1,
            "what it wrote since is a layer more"
        );
        assert!(now.starts_with(&layers));
        let under = match then.is_empty() {
            true => Vec::new(),
            false => names.into_iter().rev().collect(),
        };
        saved.push((then, under));
        assert_eq!(bench.here.lock().unwrap().touched, saved);
        comes_slowly(&bench, &now);
        layers = now;
    }
    bench.end().await;
}

/// A save is told which layers under the one it saves are small: those that
/// take few places in the pool, from the next one on until one takes more.
#[tokio::test]
async fn a_save_is_told_which_layers_under_it_are_small() {
    let bench = Bench::new().await;
    bench.memory.0.lock().unwrap().trail = vec![7];
    let mut layers = to_wake(&bench, "m-again").await;
    let large = layers[0].clone();
    let place = |at| crate::state::Placed {
        on: "pool".into(),
        at,
        by: "worker-0".into(),
    };
    bench
        .local
        .change(|state| {
            let found = state.memory.get_mut(&large).expect("it is saved");
            found.segments = (0..=SMALL as u64).map(place).collect();
        })
        .unwrap();
    for _ in 0..3 {
        wanted(&bench, "m-again", Phase::Running).await;
        want(&bench.local, phase_of("m-again", Phase::Running)).await;
        for layer in &layers {
            came(&bench, layer).await;
        }
        layers = hibernated(&bench, "m-again").await;
        comes_slowly(&bench, &layers);
    }
    assert_eq!(bench.here.lock().unwrap().small, [0, 0, 1, 2]);
    bench.end().await;
}

/// What a machine touches as it boots is not what it needs as it wakes: the
/// order it touches its memory in is told from the end of its boot on. A
/// machine that wakes has begun already, and its order is told from its start.
#[tokio::test]
async fn what_a_machine_touches_is_told_from_the_end_of_its_boot_on() {
    let bench = Bench::new().await;
    booted(&bench, "m-boots").await;
    let afresh = || bench.memory.0.lock().unwrap().afresh.len();
    assert!(
        bench.memory.0.lock().unwrap().afresh[0].1,
        "its memory is unmapped: what it touches again is told too"
    );
    let layers = hibernated(&bench, "m-boots").await;
    let before = afresh();
    comes_slowly(&bench, &layers);
    wanted(&bench, "m-boots", Phase::Running).await;
    want(&bench.local, phase_of("m-boots", Phase::Running)).await;
    for layer in &layers {
        came(&bench, layer).await;
    }
    soon("all of it is here", || nothing_on_the_way(&bench)).await;
    assert_eq!(afresh(), before, "its wake is not");
    bench.end().await;
}

/// Just before a machine is held still for a point it runs a command, as it
/// does first when it goes on from there. What that takes goes ahead of what
/// the machine uses at that moment, as its memory is unmapped for it, and
/// that ahead of all it touched until then: at every point anew.
#[tokio::test]
async fn what_a_machine_takes_to_run_a_command_is_saved_ahead_of_what_it_touched_before() {
    let bench = Bench::new().await;
    booted(&bench, "m-runs").await;
    let touches = |until_now: &[u32], meanwhile: &[u32], next: &[u32]| {
        let mut module = bench.memory.0.lock().unwrap();
        module.trail = until_now.to_vec();
        module.touches_next = VecDeque::from([meanwhile.to_vec(), next.to_vec()]);
    };
    touches(&[40, 0, 7], &[12, 40], &[3, 40]);
    want(
        &bench.local,
        Want::Capture {
            machine: "m-runs".into(),
            point: "p".into(),
        },
    )
    .await;
    want(&bench.local, until(Awaited::Ready { point: "p".into() })).await;
    assert_eq!(bench.processes.commands("m-runs"), vec![["true"]; 8]);
    // It ran on from there, and touched another page.
    touches(&[3, 40, 5], &[], &[9]);
    hibernated(&bench, "m-runs").await;
    let saved = bench.here.lock().unwrap().touched.clone();
    let saved: Vec<Vec<u32>> = saved.into_iter().map(|(pages, _)| pages).collect();
    assert_eq!(
        saved,
        [
            vec![3, 40, 12, 40, 40, 0, 7],
            vec![9, 3, 40, 5, 12, 40, 40, 0, 7]
        ]
    );
    let afresh = bench.memory.0.lock().unwrap().afresh.clone();
    let unmapped: Vec<bool> = afresh.iter().map(|(_, unmapped)| *unmapped).collect();
    let point = [true, false];
    assert_eq!(unmapped, [&[true][..], &point, &point].concat());
    bench.end().await;
}

/// A machine that is busy uses so much while its memory is unmapped that it
/// would leave no place for what it touched before, nor for what a command
/// takes: no more than half of what goes ahead is of that.
#[tokio::test]
async fn what_a_busy_machine_uses_leaves_room_for_the_rest_of_what_goes_ahead() {
    let bench = Bench::new().await;
    booted(&bench, "m-busy").await;
    let most = goes_ahead_most(128 << 20) as u32;
    {
        let mut module = bench.memory.0.lock().unwrap();
        module.trail = (0..most).collect();
        module.touches_next = VecDeque::from([(100_000..100_000 + most).collect(), vec![7, 9]]);
    }
    hibernated(&bench, "m-busy").await;
    let saved = bench.here.lock().unwrap().touched[0].0.clone();
    assert_eq!(saved.len(), most as usize);
    assert_eq!(saved[..2], [7, 9]);
    let half = most as usize / 2;
    assert!(saved[2..].iter().take(half).all(|page| *page >= 100_000));
    assert_eq!(saved[2 + half..][..3], [0, 1, 2]);
    bench.end().await;
}

/// As many pages go ahead as the host module notes of a region of the size.
#[test]
fn a_thirty_second_of_a_machines_memory_goes_ahead() {
    let pages = |gib: u64| goes_ahead_most(gib << 30);
    let mib = |mib: usize| (mib << 20) / 4096;
    assert_eq!(
        [1, 2, 4, 8, 64].map(pages),
        [64, 64, 128, 256, 256].map(mib)
    );
}

/// A machine whose memory is still on its way runs no command before it is
/// held still: it would wait for that with it.
#[tokio::test]
async fn a_machine_whose_memory_still_comes_is_held_still_as_it_is() {
    let bench = Bench::new().await;
    booted(&bench, "m-early").await;
    let layers = hibernated(&bench, "m-early").await;
    // By its vmm, which is another one from its wake on.
    let ran = || bench.processes.commands("m-early").len();
    comes_slowly(&bench, &layers);
    wanted(&bench, "m-early", Phase::Running).await;
    want(&bench.local, phase_of("m-early", Phase::Running)).await;
    let point = |name: &str| {
        let capture = Want::Capture {
            machine: "m-early".into(),
            point: name.into(),
        };
        (capture, until(Awaited::Ready { point: name.into() }))
    };
    let (capture, ready) = point("p");
    want(&bench.local, capture).await;
    want(&bench.local, ready).await;
    assert_eq!(ran(), 0, "none while it comes");
    for layer in &layers {
        came(&bench, layer).await;
    }
    let (capture, ready) = point("q");
    want(&bench.local, capture).await;
    want(&bench.local, ready).await;
    assert_eq!(ran(), 8, "and it does once that is here");
    bench.end().await;
}

/// What is ordered again is ordered as at a start: one order for each region,
/// whose newest layer is the last, whatever the machines are called.
#[tokio::test]
async fn what_comes_again_is_ordered_for_each_machine_its_newest_layer_last() {
    let bench = Bench::new().await;
    let mut each = Vec::new();
    for (machine, address) in [("m-one", "10.64.0.3"), ("m-two", "10.64.0.4")] {
        bench.create(machine, address).await;
        want(&bench.local, phase_of(machine, Phase::Running)).await;
        hibernated(&bench, machine).await;
        wanted(&bench, machine, Phase::Running).await;
        want(&bench.local, phase_of(machine, Phase::Running)).await;
        let layers = hibernated(&bench, machine).await;
        assert_eq!(layers.len(), 2);
        wanted(&bench, machine, Phase::Running).await;
        want(&bench.local, phase_of(machine, Phase::Running)).await;
        each.push(layers);
    }
    let all: BTreeSet<_> = each.concat().into_iter().collect();
    assert_eq!(bench.shared.by_region(all), each);
    bench.end().await;
}

/// A machine that cannot run a command is held still all the same, and what
/// it touched until then goes ahead.
#[tokio::test]
async fn a_machine_whose_init_does_not_answer_is_held_still_as_it_is() {
    let bench = Bench::new().await;
    booted(&bench, "m-silent").await;
    bench.memory.0.lock().unwrap().trail = vec![40, 0, 7];
    bench
        .processes
        .silent
        .store(true, std::sync::atomic::Ordering::Release);
    hibernated(&bench, "m-silent").await;
    assert_eq!(
        bench.here.lock().unwrap().touched,
        [(vec![40, 0, 7], Vec::new())]
    );
    bench.end().await;
}

/// The cluster lists here only what is: a machine captured while its memory
/// comes has layers that are not. Their bring fails then, and is ordered again.
#[tokio::test]
async fn a_layer_still_on_its_way_is_not_said_to_be_here_by_a_capture() {
    let bench = Bench::new().await;
    let layers = to_wake(&bench, "m-captured").await;
    wanted(&bench, "m-captured", Phase::Running).await;
    want(&bench.local, phase_of("m-captured", Phase::Running)).await;
    wanted(&bench, "m-captured", Phase::Paused).await;
    want(&bench.local, phase_of("m-captured", Phase::Paused)).await;
    wanted(&bench, "m-captured", Phase::Running).await;
    want(&bench.local, phase_of("m-captured", Phase::Running)).await;
    let on_the_way: BTreeSet<_> = layers.iter().cloned().collect();
    assert_eq!(bench.shared.on_the_way(), on_the_way);
    assert!(!layers.iter().any(|layer| listed_here(&bench, layer)));
    // Whoever says otherwise is not believed while the host module lacks some.
    let node = bench.local.node().clone();
    let here = |layer: &MemoryLayerName| Change::Here {
        layer: layer.clone(),
        on: node.clone(),
    };
    bench.shared.parts.cluster.register(here(&layers[0]));
    failed(&bench, &layers[0], "the pool does not answer").await;
    soon("it is ordered again", || brings_of(&bench, &layers[0]) == 2).await;
    for layer in &layers {
        came(&bench, layer).await;
    }
    soon("all of it is here", || nothing_on_the_way(&bench)).await;
    bench.end().await;
}

/// A worker told to start machines on the whole of their memory asks for it
/// so, and does not start one before.
#[tokio::test]
async fn a_worker_that_starts_machines_whole_waits_for_all_of_their_memory() {
    let bench = Bench::set_up(
        Silences::default(),
        |_, _, _| {},
        |worker| worker.with_start_way(virtax_cluster::configuration::StartWay::Whole),
    )
    .await;
    let layers = to_wake(&bench, "m-whole").await;
    bench.here.lock().unwrap().bringing_slowly = true;
    wanted(&bench, "m-whole", Phase::Running).await;
    soon("the bring is ordered", || {
        bench.here.lock().unwrap().bring_orders == 1
    })
    .await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_ne!(bench.phase("m-whole"), Phase::Running, "none of it is here");
    bench.memory.0.lock().unwrap().coming.clear();
    bench.here.lock().unwrap().bringing_slowly = false;
    want(&bench.local, phase_of("m-whole", Phase::Running)).await;
    assert!(layers.iter().all(|layer| listed_here(&bench, layer)));
    assert!(nothing_on_the_way(&bench));
    bench.end().await;
}

/// The disks of a machine do not open, once it is made over the memory asked
/// for beside them: what was made of it is given up, and its next start runs,
/// over the memory that went on coming meanwhile.
#[tokio::test]
async fn a_start_whose_disks_do_not_open_gives_up_what_it_made_beside_them() {
    let bench = Bench::new().await;
    let layers = to_wake(&bench, "m-shut").await;
    let volume = String::from("m-shut.root");
    let warming_slowly = BTreeSet::from([volume.clone()]);
    bench.here.lock().unwrap().warming_slowly = warming_slowly;
    let removed = || bench.memory.0.lock().unwrap().removed;
    let taps_made = || {
        let made = &bench.processes.taps_made;
        made.load(std::sync::atomic::Ordering::Relaxed)
    };
    let (before, taps_before) = (removed(), taps_made());
    wanted(&bench, "m-shut", Phase::Running).await;
    soon("the machine is made over its memory", || {
        bench.regions() == 1
    })
    .await;
    assert_ne!(
        bench.phase("m-shut"),
        Phase::Running,
        "its disk is not open"
    );
    say(
        &bench,
        wire::told::Told::Failed(wire::TellFailed {
            order: Some(wire::Ordered {
                order: Some(wire::ordered::Order::Warm(wire::OrderWarm {
                    volume: volume.clone(),
                    ..Default::default()
                })),
                trace: None,
            }),
            why: String::from("the pool does not answer"),
            ..Default::default()
        }),
    )
    .await;
    soon("what was made of it is given up", || {
        removed() == before + 1
    })
    .await;
    bench.here.lock().unwrap().warming_slowly.clear();
    want(&bench.local, phase_of("m-shut", Phase::Running)).await;
    assert_eq!(bench.regions(), 1, "it is made once more");
    assert_eq!(
        taps_made() - taps_before,
        2,
        "its tap went with the first start, and is made again for the next"
    );
    assert!(layers.iter().all(|layer| brings_of(&bench, layer) == 1));
    assert_eq!(bench.shared.on_the_way(), layers.iter().cloned().collect());
    bench.end().await;
}

/// The disk of a machine opens only after the machine is made over the memory
/// asked for beside it. It is noted as served before the machine runs, all the
/// same: a machine could write to it from then on, and a store that lost those
/// writes must not serve it.
#[tokio::test]
async fn a_disk_opened_after_the_memory_is_noted_as_served_before_the_machine_runs() {
    let bench = Bench::new().await;
    to_wake(&bench, "m-served").await;
    let volume = String::from("m-served.root");
    let warming_slowly = BTreeSet::from([volume.clone()]);
    bench.here.lock().unwrap().warming_slowly = warming_slowly;
    wanted(&bench, "m-served", Phase::Running).await;
    soon("the machine is made over its memory", || {
        bench.regions() == 1
    })
    .await;
    let served = || {
        let held = lock(&bench.shared.held);
        let machine = held.0.get(&MachineId::from("m-served"));
        machine.is_some_and(|machine| machine.served.has(&volume.as_str().into()))
    };
    assert!(!served(), "it is not open yet");
    bench.here.lock().unwrap().warming_slowly.clear();
    let live = bench.local.state().volumes[&VolumeName::from(volume.as_str())]
        .live
        .clone()
        .expect("it has a live layer");
    say(
        &bench,
        wire::told::Told::Warm(wire::TellWarm {
            volume: volume.clone(),
            live: live.0,
            held: false,
        }),
    )
    .await;
    want(&bench.local, phase_of("m-served", Phase::Running)).await;
    assert!(served(), "the machine runs, and may have written to it");
    bench.end().await;
}

/// What was said of a layer that is forgotten since is not taken for word of
/// the one that is to come in its place: that is ordered.
#[tokio::test]
async fn a_layer_said_coming_before_it_was_forgotten_is_ordered_again() {
    let bench = Bench::new().await;
    let layers = to_wake(&bench, "m-stale").await;
    for layer in &layers {
        let layer = layer.0.clone();
        say(&bench, wire::told::Told::Coming(wire::TellComing { layer })).await;
    }
    soon("it is said", || {
        let heard = &bench.shared.parts.link.heard;
        heard.read(|heard| layers.iter().all(|layer| heard.coming.contains(layer)))
    })
    .await;
    wanted(&bench, "m-stale", Phase::Running).await;
    want(&bench.local, phase_of("m-stale", Phase::Running)).await;
    assert!(layers.iter().all(|layer| brings_of(&bench, layer) == 1));
    bench.end().await;
}

/// A machine is not moved while its memory comes: the layers it lacks pages of
/// are named by nothing once it is on another worker.
#[tokio::test]
async fn a_machine_whose_memory_still_comes_is_moved_only_once_it_is_here() {
    let bench = Bench::new().await;
    let layers = to_wake(&bench, "m-moves").await;
    wanted(&bench, "m-moves", Phase::Running).await;
    want(&bench.local, phase_of("m-moves", Phase::Running)).await;
    let id = MachineId::from("m-moves");
    let to = NodeName::from("worker-1");
    bench
        .local
        .change(|state| {
            let machine = state.machines.get_mut(&id).expect("it runs here");
            machine.moving = Some(to.clone());
        })
        .unwrap();
    let why = || waiting::reason(&id, waiting::Source::PointFirst).unwrap_or_default();
    soon("its move waits for its memory", || {
        why().contains("all of its memory")
    })
    .await;
    assert_eq!(bench.phase("m-moves"), Phase::Running);
    assert!(bench.shared.still_comes(&id));
    // Said anew at each pass, it would change what the cluster has of the
    // machine each time, and that has the next pass begin at once.
    let told = waiting::told(&id);
    for other in ["m-other.1", "m-other.2", "m-other.3"] {
        let layer = crate::state::MemoryLayer {
            size: 64 * MIB,
            segments: Vec::new(),
            whole: true,
            here: BTreeSet::new(),
        };
        let listed = |state: &mut State| state.memory.insert(other.into(), layer);
        bench.local.change(listed).unwrap();
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert_eq!(waiting::told(&id), told, "it is said once");
    for layer in &layers {
        came(&bench, layer).await;
    }
    soon("nothing of it is still to come", || {
        !bench.shared.still_comes(&id)
    })
    .await;
    soon("its move goes on", || !why().contains("all of its memory")).await;
    bench.end().await;
}

/// The failure of a bring is told to one of those that wait for the layer.
/// Another of them does not wait on for what nothing brings any more: it has
/// the layer ordered again itself.
#[tokio::test]
async fn a_start_orders_a_layer_again_whose_failure_another_one_heard() {
    let bench = Bench::new().await;
    let layers = to_wake(&bench, "m-unheard").await;
    bench.here.lock().unwrap().bring_unanswered = true;
    wanted(&bench, "m-unheard", Phase::Running).await;
    soon("the bring is ordered", || {
        bench.here.lock().unwrap().bring_orders == 1
    })
    .await;
    let heard = &bench.shared.parts.link.heard;
    let fails = wire::TellFailed {
        order: Some(wire::Ordered {
            order: Some(wire::ordered::Order::Bring(wire::OrderBring {
                layers: layers.iter().map(|layer| layer.0.clone()).collect(),
                ahead: true,
            })),
            trace: None,
        }),
        why: String::from("the pool does not answer"),
        ..Default::default()
    };
    crate::link::heard_for_test(&*bench.local, heard, wire::told::Told::Failed(fails)).await;
    assert!(
        heard.failure(&|order| order.brings(&layers)).is_some(),
        "taken here, before the start looks"
    );
    bench.here.lock().unwrap().bring_unanswered = false;
    soon("the layers are ordered again", || {
        layers.iter().all(|layer| brings_of(&bench, layer) == 2)
    })
    .await;
    want(&bench.local, phase_of("m-unheard", Phase::Running)).await;
    bench.end().await;
}

/// A worker that ended after it made a machine's regions, and before the
/// machine ran, left them where the next ones go: they are given up first.
#[tokio::test]
async fn regions_left_by_a_start_that_was_cut_short_are_given_up_before_the_next() {
    let bench = Bench::new().await;
    let layers = to_wake(&bench, "m-cut-short").await;
    let left = HeldRegion {
        name: "region-cut-short".into(),
        at: 0,
        size: 64 * MIB,
        under: layers.clone(),
        own: "m-cut-short.own".into(),
        unsure: false,
    };
    {
        let mut module = bench.memory.0.lock().unwrap();
        module.layers.extend(layers.iter().cloned());
        let made = (left.under.clone(), left.own.clone());
        module.regions.insert(left.name.clone(), made);
    }
    let machine = HeldMachine {
        regions: vec![left.clone()],
        ..HeldMachine::default()
    };
    lock(&bench.shared.held)
        .0
        .insert(MachineId::from("m-cut-short"), machine);
    wanted(&bench, "m-cut-short", Phase::Running).await;
    want(&bench.local, phase_of("m-cut-short", Phase::Running)).await;
    assert_eq!(bench.regions(), 1, "it has one, made for this start");
    let held = lock(&bench.shared.held).0[&MachineId::from("m-cut-short")].clone();
    assert!(
        matches!(&held.regions[..], [region] if region.name != left.name),
        "{:?}",
        held.regions
    );
    bench.end().await;
}

/// The vmm kept for a machine on its way here has the machine's taps open.
/// They go when the memory it starts over cannot be had, and the vmm with
/// them: it could not run the machine at the next try.
#[tokio::test]
async fn a_start_whose_memory_cannot_be_had_ends_the_vmm_kept_for_it() {
    let bench = Bench::new().await;
    let layers = to_wake(&bench, "m-kept").await;
    let socket = bench._directory.path().join("vmm").join("kept.sock");
    std::fs::create_dir_all(socket.parent().unwrap()).unwrap();
    bench.processes.spawn(&socket).unwrap();
    lock(&bench.shared.expecting).insert(
        MachineId::from("m-kept"),
        Expected {
            from: "worker-1".into(),
            attempt: String::new(),
            built: None,
            nets: Vec::new(),
            tap_indexes: BTreeMap::new(),
            vmm: Some(socket.clone()),
            layers: BTreeSet::new(),
            carried: None,
            shows: false,
        },
    );
    let runs = || {
        bench
            .processes
            .running
            .lock()
            .unwrap()
            .contains_key(&socket)
    };
    assert!(runs());
    // Nothing knows the layer any more, here or in the cluster.
    bench
        .local
        .change(|state| {
            state.memory.remove(&layers[0]).expect("it was saved");
        })
        .unwrap();
    wanted(&bench, "m-kept", Phase::Running).await;
    soon("the vmm kept for it is ended", || !runs()).await;
    assert_ne!(bench.phase("m-kept"), Phase::Running);
    bench.end().await;
}

/// A paused machine moved here through a point, and the worker ended right
/// after it started it: the cluster knows nothing of its regions. They are
/// named before the machine is said to be here, as the cluster lets go of the
/// point then, and nothing else names the layers that are still to come.
#[tokio::test]
async fn the_memory_of_a_paused_machine_is_named_before_it_is_said_to_be_here() {
    let bench = Bench::new().await;
    let id = MachineId::from("m-unnamed");
    to_wake(&bench, "m-unnamed").await;
    for phase in [Phase::Running, Phase::Paused] {
        wanted(&bench, "m-unnamed", phase).await;
        want(&bench.local, phase_of("m-unnamed", phase)).await;
    }
    let before = bench.local.registered().len();
    bench
        .local
        .change(|state| {
            let machine = state.machines.get_mut(&id).expect("it is here");
            machine.phase = Phase::Hibernated;
            machine.regions.clear();
        })
        .unwrap();
    want(&bench.local, phase_of("m-unnamed", Phase::Paused)).await;
    let since = bench.local.registered().split_off(before);
    let named = since.iter().position(|change| {
        matches!(change, Change::Regions { machine, regions } if *machine == id && !regions.is_empty())
    });
    let said = since.iter().position(
        |change| matches!(change, Change::Transition { machine, to: Phase::Paused, .. } if *machine == id),
    );
    assert!(named.is_some() && named < said, "{since:?}");
    bench.end().await;
}

/// The bring of a running machine's memory fails: the machine is left
/// running and says why part of it waits, and the bring is ordered again
/// until the memory comes, which ends the reason.
#[tokio::test]
async fn a_bring_that_fails_under_a_running_machine_is_ordered_again_until_it_comes() {
    let bench = Bench::new().await;
    let layers = to_wake(&bench, "m-failing").await;
    let layer = &layers[0];
    wanted(&bench, "m-failing", Phase::Running).await;
    want(&bench.local, phase_of("m-failing", Phase::Running)).await;
    // It is not said to come again until the pool answers.
    bench.here.lock().unwrap().bring_unanswered = true;
    for time in 1..=3 {
        failed(&bench, layer, "the pool does not answer").await;
        soon("the layer is ordered again", || {
            bench.here.lock().unwrap().bring_orders == 1 + time
        })
        .await;
        let why = says_why("m-failing").expect("the machine says that its memory does not come");
        assert!(why.contains("the pool does not answer"), "{why}");
    }
    assert_eq!(bench.phase("m-failing"), Phase::Running);
    say(
        &bench,
        wire::told::Told::Coming(wire::TellComing {
            layer: layer.0.clone(),
        }),
    )
    .await;
    soon("memory that comes again is no trouble", || {
        says_why("m-failing").is_none()
    })
    .await;
    assert!(!nothing_on_the_way(&bench));
    for layer in &layers {
        came(&bench, layer).await;
    }
    soon("the machine's memory is seen in", || {
        nothing_on_the_way(&bench)
    })
    .await;
    bench.end().await;
}

/// A storage server that starts again while it brings a machine's layers is
/// given again those that had not come, whether the machine runs already or
/// not: one of them being here is no answer for the others.
#[tokio::test]
async fn a_storage_server_started_again_brings_the_layers_that_had_not_come() {
    let bench = Bench::with_silences(Silences {
        any: Duration::from_secs(60),
        saving: Duration::from_secs(300),
    })
    .await;
    bench.create("m-cut", "10.64.0.3").await;
    want(&bench.local, phase_of("m-cut", Phase::Running)).await;
    hibernated(&bench, "m-cut").await;
    wanted(&bench, "m-cut", Phase::Running).await;
    want(&bench.local, phase_of("m-cut", Phase::Running)).await;
    // Hibernated twice, so its memory is in two layers.
    let layers = hibernated(&bench, "m-cut").await;
    assert_eq!(layers.len(), 2, "{layers:?}");
    comes_slowly(&bench, &layers);
    bench.here.lock().unwrap().brings.clear();
    wanted(&bench, "m-cut", Phase::Running).await;
    want(&bench.local, phase_of("m-cut", Phase::Running)).await;
    came(&bench, &layers[0]).await;
    soon("the first layer is here", || {
        listed_here(&bench, &layers[0])
    })
    .await;
    restart_storage(&bench.here);
    soon("the other layer is ordered again", || {
        brings_of(&bench, &layers[1]) == 2
    })
    .await;
    assert_eq!(brings_of(&bench, &layers[0]), 1, "the one here is not");
    came(&bench, &layers[1]).await;
    soon("the machine's memory is seen in", || {
        nothing_on_the_way(&bench)
    })
    .await;
    bench.end().await;
}

/// As above, with a worker that waits for all of the memory before it starts
/// the machine: it starts once the rest has come from the storage server
/// started again.
#[tokio::test]
async fn a_start_on_the_whole_of_its_memory_outlives_a_storage_server_started_again() {
    let bench = Bench::set_up(
        Silences {
            any: Duration::from_secs(60),
            saving: Duration::from_secs(300),
        },
        |_, _, _| {},
        |worker| worker.with_start_way(virtax_cluster::configuration::StartWay::Whole),
    )
    .await;
    bench.create("m-cut-whole", "10.64.0.3").await;
    want(&bench.local, phase_of("m-cut-whole", Phase::Running)).await;
    hibernated(&bench, "m-cut-whole").await;
    wanted(&bench, "m-cut-whole", Phase::Running).await;
    want(&bench.local, phase_of("m-cut-whole", Phase::Running)).await;
    let layers = hibernated(&bench, "m-cut-whole").await;
    assert_eq!(layers.len(), 2, "{layers:?}");
    {
        let mut here = bench.here.lock().unwrap();
        here.bring_unanswered = true;
        here.bring_orders = 0;
    }
    wanted(&bench, "m-cut-whole", Phase::Running).await;
    soon("the bring is ordered", || {
        bench.here.lock().unwrap().bring_orders == 1
    })
    .await;
    came(&bench, &layers[0]).await;
    soon("the first layer is here", || {
        listed_here(&bench, &layers[0])
    })
    .await;
    bench.here.lock().unwrap().bring_unanswered = false;
    restart_storage(&bench.here);
    want(&bench.local, phase_of("m-cut-whole", Phase::Running)).await;
    bench.end().await;
}

/// A machine stopped while its memory comes gives the memory up, and wakes
/// again from the pool: what was heard of the bring before stands for
/// nothing.
#[tokio::test]
async fn a_machine_hibernated_while_its_memory_comes_wakes_again_from_the_pool() {
    let bench = Bench::new().await;
    let before = to_wake(&bench, "m-again").await;
    wanted(&bench, "m-again", Phase::Running).await;
    want(&bench.local, phase_of("m-again", Phase::Running)).await;
    let layers = hibernated(&bench, "m-again").await;
    assert_eq!(
        layers.len(),
        before.len() + 1,
        "what it wrote since is a layer more"
    );
    assert!(layers.starts_with(&before), "over those still on their way");
    soon("nothing is on its way to a hibernated machine", || {
        nothing_on_the_way(&bench)
    })
    .await;
    let heard = &bench.shared.parts.link.heard;
    assert!(
        heard.unanswered(&|order| order.brings(&layers)).is_empty(),
        "no bring of a layer forgotten here is waited for"
    );
    assert!(heard.read(|heard| heard.coming.is_empty()));
    comes_slowly(&bench, &layers);
    wanted(&bench, "m-again", Phase::Running).await;
    want(&bench.local, phase_of("m-again", Phase::Running)).await;
    assert_eq!(
        bench.shared.on_the_way(),
        layers.iter().cloned().collect(),
        "all of its layers come anew"
    );
    assert!(before.iter().all(|layer| brings_of(&bench, layer) == 2));
    bench.end().await;
}

/// Machines carried on from one point lie on the same layers: each starts at
/// once, and the layers are brought once for all of them.
#[tokio::test]
async fn machines_made_from_one_point_start_over_one_bring_of_its_memory() {
    let bench = Bench::new().await;
    to_wake(&bench, "m-first").await;
    let point = bench.local.state().machines[&MachineId::from("m-first")]
        .from
        .clone()
        .expect("a hibernated machine starts from its point");
    for (n, machine) in ["m-fork-1", "m-fork-2", "m-fork-3"].into_iter().enumerate() {
        want(
            &bench.local,
            Want::CarryOn {
                point: point.clone(),
                machine: machine.into(),
            },
        )
        .await;
        want(&bench.local, phase_of(machine, Phase::Running)).await;
        assert_eq!(bench.regions(), n + 1);
    }
    assert_eq!(
        bench.here.lock().unwrap().bring_orders,
        1,
        "one bring serves them all"
    );
    bench.end().await;
}

/// A layer still on its way is in no merge: its region is made short once
/// all of it is here.
#[test]
fn layers_on_their_way_are_not_merged() {
    let id = MachineId::from("m-short");
    let under: Vec<MemoryLayerName> = (0..5)
        .map(|n| format!("m-short.{n}").as_str().into())
        .collect();
    let mut state = State::new(64 * MIB, Vec::new());
    for layer in &under {
        state.memory.insert(
            layer.clone(),
            crate::state::MemoryLayer {
                size: 64 * MIB,
                segments: Vec::new(),
                whole: true,
                here: BTreeSet::from([NodeName::from("worker-0")]),
            },
        );
    }
    let merges = |on_the_way: &[usize]| {
        let on_the_way = on_the_way.iter().map(|n| under[*n].clone()).collect();
        super::super::mergeable(&state, &id, &under, &on_the_way)
    };
    assert_eq!(merges(&[]), under, "all of them, once they are here");
    assert_eq!(merges(&[0]), under[1..], "those over it");
    assert_eq!(merges(&[2]), under[..2], "those under it");
    assert_eq!(merges(&[1, 3]), Vec::new(), "none lies on another");
}

/// A worker started again while a machine's memory comes takes up what was
/// still on its way, as the host module says, and orders it brought: its
/// storage server may have started again too, and bring nothing any more.
#[tokio::test]
async fn a_worker_started_again_sees_in_what_was_still_on_its_way() {
    let directory = tempfile::tempdir().unwrap();
    let (local, memory, shared) = super::giving_up::alone(&directory);
    let whole = super::giving_up::listed_here(&local, &memory, "m.whole");
    let coming = super::giving_up::listed_here(&local, &memory, "m.coming");
    let lists_here = |here: bool| {
        local
            .change(|state| {
                let layer = state.memory.get_mut(&coming).expect("listed above");
                layer.here = match here {
                    true => BTreeSet::from([NodeName::from("worker-0")]),
                    false => BTreeSet::new(),
                };
            })
            .unwrap();
    };
    lists_here(false);
    memory.0.lock().unwrap().coming.insert(coming.clone());
    lock(&shared.held).0.insert(
        MachineId::from("m-restarted"),
        HeldMachine {
            regions: vec![HeldRegion {
                name: "region-restarted".into(),
                at: 0,
                size: 4096,
                under: vec![whole, coming.clone()],
                own: "m.own".into(),
                unsure: false,
            }],
            ..HeldMachine::default()
        },
    );
    shared.take_up_on_the_way();
    assert_eq!(shared.on_the_way(), BTreeSet::from([coming.clone()]));
    let ordered = || {
        let of = |order: &Order| order.brings(std::slice::from_ref(&coming));
        shared.parts.link.heard.unanswered(&of).len()
    };
    assert_eq!(ordered(), 0);
    // A storage server that ran on says again what it still brings. Ordered
    // anew, the layer would be told coming only once that bring has ended, and
    // no other machine start over it until then.
    let heard = &shared.parts.link.heard;
    let says = wire::told::Told::Coming(wire::TellComing {
        layer: coming.0.clone(),
    });
    crate::link::heard_for_test(&*local, heard, says).await;
    assert!(shared.look_at_what_comes().is_some());
    assert_eq!(ordered(), 0, "the storage server is bringing it");
    assert!(heard.read(|heard| heard.coming.contains(&coming)));
    // One that started again says nothing of it.
    heard.comes_anew(&coming);
    assert!(
        shared.look_at_what_comes().is_some(),
        "it is looked at again"
    );
    assert_eq!(ordered(), 1, "ordered brought by this run of the worker");
    assert!(shared.look_at_what_comes().is_some());
    assert_eq!(ordered(), 1, "and once only while it is on its way");
    memory.0.lock().unwrap().coming.clear();
    lists_here(true);
    assert_eq!(shared.look_at_what_comes(), None, "all of it is here");
}
