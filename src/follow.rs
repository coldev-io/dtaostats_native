//! Following the chain: one document per block, with projections refreshed in the
//! background.
//!
//! Simulating a block takes much longer than reading one, so a projection of N blocks
//! cannot be redone for every new head. Instead each horizon has a worker thread that
//! projects from the newest head, over and over, and the main thread writes a document
//! for every head with that block's real state and the latest finished projection of
//! each horizon. A projection is therefore a little older than the document it is in;
//! the document says from which block each one started (`meta.projected_from`).

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use log::{Level, debug, info, log, warn};

use crate::project::{self, project};
use crate::report::{Projection, Report};
use crate::rpc::{Head, Rpc, RpcError};
use crate::settings::{Horizon, Settings};
use crate::state::Plan;
use crate::verify::Checker;
use crate::{NODE_TIMEOUT, load_plan, publish, save_plan};

/// Pause before reconnecting or retrying after a failure, so a node that is down is
/// not hammered.
const RETRY_PAUSE: Duration = Duration::from_secs(5);
/// How often an idle worker looks for a new head.
const HEAD_POLL: Duration = Duration::from_secs(1);
/// The chain's block time. A node that asks to wait longer than this is not waited
/// for: the block is given up and the next one tried.
const BLOCK_TIME: Duration = Duration::from_secs(12);
/// How often a trouble that lasts (the node down or rationing, a projection that keeps
/// failing) is repeated as a warning. In between it is logged at debug level, and the
/// summary lines count the documents that failed.
const REMINDER: Duration = Duration::from_secs(60);

/// What the threads share.
#[derive(Default)]
struct Shared {
    /// Latest finished projection of each horizon, by its number of blocks.
    projections: Mutex<BTreeMap<u32, Projection>>,
    /// Latest read plan of each worker. Their union is what gets saved.
    plans: Mutex<BTreeMap<usize, Plan>>,
    /// First-block checks since the last summary line, and how many of them failed.
    checks: AtomicU32,
    failed_checks: AtomicU32,
    /// When each kind of trouble was last logged as a warning.
    warned: Mutex<BTreeMap<&'static str, Instant>>,
}

