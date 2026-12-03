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

/// The forecast being published: the newest value of every checkpoint, plus the block
/// the running simulation started from.
#[derive(Default)]
pub struct ForecastSlot {
    /// The configured horizons (they name the forecast keys, filled or not).
    pub horizons: Vec<sim::Horizon>,
    pub forecast: Option<Forecast>,
    pub running_from: std::collections::BTreeSet<u64>,
}

/// Run the scenarios on a flat copy of the current state in a background thread. Every
/// checkpoint is published (and saved to `saved`) as soon as all scenarios reach it.
fn start_forecast(
    ext: &mut Ext,
    horizons: Vec<sim::Horizon>,
    actors: sim::Actors,
    slot: Arc<Mutex<ForecastSlot>>,
    saved: PathBuf,
) -> Result<JoinHandle<()>, String> {
    let t = Instant::now();
    let base = flat::base_from(ext)?;
    let header = ext.header.clone();
    let from = u64::from(header.number);
    log::info!("forecast from #{from} started ({} keys copied in {:.1?})", base.len(), t.elapsed());
    slot.lock().expect("not poisoned").running_from.insert(from);
    Ok(std::thread::spawn(move || {
        let t = Instant::now();
        let publish = |runs: &[sim::Trajectory]| {
            let newer = sim::forecast(from, &horizons, runs);
            let mut slot = slot.lock().expect("not poisoned");
            let merged = slot.forecast.get_or_insert_with(Default::default);
            merged.update(&newer);
            if let Err(e) = save_forecast(&saved, merged) {
                log::warn!("{e}");
            }
            let reached = runs.iter().filter_map(|r| r.samples.keys().max()).min().copied().unwrap_or(0);
            let label = horizons.iter().find(|h| h.blocks == reached).map_or("?", |h| h.label.as_str());
            log::info!("forecast from #{from}: {label} horizon published after {:.0?}", t.elapsed());
        };
        run_scenarios(&base, &header, &horizons, &actors, &publish);
        slot.lock().expect("not poisoned").running_from.remove(&from);
        log::info!("forecast from #{from} done in {:.0?}", t.elapsed());
    }))
}

fn save_forecast(path: &std::path::Path, f: &Forecast) -> Result<(), String> {
    let text = serde_json::to_string(f).map_err(|e| e.to_string())?;
    report::write_text(path, &text)
}

/// A saved forecast, if its newest checkpoint started at most a day before `head`.
fn load_forecast(path: &std::path::Path, head: u32) -> Option<Forecast> {
    let f: Forecast = serde_json::from_slice(&std::fs::read(path).ok()?).ok()?;
    let newest = f.from_block.iter().flatten().max().copied()?;
    let fresh = newest + u64::from(sim::BLOCKS_PER_DAY) >= u64::from(head);
    log::info!(
        "saved forecast from #{newest} {}",
        if fresh { "loaded" } else { "is more than a day old, ignored" }
    );
    fresh.then_some(f)
}

/// All scenarios in parallel, each on its own view of the shared base state.
/// `publish` gets the trajectories so far whenever all scenarios have passed a new
/// checkpoint.
pub fn run_scenarios(
    base: &flat::Base,
    header: &Header,
    horizons: &[sim::Horizon],
    actors: &sim::Actors,
    publish: &(dyn Fn(&[sim::Trajectory]) + Sync),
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
                s.spawn(move || sim::simulate(FlatExt::new(base.clone()), header, marks, sc, actors, on_checkpoint))
            })
            .collect();
        jobs.into_iter().filter_map(|j| j.join().ok()).collect()
    })
}

/// Block bodies a node keeps by default (`--blocks-pruning`) bound how far a cached
/// state can be caught up by importing blocks.
const MAX_CATCH_UP: u32 = 1_500;

/// Wait until the node has finished syncing (a fresh node needs a few minutes of warp
/// sync before its state can be read).
async fn wait_synced(client: &WsClient) -> Result<(), String> {
    let mut last_log = Instant::now() - Duration::from_secs(60);
    loop {
        let health: serde_json::Value =
            client.request("system_health", rpc_params![]).await.map_err(|e| e.to_string())?;
        if health["isSyncing"] == false && health["peers"].as_u64().unwrap_or(0) > 0 {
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
        forecast_running_from: slot.running_from.iter().copied().collect(),
        json_extras: output.json_extras,
        horizons: slot.horizons.clone(),
    };
    let doc = report::dtaostats_json(&snapshot, slot.forecast.as_ref(), &meta);
    drop(slot);
    match output.write(&doc) {
        Ok(()) => log::info!("#{}: metrics in {:.0?}", snapshot.block, t.elapsed()),
        Err(e) if e.contains("Permission denied") => log::error!(
            "#{}: {e}: the output directory must be writable for uid {} (docker compose: run with \
             DTAOSTATS_UID=$(id -u) DTAOSTATS_GID=$(id -g), see README)",
            snapshot.block,
            current_uid()
        ),
        Err(e) => log::error!("#{}: {e}", snapshot.block),
    }
}

/// When forecasts start: a new run every `every` (from the newest imported state),
/// at most `jobs` at a time. Runs overlap, so a 28-day horizon that takes hours to
/// simulate is still refreshed every `every`; each run needs 3 cores and up to ~1.2 GB
/// (DESIGN.md, Resources).
pub struct Schedule {
    pub every: Duration,
    pub jobs: usize,
    /// Who keeps acting in the simulated blocks.
    pub actors: sim::Actors,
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
    if !horizons.is_empty() {
        slot.lock().expect("not poisoned").forecast =
            load_forecast(&saved, ext.header.number).filter(|f| f.horizons == horizons);
    }
    // Publish the loaded state at once, unless the output already shows a newer block
    // (a cached state is older than the head): then catching up publishes.
    match report::published_block(&output.dir) {
        Some(b) if b > ext.header.number => {
            log::info!("output already at #{b}: next written once caught up past it")
        }
        _ => {
            let loaded_hash = sp_runtime::traits::Header::hash(&ext.header);
            publish(&mut ext, loaded_hash, &slot, output);
        }
    }

    let mut jobs: Vec<JoinHandle<()>> = vec![];
    // (Kept apart from `jobs`: a run that ends early must not make the next one due.)
    let mut last_start: Option<Instant> = None;
    let mut wait = Duration::from_secs(2);
    loop {
        match follow_round(&client, &mut ext).await {
            Ok(None) => tokio::time::sleep(Duration::from_secs(2)).await,
            Ok(Some(hash)) => {
                wait = Duration::from_secs(2);
                jobs.retain(|j| !j.is_finished());
                let due = last_start.is_none_or(|t| t.elapsed() >= schedule.every);
                if !horizons.is_empty() && due && jobs.len() < schedule.jobs {
                    let mut actors = schedule.actors.clone();
                    chain::add_registration_history(&mut actors, &client, &mut ext).await;
                    jobs.push(start_forecast(&mut ext, horizons.to_vec(), actors, slot.clone(), saved.clone())?);
                    last_start = Some(Instant::now());
                }
                publish(&mut ext, hash, &slot, output);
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
