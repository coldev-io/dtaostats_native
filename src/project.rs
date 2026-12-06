//! Projections: each scenario runs the runtime forward from the newest
//! snapshot, publishes every horizon as soon as it is reached, then starts
//! again from the snapshot that is newest by then.
//!
//! Running `block_step` block by block is exact but not cheap (tens of
//! milliseconds per block on mainnet, most of it in epochs and in the swap
//! pallet's big-number math), so four weeks take hours. The current state is
//! reported on every block anyway (see `main.rs`); projections follow at the
//! speed the runtime allows, each horizon labelled with the block it starts
//! from.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::mpsc::Sender;
use std::sync::{Arc, Condvar, Mutex};

use anyhow::Result;

use crate::names;
use crate::rpc::Rpc;
use crate::sim::{self, BLOCKS_PER_DAY, Run, Scenario, SubnetSample};
use crate::state::{self, Plan, Snapshot};

/// Horizons (in days) as report keys and blocks. 1, 7 and 28 days keep the
/// names the page reads (`day`, `week`, `four_weeks`); others are `<n>d`.
pub fn horizons(days: &[u64]) -> Vec<(String, u64)> {
    let mut out: Vec<(String, u64)> = days
        .iter()
        .filter(|d| **d > 0)
        .map(|&d| {
            let name = match d {
                1 => "day".to_string(),
                7 => "week".to_string(),
                28 => "four_weeks".to_string(),
                _ => format!("{d}d"),
            };
            (name, d * BLOCKS_PER_DAY)
        })
        .collect();
    out.sort_by_key(|(_, blocks)| *blocks);
    out.dedup();
    out
}

/// Rounds of the horizon probe before day one.
const PROBE_ROUNDS: usize = 6;

/// One subnet's projected change over a horizon.
#[derive(Clone, Copy, Debug)]
pub struct Change {
    /// Price at the horizon over price at the start of the run.
    pub price_ratio: f64,
    /// Nominator yield over the horizon (0.01 = 1 %).
    pub growth: f64,
}

/// A horizon reached by one run.
#[derive(Clone, Debug)]
pub struct Horizon {
    /// Snapshot block the run started from.
    pub from_block: u64,
    pub changes: BTreeMap<u16, Change>,
}

impl Horizon {
    fn new(from_block: u64, start: &BTreeMap<u16, SubnetSample>, end: &BTreeMap<u16, SubnetSample>) -> Self {
        let changes = end
            .iter()
            .filter_map(|(id, e)| {
                let s = start.get(id)?;
                let price_ratio = if s.price > 0.0 { e.price / s.price } else { f64::NAN };
                Some((*id, Change { price_ratio, growth: e.staker_growth.exp_m1() }))
            })
            .collect();
        Self { from_block, changes }
    }
}

/// The newest result for each scenario and horizon.
#[derive(Clone, Debug, Default)]
pub struct Projections {
    pub by_scenario: BTreeMap<&'static str, BTreeMap<String, Horizon>>,
}

impl Projections {
    pub fn get(&self, scenario: &str, horizon: &str) -> Option<&Horizon> {
        self.by_scenario.get(scenario)?.get(horizon)
    }

    /// Whether every horizon of every scenario was computed from `block` or later.
    pub fn complete_since(&self, block: u64, scenarios: usize, horizons: &[(String, u64)]) -> bool {
        self.by_scenario.len() == scenarios
            && self
                .by_scenario
                .values()
                .all(|h| horizons.iter().all(|(name, _)| h.get(name).is_some_and(|x| x.from_block >= block)))
    }
}

/// What the main loop and the scenario workers share.
pub struct Shared {
    snapshot: Mutex<Option<Arc<Snapshot>>>,
    new_snapshot: Condvar,
    pub projections: Mutex<Projections>,
    /// State only long runs need, on top of the snapshot's plan (the basket
    /// flush alone visits ~300k entries over a day): loaded once per run,
    /// not on every block. Learned like the main plan and kept on disk.
    extra: Mutex<Plan>,
    extra_path: PathBuf,
    /// The newest snapshot with that state loaded: prepared by the first
    /// worker to get there, reused by the other (both scenarios need the
    /// same state; loading it once halves the load on the node).
    prepared: Mutex<Option<Arc<Snapshot>>>,
}

impl Shared {
    pub fn new(extra_path: PathBuf) -> Result<Self> {
        Ok(Self {
            snapshot: Mutex::default(),
            new_snapshot: Condvar::new(),
            projections: Mutex::default(),
            extra: Mutex::new(Plan::load(&extra_path)?),
            extra_path,
            prepared: Mutex::default(),
        })
    }

    pub fn publish_snapshot(&self, snap: Arc<Snapshot>) {
        *self.snapshot.lock().expect("snapshot lock") = Some(snap);
        self.new_snapshot.notify_all();
    }

    /// The newest snapshot after `block`, waiting for one if needed.
    fn snapshot_after(&self, block: u64) -> Arc<Snapshot> {
        let mut slot = self.snapshot.lock().expect("snapshot lock");
        loop {
            if let Some(snap) = slot.as_ref().filter(|s| s.block > block) {
                return snap.clone();
            }
            slot = self.new_snapshot.wait(slot).expect("snapshot lock");
        }
    }

    fn learn(&self, gaps: &crate::ext::Gaps) {
        let mut extra = self.extra.lock().expect("extra plan lock");
        if extra.absorb(gaps) > 0 {
            if let Err(err) = extra.save(&self.extra_path) {
                log::warn!("saving {}: {err:#}", self.extra_path.display());
            }
        }
    }
}

