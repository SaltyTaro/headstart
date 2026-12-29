//! A machine's memory that has not all come yet: a region over a layer whose
//! pages are told ahead, faults that wait for theirs, and what is asked for.

use std::os::fd::AsRawFd;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use virtax_host_module::{Incoming, MemoryLayerName, PAGE, Pages, Storage, Under};
use virtax_machine::Bytes;

use crate::common::{
    Base, PAGES, away_directory, base_page, forgotten, freeze, layer, mapped, own, removed,
    stamped, threads,
};
use crate::mapping::Address;

pub(crate) fn runs(told: &[(u64, u64)]) -> Vec<Pages> {
    told.iter()
        .map(|(from, count)| Pages {
            from: Bytes(from * PAGE),
            size: Bytes(count * PAGE),
        })
        .collect()
}

pub(crate) fn received(
    control: &virtax_host_module::Control,
    name: &str,
    pages: u64,
) -> MemoryLayerName {
    let received = layer(&format!("{name}-{}", std::process::id()));
    control
        .receive(&received, Bytes(pages * PAGE))
        .expect("the test machine can do this")
        .expect("the test machine can do this");
    received
}

/// The number `base_page` writes at the start of each page.
pub(crate) fn number(address: &Address, index: u64) -> u64 {
    let offset = usize::try_from(index * PAGE).expect("the test machine can do this");
    // SAFETY: the first word of a page of the live mapping.
    unsafe { address.0.add(offset).cast::<u64>().read_volatile() }
}

/// The byte `stamped` changes in a page.
pub(crate) fn stamp(address: &Address, index: u64) -> u8 {
    let offset = usize::try_from(index * PAGE).expect("the test machine can do this") + 100;
    // SAFETY: a byte inside the live mapping.
    unsafe { address.0.add(offset).read_volatile() }
}

/// Hands in all of a layer, a piece of the pool's size at a time.
fn handed_in(incoming: &Incoming, piece: &[u8]) {
    for at in 0..incoming.size() / piece.len() as u64 {
        incoming
            .write(at * piece.len() as u64, piece)
            .expect("the test machine can do this");
    }
}

#[test]
#[ignore = "needs root and the host module loaded"]
fn a_machine_starts_before_its_memory_has_come_and_waits_only_for_what_it_touches() {
    let control = crate::common::open().unwrap();
    let storage = Storage::open().unwrap();
    let base = Base::imported(&control, "coming-under", PAGES);
    let coming = received(&control, "coming", PAGES);
    let incoming = storage.incoming(&coming).unwrap().unwrap();
    assert!(
        incoming.expect(&runs(&[(8, 4), (10, 1)])).is_err(),
        "runs that overlap are refused"
    );
    assert!(
        incoming.expect(&runs(&[(60, 5)])).is_err(),
        "nothing past its size"
    );
    incoming.expect(&runs(&[(8, 4), (40, 2)])).unwrap();

    let (region, mapping) = mapped(
        &control,
        PAGES,
        &[base.layer.clone(), coming.clone()],
        &format!("coming-{}", std::process::id()),
    );
    assert_eq!(
        mapping.page(3),
        base_page(3),
        "a page the layer will not have is read from below at once"
    );
    assert!(
        incoming.wanted(Duration::ZERO).unwrap().is_empty(),
        "nothing is asked for yet"
    );

    let read = AtomicBool::new(false);
    let address = mapping.address();
    std::thread::scope(|scope| {
        let reader = scope.spawn(|| {
            let seen = address.read(40);
            read.store(true, Ordering::Release);
            seen
        });
        assert_eq!(
            incoming.wanted(Duration::from_secs(10)).unwrap(),
            vec![40],
            "the page it waits for is asked for"
        );
        std::thread::sleep(Duration::from_millis(50));
        assert!(!read.load(Ordering::Acquire), "it waits for the page");
        incoming.write(40 * PAGE, &stamped(40, 0xc0)).unwrap();
        assert_eq!(reader.join().unwrap(), stamped(40, 0xc0)[0]);
    });
    assert_eq!(mapping.page(40), stamped(40, 0xc0));

    std::thread::scope(|scope| {
        let address = &address;
        let writer = scope.spawn(move || address.write(9, 0x77));
        std::thread::sleep(Duration::from_millis(20));
        incoming.write(9 * PAGE, &stamped(9, 0xc0)).unwrap();
        writer.join().unwrap();
    });
    assert_eq!(
        mapping.page(9),
        stamped(9, 0x77),
        "a write waits for the page it copies up"
    );
    for index in [8, 10, 11, 41] {
        incoming.write(index * PAGE, &stamped(index, 0xc0)).unwrap();
    }
    incoming.finish().unwrap();
    for index in 0..PAGES {
        let wanted = match index {
            9 => stamped(9, 0x77),
            8..12 | 40 | 41 => stamped(index, 0xc0),
            _ => base_page(index),
        };
        assert_eq!(mapping.page(index), wanted, "page {index}");
    }
    removed(&control, vec![(region, mapping)]);
    forgotten(&control, [&coming]);
    base.forgotten(&control);
}

