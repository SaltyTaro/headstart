//! What a machine works with, once it has loaded what it was booted for.
//!
//! The host module notes the pages a machine touches first since its boot,
//! and no more once it has as many as it keeps. A machine that loads more
//! than that leaves nothing there of what it does from then on, and would
//! wait for each page of that as it wakes for the first time. So one whose
//! notes are full is looked at until it has settled: a few times in a row it
//! has touched next to nothing it never had, and kept no processor busy. Then
//! its memory is unmapped and its notes begin afresh, and say what it works
//! with.
//!
//! That is over with the first point it is held still for: what it touches
//! as it goes on from there is what it needs as it starts from the next.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant};

use tokio::sync::oneshot;

use super::{
    Cluster, HeldRegion, Processes, Shared, blocking, goes_ahead_most, lock, module_calls,
};
use crate::memory::PAGE;
use crate::names::{MachineId, NodeName, RegionName};
use crate::state::{Machine, Phase};

/// From one look at a machine to the next, at least.
#[cfg(not(test))]
pub(super) const LOOKS: Duration = Duration::from_secs(1);
/// Only a test that says so has its machines looked at.
#[cfg(test)]
pub(super) const LOOKS: Duration = Duration::from_secs(3600);

/// A machine is looked at the less often the longer its notes have gone on:
/// after this part of that time, and after so many looks' time at most.
const PART: u32 = 256;
const LOOKS_MOST: u32 = 60;

/// In how many looks' time it would fill its notes, at least, at the pace at
/// which a machine that has settled touches what it never had: that is 1 MiB
/// a second of a large one, and 256 KiB of one of up to 2 GiB.
const FILLS_IN: u32 = 256;

/// The part of one processor that it keeps busy, at most. One that does next
/// to nothing takes a tenth of it in some seconds, and a fifth in others.
const QUIET: u32 = 4;

/// So many times in a row it has to be found like that: one that loads waits
/// for its disk now and then, or for whoever sends it what it loads.
const IN_A_ROW: u32 = 3;

/// For how many looks' time its notes go on at least once it has settled:
/// what it works with may be more than is noted, and fills them soon. Four
/// times as long after each, up to the most.
const KEPT_FIRST: u32 = 10;
const KEPT_MOST: u32 = 640;

/// What is taken for a look at a machine.
pub(super) type Turn = Arc<tokio::sync::Mutex<()>>;

/// What the looks at a machine found so far.
pub(super) struct Looks {
    /// When its notes began.
    begun: Instant,
    /// For how long from then on its memory is not unmapped.
    kept: Duration,
    /// Of one that loads, what the last look found.
    pub(super) loads: Option<Loads>,
    /// Whether this worker found it running as it started: of what was noted
    /// before then, it knows only what the host module still has.
    found: bool,
}

/// A look at a machine that loads.
pub(super) struct Loads {
    pub(super) at: Instant,
    /// How long processors had worked for it until then.
    pub(super) worked: Duration,
    /// How many looks in a row, this one the last, found it quiet.
    pub(super) quiet: u32,
}

impl Looks {
    pub(super) fn new(found: bool) -> Self {
        Self {
            begun: Instant::now(),
            kept: Duration::ZERO,
            loads: None,
            found,
        }
    }

    /// How long it is until the next look when nothing makes that sooner.
    fn pause(&self, looks: Duration) -> Duration {
        (self.begun.elapsed() / PART).clamp(looks, looks * LOOKS_MOST)
    }
}

/// Whether `machine` runs on `node`, and is not on its way to another.
pub(super) fn runs_on(machine: &Machine, node: &NodeName) -> bool {
    machine.phase == Phase::Running && machine.moving.is_none() && machine.on.as_ref() == Some(node)
}

