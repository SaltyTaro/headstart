use super::*;

#[test]
fn reads_join_near_wants_of_a_key_and_split_long_ones() {
    let (a, b) = (Key::new("a").expect("key"), Key::new("b").expect("key"));
    let mut bufs: Vec<Vec<u8>> = vec![
        vec![0; 10],
        vec![0; 10],
        vec![0; 25],
        vec![0; 10],
        vec![0; 4],
    ];
    let [one, two, long, far, other] = &mut bufs[..] else {
        unreachable!()
    };
    let mut wants = [
        Want {
            key: &a,
            at: 30,
            into: two,
        },
        Want {
            key: &a,
            at: 0,
            into: one,
        },
        Want {
            key: &a,
            at: 100,
            into: long,
        },
        Want {
            key: &a,
            at: 1000,
            into: far,
        },
        Want {
            key: &b,
            at: 0,
            into: other,
        },
    ];
    let settings = FetchSettings {
        part: NonZeroU64::new(20).expect("not 0"),
        join_gap: 20,
        ..FetchSettings::default()
    };
    let reads: Vec<(String, Vec<(u64, usize)>)> = plan(&mut wants, &settings)
        .iter()
        .map(|read| {
            (
                read.key.as_str().to_owned(),
                read.pieces
                    .iter()
                    .map(|piece| (piece.at, piece.into.len()))
                    .collect(),
            )
        })
        .collect();
    assert_eq!(
        reads,
        [
            ("a".to_owned(), vec![(0, 10)]),
            ("a".to_owned(), vec![(30, 10)]),
            ("a".to_owned(), vec![(100, 20)]),
            ("a".to_owned(), vec![(120, 5)]),
            ("a".to_owned(), vec![(1000, 10)]),
            ("b".to_owned(), vec![(0, 4)]),
        ]
    );
    let settings = FetchSettings {
        join_gap: 20,
        ..FetchSettings::default()
    };
    let joined = plan(&mut wants, &settings);
    assert_eq!(joined[0].pieces.len(), 2, "0..10 and 30..40 are 20 apart");
    assert_eq!(joined[0].span(), 40);
}

#[test]
fn the_limit_halves_on_slow_down_once_a_burst_and_grows_back_one_at_a_time() {
    let limit = Limit::new(
        InFlight::Adaptive {
            first: NonZeroUsize::new(16).expect("not 0"),
            most: NonZeroUsize::new(18).expect("not 0"),
        },
        Duration::from_millis(20),
        Duration::from_secs(1),
    );
    limit.slowed();
    limit.slowed();
    assert_eq!(limit.limit(), 8);
    assert_eq!(limit.semaphore.available_permits(), 8);
    assert!(
        locked(&limit.state).quiet_until.is_some(),
        "a pause after a SlowDown"
    );
    for _ in 0..8 {
        limit.answered();
    }
    assert_eq!(limit.limit(), 9);
    assert_eq!(limit.semaphore.available_permits(), 9);
    for _ in 0..200 {
        limit.answered();
    }
    assert_eq!(limit.limit(), 18);
}

#[test]
fn a_learned_quantile_waits_for_enough_samples() {
    let mut learned = Learned::default();
    for ms in 1..=31 {
        learned.add(4096, Duration::from_millis(ms));
    }
    assert_eq!(learned.quantile(4096, 0.9), None);
    learned.add(4096, Duration::from_millis(32));
    assert_eq!(learned.quantile(4000, 0.5), Some(Duration::from_millis(16)));
    assert_eq!(learned.quantile(1 << 20, 0.5), None, "another size class");
}

fn limit_of(first: usize) -> Arc<Limit> {
    let number = |n| NonZeroUsize::new(n).expect("not 0");
    let mode = InFlight::Adaptive {
        first: number(first),
        most: number(256),
    };
    let pause = Duration::from_millis(1);
    Arc::new(Limit::new(mode, pause, pause))
}

async fn has(permit: impl Future<Output = Permit>) -> Option<Permit> {
    tokio::time::timeout(Duration::from_millis(20), permit)
        .await
        .ok()
}

/// Reads nobody waits on fill the limit and stand in line for it: one that
/// is waited on goes past them, with so many others and no more.
#[tokio::test(start_paused = true)]
async fn a_read_that_is_waited_on_does_not_stand_in_line_for_the_limit() {
    let limit = limit_of(4);
    let mut held = Vec::new();
    for _ in 0..4 {
        held.push(limit.acquire().await);
    }
    let line = tokio::spawn({
        let limit = Arc::clone(&limit);
        async move { limit.acquire().await }
    });
    tokio::task::yield_now().await;
    let mut past = Vec::new();
    for _ in 0..PAST_LIMIT {
        past.push(has(limit.acquire_ahead()).await.expect("past the limit"));
    }
    assert!(
        has(limit.acquire_ahead()).await.is_none(),
        "no more past it"
    );
    past.pop();
    assert!(has(limit.acquire_ahead()).await.is_some(), "one for one");
    assert!(!line.is_finished(), "what nobody waits on keeps the limit");
    held.pop();
    let _first_in_line = line.await.expect("the one in line is next");
}

/// The limit is cut to two, and a hundred reads nobody waits on stand in line
/// as others come that are waited on. One of them goes before those, not all.
#[tokio::test(start_paused = true)]
async fn under_a_cut_limit_one_read_goes_before_what_is_waited_on() {
    let limit = limit_of(4);
    limit.slowed();
    tokio::time::sleep(Duration::from_millis(200)).await;
    let went = Arc::new(Mutex::new(Vec::new()));
    let read = |ahead: bool| {
        let (limit, went) = (Arc::clone(&limit), Arc::clone(&went));
        tokio::spawn(async move {
            let _permit = match ahead {
                true => limit.acquire_ahead().await,
                false => limit.acquire_behind().await,
            };
            locked(&went).push(ahead);
            tokio::time::sleep(Duration::from_millis(10)).await;
        })
    };
    let behind: Vec<_> = (0..100).map(|_| read(false)).collect();
    tokio::time::sleep(Duration::from_millis(15)).await;
    let before = locked(&went).len();
    assert_eq!(before, 4, "two at once");
    let ahead: Vec<_> = (0..20).map(|_| read(true)).collect();
    for read in ahead {
        read.await.expect("it is read");
    }
    let order = locked(&went)[before..].to_vec();
    let first = order.iter().position(|ahead| *ahead);
    assert_eq!(first, Some(1), "behind one: {order:?}");
    let last = order.iter().rposition(|ahead| *ahead).expect("20 went");
    let between = order[..last].iter().filter(|ahead| !**ahead).count();
    assert_eq!(between, 1, "none of the others went meanwhile: {order:?}");
    for read in behind {
        read.await.expect("it is read");
    }
}

/// The store asked for fewer requests than it was asked for at first: what
/// is waited on keeps to the limit then, as everything does.
#[tokio::test(start_paused = true)]
async fn nothing_goes_past_a_limit_the_store_has_cut() {
    let limit = limit_of(4);
    limit.slowed();
    assert_eq!(limit.limit(), 2);
    let held = [
        has(limit.acquire_ahead()).await.expect("within the limit"),
        has(limit.acquire_ahead()).await.expect("within the limit"),
    ];
    assert!(has(limit.acquire_ahead()).await.is_none());
    drop(held);
    assert!(has(limit.acquire_ahead()).await.is_some());
}
