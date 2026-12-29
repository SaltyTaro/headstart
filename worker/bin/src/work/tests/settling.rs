//! When a machine that loaded more than is noted of it has settled, and what
//! is noted of it from then on.

use super::on_the_way::{booted, hibernated, soon, wanted};
use super::*;
use crate::work::settling::{Loads, Looks, runs_on};

const LOOKS: Duration = Duration::from_millis(20);

/// As many pages as one that has settled may touch from one look to the next:
/// a 256th of what is noted of it.
const FEW: usize = 64;

/// A bench whose worker looks so often at the machines that boot.
async fn looking_every(looks: Duration) -> Bench {
    let set = |worker: Worker<_, _>| worker.with_looks(looks);
    Bench::set_up(Silences::default(), |_, _, _| {}, set).await
}

/// As many pages of a machine of the bench as are noted.
fn most() -> usize {
    goes_ahead_most(64 * MIB)
}

fn pages(from: usize, many: usize) -> Vec<u32> {
    (from as u32..(from + many) as u32).collect()
}

/// Whether all was unmapped, each time that the notes of a machine began.
fn unmapped(bench: &Bench) -> Vec<bool> {
    let module = bench.memory.0.lock().unwrap();
    module
        .afresh
        .iter()
        .map(|(_, unmapped)| *unmapped)
        .collect()
}

/// The machine touched `until_now`, and touches each of `next` from another
/// time on that its notes begin.
fn touches<const N: usize>(bench: &Bench, until_now: Vec<u32>, next: [Vec<u32>; N]) {
    let mut module = bench.memory.0.lock().unwrap();
    module.trail = until_now;
    module.touches_next = VecDeque::from(next);
}

/// How many machines are looked at.
fn looked_at(bench: &Bench) -> usize {
    lock(&bench.shared.settling).len()
}

/// What went ahead as a machine was saved first.
fn went_ahead(bench: &Bench) -> Vec<u32> {
    bench.here.lock().unwrap().touched[0].0.to_vec()
}

/// A machine loads more than the host module notes of it. Once it touches
/// hardly anything that it never had, for a few looks in a row, its memory is
/// unmapped, and what it touches from then on goes ahead of all that it loaded.
#[tokio::test]
async fn what_a_machine_works_with_once_it_has_loaded_goes_ahead() {
    let bench = looking_every(LOOKS).await;
    booted(&bench, "m-loads").await;
    let next = [
        pages(most(), most()),
        pages(2 * most(), FEW),
        pages(3 * most(), FEW),
        Vec::new(),
        vec![70, 7],
        // As it is held still: at that moment, and for a command.
        Vec::new(),
        vec![9],
    ];
    touches(&bench, pages(0, most()), next);
    let loads = [true, false, false, false, false, true];
    soon("it has settled", || unmapped(&bench) == loads).await;
    // Its notes have all that it touched since.
    tokio::time::sleep(LOOKS * 20).await;
    assert_eq!(unmapped(&bench), loads);
    hibernated(&bench, "m-loads").await;
    let saved = went_ahead(&bench);
    assert_eq!(saved.len(), most());
    assert_eq!(saved[..3], [9, 70, 7]);
    assert_eq!(saved[3..], pages(0, most() - 3));
    bench.end().await;
}

/// One that loads eight times as slowly as it takes to be left alone is not
/// unmapped before it is done, however often it has to wait for a moment.
#[tokio::test]
async fn a_machine_that_loads_slowly_has_not_settled() {
    // Eight looks' time may pass from one to the next where much else runs.
    let bench = looking_every(LOOKS * 5).await;
    booted(&bench, "m-slow").await;
    let some = || pages(0, 8 * FEW);
    let none = Vec::new;
    let next = [
        some(),
        some(),
        some(),
        none(),
        some(),
        none(),
        none(),
        some(),
        none(),
        none(),
        none(),
        vec![7],
    ];
    touches(&bench, pages(0, most()), next);
    soon("it has settled", || {
        unmapped(&bench).last() == Some(&true) && unmapped(&bench).len() > 1
    })
    .await;
    let loaded = unmapped(&bench).len() - 2;
    assert_eq!(loaded, 11, "{:?}", unmapped(&bench));
    bench.end().await;
}

/// A machine that keeps a processor busy, were it for half of its time only,
/// works with memory it has: it would have to fault on all of that again. It
/// is left alone until it is quiet.
#[tokio::test]
async fn a_machine_that_keeps_a_processor_busy_has_not_settled() {
    let bench = looking_every(LOOKS).await;
    booted(&bench, "m-busy").await;
    *bench.processes.busy_since.lock().unwrap() = Some(Instant::now());
    touches(&bench, pages(0, most()), []);
    soon("it is looked at", || unmapped(&bench).len() > 8).await;
    assert!(unmapped(&bench)[1..].iter().all(|unmapped| !unmapped));
    *bench.processes.busy_since.lock().unwrap() = None;
    soon("it has settled", || unmapped(&bench).last() == Some(&true)).await;
    bench.end().await;
}

