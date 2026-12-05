//! Follow the chain: import every finalized block by executing it natively on the
//! loaded state, exactly like a node does, and recompute the metrics after each one.
//!
//! `Executive::execute_block` checks the resulting storage root against the header, so
//! every block also proves that the state (and the runtime build) matches the chain.
//! A node is only asked for block bodies, a few hundred bytes to kilobytes per block.

use std::{
    panic::AssertUnwindSafe,
    path::PathBuf,
    sync::{Arc, Mutex},
    thread::JoinHandle,
    time::{Duration, Instant},
};

use codec::Decode;
use node_subtensor_runtime::{Block, Executive, Header, UncheckedExtrinsic, VERSION};
use serde::Deserialize;
use sp_core::{Bytes, H256};
use sp_runtime::DigestItem;
use substrate_rpc_client::{ClientT, WsClient, rpc_params, ws_client};

use crate::{
    chain::{self, Ext, StateArgs},
    flat::{self, FlatExt},
    metrics, report,
    sim::{self, Forecast, Scenario},
};

#[derive(Deserialize)]
struct RpcSignedBlock {
    block: RpcBlock,
}
#[derive(Deserialize)]
struct RpcBlock {
    header: Header,
    extrinsics: Vec<Bytes>,
}

/// Fetch block `hash` in the form the runtime imports it: the author's seal is not part
/// of what the runtime computes, so it is removed from the digest (as the node does).
pub async fn fetch_block(client: &WsClient, hash: H256) -> Result<Block, String> {
    let signed: RpcSignedBlock = client
        .request("chain_getBlock", rpc_params![hash])
        .await
        .map_err(|e| format!("chain_getBlock {hash:?}: {e}"))?;
    let mut header = signed.block.header;
    header.digest.logs.retain(|d| !matches!(d, DigestItem::Seal(..)));
    let extrinsics = signed
        .block
        .extrinsics
        .iter()
        .map(|x| UncheckedExtrinsic::decode(&mut &x[..]).map_err(|e| e.to_string()))
        .collect::<Result<_, _>>()?;
    Ok(Block { header, extrinsics })
}

fn panic_text(e: Box<dyn std::any::Any + Send>) -> String {
    e.downcast_ref::<String>()
        .cloned()
        .or_else(|| e.downcast_ref::<&str>().map(|s| s.to_string()))
        .unwrap_or_else(|| "panic".into())
}

/// Execute `block` on `ext` (state root, digest and extrinsics root are checked by the
/// runtime) and make it the new head.
pub fn import(ext: &mut Ext, block: Block) -> Result<(), String> {
    let number = block.header.number;
    let header = block.header.clone();
    ext.execute_with(|| {
        std::panic::catch_unwind(AssertUnwindSafe(|| Executive::execute_block(block)))
    })
    .map_err(|e| format!("block #{number} does not reproduce: {}", panic_text(e)))?;
    ext.commit_all()?;
    ext.header = header;
    Ok(())
}

async fn block_hash(client: &WsClient, number: u32) -> Result<H256, String> {
    client
        .request::<Option<H256>, _>("chain_getBlockHash", rpc_params![number])
        .await
        .map_err(|e| e.to_string())?
        .ok_or(format!("block {number} not found"))
}

async fn spec_version_at(client: &WsClient, hash: H256) -> Result<u64, String> {
    let v: serde_json::Value = client
        .request("state_getRuntimeVersion", rpc_params![hash])
        .await
        .map_err(|e| e.to_string())?;
    Ok(v["specVersion"].as_u64().unwrap_or_default())
}

/// Why following stopped: the node did not answer (retry), a block did not reproduce
/// (stop), or the chain moved to a runtime this build does not embed (freeze the output
/// until the tool is rebuilt).
enum Failure {
    Rpc(String),
    Fatal(String),
    Upgrade(u64),
}

impl From<Failure> for String {
    fn from(f: Failure) -> String {
        match f {
            Failure::Rpc(e) | Failure::Fatal(e) => e,
            Failure::Upgrade(spec) => chain::spec_mismatch(spec),
        }
    }
}

