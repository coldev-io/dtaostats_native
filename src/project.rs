//! One projection run: load the state of a block, simulate forward, and take a
//! snapshot at each horizon.

use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

use log::{debug, warn};

use crate::report::{self, Projection, Snapshot};
use crate::rpc::{Head, Rpc};
use crate::settings::Horizon;
use crate::sim::{self, Tracker};
use crate::state::{Plan, RemoteState};
use crate::verify::{self, Aggregates, Checker, Comparison, Outcome};

/// The simulation hands control back this often: to answer the node's pings, and so
/// that the first-block check runs as soon as the chain has produced the block to
/// compare with.
const CHUNK: Duration = Duration::from_secs(3);
/// How long a run that finished within one block time waits for that block.
const CHECK_WAIT: Duration = Duration::from_secs(30);
/// A projection of at least this many blocks runs for longer than a pruning node keeps
/// the state of its start block (256 blocks by default, 51 minutes), so it takes whole
/// storage items at its start instead of trusting that it will need the same keys as
/// the last run.
const LONG_RUN_BLOCKS: u32 = 100_000;

/// A simulation in progress, starting from the real state of one block.
pub struct Trajectory {
    base: Head,
    now: Snapshot,
    state: RemoteState,
    tracker: Tracker,
    /// Blocks simulated so far.
    done: u32,
    started: Instant,
}

impl Trajectory {
    /// Loads the state of `base` for a run of `blocks` blocks, preloading `plan` if
    /// there is one.
    pub fn start(
        rpc: &mut Rpc,
        base: &Head,
        blocks: u32,
        plan: Option<&Plan>,
        max_scan_keys: usize,
    ) -> Result<Self, String> {
        let started = Instant::now();
        let mut state =
            RemoteState::new(base.hash.clone(), sim::stubbed_items(), sim::discarded_items(), max_scan_keys);
        if let Some(plan) = plan {
            let loaded = state.preload(rpc, plan).and_then(|()| match blocks >= LONG_RUN_BLOCKS {
                true => state.preload_items(rpc, plan),
                false => Ok(()),
            });
            loaded.map_err(|e| format!("cannot load the state of block {}: {e}", base.number))?;
        }
        let (now, tracker) = state.execute(rpc, || (report::snapshot(), Tracker::start()))?;
        if now.block != base.number {
            return Err(format!("the state of block {} says it is block {}", base.number, now.block));
        }
        Ok(Self { base: base.clone(), now, state, tracker, done: 0, started })
    }

    /// Simulates until `target` blocks past the base, or until `CHUNK` is used up.
    /// Returns whether the target was reached.
    fn advance(&mut self, rpc: &mut Rpc, target: u32) -> Result<bool, String> {
        let (tracker, done) = (&mut self.tracker, &mut self.done);
        let started = Instant::now();
        self.state.execute(rpc, || {
            while *done < target {
                tracker.step_block();
                *done += 1;
                if *done % 32 == 0 && started.elapsed() >= CHUNK {
                    break;
                }
            }
        })?;
        rpc.keep_alive();
        Ok(self.done >= target)
    }

