//! Machines that run before all of their memory is here.
//!
//! A machine that starts from a point starts once the host module knows which
//! pages the layers under its regions have. The pages come from the pool while
//! it runs, those it waits for first. Until all of them are here, this worker
//! watches the layers: a bring that fails is ordered again, for as long as a
//! machine here lies on the layer. The machine cannot go on without the pages
//! it lacks, and starting it again would lose what it did since: so what of it
//! needs one waits, as for a disk that does not answer, and goes on once the
//! page has come.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio_util::sync::CancellationToken;

use super::{Cluster, HeldRegion, Processes, Shared, lock};
use crate::link::Order;
use crate::memory::Has;
use crate::names::{MachineId, MemoryLayerName};
use crate::waiting;

/// The pause before a layer whose bring failed is ordered again, after the
/// first failure; it doubles with each failure in a row, up to the most.
#[cfg(not(test))]
const AGAIN_FIRST: Duration = Duration::from_millis(500);
#[cfg(test)]
const AGAIN_FIRST: Duration = Duration::from_millis(50);
const AGAIN_MOST: Duration = Duration::from_secs(10);

/// How long what is on its way is left before it is looked at again when
/// nothing is heard of it.
const LOOKED_AT: Duration = Duration::from_secs(5);

/// A layer of memory machines here lie on, not all of which is here.
#[derive(Debug)]
struct Layer {
    since: Instant,
    /// How many of its brings failed in a row, and why the last did.
    failed: u32,
    why: String,
    /// When it is ordered again, after a failure.
    again_at: Option<Instant>,
}

/// The layers of memory on their way to machines that run already.
#[derive(Debug, Default)]
pub struct OnTheWay {
    layers: BTreeMap<MemoryLayerName, Layer>,
    /// The machines whose waiting reason says that their memory does not come.
    said: BTreeSet<MachineId>,
}

/// The pause after `failed` failures in a row.
fn pause(failed: u32) -> Duration {
    AGAIN_FIRST
        .saturating_mul(1u32 << failed.saturating_sub(1).min(16))
        .min(AGAIN_MOST)
}

impl<C: Cluster, P: Processes> Shared<C, P> {
    /// Watches the layers under `regions` that are still on their way, until
    /// all of them is here. Says how many they are.
    fn watch(&self, regions: &[HeldRegion]) -> usize {
        let lacking: Vec<MemoryLayerName> = regions
            .iter()
            .flat_map(|region| &region.under)
            .filter(|layer| match self.parts.memory.has(layer) {
                Ok(has) => has == Has::Some,
                Err(error) => {
                    tracing::warn!(%layer, "the host module does not say whether all of a layer of memory is here: it is watched: {error:#}");
                    true
                }
            })
            .cloned()
            .collect();
        if lacking.is_empty() {
            return 0;
        }
        let mut on_the_way = lock(&self.on_the_way);
        for layer in &lacking {
            on_the_way
                .layers
                .entry(layer.clone())
                .or_insert_with(|| Layer {
                    since: Instant::now(),
                    failed: 0,
                    why: String::new(),
                    again_at: None,
                });
        }
        drop(on_the_way);
        self.more_on_the_way.notify_one();
        lacking.len()
    }

    /// Machine `id` starts over `regions`, just made here: what of the layers
    /// under them is still to come does so while it runs.
    pub(super) fn starts_over(&self, id: &MachineId, regions: &[HeldRegion]) {
        let layers = self.watch(regions);
        if layers > 0 {
            tracing::info!(%id, layers, "the machine starts before all of its memory is here: the rest comes from the pool while it runs, what it waits for first");
        }
    }

    /// Takes up what was on its way to the machines held here when an earlier
    /// run of this worker ended: the storage server may have started again
    /// too, and then nothing brings it until it is ordered again.
    pub(super) fn take_up_on_the_way(&self) {
        let held: Vec<(MachineId, Vec<HeldRegion>)> = lock(&self.held)
            .0
            .iter()
            .map(|(id, machine)| (id.clone(), machine.regions.clone()))
            .collect();
        for (id, regions) in held {
            let layers = self.watch(&regions);
            if layers > 0 {
                tracing::info!(%id, layers, "part of the memory of a machine that runs here was still on its way when this worker started: it is seen in");
            }
        }
    }

    /// The layers of memory here that not all of has come of.
    pub(super) fn on_the_way(&self) -> BTreeSet<MemoryLayerName> {
        lock(&self.on_the_way).layers.keys().cloned().collect()
    }

    /// Whether part of the memory `id` runs over here is still to come: by
    /// the host module, which has all of a layer before anyone says so.
    pub(super) fn still_comes(&self, id: &MachineId) -> bool {
        let held = lock(&self.held).0.get(id).cloned().unwrap_or_default();
        let mut under = held.regions.iter().flat_map(|region| &region.under);
        under.any(|layer| matches!(self.parts.memory.has(layer), Ok(Has::Some)))
    }

    /// Sees every layer on its way in, until `stop`.
    pub(super) async fn see_in(self: Arc<Self>, stop: CancellationToken) {
        let mut changes = self.parts.cluster.changes();
        let mut heard = self.parts.link.heard.changes();
        loop {
            changes.mark_unchanged();
            heard.mark_unchanged();
            let next = self.look_at_what_comes();
            let some = next.is_some();
            tokio::select! {
                () = stop.cancelled() => return,
                () = self.more_on_the_way.notified() => {}
                _ = changes.changed(), if some => {}
                _ = heard.changed(), if some => {}
                () = tokio::time::sleep(next.unwrap_or_default()), if some => {}
            }
        }
    }