/// What a machine works with may be more than is noted: it is not unmapped
/// again and again for that.
#[tokio::test]
async fn a_machine_that_settled_is_left_alone_the_longer_each_time() {
    let bench = looking_every(LOOKS).await;
    booted(&bench, "m-large").await;
    touches(&bench, pages(0, most()), []);
    bench.memory.0.lock().unwrap().touches_again = pages(0, most());
    let settled = || {
        let module = bench.memory.0.lock().unwrap();
        let each = module.afresh.iter().zip(&module.afresh_at);
        let each = each.filter(|((_, unmapped), _)| *unmapped);
        each.map(|(_, at)| *at).skip(1).collect::<Vec<_>>()
    };
    soon("it has settled three times", || settled().len() == 3).await;
    let at = settled();
    assert!(at[1] - at[0] >= LOOKS * 10, "after the first time");
    assert!(at[2] - at[1] >= LOOKS * 40, "after the second");
    bench.end().await;
}

/// What a machine touches as it goes on from a point is what it needs when it
/// starts from the next one, however much that is.
#[tokio::test]
async fn a_machine_that_was_held_still_for_a_point_is_looked_at_no_more() {
    let bench = looking_every(LOOKS).await;
    booted(&bench, "m-point").await;
    assert_eq!(looked_at(&bench), 1);
    captured(&bench, "m-point").await;
    let at_the_point = unmapped(&bench).len();
    touches(&bench, pages(0, most()), []);
    tokio::time::sleep(LOOKS * 20).await;
    assert_eq!(unmapped(&bench).len(), at_the_point);
    hibernated(&bench, "m-point").await;
    wanted(&bench, "m-point", Phase::Running).await;
    want(&bench.local, phase_of("m-point", Phase::Running)).await;
    assert_eq!(looked_at(&bench), 0, "nor is one that wakes");
    bench.end().await;
}

async fn captured(bench: &Bench, machine: &str) {
    let capture = Want::Capture {
        machine: machine.into(),
        point: "p".into(),
    };
    want(&bench.local, capture).await;
    want(&bench.local, until(Awaited::Ready { point: "p".into() })).await;
    assert_eq!(looked_at(bench), 0);
}

/// Nor is one that was paused by then, and has run no command ahead of that.
#[tokio::test]
async fn a_machine_captured_while_it_is_paused_is_looked_at_no_more() {
    let bench = looking_every(LOOKS).await;
    booted(&bench, "m-paused").await;
    wanted(&bench, "m-paused", Phase::Paused).await;
    want(&bench.local, phase_of("m-paused", Phase::Paused)).await;
    captured(&bench, "m-paused").await;
    touches(&bench, pages(0, most()), []);
    wanted(&bench, "m-paused", Phase::Running).await;
    want(&bench.local, phase_of("m-paused", Phase::Running)).await;
    tokio::time::sleep(LOOKS * 20).await;
    assert_eq!(unmapped(&bench), [true], "that of its boot");
    bench.end().await;
}

/// How little a machine did while it was paused does not make it a quiet one
/// as it goes on: it is as if it had been looked at then.
#[tokio::test]
async fn a_machine_is_as_busy_after_a_pause_as_it_was_before() {
    let bench = Bench::new().await;
    booted(&bench, "m").await;
    wanted(&bench, "m", Phase::Paused).await;
    want(&bench.local, phase_of("m", Phase::Paused)).await;
    let ago = |seconds| Instant::now().checked_sub(Duration::from_secs(seconds));
    *bench.processes.busy_since.lock().unwrap() = ago(25);
    let mut looks = Looks::new(false);
    looks.loads = Some(Loads {
        at: ago(60).unwrap(),
        worked: Duration::ZERO,
        quiet: 2,
    });
    let (id, socket) = (MachineId::from("m"), Path::new("vmm.sock"));
    let next = bench.shared.look(&id, socket, &mut looks).await.unwrap();
    assert!(next.is_some(), "it is looked at again");
    let loads = looks.loads.expect("it loads still");
    assert!(loads.at.elapsed() < Duration::from_secs(30));
    assert!(loads.worked >= Duration::from_secs(5));
    assert_eq!(loads.quiet, 0);
    assert_eq!(unmapped(&bench), [true], "that of its boot");
    bench.end().await;
}

/// A machine on its way to another worker, or there already while its still
/// copy is kept here, is that worker's.
#[tokio::test]
async fn a_machine_that_leaves_or_has_left_does_not_run_here() {
    let bench = Bench::new().await;
    booted(&bench, "m").await;
    let state = bench.local.state();
    let here = NodeName::from("worker-0");
    let machine = &state.machines[&MachineId::from("m")];
    assert!(runs_on(machine, &here));
    let there = || Some(NodeName::from("worker-1"));
    let leaves = Machine {
        moving: there(),
        ..machine.clone()
    };
    let left = Machine {
        on: there(),
        ..machine.clone()
    };
    assert!(!runs_on(&leaves, &here) && !runs_on(&left, &here));
    bench.end().await;
}