/// A fault maps the pages near its own that are in memory. One that a layer
/// still to come will have is not among them, though a layer below has it in
/// memory: the machine would read what was there before.
#[test]
#[ignore = "needs root and the host module loaded"]
fn a_page_still_to_come_is_never_shown_as_the_layer_below_has_it() {
    let control = crate::common::open().unwrap();
    let storage = Storage::open().unwrap();
    let below = received(&control, "below", PAGES);
    let whole = storage.incoming(&below).unwrap().unwrap();
    for index in 0..PAGES {
        whole.write(index * PAGE, &base_page(index)).unwrap();
    }
    whole.finish().unwrap();
    let coming = received(&control, "above", PAGES);
    let incoming = storage.incoming(&coming).unwrap().unwrap();
    incoming.expect(&runs(&[(8, 8)])).unwrap();
    let (region, mapping) = mapped(
        &control,
        PAGES,
        &[below.clone(), coming.clone()],
        &format!("above-{}", std::process::id()),
    );
    let address = mapping.address();
    assert_eq!(
        number(&address, 7),
        7,
        "the page beside them, from below, and what is near it"
    );
    std::thread::scope(|scope| {
        let reader = scope.spawn(|| stamp(&address, 12));
        std::thread::sleep(Duration::from_millis(50));
        assert!(
            !reader.is_finished(),
            "page 12 is waited for, not read from below"
        );
        for index in 8..16 {
            incoming.write(index * PAGE, &stamped(index, 0xe7)).unwrap();
        }
        assert_eq!(reader.join().unwrap(), 0xe7);
    });
    incoming.finish().unwrap();
    for index in 0..PAGES {
        let wanted = match index {
            8..16 => stamped(index, 0xe7),
            _ => base_page(index),
        };
        assert_eq!(mapping.page(index), wanted, "page {index}");
    }
    removed(&control, vec![(region, mapping)]);
    forgotten(&control, [&coming, &below]);
}

fn refused<T: std::fmt::Debug>(answer: std::io::Result<T>) -> Option<i32> {
    let refused = answer.expect_err("the host module refuses it");
    refused.raw_os_error()
}

/// A layer told ahead is whole only once every page told is there: a page it
/// lacked would read as the layer below has it, for good.
#[test]
#[ignore = "needs root and the host module loaded"]
fn a_layer_told_ahead_is_refused_as_whole_while_a_page_of_it_lacks() {
    let control = crate::common::open().unwrap();
    let storage = Storage::open().unwrap();
    let coming = received(&control, "lacking", PAGES);
    let incoming = storage.incoming(&coming).unwrap().unwrap();
    incoming.expect(&runs(&[(4, 3), (50, 1)])).unwrap();
    assert_eq!(
        refused(incoming.write(7 * PAGE, &stamped(7, 1))),
        Some(libc::EINVAL),
        "a page it was not told to have"
    );
    assert_eq!(
        refused(incoming.write(4 * PAGE, &stamped(4, 1)[..512])),
        Some(libc::EINVAL),
        "a part of a page"
    );
    for index in [4, 5, 50, 50] {
        incoming.write(index * PAGE, &stamped(index, 1)).unwrap();
        assert_eq!(
            refused(incoming.make_whole()),
            Some(libc::ENODATA),
            "page 6 lacks"
        );
    }
    incoming.write(6 * PAGE, &stamped(6, 1)).unwrap();
    incoming.make_whole().unwrap();
    assert_eq!(
        refused(incoming.wanted(Duration::from_secs(10))),
        Some(libc::EPERM),
        "nothing is asked for of a whole layer, and nobody waits to be asked"
    );
    drop(incoming);
    forgotten(&control, [&coming]);
}