/// Import blocks `ext.header.number + 1 ..= to`. Returns the hash of the last one.
async fn import_range(client: &WsClient, ext: &mut Ext, to: u32) -> Result<H256, Failure> {
    let mut last = H256::zero();
    for number in ext.header.number + 1..=to {
        let hash = block_hash(client, number).await.map_err(Failure::Rpc)?;
        let block = fetch_block(client, hash).await.map_err(Failure::Rpc)?;
        let (txs, t) = (block.extrinsics.len(), Instant::now());
        import(ext, block).map_err(Failure::Fatal)?;
        log::info!("imported #{number} ({txs} extrinsics) in {:.0?}, state root matches", t.elapsed());
        last = hash;
    }
    Ok(last)
}

/// `verify`: load the full state at a block and import the following `blocks` blocks.
pub async fn verify(state: StateArgs, blocks: u32) -> Result<(), String> {
    let (mut ext, _) = chain::load(&StateArgs { full: true, ..state.clone() }).await?;
    let client = ws_client(&state.rpc).await?;
    let to = ext.header.number + blocks;
    let t = Instant::now();
    import_range(&client, &mut ext, to).await.map_err(String::from)?;
    log::info!("{blocks} blocks reproduced bit for bit in {:.1?}", t.elapsed());
    Ok(())
}

/// The forecast being published, and the runs in flight.
#[derive(Default)]
pub struct ForecastSlot {
    /// The configured horizons (they name the forecast keys, filled or not).
    pub horizons: Vec<sim::Horizon>,
    /// The newest complete forecast (every horizon, every scenario, one run).
    pub forecast: Option<Forecast>,
    /// Until a complete forecast exists: the horizons the newest run has finished so far
    /// (the others `null`). Never shown once `forecast` is set.
    pub partial: Option<Forecast>,
    /// Runs in flight by start block: when they started and how far they are.
    pub runs: std::collections::BTreeMap<u64, report::RunProgress>,
    /// Bumped whenever the shown forecast changes.
    pub version: u64,
}

impl ForecastSlot {
    /// What the output shows: the complete forecast, else the first run's horizons so far.
    fn shown(&self) -> Option<&Forecast> {
        self.forecast.as_ref().or(self.partial.as_ref())
    }
}

