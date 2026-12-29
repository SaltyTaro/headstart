//! Which brings of memory wait for an answer: what of them is asked for again
//! of a storage server that takes the place of one that went.

use std::sync::atomic::{AtomicU64, Ordering};

use super::*;

fn bring(layers: &[&str]) -> Order {
    Order::Bring {
        layers: layers.iter().map(|layer| (*layer).into()).collect(),
        ahead: true,
    }
}

/// The storage server says that `layer` is here.
fn here(heard: &Hearing, layer: &str) {
    heard.answered(|order| order.no_more_of(&[layer.into()]));
}

fn again(heard: &Hearing, sent: &[(Order, Option<virtax_program::TraceContext>)]) -> Vec<Order> {
    let again = heard.still_unanswered(sent).into_iter();
    again.map(|(order, _)| order).collect()
}

/// A machine that was woken many times over a large layer, each time with a
/// small one of its last hibernation, is asked for what lacks once: not once
/// for each wake, which the storage server would carry out one after another
/// with the next wake behind them.
#[test]
fn a_layer_brought_at_every_wake_is_asked_for_again_once() {
    let heard = Hearing::default();
    let mut sent = Vec::new();
    for wake in ["first", "second", "third"] {
        let order = bring(&[wake, "large"]);
        heard.ordered(&order);
        sent.push((order, None));
        here(&heard, wake);
    }
    let save = Order::Save {
        layer: "saved".into(),
        touched: Touched::default(),
        under: Vec::new(),
        small: 0,
    };
    heard.ordered(&save);
    sent.push((save.clone(), None));
    assert_eq!(again(&heard, &sent), [bring(&["large"]), save.clone()]);
    here(&heard, "large");
    assert_eq!(again(&heard, &sent), [save]);
}

#[test]
fn a_layer_ordered_again_is_waited_for_by_the_later_order_alone() {
    let heard = Hearing::default();
    heard.ordered(&bring(&["small", "large"]));
    heard.ordered(&bring(&["other", "large"]));
    assert_eq!(
        heard.unanswered(&|_| true),
        [bring(&["small"]), bring(&["other", "large"])]
    );
    heard.ordered(&bring(&["small"]));
    assert_eq!(
        heard.unanswered(&|_| true),
        [bring(&["other", "large"]), bring(&["small"])]
    );
}

/// The storage server is ordered to forget a layer a while after the host
/// module forgot it, once others are forgotten too. A layer brought anew by
/// then is waited for all the same.
#[tokio::test]
async fn a_layer_brought_anew_before_the_order_to_forget_it_is_waited_for() {
    let directory = tempfile::tempdir().unwrap();
    let cluster = crate::cluster::Local::open(
        "worker-0".into(),
        directory.path().join("record.json"),
        || crate::state::State::new(64 << 20, Vec::new()),
    )
    .unwrap();
    let link = Link::open(directory.path().join("none.sock"), Arc::new(cluster));
    let brings = || {
        link.heard
            .unanswered(&|order| matches!(order, Order::Bring { .. }))
    };
    link.order(bring(&["small", "large"]));
    link.heard.forgotten(&"large".into());
    assert_eq!(brings(), [bring(&["small"])], "one forgotten is not");
    link.order(bring(&["large"]));
    link.order(Order::Forget(vec![LocalLayer::Memory("large".into())]));
    assert_eq!(brings(), [bring(&["small"]), bring(&["large"])]);
}

/// Whoever finds that an order is answered finds what became of it: one that
/// the storage server refuses is not gone from those that wait for an answer
/// before it is among those refused.
#[tokio::test]
async fn an_order_that_is_refused_is_found_waiting_until_it_is_found_refused() {
    const TIMES: u64 = 20_000;
    let directory = tempfile::tempdir().unwrap();
    let cluster = crate::cluster::Local::open(
        "worker-0".into(),
        directory.path().join("record.json"),
        || crate::state::State::new(64 << 20, Vec::new()),
    )
    .unwrap();
    let freeze = |nth: u64| Order::Freeze {
        volume: "volume".into(),
        live: format!("live-{nth}").as_str().into(),
        if_written: false,
    };
    let (heard, now) = (Arc::new(Hearing::default()), Arc::new(AtomicU64::new(0)));
    let looks = std::thread::spawn({
        let (heard, now) = (Arc::clone(&heard), Arc::clone(&now));
        move || {
            let mut lost = 0;
            loop {
                let nth = now.load(Ordering::Acquire);
                if nth == TIMES {
                    return lost;
                }
                let order = freeze(nth);
                let waits = !heard.unanswered(&|one| *one == order).is_empty();
                let refused = heard.read(|heard| heard.failed.iter().any(|(one, _)| *one == order));
                // Unless the next one's turn has come, and this one was taken.
                if !waits && !refused && now.load(Ordering::Acquire) == nth {
                    lost += 1;
                }
            }
        }
    });
    heard.ordered(&freeze(0));
    for nth in 0..TIMES {
        let refused = wire::TellFailed {
            order: Some(freeze(nth).into()),
            why: "its live layer is let go".into(),
            ..Default::default()
        };
        heard_for_test(&cluster, &heard, wire::told::Told::Failed(refused)).await;
        heard.ordered(&freeze(nth + 1));
        now.store(nth + 1, Ordering::Release);
        assert!(heard.failure(&|one| *one == freeze(nth)).is_some());
    }
    assert_eq!(looks.join().unwrap(), 0, "it was in neither place");
}