    /// Looks at each layer on its way: whether it is here now, or no machine
    /// here needs it any more; orders it again when its bring failed, or was
    /// never ordered by this run of the worker. Says when to look again at
    /// the latest; none when nothing is on its way.
    pub(super) fn look_at_what_comes(&self) -> Option<Duration> {
        let mut guard = lock(&self.on_the_way);
        let OnTheWay { layers, said } = &mut *guard;
        if layers.is_empty() && said.is_empty() {
            return None;
        }
        let mut over: BTreeMap<MemoryLayerName, BTreeSet<MachineId>> = BTreeMap::new();
        for (id, machine) in &lock(&self.held).0 {
            for layer in machine.regions.iter().flat_map(|region| &region.under) {
                if layers.contains_key(layer) {
                    over.entry(layer.clone()).or_default().insert(id.clone());
                }
            }
        }
        let now = Instant::now();
        let mut next = LOOKED_AT;
        let mut again = BTreeSet::new();
        let mut came: BTreeSet<MachineId> = BTreeSet::new();
        layers.retain(|name, layer| {
            let Some(machines) = over.get(name) else {
                tracing::debug!(layer = %name, "no machine here lies on a layer of memory on its way any more");
                return false;
            };
            // The host module alone knows: the cluster may list here a layer
            // that is still to come, and lists one that has come later.
            match self.parts.memory.has(name) {
                Ok(Has::All) => {
                    tracing::info!(layer = %name, took_ms = layer.since.elapsed().as_millis(), "all of a layer of memory machines run over is here");
                    came.extend(machines.iter().cloned());
                    return false;
                }
                // Forgotten, with the machine that lay on it.
                Ok(Has::None) => return false,
                Ok(Has::Some) => {}
                Err(error) => {
                    tracing::warn!(layer = %name, "the host module does not say whether all of a layer of memory is here: it is asked again: {error:#}");
                    return true;
                }
            }
            let this = std::slice::from_ref(name);
            let heard = &self.parts.link.heard;
            if let Some((_, why)) = heard.failure(&|order| order.brings(this)) {
                layer.failed = layer.failed.saturating_add(1);
                let pause = pause(layer.failed);
                tracing::warn!(layer = %name, ?machines, failed = layer.failed, again_in_ms = pause.as_millis(), "a layer of memory machines run over did not come: what of them needs its pages waits, and it is ordered again: {why}");
                layer.why = why;
                layer.again_at = Some(now + pause);
            }
            // Told coming, it is on its way whoever ordered it: an earlier run
            // of this worker, say. Ordered again, it would come anew only once
            // that bring has ended, and no other machine start over it until
            // then.
            if heard.read(|heard| heard.coming.contains(name))
                || !heard.unanswered(&|order| order.brings(this)).is_empty()
            {
                return true;
            }
            match layer.again_at.map(|at| at.saturating_duration_since(now)) {
                Some(pause) if !pause.is_zero() => next = next.min(pause),
                _ => {
                    layer.again_at = None;
                    again.insert(name.clone());
                }
            }
            true
        });
        // One that comes again after a failure is no trouble any more.
        let coming = self.parts.link.heard.read(|heard| heard.coming.clone());
        let failing: BTreeMap<MachineId, String> = layers
            .iter()
            .filter(|(name, layer)| layer.failed > 0 && !coming.contains(*name))
            .flat_map(|(name, layer)| {
                let machines = over.get(name).into_iter().flatten();
                machines.map(|id| (id.clone(), layer.why.clone()))
            })
            .collect();
        let waits: BTreeSet<&MachineId> = layers
            .keys()
            .filter_map(|name| over.get(name))
            .flatten()
            .collect();
        crate::metered::memory_to_come(waits.len());
        for id in came.iter().filter(|id| !waits.contains(id)) {
            tracing::info!(%id, "all of the machine's memory is here");
        }
        let over_now: Vec<MachineId> = said
            .iter()
            .filter(|id| !failing.contains_key(*id))
            .cloned()
            .collect();
        *said = failing.keys().cloned().collect();
        let some = !layers.is_empty();
        drop(guard);
        for id in &over_now {
            waiting::over(id, waiting::Source::Memory);
        }
        for (id, why) in failing {
            waiting::says(
                &id,
                waiting::Source::Memory,
                format!(
                    "part of its memory has not come from the pool yet, and what of it needs that part waits: it is asked for again ({why})"
                ),
            );
        }
        for layers in self.by_region(again) {
            let ordered = layers.iter().map(|layer| (layer.clone(), now));
            lock(&self.bringing).extend(ordered);
            self.parts.link.order(Order::Bring {
                layers,
                ahead: true,
            });
        }
        some.then_some(next)
    }

    /// Those of `layers` that each region held here lies on, its newest last,
    /// and each layer once: they are ordered as they were when the machine
    /// started, since what it needs first is at the front of the last.
    pub(super) fn by_region(&self, layers: BTreeSet<MemoryLayerName>) -> Vec<Vec<MemoryLayerName>> {
        let mut left = layers;
        let held = lock(&self.held);
        let regions = held.0.values().flat_map(|machine| &machine.regions);
        regions
            .map(|region| {
                let under = region.under.iter().filter(|layer| left.remove(*layer));
                under.cloned().collect::<Vec<_>>()
            })
            .filter(|layers| !layers.is_empty())
            .collect()
    }
}