impl<C: Cluster, P: Processes> Shared<C, P> {
    /// Has what `id` touches noted from now on, which has just booted, its vmm
    /// listening on `socket`, and looks at it from then on; a look at an
    /// earlier boot of it ends before. Tells when its notes have begun: they
    /// do so too when nobody waits for that any more.
    pub(super) fn has_booted(
        self: &Arc<Self>,
        id: &MachineId,
        socket: PathBuf,
    ) -> oneshot::Receiver<()> {
        let turn = Turn::default();
        let begins = Arc::clone(&turn)
            .try_lock_owned()
            .expect("nobody else has it yet");
        let before = lock(&self.settling).insert(id.clone(), Arc::clone(&turn));
        let (tells, told) = oneshot::channel();
        let (shared, id) = (Arc::clone(self), id.clone());
        tokio::spawn(async move {
            if let Some(before) = before {
                let _over = before.lock().await;
            }
            shared.touched_afresh(&id, true).await;
            drop(begins);
            let _ = tells.send(());
            let (pause, shared) = (shared.looks, Arc::downgrade(&shared));
            look_at(shared, id, socket, turn, Looks::new(false), pause).await;
        });
        told
    }

    /// Looks on at `id`, which this worker found running as it started, as
    /// the `nth` machine, its vmm listening on `socket`. They are not all
    /// looked at at once.
    pub(super) fn look_on(self: &Arc<Self>, id: &MachineId, socket: PathBuf, nth: usize) {
        let turn = Turn::default();
        lock(&self.settling).insert(id.clone(), Arc::clone(&turn));
        let nth = u32::try_from(nth).unwrap_or_default() % LOOKS_MOST;
        let (pause, shared) = (self.looks * (nth + 1), Arc::downgrade(self));
        let looks = Looks::new(true);
        tokio::spawn(look_at(shared, id.clone(), socket, turn, looks, pause));
    }

    /// Looks at `id` no more. Nothing changes what is noted of it once this is
    /// over but whoever asked for that.
    pub(super) async fn look_no_more(&self, id: &MachineId) {
        let turn = lock(&self.settling).remove(id);
        if let Some(turn) = turn {
            let _over = turn.lock().await;
        }
    }

    /// One look. Says when the next is, or that there is none: the machine is
    /// not here any more, or was held still for a point.
    pub(super) async fn look(
        &self,
        id: &MachineId,
        socket: &Path,
        looks: &mut Looks,
    ) -> anyhow::Result<Option<Duration>> {
        let held = lock(&self.held).0.get(id).cloned().unwrap_or_default();
        let regions = held.regions;
        let state = self.parts.cluster.state();
        let machine = state.machines.get(id);
        if regions.is_empty()
            || regions.iter().any(|region| !region.under.is_empty())
            // Nor is one looked at that does not tell when it has booted.
            || machine.is_some_and(|machine| machine.begin.is_none())
        {
            return Ok(None);
        }
        if !machine.is_some_and(|machine| runs_on(machine, &self.node())) {
            if looks.loads.is_none() {
                return Ok(Some(looks.pause(self.looks)));
            }
            // How little it did while it was held still says nothing of it.
            looks.loads = Some(self.loads(socket).await?);
            return Ok(Some(self.looks));
        }
        let memory = &self.parts.memory;
        let names: Vec<RegionName> = regions.iter().map(|region| region.name.clone()).collect();
        let noted = module_calls::noted(memory, names.clone()).await?;
        let Some(last) = &looks.loads else {
            let mut each = noted.iter().zip(&regions);
            let full = each.any(|((_, places), region)| *places >= goes_ahead_most(region.size));
            if !full && !(looks.found && self.holds_more_than_noted(&regions).await?) {
                looks.found = false;
                return Ok(Some(looks.pause(self.looks)));
            }
            let loads = self.loads(socket).await?;
            // It goes behind what is noted from now on.
            for ((mut pages, _), region) in noted.into_iter().zip(&regions) {
                let mut before = lock(&self.touched_before);
                pages.extend(before.remove(&region.name).into_iter().flatten());
                pages.truncate(goes_ahead_most(region.size));
                before.insert(region.name.clone(), pages);
            }
            module_calls::touched_afresh(memory, names, false).await?;
            (looks.found, looks.loads) = (false, Some(loads));
            return Ok(Some(self.looks));
        };
        let mut now = self.loads(socket).await?;
        let since = now.at.saturating_duration_since(last.at);
        let new: usize = noted.iter().map(|(pages, _)| pages.len()).sum();
        let most: usize = regions
            .iter()
            .map(|region| goes_ahead_most(region.size))
            .sum();
        let slowly = since.as_nanos() * most as u128
            >= self.looks.as_nanos() * u128::from(FILLS_IN) * new as u128;
        if slowly && now.worked.saturating_sub(last.worked) <= since / QUIET {
            now.quiet = last.quiet + 1;
        }
        let settled = now.quiet >= IN_A_ROW && looks.begun.elapsed() >= looks.kept;
        // One machine at a time is unmapped for this. No other waits for that,
        // nor does whoever wants to hold it still: it is looked at again.
        let one = settled.then(|| self.settles.try_lock().ok()).flatten();
        module_calls::touched_afresh(memory, names, one.is_some()).await?;
        if one.is_none() {
            let pause = match now.quiet {
                0 => looks.pause(self.looks),
                _ => self.looks,
            };
            looks.loads = Some(now);
            return Ok(Some(pause));
        }
        tracing::info!(%id, after_ms = looks.begun.elapsed().as_millis(), took_ms = now.at.elapsed().as_millis(), "the machine has loaded more than is noted, and settled: what it works with from now on is noted afresh");
        *looks = Looks {
            kept: (looks.kept * 4).clamp(self.looks * KEPT_FIRST, self.looks * KEPT_MOST),
            ..Looks::new(false)
        };
        Ok(Some(self.looks))
    }