/// What has come of a layer is read while the rest of it is still to come: as
/// it stays, and a page still to come told from one the layer never has.
#[test]
#[ignore = "needs root and the host module loaded"]
fn what_has_come_of_a_layer_is_read_before_the_rest_has() {
    let control = crate::common::open().unwrap();
    let storage = Storage::open().unwrap();
    let coming = received(&control, "partly", PAGES);
    let incoming = storage.incoming(&coming).unwrap().unwrap();
    incoming.write(5 * PAGE, &stamped(5, 1)).unwrap();
    let busy = |opened: std::io::Result<_>| {
        let refused = opened.err().and_then(|error| error.raw_os_error());
        refused == Some(libc::EBUSY)
    };
    assert!(busy(storage.partly(&coming)), "nothing was told of it");
    incoming.expect(&runs(&[(4, 3)])).unwrap();
    assert!(busy(storage.outgoing(&coming)), "it is not whole");
    let partly = storage.partly(&coming).unwrap().unwrap();
    let read = |index: u64| {
        let mut page = vec![0; PAGE as usize];
        let read = partly.read(index * PAGE, &mut page);
        read.map(|()| page).map_err(|error| error.raw_os_error())
    };
    assert_eq!(read(5), Ok(stamped(5, 1)));
    assert_eq!(read(4), Err(Some(libc::EBUSY)), "it is still to come");
    assert_eq!(read(7), Err(Some(libc::ENODATA)), "it never comes");
    assert_eq!(partly.has(0).unwrap(), (1 << 5, 1 << 4 | 1 << 6));
    assert_eq!(partly.has(PAGES).unwrap(), (0, 0), "past its end");
    incoming.write(4 * PAGE, &stamped(4, 1)).unwrap();
    assert_eq!(read(4), Ok(stamped(4, 1)));
    assert_eq!(read(6), Err(Some(libc::EBUSY)));
    incoming.write(6 * PAGE, &stamped(6, 1)).unwrap();
    incoming.make_whole().unwrap();
    // Forgotten, it is read for as long as it is held.
    drop(incoming);
    forgotten(&control, [&coming]);
    for index in 4..7 {
        assert_eq!(read(index), Ok(stamped(index, 1)));
    }
    assert_eq!(partly.has(0).unwrap(), (0b111 << 4, 0));
    assert_eq!(partly.has(5).unwrap(), (0b11, 0), "from any page on");
}

/// Whoever hands a layer in finds out that it was forgotten at its next
/// write, and never makes a layer of the same name whole.
#[test]
#[ignore = "needs root and the host module loaded"]
fn a_layer_forgotten_while_it_comes_takes_nothing_more() {
    let control = crate::common::open().unwrap();
    let storage = Storage::open().unwrap();
    let coming = received(&control, "forgotten", PAGES);
    let incoming = storage.incoming(&coming).unwrap().unwrap();
    incoming.expect(&runs(&[(0, PAGES)])).unwrap();
    incoming.write(0, &stamped(0, 1)).unwrap();
    forgotten(&control, [&coming]);
    control
        .receive(&coming, Bytes(PAGES * PAGE))
        .unwrap()
        .unwrap();
    assert_eq!(
        refused(incoming.write(PAGE, &stamped(1, 1))),
        Some(libc::ESTALE)
    );
    assert_eq!(
        refused(incoming.wanted(Duration::from_secs(10))),
        Some(libc::ESTALE)
    );
    assert_eq!(refused(incoming.make_whole()), Some(libc::ESTALE));
    assert_eq!(
        refused(incoming.expect(&runs(&[(0, PAGES)]))),
        Some(libc::ESTALE)
    );
    assert!(
        control
            .create(Bytes(PAGES * PAGE), std::slice::from_ref(&coming), &own())
            .unwrap()
            .is_err(),
        "the new layer of that name was told nothing: no region goes over it"
    );
    drop(incoming);
    forgotten(&control, [&coming]);
}