impl Shared {
    /// Logs a trouble of one `kind`: as a warning when it starts and then once per
    /// `REMINDER`, whichever thread meets it.
    fn trouble(&self, kind: &'static str, message: std::fmt::Arguments) {
        let mut warned = lock(&self.warned);
        let due = warned.get(kind).is_none_or(|last| last.elapsed() >= REMINDER);
        if due {
            warned.insert(kind, Instant::now());
        }
        drop(warned);
        log!(if due { Level::Warn } else { Level::Debug }, "{message}");
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    // A panicking thread cannot leave these maps half-updated: every update is one insert.
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Splits the horizons over `workers` threads. Each horizon gets its own worker while
/// workers last; the last worker takes all that remain, in one simulation, and starts
/// its next one only when the longest of them is done.
fn groups(horizons: &[Horizon], workers: usize) -> Vec<Vec<Horizon>> {
    if horizons.is_empty() {
        return Vec::new();
    }
    let (alone, together) = horizons.split_at(workers.clamp(1, horizons.len()) - 1);
    alone.iter().map(|horizon| vec![horizon.clone()]).chain([together.to_vec()]).collect()
}

fn connect(settings: &Settings) -> Result<Rpc, RpcError> {
    Rpc::connect(&settings.node, NODE_TIMEOUT, BLOCK_TIME)
}

/// Says why the node cannot be used right now and waits before the next attempt: as
/// long as the node asked for, or a few seconds.
fn wait_after(error: &RpcError, settings: &Settings, shared: &Shared) {
    let pause = match error {
        RpcError::Busy(wait) => (*wait).max(RETRY_PAUSE),
        _ => RETRY_PAUSE,
    };
    shared.trouble("node", format_args!("{}: {error}; trying again in {} s", settings.node, pause.as_secs()));
    std::thread::sleep(pause);
}

/// Runs until the process is stopped.
pub fn follow(settings: &Settings) -> ! {
    let shared = Shared::default();
    std::thread::scope(|scope| {
        for (index, horizons) in groups(&settings.horizons, settings.workers).into_iter().enumerate() {
            let shared = &shared;
            scope.spawn(move || worker(settings, index, &horizons, shared));
        }
        write_documents(settings, &shared)
    })
}

/// What happened since the last summary line.
#[derive(Default)]
struct Tally {
    written: u32,
    failed: u32,
    skipped: usize,
    seconds: f64,
    calls: u64,
    keys: u64,
    /// Runtime version of the chain at the last block written.
    chain_spec_version: u32,
}

/// Main thread: writes one document for every new head.
fn write_documents(settings: &Settings, shared: &Shared) -> ! {
    // Keys the state snapshot reads; learned on the first block.
    let mut plan = None;
    let mut tally = Tally::default();
    let mut first = true;
    loop {
        let subscribed = connect(settings).and_then(|mut rpc| {
            rpc.subscribe_heads(settings.finalized)?;
            Ok(rpc)
        });
        let mut rpc = match subscribed {
            Ok(rpc) => rpc,
            Err(error) => {
                wait_after(&error, settings, shared);
                continue;
            }
        };
        info!(
            "following {} heads of {}; documents go to {}",
            if settings.finalized { "finalized" } else { "best" },
            settings.node,
            settings.out.display()
        );
        while !rpc.is_broken() {
            // Always the newest head: a document about an older block is of no use.
            let head = rpc.next_head().and_then(|(number, skipped)| {
                tally.skipped += skipped;
                rpc.block_at(number)
            });
            let head = match head {
                Ok(head) => head,
                Err(error) => {
                    shared.trouble("node", format_args!("cannot read the chain head: {error}"));
                    continue;
                }
            };
            match document(&mut rpc, &head, &mut plan, shared, settings) {
                Ok(cost) => {
                    tally.written += 1;
                    tally.seconds += cost.seconds;
                    tally.calls += cost.calls;
                    tally.keys += cost.keys;
                    tally.chain_spec_version = cost.chain_spec_version;
                }
                Err(message) => {
                    tally.failed += 1;
                    shared.trouble("document", format_args!("block {}: no document: {message}", head.number));
                }
            }
            if first || tally.written + tally.failed >= settings.log_every {
                summarize(&head, &std::mem::take(&mut tally), shared, settings);
                first = false;
            }
        }
        warn!("lost the node; reconnecting in {} s", RETRY_PAUSE.as_secs());
        std::thread::sleep(RETRY_PAUSE);
    }
}

/// What one document took, and the chain's runtime version at its block.
struct Cost {
    seconds: f64,
    calls: u64,
    keys: u64,
    chain_spec_version: u32,
}

/// Writes the document for `head`: its real state plus the latest projections.
fn document(
    rpc: &mut Rpc,
    head: &Head,
    plan: &mut Option<Plan>,
    shared: &Shared,
    settings: &Settings,
) -> Result<Cost, String> {
    let started = Instant::now();
    let before = rpc.stats();
    let chain_spec_version = project::spec_version(rpc, head)?;
    let now = project::snapshot_at(rpc, head, plan, settings.max_scan_keys)?;
    let projections: Vec<Projection> = lock(&shared.projections).values().cloned().collect();
    let seconds = started.elapsed().as_secs_f64();
    let report = Report::new(head, chain_spec_version, &now, &projections, &settings.horizons, seconds);
    let (path, size) = publish(settings, &report)?;
    let after = rpc.stats();
    let (calls, keys) = (after.calls - before.calls, after.keys - before.keys);
    debug!(
        "block {}: {} subnets, state in {seconds:.2} s ({calls} node calls, {keys} keys), wrote {} ({} KiB)",
        head.number,
        now.subnets.len(),
        path.display(),
        size / 1024
    );
    Ok(Cost { seconds, calls, keys, chain_spec_version })
}

/// The summary line: what was written since the last one, and how fresh and how
/// well checked the projections are.
fn summarize(head: &Head, tally: &Tally, shared: &Shared, settings: &Settings) {
    let per_block = |total: f64| if tally.written > 0 { total / f64::from(tally.written) } else { 0.0 };
    let projections = lock(&shared.projections);
    let ages: Vec<String> = settings
        .horizons
        .iter()
        .map(|horizon| match projections.get(&horizon.blocks) {
            Some(projection) => {
                format!("{} from {} ({:.0} s)", horizon.label, projection.from.number, projection.seconds)
            }
            None => format!("{} not yet", horizon.label),
        })
        .collect();
    let checks = shared.checks.swap(0, Ordering::Relaxed);
    let failed_checks = shared.failed_checks.swap(0, Ordering::Relaxed);
    // Repeated on every line while it lasts: the projections may be wrong until the rebuild.
    let (chain, linked) = (tally.chain_spec_version, node_subtensor_runtime::VERSION.spec_version);
    let mismatch = if tally.written == 0 || chain == linked {
        String::new()
    } else {
        format!(" [chain runs spec {chain}, this binary links {linked}]")
    };
    info!(
        "block {}: {} written, {} skipped, {} failed; per block {:.2} s, {:.1} node calls, {:.0} keys; projections: \
         {}; first-block checks: {checks} made, {failed_checks} failed{mismatch}",
        head.number,
        tally.written,
        tally.skipped,
        tally.failed,
        per_block(tally.seconds),
        per_block(tally.calls as f64),
        per_block(tally.keys as f64),
        if ages.is_empty() { "none".to_string() } else { ages.join(", ") },
    );
}

/// Worker thread: projects `horizons` from the newest head, again and again.
fn worker(settings: &Settings, index: usize, horizons: &[Horizon], shared: &Shared) -> ! {
    let mut plan = load_plan(&settings.out);
    // On a first start nobody knows yet which keys a projection reads. Only the first
    // worker finds out, key by key; the others wait for what it learned.
    while plan.is_none() && index > 0 {
        std::thread::sleep(HEAD_POLL);
        let plans = lock(&shared.plans);
        plan = (!plans.is_empty()).then(|| Plan::union(plans.values()));
    }
    let mut checker = settings.check.then(Checker::default);
    let mut connection: Option<Rpc> = None;
    let mut last_base = None;
    loop {
        let rpc = match &mut connection {
            Some(rpc) if !rpc.is_broken() => rpc,
            slot => match connect(settings) {
                Ok(rpc) => slot.insert(rpc),
                Err(error) => {
                    wait_after(&error, settings, shared);
                    continue;
                }
            },
        };
        let base = match rpc.head(settings.finalized) {
            Ok(base) if Some(base.number) != last_base => base,
            Ok(_) => {
                std::thread::sleep(HEAD_POLL);
                continue;
            }
            Err(error) => {
                wait_after(&error, settings, shared);
                continue;
            }
        };
        // A horizon is published when it is reached, not when the longest of the run is.
        let mut publish = |projection: &Projection| {
            lock(&shared.projections).insert(projection.horizon.blocks, projection.clone());
        };
        let outcome = project(rpc, &base, horizons, &mut plan, checker.as_mut(), settings.max_scan_keys, &mut publish);
        if let Some(plan) = &plan {
            let mut plans = lock(&shared.plans);
            plans.insert(index, plan.clone());
            save_plan(&settings.out, &Plan::union(plans.values()));
        }
        match outcome {
            Ok(run) => {
                last_base = Some(base.number);
                if let Some(check) = run.projections.first().and_then(|projection| projection.check.as_ref()) {
                    shared.checks.fetch_add(1, Ordering::Relaxed);
                    shared.failed_checks.fetch_add(u32::from(!check.ok), Ordering::Relaxed);
                }
                // Once more, now that every projection carries the result of the check.
                let mut latest = lock(&shared.projections);
                latest.extend(run.projections.into_iter().map(|projection| (projection.horizon.blocks, projection)));
            }
            Err(message) => {
                let pause = RETRY_PAUSE.as_secs();
                shared.trouble(
                    "projection",
                    format_args!("projection from block {}: {message}; trying again in {pause} s", base.number),
                );
                std::thread::sleep(RETRY_PAUSE);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn horizons_are_split_over_workers() {
        let horizons: Vec<Horizon> = [("1d", 7200), ("1w", 50_400), ("4w", 201_600)]
            .map(|(label, blocks)| Horizon { label: label.into(), blocks })
            .to_vec();
        let labels = |workers| -> Vec<Vec<String>> {
            groups(&horizons, workers).iter().map(|group| group.iter().map(|h| h.label.clone()).collect()).collect()
        };
        assert_eq!(labels(1), [vec!["1d", "1w", "4w"]]);
        assert_eq!(labels(2), [vec!["1d"], vec!["1w", "4w"]]);
        assert_eq!(labels(3), [vec!["1d"], vec!["1w"], vec!["4w"]]);
        // More workers than horizons, or none: one group per horizon at most, and at least one.
        assert_eq!(labels(8).len(), 3);
        assert_eq!(labels(0).len(), 1);
        // Without horizons there is nothing to project and no worker.
        assert!(groups(&[], 3).is_empty());
    }
}