/// `latest` with what long runs need loaded on top: the projection plan, then
/// whatever `sim::horizon_probe` reads (every epoch and the whole basket queue
/// at once), round by round. Done once per snapshot for both scenarios.
fn prepare(latest: &Arc<Snapshot>, rpc: &mut Rpc, shared: &Shared) -> Option<Arc<Snapshot>> {
    let mut prepared = shared.prepared.lock().expect("prepared lock");
    if let Some(snap) = prepared.as_ref().filter(|s| s.block == latest.block) {
        return Some(snap.clone());
    }
    let mut snap = (**latest).clone();
    let extra = shared.extra.lock().expect("extra plan lock").clone();
    if !extra.is_empty() {
        if let Err(err) = snap.load(rpc, &extra.keys, &extra.prefixes) {
            log::warn!("loading the projection plan failed: {err:#}");
            return None;
        }
    }
    for round in 1..=PROBE_ROUNDS {
        let gaps = state::probing(|| sim::horizon_probe(&snap));
        if gaps.is_empty() {
            break;
        }
        log::info!(
            "long runs need {} entries and {} prefixes more ({}); loading them (round {round})",
            gaps.missing.len(),
            gaps.iterated.len(),
            names::summary(&names::tally(gaps.missing.iter().chain(&gaps.iterated)), 4)
        );
        shared.learn(&gaps);
        if let Err(err) = snap.load(rpc, &gaps.missing, &gaps.iterated) {
            log::warn!("loading failed: {err:#}");
            return None;
        }
    }
    let snap = Arc::new(snap);
    *prepared = Some(snap.clone());
    Some(snap)
}

/// Prepare a run from `latest` (see `prepare`) and run day one without the
/// node. If that read anything not loaded, it is learned, loaded into the
/// same snapshot and day one runs again, this time with the node attached
/// from the start, so the run is exact. Public nodes keep a block's state for
/// less than an hour: if it is already gone, `None` tells the caller to start
/// over from a newer snapshot.
fn start_run(
    scenario: Scenario,
    latest: &Arc<Snapshot>,
    rpc: &mut Rpc,
    shared: &Shared,
) -> Option<(Run, BTreeMap<u16, SubnetSample>)> {
    let name = scenario.name();
    let snap = prepare(latest, rpc, shared)?;
    let mut run = Run::new(&snap, scenario);
    run.keep_actors_alive();
    let day = state::probing(|| run.advance_to(BLOCKS_PER_DAY));
    if let (Ok(day), true) = (&day, run.gaps().is_empty()) {
        let day = day.clone();
        run.fetch_from(snap.source(rpc));
        return Some((run, day));
    }
    let gaps = run.take_gaps();
    log::info!(
        "{name}: day one read {} entries and {} prefixes that were not loaded ({}); loading them, running it again",
        gaps.missing.len(),
        gaps.iterated.len(),
        names::summary(&names::tally(gaps.missing.iter().chain(&gaps.iterated)), 4)
    );
    shared.learn(&gaps);
    let mut more = (*snap).clone();
    if let Err(err) = more.load(rpc, &gaps.missing, &gaps.iterated) {
        log::info!("{name}: the node no longer has block {} ({err:#}); starting over from a newer block", snap.block);
        return None;
    }
    let mut run = Run::new(&more, scenario);
    run.keep_actors_alive();
    run.fetch_from(more.source(rpc));
    match run.advance_to(BLOCKS_PER_DAY) {
        Ok(day) => Some((run, day)),
        Err(e) => {
            log::error!("{name}: the runtime failed ({e}); starting over from a newer block");
            None
        }
    }
}

/// A scenario worker: runs from the newest snapshot through every horizon,
/// publishing each, and starts again. With `once`, stops after one run.
pub fn work(
    scenario: Scenario,
    horizons: Vec<(String, u64)>,
    mut rpc: Rpc,
    shared: Arc<Shared>,
    events: Sender<()>,
    once: bool,
) {
    let mut last = 0;
    loop {
        let snap = shared.snapshot_after(last);
        last = snap.block;
        log::info!("{}: projecting from block {}", scenario.name(), snap.block);
        let Some((mut run, day)) = start_run(scenario, &snap, &mut rpc, &shared) else {
            continue;
        };
        let start = run.start().clone();
        for (name, blocks) in &horizons {
            let blocks = *blocks;
            let end = if blocks == BLOCKS_PER_DAY {
                day.clone()
            } else if blocks < BLOCKS_PER_DAY {
                continue; // day one has passed it already
            } else {
                match run.advance_to(blocks) {
                    Ok(end) => end,
                    Err(e) => {
                        log::error!("{}: the runtime failed ({e}); starting over from a newer block", scenario.name());
                        break;
                    }
                }
            };
            let horizon = Horizon::new(snap.block, &start, &end);
            shared
                .projections
                .lock()
                .expect("projections lock")
                .by_scenario
                .entry(scenario.name())
                .or_default()
                .insert(name.clone(), horizon);
            log::info!(
                "{}: {name} from block {} done after {:.0} s ({} node calls while running)",
                scenario.name(),
                snap.block,
                run.seconds(),
                run.fetches()
            );
            if run.fetch_failures() > 0 {
                log::warn!(
                    "{}: {} reads could not be fetched (the node no longer has block {}); this run may be slightly off",
                    scenario.name(),
                    run.fetch_failures(),
                    snap.block
                );
            }
            if events.send(()).is_err() {
                return;
            }
        }
        shared.learn(&run.take_gaps());
        if once {
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn horizons_keep_the_page_names() {
        let h = horizons(&[28, 1, 7, 3, 7]);
        let names: Vec<&str> = h.iter().map(|(n, _)| n.as_str()).collect();
        assert_eq!(names, ["day", "3d", "week", "four_weeks"]);
        assert_eq!(h[3].1, 28 * BLOCKS_PER_DAY);
    }
}