/// A storage server goes away while a machine waits for a page: the machine
/// waits on, the server after it is asked for that page, and carries on from
/// what is there. A page the machine has seen is not written again.
#[test]
#[ignore = "needs root and the host module loaded"]
fn a_layer_left_half_way_is_carried_on_by_the_next_server() {
    let control = crate::common::open().unwrap();
    let storage = Storage::open().unwrap();
    let coming = received(&control, "carried", 256);
    let first = storage.incoming(&coming).unwrap().unwrap();
    first.expect(&runs(&[(0, 256)])).unwrap();
    for index in 0..100 {
        first.write(index * PAGE, &stamped(index, 1)).unwrap();
    }
    let (region, mapping) = mapped(
        &control,
        256,
        std::slice::from_ref(&coming),
        &format!("carried-{}", std::process::id()),
    );
    let address = mapping.address();
    std::thread::scope(|scope| {
        let reader = scope.spawn(|| stamp(&address, 200));
        assert_eq!(
            first.wanted(Duration::from_secs(10)).unwrap(),
            vec![200],
            "the first server took the asking"
        );
        drop(first);
        std::thread::sleep(Duration::from_millis(50));
        assert!(!reader.is_finished(), "the machine waits on");
        let next = storage.incoming(&coming).unwrap().unwrap();
        let told = Instant::now();
        next.expect(&runs(&[(0, 256)])).unwrap();
        assert_eq!(
            next.wanted(Duration::from_secs(10)).unwrap(),
            vec![200],
            "the next one is asked again"
        );
        let after = told.elapsed();
        assert!(after < Duration::from_millis(500), "at once: {after:?}");
        for index in 0..256 {
            next.write(index * PAGE, &stamped(index, 2)).unwrap();
        }
        next.make_whole().unwrap();
        assert_eq!(reader.join().unwrap(), 2);
    });
    for index in 0..256 {
        let wanted = if index < 100 { 1 } else { 2 };
        assert_eq!(stamp(&address, index), wanted, "page {index}");
    }
    removed(&control, vec![(region, mapping)]);
    forgotten(&control, [&coming]);
}

/// How often this process's thread `thread` has gone to sleep.
fn slept(thread: libc::pid_t) -> u64 {
    let status = std::fs::read_to_string(format!("/proc/self/task/{thread}/status"))
        .expect("the test machine can do this");
    let count = status
        .lines()
        .find_map(|line| line.strip_prefix("voluntary_ctxt_switches:"))
        .expect("the kernel says how often a thread slept");
    count.trim().parse().expect("the test machine can do this")
}

/// Pages are laid by the thousand while faults wait for others: each fault is
/// woken by its own page alone, and does not ask for it again at every other.
#[test]
#[ignore = "needs root and the host module loaded"]
fn a_page_laid_wakes_only_who_waits_for_it() {
    const COME: u64 = 8192;
    const WAIT: [u64; 3] = [COME - 1, COME - 200, COME - 400];
    let control = crate::common::open().unwrap();
    let storage = Storage::open().unwrap();
    let coming = received(&control, "woken", COME);
    let incoming = storage.incoming(&coming).unwrap().unwrap();
    incoming.expect(&runs(&[(0, COME)])).unwrap();
    let (region, mapping) = mapped(
        &control,
        COME,
        std::slice::from_ref(&coming),
        &format!("woken-{}", std::process::id()),
    );
    let address = mapping.address();
    std::thread::scope(|scope| {
        let waiters = WAIT.map(|index| {
            let (said, says) = std::sync::mpsc::channel();
            let address = &address;
            let waiter = scope.spawn(move || {
                // SAFETY: asks for this thread's own number.
                said.send(unsafe { libc::gettid() }).unwrap();
                stamp(address, index)
            });
            (index, says.recv().unwrap(), waiter)
        });
        std::thread::sleep(Duration::from_millis(100));
        let asked = incoming.wanted(Duration::from_secs(10)).unwrap();
        assert_eq!(asked.len(), WAIT.len(), "each asks for its page: {asked:?}");
        let before = waiters.each_ref().map(|(_, thread, _)| slept(*thread));
        let began = Instant::now();
        let mut again = 0;
        for index in (0..COME).filter(|index| !WAIT.contains(index)) {
            incoming.write(index * PAGE, &stamped(index, 1)).unwrap();
            again += incoming.wanted(Duration::ZERO).unwrap().len() as u64;
        }
        let after = waiters.each_ref().map(|(_, thread, _)| slept(*thread));
        // Each looks once a second whatever happens.
        let looks = began.elapsed().as_secs() + 1;
        println!(
            "virtax-try: {COME} pages laid in {:?}: faults that waited for others slept {before:?} times before and {after:?} after, and asked {again} times again",
            began.elapsed()
        );
        assert!(again <= looks * WAIT.len() as u64, "asked {again} times");
        for (before, after) in before.iter().zip(after) {
            assert!(after - before <= looks, "woken {} times", after - before);
        }
        for (index, _, waiter) in waiters {
            assert!(!waiter.is_finished(), "page {index} has not come");
            incoming.write(index * PAGE, &stamped(index, 7)).unwrap();
            assert_eq!(waiter.join().unwrap(), 7);
        }
    });
    incoming.make_whole().unwrap();
    removed(&control, vec![(region, mapping)]);
    drop(incoming);
    forgotten(&control, [&coming]);
}

