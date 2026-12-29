use std::sync::LazyLock;
use std::time::{Duration, Instant};

use opentelemetry::KeyValue;
use opentelemetry::metrics::{Counter, Histogram};
use virtax_program::telemetry::metrics::storage;

struct Instruments {
    fetch_bytes: Counter<u64>,
    fetch_duration: Histogram<f64>,
    push_bytes: Counter<u64>,
    push_duration: Histogram<f64>,
    cache_evicted: Counter<u64>,
    write_wait: Histogram<f64>,
    memory_wait: Histogram<f64>,
    unkept: Counter<u64>,
}

static INSTRUMENTS: LazyLock<Instruments> = LazyLock::new(|| {
    let meter = opentelemetry::global::meter("virtax-storage");
    Instruments {
        fetch_bytes: meter
            .u64_counter(storage::CHUNK_FETCH_BYTES)
            .with_unit("By")
            .build(),
        fetch_duration: meter
            .f64_histogram(storage::CHUNK_FETCH_DURATION)
            .with_unit("s")
            .build(),
        push_bytes: meter
            .u64_counter(storage::CHUNK_PUSH_BYTES)
            .with_unit("By")
            .build(),
        push_duration: meter
            .f64_histogram(storage::CHUNK_PUSH_DURATION)
            .with_unit("s")
            .build(),
        cache_evicted: meter
            .u64_counter(storage::CACHE_EVICTED_BYTES)
            .with_unit("By")
            .build(),
        write_wait: meter
            .f64_histogram(storage::WRITE_WAIT_DURATION)
            .with_unit("s")
            .build(),
        memory_wait: meter
            .f64_histogram(storage::MEMORY_WAIT_DURATION)
            .with_unit("s")
            // One read from a bucket takes tens of milliseconds: the default
            // buckets, the least of which ends at 5 s, would not tell.
            .with_boundaries(vec![
                0.001, 0.0025, 0.005, 0.01, 0.025, 0.05, 0.075, 0.1, 0.15, 0.25, 0.5, 1.0, 2.5,
                10.0,
            ])
            .build(),
        unkept: meter
            .u64_counter(storage::CHUNK_UNKEPT_BYTES)
            .with_unit("By")
            .build(),
    }
});

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Moved {
    Bytes(u64),
    Failed,
}

impl Moved {
    fn outcome(self) -> [KeyValue; 1] {
        [KeyValue::new(
            "virtax.outcome",
            match self {
                Self::Bytes(_) => "ok",
                Self::Failed => "error",
            },
        )]
    }
}

pub fn fetched(moved: Moved, since: Instant) {
    if let Moved::Bytes(bytes) = moved {
        INSTRUMENTS.fetch_bytes.add(bytes, &[]);
    }
    INSTRUMENTS
        .fetch_duration
        .record(since.elapsed().as_secs_f64(), &moved.outcome());
}

pub fn pushed(moved: Moved, since: Instant) {
    if let Moved::Bytes(bytes) = moved {
        INSTRUMENTS.push_bytes.add(bytes, &[]);
    }
    INSTRUMENTS
        .push_duration
        .record(since.elapsed().as_secs_f64(), &moved.outcome());
}

/// A machine's write that waited for its disk's log to come within its
/// bound: how long, and whether it went on over the bound at the longest.
pub fn waited(since: Instant, gave_up: bool) {
    INSTRUMENTS.write_wait.record(
        since.elapsed().as_secs_f64(),
        &[KeyValue::new(
            "virtax.outcome",
            match gave_up {
                true => "gave_up",
                false => "ok",
            },
        )],
    );
}

/// A machine that runs before all of its memory is here waited so long for a
/// piece of it.
pub fn waited_for_memory(waited: Duration) {
    INSTRUMENTS.memory_wait.record(waited.as_secs_f64(), &[]);
}

pub fn evicted(bytes: u64) {
    if bytes > 0 {
        INSTRUMENTS.cache_evicted.add(bytes, &[]);
    }
}

/// A fetched chunk handed to its readers and not kept, for the memory waiting
/// to be kept was at its bound.
pub fn unkept(bytes: u64) {
    INSTRUMENTS.unkept.add(bytes, &[]);
}