/// The worker starts again while a machine loads: what was noted of it first
/// went with it. It is looked at on, and what it works with goes ahead.
#[tokio::test]
async fn a_machine_that_loads_as_its_worker_starts_again_is_looked_at_on() {
    let bench = Bench::new().await;
    booted(&bench, "m-on").await;
    let next = [
        Vec::new(),
        Vec::new(),
        Vec::new(),
        vec![70, 7],
        // As it is held still: at that moment, and for a command.
        Vec::new(),
        vec![9],
    ];
    touches(&bench, vec![5], next);
    let more = (most() as u64 + 1) * crate::memory::PAGE;
    bench.memory.0.lock().unwrap().written = vec![more; 100];
    let bench = bench.started_again(|worker| worker.with_looks(LOOKS)).await;
    let loads = [true, false, false, false, true];
    soon("it has settled", || unmapped(&bench) == loads).await;
    hibernated(&bench, "m-on").await;
    assert_eq!(went_ahead(&bench), [9, 70, 7, 5]);
    bench.end().await;
}

/// One of which all that it touched is noted is left alone then, and one that
/// lies on a point's memory is not looked at.
#[tokio::test]
async fn a_worker_that_starts_again_unmaps_no_machine_without_need() {
    let bench = Bench::new().await;
    booted(&bench, "m").await;
    touches(&bench, vec![5], []);
    let bench = bench.started_again(|worker| worker.with_looks(LOOKS)).await;
    soon("it is found", || looked_at(&bench) == 1).await;
    tokio::time::sleep(LOOKS * 20).await;
    assert_eq!(unmapped(&bench), [true], "that of its boot");
    captured(&bench, "m").await;
    let at_the_point = unmapped(&bench).len();
    touches(&bench, pages(0, most()), []);
    let bench = bench.started_again(|worker| worker.with_looks(LOOKS)).await;
    tokio::time::sleep(LOOKS * 20).await;
    assert_eq!(unmapped(&bench).len(), at_the_point);
    assert_eq!(looked_at(&bench), 0);
    bench.end().await;
}

/// A call to the host module may fail once: the machine is looked at again.
#[tokio::test]
async fn a_look_that_fails_is_not_the_last_one() {
    let bench = looking_every(LOOKS / 5).await;
    booted(&bench, "m").await;
    bench.memory.0.lock().unwrap().trail_fails = 2;
    touches(&bench, pages(0, most()), []);
    soon("it has settled", || {
        unmapped(&bench).len() > 1 && unmapped(&bench).last() == Some(&true)
    })
    .await;
    bench.end().await;
}

/// Each machine is unmapped alone, as that takes a processor for a while; one
/// that has settled meanwhile is looked at again.
#[tokio::test]
async fn one_machine_at_a_time_is_unmapped_as_it_has_settled() {
    let bench = looking_every(LOOKS).await;
    booted(&bench, "m").await;
    let another = bench.shared.settles.lock().await;
    touches(&bench, pages(0, most()), []);
    soon("it is looked at", || unmapped(&bench).len() > 8).await;
    assert!(unmapped(&bench)[1..].iter().all(|unmapped| !unmapped));
    drop(another);
    soon("it has settled", || unmapped(&bench).last() == Some(&true)).await;
    bench.end().await;
}

/// Whoever wants a machine held still, or gives it up, goes on once nothing is
/// done to its memory for a look any more.
#[tokio::test]
async fn a_look_under_way_is_waited_for() {
    let bench = looking_every(LOOKS).await;
    booted(&bench, "m").await;
    bench.memory.0.lock().unwrap().unmapping_takes = Some(Duration::from_millis(300));
    touches(&bench, pages(0, most()), []);
    let unmapping = || bench.memory.0.lock().unwrap().unmapping;
    soon("it is unmapped", unmapping).await;
    bench.shared.look_no_more(&MachineId::from("m")).await;
    assert!(!unmapping());
    assert_eq!(unmapped(&bench).last(), Some(&true));
    bench.end().await;
}

/// The task that tells a machine what it is given may be cut short as the
/// machine has booted: its notes begin all the same, and whoever wants it held
/// still waits for that.
#[tokio::test]
async fn the_notes_of_a_machine_begin_also_when_nobody_waits_for_it() {
    let bench = Bench::new().await;
    booted(&bench, "m").await;
    bench.memory.0.lock().unwrap().unmapping_takes = Some(Duration::from_millis(100));
    let id = MachineId::from("m");
    drop(bench.shared.has_booted(&id, PathBuf::from("vmm.sock")));
    bench.shared.look_no_more(&id).await;
    assert_eq!(unmapped(&bench), [true, true]);
    assert_eq!(looked_at(&bench), 0);
    bench.end().await;
}