/// A machine moves, and is captured, before all of its memory has come: what
/// it wrote is read out of its region; a page still to come is not, and is
/// never read as the layer below has it.
#[test]
#[ignore = "needs root and the host module loaded"]
fn what_a_machine_wrote_is_read_while_the_rest_is_still_to_come() {
    let control = crate::common::open().unwrap();
    let storage = Storage::open().unwrap();
    let base = Base::imported(&control, "read-under", PAGES);
    let coming = received(&control, "read", PAGES);
    let incoming = storage.incoming(&coming).unwrap().unwrap();
    incoming.expect(&runs(&[(8, 8)])).unwrap();
    let (region, mapping) = mapped(
        &control,
        PAGES,
        &[base.layer.clone(), coming.clone()],
        &format!("read-{}", std::process::id()),
    );
    let read = |index: u64| {
        let mut page = vec![0u8; PAGE as usize];
        let one = Pages {
            from: Bytes(index * PAGE),
            size: Bytes(PAGE),
        };
        control
            .read(&region.name, one, &mut page)
            .map(|answer| answer.map(|_| page))
    };
    mapping.address().write(30, 0x55);
    assert_eq!(read(30).unwrap().unwrap(), stamped(30, 0x55));
    assert_eq!(read(3).unwrap().unwrap(), base_page(3));
    let not_yet = read(9).unwrap_err();
    assert!(
        not_yet.to_string().contains("busy"),
        "page 9 is still to come: {not_yet}"
    );
    incoming.write(9 * PAGE, &stamped(9, 0x66)).unwrap();
    assert_eq!(read(9).unwrap().unwrap(), stamped(9, 0x66));
    removed(&control, vec![(region, mapping)]);
    drop(incoming);
    forgotten(&control, [&coming]);
    base.forgotten(&control);
}

const WAITING: &str = "VIRTAX_TRY_WAITING";

/// The other process of `a_process_killed_while_it_waits_for_a_page_ends`.
#[test]
#[ignore = "run by a_process_killed_while_it_waits_for_a_page_ends"]
fn waits_for_a_page_for_ever() {
    let Ok(socket) = std::env::var(WAITING) else {
        return;
    };
    let descriptor = crate::handing::receive_descriptor(socket.parse().unwrap());
    // SAFETY: a shared mapping of the descriptor just received, which the process ends with.
    let address = unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            (PAGES * PAGE) as usize,
            libc::PROT_READ,
            libc::MAP_SHARED,
            descriptor,
            0,
        )
    };
    assert_ne!(address, libc::MAP_FAILED);
    let byte = Address(address.cast()).read(20);
    panic!("page 20 never comes, and read as {byte}");
}

#[test]
#[ignore = "needs root and the host module loaded"]
fn a_process_killed_while_it_waits_for_a_page_ends() {
    let control = crate::common::open().unwrap();
    let storage = Storage::open().unwrap();
    let coming = received(&control, "killed", PAGES);
    let incoming = storage.incoming(&coming).unwrap().unwrap();
    incoming.expect(&runs(&[(0, PAGES)])).unwrap();
    let (region, mapping) = mapped(
        &control,
        PAGES,
        std::slice::from_ref(&coming),
        &format!("killed-{}", std::process::id()),
    );
    let (ours, theirs) = std::os::unix::net::UnixStream::pair().unwrap();
    // SAFETY: clearing close-on-exec on a descriptor this process owns, so that the child inherits it.
    unsafe { libc::fcntl(theirs.as_raw_fd(), libc::F_SETFD, 0) };
    let mut child = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--ignored", "--exact", "coming::waits_for_a_page_for_ever"])
        .env(WAITING, theirs.as_raw_fd().to_string())
        .spawn()
        .unwrap();
    drop(theirs);
    crate::handing::send_descriptor(&ours, mapping.memory.file().as_raw_fd());
    assert_eq!(incoming.wanted(Duration::from_secs(30)).unwrap(), vec![20]);
    std::thread::sleep(Duration::from_millis(50));
    assert!(child.try_wait().unwrap().is_none(), "it waits");
    let killed = Instant::now();
    child.kill().unwrap();
    child.wait().unwrap();
    let took = killed.elapsed();
    println!("virtax-try: a process waiting for a page ended {took:?} after it was killed");
    assert!(took < Duration::from_millis(500), "{took:?}");
    removed(&control, vec![(region, mapping)]);
    drop(incoming);
    forgotten(&control, [&coming]);
}