    /// What there is to know at this moment of a machine that loads, whose vmm
    /// listens on `socket`.
    async fn loads(&self, socket: &Path) -> anyhow::Result<Loads> {
        let (processes, socket) = (Arc::clone(&self.parts.processes), socket.to_owned());
        Ok(Loads {
            worked: blocking(move || processes.worked(&socket)).await?,
            at: Instant::now(),
            quiet: 0,
        })
    }

    /// Whether the machine of `regions`, none of which lies on a layer, has
    /// touched more than is noted: what the host module has of that then may
    /// be from a moment while it loaded.
    async fn holds_more_than_noted(&self, regions: &[HeldRegion]) -> anyhow::Result<bool> {
        let memory = Arc::clone(&self.parts.memory);
        let each: Vec<_> = regions
            .iter()
            .map(|region| {
                (
                    region.own.clone(),
                    goes_ahead_most(region.size) as u64 * PAGE,
                )
            })
            .collect();
        blocking(move || {
            for (own, noted) in each {
                if memory.held(&own)? > noted {
                    return Ok(true);
                }
            }
            Ok(false)
        })
        .await
    }
}

/// Looks at `id`, the first time after `pause`, for as long as `turn` is what
/// is taken for that: not once it is to be looked at no more, or booted again.
async fn look_at<C: Cluster, P: Processes>(
    shared: Weak<Shared<C, P>>,
    id: MachineId,
    socket: PathBuf,
    turn: Turn,
    mut looks: Looks,
    mut pause: Duration,
) {
    let mut said = false;
    loop {
        tokio::time::sleep(pause).await;
        let Some(shared) = shared.upgrade() else {
            return;
        };
        let _turn = turn.lock().await;
        let still = |settling: &BTreeMap<MachineId, Turn>| {
            settling.get(&id).is_some_and(|now| Arc::ptr_eq(now, &turn))
        };
        if !still(&lock(&shared.settling)) {
            return;
        }
        match shared.look(&id, &socket, &mut looks).await {
            Ok(Some(next)) => (pause, said) = (next, false),
            Ok(None) => {
                let mut settling = lock(&shared.settling);
                if still(&settling) {
                    settling.remove(&id);
                }
                return;
            }
            Err(error) => {
                if !std::mem::replace(&mut said, true) {
                    tracing::warn!(%id, "whether the machine has settled cannot be told; it is looked at again later: {error:#}");
                }
                pause = shared.looks * LOOKS_MOST;
            }
        }
    }
}