    /// Simulates to each horizon in turn and hands each projection to `finished` as soon
    /// as it is reached. With a `checker`, the first simulated block is compared with the
    /// chain's as soon as the chain has produced it.
    fn run(
        &mut self,
        rpc: &mut Rpc,
        horizons: &[Horizon],
        mut checker: Option<&mut Checker>,
        max_scan_keys: usize,
        finished: &mut dyn FnMut(&Projection),
    ) -> Result<(Vec<Projection>, Option<Comparison>), String> {
        let mut projections = Vec::with_capacity(horizons.len());
        let mut first_block: Option<Aggregates> = None;
        let mut comparison = None;
        for horizon in horizons {
            loop {
                let target = if checker.is_some() && first_block.is_none() { 1 } else { horizon.blocks };
                let reached = self.advance(rpc, target)?;
                if let Some(active) = checker.as_deref_mut() {
                    match &first_block {
                        None => first_block = Some(self.state.execute(rpc, verify::aggregates)?),
                        Some(simulated) => {
                            if let Some(result) = check(active, rpc, &self.base, simulated, max_scan_keys) {
                                comparison = result;
                                checker = None;
                            }
                        }
                    }
                }
                if reached && target == horizon.blocks {
                    break;
                }
            }
            let end = self.state.execute(rpc, report::snapshot)?;
            let seconds = self.started.elapsed().as_secs_f64();
            let stats = self.state.stats();
            debug!(
                "block {}: {} blocks simulated after {seconds:.1} s; so far {} keys read singly, {} items mirrored",
                self.base.number, horizon.blocks, stats.faults, stats.mirrored_items
            );
            let mut projection = Projection::new(horizon, &self.base, &self.now, &end, &self.tracker.flows, seconds);
            projection.check = comparison.as_ref().map(|comparison| comparison.check.clone());
            finished(&projection);
            projections.push(projection);
        }
        // A run shorter than one block time ends before there is a block to compare with.
        if let (Some(active), Some(simulated)) = (checker, &first_block) {
            let deadline = Instant::now() + CHECK_WAIT;
            comparison = loop {
                match check(active, rpc, &self.base, simulated, max_scan_keys) {
                    Some(result) => break result,
                    None if Instant::now() >= deadline => break None,
                    None => std::thread::sleep(Duration::from_secs(1)),
                }
            };
        }
        for projection in &mut projections {
            projection.check = comparison.as_ref().map(|comparison| comparison.check.clone());
        }
        Ok((projections, comparison))
    }
}

/// One attempt at the first-block check. `None`: the block does not exist yet, try
/// again later. `Some(None)`: it cannot be done.
fn check(
    checker: &mut Checker,
    rpc: &mut Rpc,
    base: &Head,
    simulated: &Aggregates,
    max_scan_keys: usize,
) -> Option<Option<Comparison>> {
    let reason = match checker.check(rpc, base, simulated, max_scan_keys) {
        Ok(Outcome::Checked(comparison)) => return Some(Some(comparison)),
        Ok(Outcome::NotYet) => return None,
        Ok(Outcome::Unavailable(reason)) => reason,
        Err(error) => error.to_string(),
    };
    debug!("block {}: first-block check skipped: {reason}", base.number);
    Some(None)
}

/// What a finished run produced.
pub struct Run {
    pub chain_spec_version: u32,
    /// State of the base block.
    pub now: Snapshot,
    pub projections: Vec<Projection>,
    /// What the run cost and how its first block compared with the chain, for the log.
    pub summary: String,
}