/// Run the scenarios on a flat copy of the current state in a background thread. Until
/// a complete forecast exists, each horizon is shown as soon as all scenarios have
/// reached it (the others stay `null`, and the meta says so). From then on only complete
/// forecasts are shown: a finished run replaces the shown one (if it starts from a newer
/// block) in one piece, and is saved to `saved`.
fn start_forecast(
    ext: &mut Ext,
    horizons: Vec<sim::Horizon>,
    actors: sim::Actors,
    steps: sim::Steps,
    slot: Arc<Mutex<ForecastSlot>>,
    saved: PathBuf,
) -> Result<JoinHandle<()>, String> {
    let t = Instant::now();
    let base = flat::base_from(ext)?;
    let header = ext.header.clone();
    let from = u64::from(header.number);
    log::info!(
        "forecast from #{from} started, time steps {} ({} keys copied in {:.1?})",
        steps.label(),
        base.len(),
        t.elapsed()
    );
    let label = steps.label();
    slot.lock().expect("not poisoned").runs.insert(
        from,
        report::RunProgress { from_block: from, started: Instant::now(), simulated: 0, steps: label.clone() },
    );
    Ok(std::thread::spawn(move || {
        let t = Instant::now();
        let longest = horizons.last().map_or(0, |h| h.blocks);
        let progress = |simulated: u32| {
            let mut slot = slot.lock().expect("not poisoned");
            match slot.runs.get_mut(&from) {
                // each scenario reports when the slowest one passes a mark: log it once
                Some(run) if run.simulated < simulated => run.simulated = simulated,
                _ => return,
            }
            let eta = report::eta_seconds(t.elapsed().as_secs_f64(), simulated, longest);
            log::info!(
                "forecast from #{from}: {:.2} of {:.0} days simulated after {:.1} min, done in ~{}",
                f64::from(simulated) / f64::from(sim::BLOCKS_PER_DAY),
                f64::from(longest) / f64::from(sim::BLOCKS_PER_DAY),
                t.elapsed().as_secs_f64() / 60.0,
                eta.map_or("?".into(), |s| format!("{:.0} min", s / 60.0))
            );
        };
        let reached_horizon = |runs: &[sim::Trajectory]| {
            let reached = runs.iter().filter_map(|r| r.samples.keys().max()).min().copied().unwrap_or(0);
            let name = horizons.iter().find(|h| h.blocks == reached).map_or("?", |h| h.label.as_str());
            log::info!("forecast from #{from}: {name} reached after {:.0?}", t.elapsed());
            let mut slot = slot.lock().expect("not poisoned");
            // Before the first complete forecast: show the run with the most horizons
            // done (the newer one when tied), so no column goes back to null.
            let mut f = sim::forecast(from, &horizons, runs);
            let filled = |f: &Forecast| f.from_block.iter().flatten().count();
            let newer = slot.partial.as_ref().is_none_or(|p| {
                (filled(&f), f.block()) >= (filled(p), p.block())
            });
            if slot.forecast.is_none() && newer {
                f.steps = label.clone();
                f.seconds = t.elapsed().as_secs_f64();
                slot.partial = Some(f);
                slot.version += 1;
            }
        };
        let runs = run_scenarios(&base, &header, &horizons, &actors, &steps, &reached_horizon, &progress);
        let mut done = sim::forecast(from, &horizons, &runs);
        done.steps = label.clone();
        done.seconds = t.elapsed().as_secs_f64();
        let mut slot = slot.lock().expect("not poisoned");
        slot.runs.remove(&from);
        if !done.complete() {
            log::warn!("forecast from #{from} ended incomplete after {:.0?}; not published", t.elapsed());
            return;
        }
        if slot.forecast.as_ref().is_some_and(|f| f.block() >= Some(from)) {
            log::info!("forecast from #{from} done in {:.0?}; a newer one is already published", t.elapsed());
            return;
        }
        if let Err(e) = save_forecast(&saved, &done) {
            log::warn!("{e}");
        }
        slot.forecast = Some(done);
        slot.partial = None;
        slot.version += 1;
        log::info!("forecast from #{from} done in {:.0?}, published", t.elapsed());
    }))
}

fn save_forecast(path: &std::path::Path, f: &Forecast) -> Result<(), String> {
    let text = serde_json::to_string(f).map_err(|e| e.to_string())?;
    report::write_text(path, &text)
}

/// A saved complete forecast, if it started at most [`SAVED_FORECAST_MAX_AGE`] blocks
/// before `head` and was made with the same horizons and time steps.
fn load_forecast(path: &std::path::Path, head: u32, horizons: &[sim::Horizon], steps: &sim::Steps) -> Option<Forecast> {
    let f: Forecast = serde_json::from_slice(&std::fs::read(path).ok()?).ok()?;
    let from = f.block()?;
    let usable = f.complete()
        && f.horizons == horizons
        && f.steps == steps.label()
        && from + SAVED_FORECAST_MAX_AGE >= u64::from(head);
    log::info!(
        "saved forecast from #{from} {}",
        if usable { "loaded" } else { "not used (too old, or other horizons or time steps)" }
    );
    usable.then_some(f)
}

/// How old a saved forecast may be to be shown after a restart until the new run is done.
const SAVED_FORECAST_MAX_AGE: u64 = 1_800;

