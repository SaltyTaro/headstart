//! What ends the wait for a page that is still to come, other than the page,
//! and what is counted of a layer as its pages come.

use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use virtax_host_module::{PAGE, Storage};
use virtax_machine::Bytes;

use crate::away::{File, put_away};
use crate::coming::{number, received, runs, stamp};
use crate::common::{PAGES, base_page, forgotten, mapped, removed, stamped};
use crate::mapping::Address;

const MIB: u64 = 1 << 20;

/// A storage server's thread reads a machine's memory as the machine is
/// killed: the server puts memory of its own in that place, and the worker
/// takes the machine out of the module. The thread goes on, though the page
/// it waited for never comes, and nothing of the layer stays.
#[test]
#[ignore = "needs root and the host module loaded"]
fn a_wait_ends_once_the_machine_is_gone_and_the_layer_with_it() {
    let control = crate::common::open().unwrap();
    let storage = Storage::open().unwrap();
    let held = control.held().unwrap();
    let coming = received(&control, "gone", PAGES);
    let incoming = storage.incoming(&coming).unwrap().unwrap();
    incoming.expect(&runs(&[(0, PAGES)])).unwrap();
    incoming.write(0, &base_page(0)).unwrap();
    let name = format!("gone-{}", std::process::id());
    let (region, mapping) = mapped(&control, PAGES, std::slice::from_ref(&coming), &name);
    let address = mapping.address();
    std::thread::scope(|scope| {
        let waits = scope.spawn(|| {
            let seen = stamp(&address, 20);
            (seen, Instant::now())
        });
        assert_eq!(incoming.wanted(Duration::from_secs(10)).unwrap(), vec![20]);
        let replaced = mapping.let_go();
        let gone = Instant::now();
        assert_eq!(
            control.remove(&region.name).unwrap(),
            Ok(region.name.clone())
        );
        forgotten(&control, [&coming]);
        let refused = incoming.wanted(Duration::from_secs(10)).unwrap_err();
        assert_eq!(refused.raw_os_error(), Some(libc::ESTALE));
        let (seen, ended) = waits.join().unwrap();
        assert_eq!(seen, 0, "it reads what lies there now");
        let took = ended.duration_since(gone);
        println!("virtax-try: a wait for a page ended {took:?} after its machine was gone");
        assert!(took < Duration::from_millis(500), "{took:?}");
        drop(replaced);
    });
    drop(incoming);
    let now = control.held().unwrap();
    assert_eq!((now.in_memory, now.layers), (held.in_memory, held.layers));
}

/// The layer stays, as another machine is over it, and the page still does
/// not come: who waited for it looks again at what is mapped, and goes on.
#[test]
#[ignore = "needs root and the host module loaded"]
fn a_wait_ends_where_other_memory_was_put_in_its_place() {
    let control = crate::common::open().unwrap();
    let storage = Storage::open().unwrap();
    let coming = received(&control, "replaced", PAGES);
    let incoming = storage.incoming(&coming).unwrap().unwrap();
    incoming.expect(&runs(&[(0, PAGES)])).unwrap();
    let name = format!("replaced-{}", std::process::id());
    let (region, mapping) = mapped(&control, PAGES, std::slice::from_ref(&coming), &name);
    let address = mapping.address();
    std::thread::scope(|scope| {
        let waits = scope.spawn(|| stamp(&address, 20));
        assert_eq!(incoming.wanted(Duration::from_secs(10)).unwrap(), vec![20]);
        let replaced = mapping.let_go();
        let gone = Instant::now();
        assert_eq!(waits.join().unwrap(), 0);
        let took = gone.elapsed();
        println!("virtax-try: a wait for a page ended {took:?} after its place was taken");
        assert!(took < Duration::from_secs(2), "{took:?}");
        drop(replaced);
    });
    assert_eq!(
        control.remove(&region.name).unwrap(),
        Ok(region.name.clone())
    );
    drop(incoming);
    forgotten(&control, [&coming]);
}