static SIGNALS: AtomicU32 = AtomicU32::new(0);

extern "C" fn signalled(_: libc::c_int) {
    SIGNALS.fetch_add(1, Ordering::SeqCst);
}

/// The CPU time this thread has used.
fn used(thread: libc::pthread_t) -> Duration {
    let mut clock = 0;
    // SAFETY: the thread runs, and clock and time are plain values the calls write.
    unsafe {
        assert_eq!(libc::pthread_getcpuclockid(thread, &raw mut clock), 0);
        let mut time: libc::timespec = std::mem::zeroed();
        assert_eq!(libc::clock_gettime(clock, &raw mut time), 0);
        Duration::new(time.tv_sec as u64, time.tv_nsec as u32)
    }
}

/// A thread that waits for a page takes a signal meanwhile, as a processor's
/// thread does when its machine is paused; a system call that waits for one
/// cannot, and does not spin over the signal either.
#[test]
#[ignore = "needs root and the host module loaded"]
fn a_signal_is_taken_while_a_page_is_waited_for() {
    let control = crate::common::open().unwrap();
    let storage = Storage::open().unwrap();
    let coming = received(&control, "signal", PAGES);
    let incoming = storage.incoming(&coming).unwrap().unwrap();
    incoming.expect(&runs(&[(0, PAGES)])).unwrap();
    let (region, mapping) = mapped(
        &control,
        PAGES,
        std::slice::from_ref(&coming),
        &format!("signal-{}", std::process::id()),
    );
    // SAFETY: the handler only counts, in an atomic.
    unsafe {
        let mut action: libc::sigaction = std::mem::zeroed();
        action.sa_sigaction = signalled as extern "C" fn(libc::c_int) as usize;
        assert_eq!(
            libc::sigaction(libc::SIGUSR1, &raw const action, std::ptr::null_mut()),
            0
        );
    }
    let address = mapping.address();
    let file = std::fs::File::create(
        away_directory().join(format!("virtax-signal-{}", std::process::id())),
    )
    .unwrap();
    for (index, by_kernel) in [(10u64, false), (11, true)] {
        SIGNALS.store(0, Ordering::SeqCst);
        std::thread::scope(|scope| {
            let (said, says) = std::sync::mpsc::channel();
            let (address, file) = (&address, &file);
            let waiter = scope.spawn(move || {
                // SAFETY: asks for this thread's own handle.
                said.send(unsafe { libc::pthread_self() }).unwrap();
                if !by_kernel {
                    return stamp(address, index);
                }
                let offset = usize::try_from(index * PAGE).unwrap();
                // SAFETY: a page of the live mapping, copied by the kernel.
                let wrote = unsafe {
                    libc::pwrite(
                        file.as_raw_fd(),
                        address.0.add(offset).cast(),
                        PAGE as usize,
                        0,
                    )
                };
                assert_eq!(wrote, PAGE as isize, "{}", std::io::Error::last_os_error());
                stamp(address, index)
            });
            let thread = says.recv().unwrap();
            assert_eq!(
                incoming.wanted(Duration::from_secs(10)).unwrap(),
                vec![index]
            );
            std::thread::sleep(Duration::from_millis(20));
            // SAFETY: the thread runs: it waits for a page that has not come.
            unsafe { assert_eq!(libc::pthread_kill(thread, libc::SIGUSR1), 0) };
            let sent = Instant::now();
            let before = used(thread);
            std::thread::sleep(Duration::from_millis(300));
            let spent = used(thread).saturating_sub(before);
            let taken = SIGNALS.load(Ordering::SeqCst);
            println!(
                "virtax-try: 0.3 s after a signal, a wait for a page {} had taken {taken} and used {spent:?}",
                if by_kernel {
                    "in a system call"
                } else {
                    "of its own"
                }
            );
            assert_eq!(taken, u32::from(!by_kernel), "{:?}", sent.elapsed());
            assert!(spent < Duration::from_millis(100), "it spins: {spent:?}");
            assert!(!waiter.is_finished(), "it waits on");
            incoming.write(index * PAGE, &stamped(index, 0x33)).unwrap();
            assert_eq!(waiter.join().unwrap(), 0x33);
            assert_eq!(SIGNALS.load(Ordering::SeqCst), 1, "taken in the end");
        });
        let _ = incoming.wanted(Duration::ZERO).unwrap();
    }
    let _ = std::fs::remove_file(
        away_directory().join(format!("virtax-signal-{}", std::process::id())),
    );
    removed(&control, vec![(region, mapping)]);
    drop(incoming);
    forgotten(&control, [&coming]);
}