/// Projects from `base` to each of `horizons` (shortest first) and logs one line about
/// it. `plan` is used to load the state and replaced by what this run needed. Each
/// projection is also handed to `finished` when its horizon is reached, long before
/// the run ends if longer horizons follow.
pub fn project(
    rpc: &mut Rpc,
    base: &Head,
    horizons: &[Horizon],
    plan: &mut Option<Plan>,
    checker: Option<&mut Checker>,
    max_scan_keys: usize,
    finished: &mut dyn FnMut(&Projection),
) -> Result<Run, String> {
    let before = rpc.stats();
    let chain_spec_version = spec_version(rpc, base)?;
    let longest = horizons.last().map_or(0, |horizon| horizon.blocks);
    let mut trajectory = Trajectory::start(rpc, base, longest, plan.as_ref(), max_scan_keys)?;
    let loaded = trajectory.started.elapsed();
    let outcome = trajectory.run(rpc, horizons, checker, max_scan_keys, finished);
    // Keep what the run learned about the keys it needs, even if it failed part-way:
    // the next attempt then loads them up front.
    *plan = Some(trajectory.state.plan());
    let (projections, comparison) = outcome?;

    let stats = trajectory.state.stats();
    let after = rpc.stats();
    let timings: Vec<String> =
        projections.iter().map(|p| format!("{} after {:.1} s", p.horizon.label, p.seconds)).collect();
    let timings = if timings.is_empty() { "no projection".to_string() } else { timings.join(", ") };
    let checked = match &comparison {
        Some(comparison) => format!("first block vs chain: {}", comparison.summary()),
        None => "first block not checked".into(),
    };
    let waited = after.waited - before.waited;
    let waited = if waited.is_zero() {
        String::new()
    } else {
        format!(", waiting {:.0} s at its request", waited.as_secs_f64())
    };
    let summary = format!(
        "{} subnets, state in {:.2} s; from the node {} keys in {} calls, {:.1} MiB{waited} ({} keys from the plan, {} \
         items mirrored, {} keys singly); {timings}; {checked}",
        trajectory.now.subnets.len(),
        loaded.as_secs_f64(),
        after.keys - before.keys,
        after.calls - before.calls,
        (after.bytes_in - before.bytes_in) as f64 / f64::from(1 << 20),
        stats.preloaded,
        stats.mirrored_items,
        stats.faults,
    );
    // Following the chain repeats the essentials of this in its summary lines.
    debug!("projected from block {}: {summary}", base.number);
    if let Some(comparison) = comparison.filter(|comparison| comparison.check.unexplained > 0) {
        warn!("block {}: the simulation differs from the chain where it should not:", comparison.check.block);
        for line in comparison.lines.iter().filter(|line| line.contains("UNEXPLAINED")) {
            warn!("  {line}");
        }
    }
    Ok(Run { chain_spec_version, now: trajectory.now, projections, summary })
}

/// Simulates `blocks` blocks from `base` and returns the state reached, for `verify`.
pub fn simulate(
    rpc: &mut Rpc,
    base: &Head,
    blocks: u32,
    plan: &mut Option<Plan>,
    max_scan_keys: usize,
) -> Result<Aggregates, String> {
    spec_version(rpc, base)?;
    let mut trajectory = Trajectory::start(rpc, base, blocks, plan.as_ref(), max_scan_keys)?;
    let outcome = (|| {
        while !trajectory.advance(rpc, blocks)? {}
        trajectory.state.execute(rpc, verify::aggregates)
    })();
    *plan = Some(trajectory.state.plan());
    outcome
}

/// State of `head` alone, with no simulation.
pub fn snapshot_at(
    rpc: &mut Rpc,
    head: &Head,
    plan: &mut Option<Plan>,
    max_scan_keys: usize,
) -> Result<Snapshot, String> {
    let mut state = RemoteState::new(head.hash.clone(), sim::stubbed_items(), sim::discarded_items(), max_scan_keys);
    if let Some(plan) = plan.as_ref() {
        state.preload(rpc, plan).map_err(|e| format!("cannot load the state of block {}: {e}", head.number))?;
    }
    let now = state.execute(rpc, report::snapshot)?;
    *plan = Some(state.plan());
    Ok(now)
}

/// Spec version the chain runs at `head`. Warns, once per version, if this binary
/// links another one.
pub fn spec_version(rpc: &mut Rpc, head: &Head) -> Result<u32, String> {
    static WARNED_FOR: AtomicU32 = AtomicU32::new(0);
    let chain = rpc.spec_version(&head.hash).map_err(|e| format!("cannot read the runtime version: {e}"))?;
    let linked = node_subtensor_runtime::VERSION.spec_version;
    if chain != linked && WARNED_FOR.swap(chain, Ordering::Relaxed) != chain {
        warn!(
            "block {}: the chain runs spec {chain} but this binary links spec {linked}; projections may not match \
             the chain. Rebuild against the matching subtensor tag (README, \"Merging a subtensor upgrade\")",
            head.number
        );
    }
    Ok(chain)
}