/// All scenarios in parallel, each on its own view of the shared base state.
/// `publish` gets the trajectories so far whenever all scenarios have passed a new
/// checkpoint; `progress` the blocks all of them have simulated, as they advance.
pub fn run_scenarios(
    base: &flat::Base,
    header: &Header,
    horizons: &[sim::Horizon],
    actors: &sim::Actors,
    steps: &sim::Steps,
    publish: &(dyn Fn(&[sim::Trajectory]) + Sync),
    progress: &(dyn Fn(u32) + Sync),
) -> Vec<sim::Trajectory> {
    let marks: Vec<u32> = horizons.iter().map(|h| h.blocks).collect();
    let latest: Mutex<std::collections::BTreeMap<Scenario, sim::Trajectory>> = Default::default();
    let published = Mutex::new(0u32);
    let on_checkpoint = |t: &sim::Trajectory| {
        let mut latest = latest.lock().expect("not poisoned");
        latest.insert(t.scenario.expect("set by simulate"), t.clone());
        if latest.len() < Scenario::ALL.len() {
            return;
        }
        progress(latest.values().map(|t| t.blocks).min().unwrap_or(0));
        let reached =
            latest.values().map(|t| t.samples.keys().max().copied().unwrap_or(0)).min().unwrap_or(0);
        let mut published = published.lock().expect("not poisoned");
        if reached > *published {
            *published = reached;
            publish(&latest.values().cloned().collect::<Vec<_>>());
        }
    };
    std::thread::scope(|s| {
        let jobs: Vec<_> = Scenario::ALL
            .iter()
            .map(|&sc| {
                let (on_checkpoint, marks) = (&on_checkpoint, &marks);
                s.spawn(move || sim::simulate(FlatExt::new(base.clone()), header, marks, sc, actors, steps, on_checkpoint))
            })
            .collect();
        jobs.into_iter().filter_map(|j| j.join().ok()).collect()
    })
}

/// Block bodies a node keeps by default (`--blocks-pruning`) bound how far a cached
/// state can be caught up by importing blocks.
const MAX_CATCH_UP: u32 = 1_500;

/// Age in seconds of the node's finalized head (its `Timestamp::Now`), if readable.
async fn head_age_secs(client: &WsClient) -> Option<u64> {
    use codec::Decode;
    let (hash, _) = chain::resolve_block(client, None).await.ok()?;
    // twox128("Timestamp") ++ twox128("Now")
    let key = Bytes(
        sp_core::bytes::from_hex("f0c365c3cf59d671eb72da0e7a4113c49f1f0515f462cdcf84e0f1d6045dfcbb").ok()?,
    );
    let value: Option<Bytes> = client.request("state_getStorage", rpc_params![key, hash]).await.ok()?;
    let millis = u64::decode(&mut &value?[..]).ok()?;
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).ok()?.as_millis() as u64;
    Some(now.saturating_sub(millis) / 1000)
}

/// Wait until the node has finished syncing (a fresh node needs a few minutes of warp
/// sync before its state can be read). Synced: its finalized head is less than 10
/// minutes old, or it reports no sync in progress and has peers. (A node whose own
/// peers this container cannot see, in a locked-down setup, is judged by its head.)
async fn wait_synced(client: &WsClient) -> Result<(), String> {
    let mut last_log = Instant::now() - Duration::from_secs(60);
    loop {
        let health: serde_json::Value =
            client.request("system_health", rpc_params![]).await.map_err(|e| e.to_string())?;
        if health["isSyncing"] == false && health["peers"].as_u64().unwrap_or(0) > 0 {
            return Ok(());
        }
        if let Some(age) = head_age_secs(client).await.filter(|&age| age < 600) {
            log::info!("node head is {age} s old: synced ({health})");
            return Ok(());
        }
        if last_log.elapsed() > Duration::from_secs(30) {
            log::info!("waiting for the node to sync ({health})");
            last_log = Instant::now();
        }
        tokio::time::sleep(Duration::from_secs(5)).await;
    }
}

/// Newest cached full state, as (block, path).
fn newest_full_snapshot(dir: &std::path::Path) -> Option<(u32, PathBuf)> {
    std::fs::read_dir(dir)
        .ok()?
        .flatten()
        .filter_map(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            let n = name.strip_prefix("finney-")?.strip_suffix("-full.snap")?.parse().ok()?;
            Some((n, e.path()))
        })
        .max()
}

/// The state to follow from: a cached full state close enough to the head to be caught
/// up by importing blocks, else a fresh one from the node.
async fn initial_state(state: &StateArgs, head: u32) -> Result<Ext, String> {
    let full = StateArgs { full: true, ..state.clone() };
    if state.snapshot.is_none() && state.pairs.is_none() && state.at.is_none() {
        if let Some((n, path)) = newest_full_snapshot(&state.cache_dir) {
            if n <= head && head - n <= MAX_CATCH_UP {
                log::info!("resuming from cached state at #{n}, {} blocks behind", head - n);
                return Ok(chain::load(&StateArgs { snapshot: Some(path), ..full }).await?.0);
            }
        }
    }
    Ok(chain::load(&full).await?.0)
}