/// More memory comes than the module may keep: what has come is put away to
/// make room for the rest, while a machine reads and writes it.
#[test]
#[ignore = "needs root and the host module loaded"]
fn a_layer_larger_than_the_room_comes_while_its_first_pages_are_put_away() {
    const MIB: u64 = 1 << 20;
    const MANY: u64 = 96 * MIB / PAGE;
    let control = crate::common::open().unwrap();
    let storage = Storage::open().unwrap();
    let file = crate::away::File::made("coming", 256 * MIB);
    let away = crate::away::put_away(&control, &file, 32 * MIB);
    let coming = received(&control, "larger", MANY);
    let incoming = storage.incoming(&coming).unwrap().unwrap();
    incoming.expect(&runs(&[(0, MANY)])).unwrap();
    let (region, mapping) = mapped(
        &control,
        MANY,
        std::slice::from_ref(&coming),
        &format!("larger-{}", std::process::id()),
    );
    let address = mapping.address();
    std::thread::scope(|scope| {
        for thread in 0..2u64 {
            let address = &address;
            scope.spawn(move || {
                let mut at = thread + 1;
                for _ in 0..4000 {
                    at = at.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
                    let index = (at >> 33) % MANY;
                    assert_eq!(number(address, index), index, "page {index}");
                    if index % 16 == thread {
                        address.write(index, 0x99);
                    }
                }
            });
        }
        let pieces = MANY / 256;
        for piece in 0..pieces {
            let mut bytes = Vec::with_capacity(MIB as usize);
            for index in piece * 256..(piece + 1) * 256 {
                bytes.extend_from_slice(&base_page(index));
            }
            incoming.write(piece * MIB, &bytes).unwrap();
        }
        incoming.make_whole().unwrap();
    });
    let held = control.held().unwrap();
    println!(
        "virtax-try: {} MiB came with room for 32: {} MiB are put away",
        MANY * PAGE / MIB,
        held.put_away.0 / MIB
    );
    assert!(held.put_away.0 > 0, "{held:?}");
    for index in 0..MANY {
        assert_eq!(number(&address, index), index, "page {index}");
    }
    drop(incoming);
    removed(&control, vec![(region, mapping)]);
    forgotten(&control, [&coming]);
    drop(away);
}