/// Two layers are still to come that both will have the page. The upper one's
/// is laid as a machine looks for it: that is the page it sees, and it never
/// waits for the lower one's, which does not come.
#[test]
#[ignore = "needs root and the host module loaded"]
fn a_page_is_never_waited_for_below_the_layer_that_has_it() {
    const MANY: u64 = 48 << 10;
    let control = crate::common::open().unwrap();
    let storage = Storage::open().unwrap();
    let (lower, upper) = (
        received(&control, "lower", MANY),
        received(&control, "upper", MANY),
    );
    let never = storage.incoming(&lower).unwrap().unwrap();
    let incoming = storage.incoming(&upper).unwrap().unwrap();
    for one in [&never, &incoming] {
        one.expect(&runs(&[(0, MANY)])).unwrap();
    }
    let name = format!("upper-{}", std::process::id());
    let layers = [lower.clone(), upper.clone()];
    let (region, mapping) = mapped(&control, MANY, &layers, &name);
    let address = mapping.address();
    let (arrived, longest) = (AtomicU64::new(0), AtomicU64::new(0));
    let together = |step: u64| {
        arrived.fetch_add(1, Ordering::AcqRel);
        while arrived.load(Ordering::Acquire) < (step + 1) * 2 {
            std::hint::spin_loop();
        }
    };
    std::thread::scope(|scope| {
        scope.spawn(|| {
            for page in 0..MANY {
                together(page);
                let began = Instant::now();
                assert_eq!(number(&address, page), page);
                let took = u64::try_from(began.elapsed().as_nanos()).unwrap();
                longest.fetch_max(took, Ordering::Relaxed);
            }
        });
        for page in 0..MANY {
            let bytes = base_page(page);
            together(page);
            for _ in 0..page % 251 {
                std::hint::spin_loop();
            }
            incoming.write(page * PAGE, &bytes).unwrap();
        }
    });
    let longest = Duration::from_nanos(longest.into_inner());
    println!("virtax-try: {MANY} pages were read as they were laid, the slowest in {longest:?}");
    assert!(longest < Duration::from_millis(900), "one waited below");
    drop(never);
    drop(incoming);
    removed(&control, vec![(region, mapping)]);
    forgotten(&control, &layers);
}

/// A piece is handed in twice at once, and what the first hand-in laid is put
/// away before the second lays it: the layer has those pages once, and is not
/// taken for whole while others lack.
#[test]
#[ignore = "needs root and the host module loaded"]
fn a_piece_handed_in_twice_counts_once_though_it_was_put_away_between() {
    const PIECE: u64 = MIB / PAGE;
    let control = crate::common::open().unwrap();
    let storage = Storage::open().unwrap();
    let file = File::made("twice", 64 * MIB);
    let away = put_away(&control, &file, 32 * MIB);
    let twice = received(&control, "twice", 2 * PIECE);
    let incoming = storage.incoming(&twice).unwrap().unwrap();
    incoming.expect(&runs(&[(0, 2 * PIECE)])).unwrap();
    let piece = |nth: u64| -> Vec<u8> {
        (nth * PIECE..(nth + 1) * PIECE)
            .flat_map(base_page)
            .collect()
    };
    // The second hand-in copies from memory that has itself still to come, so
    // that it is held between looking at the layer and laying its pages.
    let source = received(&control, "source", PIECE);
    let holds = storage.incoming(&source).unwrap().unwrap();
    holds.expect(&runs(&[(0, PIECE)])).unwrap();
    let name = format!("source-{}", std::process::id());
    let (region, mapping) = mapped(&control, PIECE, std::slice::from_ref(&source), &name);
    let address = mapping.address();
    std::thread::scope(|scope| {
        let (address, incoming) = (&address, &incoming);
        let second = scope.spawn(move || {
            let Address(from) = *address;
            // SAFETY: the live mapping's own memory, written by nobody.
            incoming.write(0, unsafe { std::slice::from_raw_parts(from, MIB as usize) })
        });
        assert_eq!(holds.wanted(Duration::from_secs(10)).unwrap(), vec![0]);
        incoming.write(0, &piece(0)).unwrap();
        let host = file.host();
        control.put_away(Some(&host), Some(Bytes(0))).unwrap();
        let deadline = Instant::now() + Duration::from_secs(30);
        while control.held().unwrap().put_away.0 < MIB {
            assert!(Instant::now() < deadline, "the piece is put away");
            std::thread::sleep(Duration::from_millis(5));
        }
        control
            .put_away(Some(&host), Some(Bytes(32 * MIB)))
            .unwrap();
        holds.write(0, &piece(0)).unwrap();
        second.join().unwrap().unwrap();
    });
    let refused = incoming.make_whole().unwrap_err();
    assert_eq!(
        refused.raw_os_error(),
        Some(libc::ENODATA),
        "half of it lacks"
    );
    incoming.write(MIB, &piece(1)).unwrap();
    incoming.make_whole().unwrap();
    holds.make_whole().unwrap();
    let (over, sees) = mapped(
        &control,
        2 * PIECE,
        std::slice::from_ref(&twice),
        &format!("twice-{}", std::process::id()),
    );
    for index in 0..2 * PIECE {
        assert_eq!(sees.page(index), base_page(index), "page {index}");
    }
    drop((incoming, holds));
    removed(&control, vec![(region, mapping), (over, sees)]);
    forgotten(&control, [&twice, &source]);
    drop(away);
}