/// Connect to the node, retrying (with backoff) until it answers.
async fn connect(rpc: &str) -> WsClient {
    let mut wait = Duration::from_secs(2);
    loop {
        match ws_client(rpc).await {
            Ok(client) => return client,
            Err(e) => {
                log::warn!("node at {rpc} not reachable ({e}), retrying in {wait:?}");
                tokio::time::sleep(wait).await;
                wait = (wait * 2).min(Duration::from_secs(60));
            }
        }
    }
}

/// What `start` found: a state to follow, or a chain whose runtime this build does not
/// embed (then no state is loaded at all).
enum Started {
    Ready(WsClient, Box<Ext>),
    Upgrade(u64),
}

/// Wait for a synced node and load the state to follow from.
async fn start(state: &StateArgs) -> Result<Started, String> {
    let client = connect(&state.rpc).await;
    wait_synced(&client).await?;
    let (hash, head) = chain::resolve_block(&client, None).await?;
    let spec = spec_version_at(&client, hash).await?;
    if spec != chain::native_spec() {
        return Ok(Started::Upgrade(spec));
    }
    let ext = initial_state(state, head).await?;
    Ok(Started::Ready(client, Box::new(ext)))
}

/// Import what was finalized since the last round. `None`: nothing new.
///
/// If the head runs another runtime, the blocks up to the last one whose resulting
/// state still runs the embedded runtime are imported (the block that sets the new
/// code is not: executing `set_code` needs the wasm executor). With nothing left to
/// import, `Failure::Upgrade`.
async fn follow_round(client: &WsClient, ext: &mut Ext) -> Result<Option<H256>, Failure> {
    let (hash, head) = chain::resolve_block(client, None).await.map_err(Failure::Rpc)?;
    if head <= ext.header.number {
        return Ok(None);
    }
    let spec = spec_version_at(client, hash).await.map_err(Failure::Rpc)?;
    if spec == chain::native_spec() {
        return import_range(client, ext, head).await.map(Some);
    }
    let mut last = None;
    for number in ext.header.number + 1..=head {
        let hash = block_hash(client, number).await.map_err(Failure::Rpc)?;
        if spec_version_at(client, hash).await.map_err(Failure::Rpc)? != chain::native_spec() {
            break;
        }
        last = Some(import_range(client, ext, number).await?);
    }
    last.map(Some).ok_or(Failure::Upgrade(spec))
}

/// The chain runs a runtime this build does not embed: keep the last output, marked
/// stale, and wait. Nothing is reloaded or rewritten (a restart would only republish
/// old numbers), the health check fails, and a reminder with the command to run is
/// logged every 10 minutes. Returns if the node reports the embedded runtime again
/// (for example after `DTAOSTATS_RPC` was pointed at another chain).
async fn stay_stale(rpc: &str, out: &std::path::Path, mut spec: u64) {
    let reason = chain::spec_mismatch(spec);
    let command = chain::bump_command(spec);
    match report::mark_stale(out, &reason, &command) {
        Ok(Some(block)) => log::error!("{reason}: output frozen at #{block} and marked stale; run {command}"),
        Ok(None) => log::error!("{reason}: no output yet; run {command}"),
        Err(e) => log::error!("{reason}: cannot mark the output stale ({e}); run {command}"),
    }
    let mut last_log = Instant::now();
    let mut client = connect(rpc).await;
    loop {
        tokio::time::sleep(Duration::from_secs(60)).await;
        if !client.is_connected() {
            client = connect(rpc).await;
        }
        if let Ok((hash, _)) = chain::resolve_block(&client, None).await {
            if let Ok(now) = spec_version_at(&client, hash).await {
                spec = now;
            }
        }
        if spec == chain::native_spec() {
            log::info!("the node runs spec_version {spec} again: resuming");
            return;
        }
        if last_log.elapsed() >= Duration::from_secs(600) {
            log::error!("{}: output stays frozen; run {}", chain::spec_mismatch(spec), chain::bump_command(spec));
            last_log = Instant::now();
        }
    }
}