/// Many threads read and write a machine's memory, and it is frozen again and
/// again, while its pages come in an order of their own: every page read is
/// the one that was to come, or what was last written over it.
#[test]
#[ignore = "needs root and the host module loaded"]
fn memory_that_comes_while_a_machine_runs_and_is_frozen_reads_right() {
    const MANY: u64 = 32 * 1024;
    let control = crate::common::open().unwrap();
    let storage = Storage::open().unwrap();
    let coming = received(&control, "storm", MANY);
    let incoming = storage.incoming(&coming).unwrap().unwrap();
    // Every page but each seventh, which reads as zeros from below.
    let told: Vec<(u64, u64)> = (0..MANY.div_ceil(7))
        .map(|at| (at * 7, 6.min(MANY - at * 7)))
        .collect();
    incoming.expect(&runs(&told)).unwrap();
    let (region, mapping) = mapped(
        &control,
        MANY,
        std::slice::from_ref(&coming),
        &format!("storm-{}", std::process::id()),
    );
    let address = mapping.address();
    let waited = AtomicU64::new(0);
    let done = AtomicBool::new(false);
    let mut frozen = region.clone();
    std::thread::scope(|scope| {
        let mut running = Vec::new();
        for thread in 0..threads().clamp(2, 8) as u64 {
            let (address, waited) = (&address, &waited);
            running.push(scope.spawn(move || {
                let mut at = thread.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1;
                for turn in 0..60_000u64 {
                    at = at.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
                    let index = (at >> 33) % MANY;
                    let begun = Instant::now();
                    let wanted = if index % 7 == 6 { 0 } else { index };
                    assert_eq!(number(address, index), wanted, "page {index}");
                    if begun.elapsed() > Duration::from_micros(200) {
                        waited.fetch_add(1, Ordering::Relaxed);
                    }
                    // Each thread writes its own pages, past the bytes all check.
                    if turn % 5 == 0 && index % 8 == thread {
                        address.write(index, thread as u8);
                    }
                }
            }));
        }
        let server = scope.spawn(|| {
            let laid = |group: u64| {
                for index in group * 64..((group + 1) * 64).min(MANY) {
                    if index % 7 != 6 {
                        incoming.write(index * PAGE, &base_page(index)).unwrap();
                    }
                }
            };
            let mut left: Vec<u64> = (0..MANY / 64).rev().collect();
            while let Some(next) = left.pop() {
                for page in incoming.wanted(Duration::ZERO).unwrap() {
                    if let Some(at) = left.iter().position(|group| *group == page / 64) {
                        laid(left.swap_remove(at));
                    }
                }
                laid(next);
                std::thread::sleep(Duration::from_micros(300));
            }
            incoming.finish().unwrap();
        });
        let freezer = scope.spawn(|| {
            let mut region = region.clone();
            while !done.load(Ordering::Acquire) && region.chain.under.len() < 40 {
                region = freeze(&control, &region);
                std::thread::sleep(Duration::from_millis(5));
            }
            region
        });
        for thread in running {
            thread.join().unwrap();
        }
        server.join().unwrap();
        done.store(true, Ordering::Release);
        frozen = freezer.join().unwrap();
    });
    for index in 0..MANY {
        let wanted = if index % 7 == 6 { 0 } else { index };
        assert_eq!(number(&address, index), wanted, "page {index}");
    }
    println!(
        "virtax-try: {MANY} pages came while the machine ran, frozen {} times: every page read right, and {} reads waited",
        frozen.chain.under.len() - 1,
        waited.load(Ordering::Relaxed)
    );
    removed(&control, vec![(region, mapping)]);
    let under: Vec<MemoryLayerName> = frozen
        .chain
        .under
        .iter()
        .map(|under| match under {
            Under::Provided(layer) | Under::Shared(layer) => layer.clone(),
        })
        .collect();
    forgotten(&control, &under);
}

/// How long until a machine reads its first page, by how much memory it has:
/// once all of it was handed in, and once only what it touches was.
#[test]
#[ignore = "needs root and the host module loaded"]
fn the_first_page_does_not_wait_for_the_rest() {
    let control = crate::common::open().unwrap();
    let storage = Storage::open().unwrap();
    let piece = vec![0xabu8; 1 << 20];
    for mib in [64u64, 256, 768] {
        let pages = mib * 256;
        let mut took = Vec::new();
        for ahead in [false, true] {
            let name = received(&control, &format!("first-{mib}-{ahead}"), pages);
            let begun = Instant::now();
            let incoming = storage.incoming(&name).unwrap().unwrap();
            if ahead {
                incoming.expect(&runs(&[(0, pages)])).unwrap();
            } else {
                handed_in(&incoming, &piece);
            }
            let label = format!("first-{mib}-{ahead}-{}", std::process::id());
            let first = std::thread::scope(|scope| {
                if ahead {
                    let (region, mapping) =
                        mapped(&control, pages, std::slice::from_ref(&name), &label);
                    let address = mapping.address();
                    let reader = scope.spawn(move || {
                        assert_eq!(address.read(pages / 2), 0xab);
                        begun.elapsed()
                    });
                    let asked = incoming.wanted(Duration::from_secs(10)).unwrap();
                    incoming
                        .write((asked[0] * PAGE) >> 20 << 20, &piece)
                        .unwrap();
                    let first = reader.join().unwrap();
                    handed_in(&incoming, &piece);
                    incoming.finish().unwrap();
                    removed(&control, vec![(region, mapping)]);
                    first
                } else {
                    incoming.finish().unwrap();
                    let (region, mapping) =
                        mapped(&control, pages, std::slice::from_ref(&name), &label);
                    assert_eq!(mapping.address().read(pages / 2), 0xab);
                    let first = begun.elapsed();
                    removed(&control, vec![(region, mapping)]);
                    first
                }
            });
            took.push(first);
            forgotten(&control, [&name]);
        }
        println!(
            "virtax-try: first page of {mib} MiB: {:.2} ms once all of it came, {:.2} ms ahead of it",
            took[0].as_secs_f64() * 1000.0,
            took[1].as_secs_f64() * 1000.0
        );
        assert!(took[1] < took[0], "{took:?}");
    }
}