/// Once a layer is whole, whoever handed it in can neither tell more of it nor
/// lay anything into it: machines take what it lacks from the layers below.
#[test]
#[ignore = "needs root and the host module loaded"]
fn a_layer_that_is_whole_stays_as_it_is() {
    let control = crate::common::open().unwrap();
    let storage = Storage::open().unwrap();
    let whole = received(&control, "whole", PAGES);
    let incoming = storage.incoming(&whole).unwrap().unwrap();
    incoming.expect(&runs(&[(0, 2)])).unwrap();
    for page in 0..2 {
        incoming.write(page * PAGE, &base_page(page)).unwrap();
    }
    incoming.make_whole().unwrap();
    let told = incoming.expect(&runs(&[(0, 3)])).unwrap_err();
    assert_eq!(told.raw_os_error(), Some(libc::EPERM));
    incoming.make_whole().unwrap();
    for page in [0, 2] {
        let laid = incoming.write(page * PAGE, &stamped(page, 1)).unwrap_err();
        assert_eq!(laid.raw_os_error(), Some(libc::EPERM));
    }
    drop(incoming);
    forgotten(&control, [&whole]);
}

/// More faults wait than one answer has room for: the next has the others,
/// and each page is named once.
#[test]
#[ignore = "needs root and the host module loaded"]
fn pages_asked_for_past_one_answer_are_in_the_next() {
    const FAULTS: u64 = 300;
    const APART: u64 = 23;
    let control = crate::common::open().unwrap();
    let storage = Storage::open().unwrap();
    let coming = received(&control, "many", FAULTS * APART);
    let incoming = storage.incoming(&coming).unwrap().unwrap();
    incoming.expect(&runs(&[(0, FAULTS * APART)])).unwrap();
    let name = format!("many-{}", std::process::id());
    let layers = std::slice::from_ref(&coming);
    let (region, mapping) = mapped(&control, FAULTS * APART, layers, &name);
    let address = &mapping.address();
    std::thread::scope(|scope| {
        for nth in 0..FAULTS {
            scope.spawn(move || assert_eq!(stamp(address, nth * APART), 5));
        }
        let mut asked = Vec::new();
        let deadline = Instant::now() + Duration::from_secs(20);
        while asked.len() < FAULTS as usize {
            assert!(Instant::now() < deadline, "{} were asked for", asked.len());
            let more = incoming.wanted(Duration::from_millis(100)).unwrap();
            assert!(more.len() <= 256);
            for page in more {
                // One that waits for a second asks again.
                if !asked.contains(&page) {
                    asked.push(page);
                }
            }
        }
        asked.sort_unstable();
        let all: Vec<u64> = (0..FAULTS).map(|nth| nth * APART).collect();
        assert_eq!(asked, all);
        for page in all {
            incoming.write(page * PAGE, &stamped(page, 5)).unwrap();
        }
    });
    drop(incoming);
    removed(&control, vec![(region, mapping)]);
    forgotten(&control, [&coming]);
}

static TAKEN: AtomicU32 = AtomicU32::new(0);

extern "C" fn taken(_: libc::c_int) {
    TAKEN.fetch_add(1, Ordering::SeqCst);
}

/// A signal does not end a server's wait for what machines ask for.
#[test]
#[ignore = "needs root and the host module loaded"]
fn a_server_goes_on_waiting_for_what_is_asked_after_a_signal() {
    let control = crate::common::open().unwrap();
    let storage = Storage::open().unwrap();
    let coming = received(&control, "asked", PAGES);
    let incoming = storage.incoming(&coming).unwrap().unwrap();
    incoming.expect(&runs(&[(0, PAGES)])).unwrap();
    let name = format!("asked-{}", std::process::id());
    let (region, mapping) = mapped(&control, PAGES, std::slice::from_ref(&coming), &name);
    // SAFETY: the handler only counts, in an atomic.
    unsafe {
        let mut action: libc::sigaction = std::mem::zeroed();
        action.sa_sigaction = taken as extern "C" fn(libc::c_int) as usize;
        action.sa_flags = libc::SA_RESTART;
        let set = libc::sigaction(libc::SIGUSR2, &raw const action, std::ptr::null_mut());
        assert_eq!(set, 0);
    }
    let address = mapping.address();
    std::thread::scope(|scope| {
        let (said, says) = std::sync::mpsc::channel();
        let incoming = &incoming;
        let server = scope.spawn(move || {
            // SAFETY: asks for this thread's own handle.
            said.send(unsafe { libc::pthread_self() }).unwrap();
            incoming.wanted(Duration::from_secs(20))
        });
        let thread = says.recv().unwrap();
        std::thread::sleep(Duration::from_millis(50));
        // SAFETY: the thread runs: it waits for a page to be asked for.
        unsafe { assert_eq!(libc::pthread_kill(thread, libc::SIGUSR2), 0) };
        while TAKEN.load(Ordering::SeqCst) == 0 {
            std::thread::sleep(Duration::from_millis(1));
        }
        std::thread::sleep(Duration::from_millis(50));
        assert!(!server.is_finished(), "nothing is asked for yet");
        let reader = scope.spawn(|| stamp(&address, 3));
        assert_eq!(server.join().unwrap().unwrap(), vec![3]);
        incoming.write(3 * PAGE, &stamped(3, 9)).unwrap();
        assert_eq!(reader.join().unwrap(), 9);
    });
    drop(incoming);
    removed(&control, vec![(region, mapping)]);
    forgotten(&control, [&coming]);
}