/// The uid this process runs as ("?" where /proc is missing).
fn current_uid() -> String {
    use std::os::unix::fs::MetadataExt;
    std::fs::metadata("/proc/self").map_or("?".into(), |m| m.uid().to_string())
}

/// Compute the metrics on the current state and write the output files.
fn publish(ext: &mut Ext, block_hash: H256, slot: &Mutex<ForecastSlot>, output: &report::Output) {
    let t = Instant::now();
    let snapshot = ext.execute_with(metrics::collect);
    let slot = slot.lock().expect("not poisoned");
    let meta = report::Meta {
        block_hash: format!("{block_hash:?}"),
        spec_version: VERSION.spec_version,
        forecast_runs: slot.runs.values().cloned().collect(),
        json_extras: output.json_extras,
        horizons: slot.horizons.clone(),
    };
    let doc = report::dtaostats_json(&snapshot, slot.shown(), &meta);
    drop(slot);
    match output.write(&doc) {
        Ok(()) => log::info!("#{}: metrics in {:.0?}", snapshot.block, t.elapsed()),
        Err(e) if e.contains("Permission denied") => log::error!(
            "#{}: {e}: the output directory must be writable for uid {} (docker compose: \
             DTAOSTATS_UID and DTAOSTATS_GID must name a user that may write there, or leave \
             both unset to run as root; see README)",
            snapshot.block,
            current_uid()
        ),
        Err(e) => log::error!("#{}: {e}", snapshot.block),
    }
}

/// When forecasts start: a new run every `every` (from the newest imported state),
/// at most `jobs` at a time. Runs overlap, so a forecast that takes longer than `every`
/// to simulate is still refreshed every `every`; each run needs 3 cores and up to ~1.2 GB
/// (DESIGN.md, Resources). `every` = None: a run's duration / `jobs` (staggered runs
/// back to back; before the first run is done, its duration as estimated from its pace).
pub struct Schedule {
    pub every: Option<Duration>,
    pub jobs: usize,
    /// Who keeps acting in the simulated blocks.
    pub actors: sim::Actors,
    /// The forecast's time steps.
    pub steps: sim::Steps,
}

/// `serve`: follow the finalized chain and rewrite the output after every block.
///
/// Node errors are retried with backoff; the state and a running forecast are kept. A
/// runtime upgrade freezes the output (marked stale) until the tool is rebuilt. Only a
/// block that does not reproduce stops the process.
pub async fn serve(
    state: StateArgs,
    output: report::Output,
    horizons: Vec<sim::Horizon>,
    schedule: Schedule,
) -> Result<(), String> {
    loop {
        let mut wait = Duration::from_secs(2);
        let started = loop {
            match start(&state).await {
                Ok(started) => break started,
                Err(e) => {
                    log::warn!("startup failed ({e}), retrying in {wait:?}");
                    tokio::time::sleep(wait).await;
                    wait = (wait * 2).min(Duration::from_secs(60));
                }
            }
        };
        let spec = match started {
            Started::Upgrade(spec) => spec,
            Started::Ready(client, ext) => {
                follow(&state, client, *ext, &output, &horizons, &schedule).await?
            }
        };
        stay_stale(&state.rpc, &output.dir, spec).await;
    }
}

/// Follow from a loaded state until the chain changes its runtime (returns its spec).
async fn follow(
    state: &StateArgs,
    mut client: WsClient,
    mut ext: Ext,
    output: &report::Output,
    horizons: &[sim::Horizon],
    schedule: &Schedule,
) -> Result<u64, String> {
    let saved = state.cache_dir.join("forecast.json");
    let slot: Arc<Mutex<ForecastSlot>> =
        Arc::new(Mutex::new(ForecastSlot { horizons: horizons.to_vec(), ..Default::default() }));
    let forecasting = !horizons.is_empty();
    if forecasting {
        slot.lock().expect("not poisoned").forecast =
            load_forecast(&saved, ext.header.number, horizons, &schedule.steps);
    }
    let mut jobs: Vec<JoinHandle<()>> = vec![];
    // (Kept apart from `jobs`: a run that ends early must not make the next one due.)
    let mut last_start: Option<Instant> = None;
    // A new run is due when the interval has passed since the last start and fewer than
    // `jobs` runs are in flight.
    let start_due = |jobs: &mut Vec<JoinHandle<()>>, last: &mut Option<Instant>| {
        jobs.retain(|j| !j.is_finished());
        let interval = schedule.every.or_else(|| {
            let slot = slot.lock().expect("not poisoned");
            // A run's duration: the last complete one's, or before it, that of the run in
            // flight at its pace so far (once it has simulated a day).
            let longest = f64::from(horizons.last().map_or(0, |h| h.blocks));
            let seconds = slot.forecast.as_ref().map(|f| f.seconds).or_else(|| {
                let run = slot.runs.values().max_by_key(|r| r.from_block)?;
                (f64::from(run.simulated) >= sim::BLOCKS_PER_DAY as f64)
                    .then(|| run.started.elapsed().as_secs_f64() * longest / f64::from(run.simulated))
            })?;
            Some(Duration::from_secs_f64(seconds / schedule.jobs.max(1) as f64))
        });
        let due = match (*last, interval) {
            (None, _) => true,
            (Some(t), Some(interval)) => t.elapsed() >= interval,
            (Some(_), None) => jobs.is_empty(),
        };
        let start = forecasting && due && jobs.len() < schedule.jobs;
        if start {
            *last = Some(Instant::now());
        }
        start
    };
    // The block and the forecast version the output shows. A newer output (a restart
    // from an older cached state) is kept until the state has caught up past it.
    let mut shown: (u32, u64) = (report::published_block(&output.dir).unwrap_or(0), 0);
    if shown.0 > ext.header.number {
        log::info!("output already at #{}: next written once caught up past it", shown.0);
    } else {
        // The first output, at once: current metrics, and the saved forecast if there is
        // one (else the forecast columns are null and the meta says when they come).
        let hash = sp_runtime::traits::Header::hash(&ext.header);
        publish(&mut ext, hash, &slot, output);
        shown = (ext.header.number, slot.lock().expect("not poisoned").version);
    }
    // The first run starts from the loaded state at once.
    if start_due(&mut jobs, &mut last_start) {
        let mut actors = schedule.actors.clone();
        chain::add_registration_history(&mut actors, &client, &mut ext).await;
        jobs.push(start_forecast(&mut ext, horizons.to_vec(), actors, schedule.steps.clone(), slot.clone(), saved.clone())?);
    }
    let mut wait = Duration::from_secs(2);
    loop {
        let round = follow_round(&client, &mut ext).await;
        if let Ok(Some(_)) = round {
            wait = Duration::from_secs(2);
            if start_due(&mut jobs, &mut last_start) {
                let mut actors = schedule.actors.clone();
                chain::add_registration_history(&mut actors, &client, &mut ext).await;
                jobs.push(start_forecast(&mut ext, horizons.to_vec(), actors, schedule.steps.clone(), slot.clone(), saved.clone())?);
            }
        }
        match round {
            Ok(_) => {
                let version = slot.lock().expect("not poisoned").version;
                let head = ext.header.number;
                // Rewritten after every block, and as soon as the shown forecast changes.
                if (head, version) != shown && head >= shown.0 {
                    let hash = sp_runtime::traits::Header::hash(&ext.header);
                    publish(&mut ext, hash, &slot, output);
                    shown = (head, version);
                }
                if matches!(round, Ok(None)) {
                    tokio::time::sleep(Duration::from_secs(2)).await;
                }
            }
            Err(Failure::Upgrade(spec)) => return Ok(spec),
            Err(Failure::Fatal(e)) => return Err(e),
            Err(Failure::Rpc(e)) => {
                log::warn!("node: {e}; retrying in {wait:?}");
                tokio::time::sleep(wait).await;
                wait = (wait * 2).min(Duration::from_secs(60));
                if !client.is_connected() {
                    client = connect(&state.rpc).await;
                }
            }
        }
    }
}
