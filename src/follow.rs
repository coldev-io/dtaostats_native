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

/// Import blocks `ext.header.number + 1 ..= to`. Returns the hash of the last one.
async fn import_range(client: &WsClient, ext: &mut Ext, to: u32) -> Result<H256, String> {
    let mut last = H256::zero();
    for number in ext.header.number + 1..=to {
        let hash = block_hash(client, number).await?;
        let block = fetch_block(client, hash).await?;
        let (txs, t) = (block.extrinsics.len(), Instant::now());
        import(ext, block)?;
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
    import_range(&client, &mut ext, to).await?;
    log::info!("{blocks} blocks reproduced bit for bit in {:.1?}", t.elapsed());
    Ok(())
}

/// Run the scenarios on a flat copy of the current state in a background thread.
fn start_forecast(
    ext: &mut Ext,
    days: u32,
    slot: Arc<Mutex<Option<Forecast>>>,
) -> Result<JoinHandle<()>, String> {
    let t = Instant::now();
    let base = flat::base_from(ext)?;
    let header = ext.header.clone();
    let from = u64::from(header.number);
    log::info!("forecast from #{from} started ({} keys copied in {:.1?})", base.len(), t.elapsed());
    Ok(std::thread::spawn(move || {
        let t = Instant::now();
        let runs = run_scenarios(&base, &header, days);
        *slot.lock().expect("not poisoned") = Some(sim::forecast(from, days, &runs));
        log::info!("forecast from #{from} done in {:.0?}", t.elapsed());
    }))
}

/// All scenarios in parallel, each on its own view of the shared base state.
pub fn run_scenarios(base: &flat::Base, header: &Header, days: u32) -> Vec<sim::Trajectory> {
    std::thread::scope(|s| {
        let jobs: Vec<_> = Scenario::ALL
            .iter()
            .map(|&sc| s.spawn(move || sim::simulate(FlatExt::new(base.clone()), header, days, sc)))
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
    if state.snapshot.is_none() && state.at.is_none() {
        if let Some((n, path)) = newest_full_snapshot(&state.cache_dir) {
            if n <= head && head - n <= MAX_CATCH_UP {
                log::info!("resuming from cached state at #{n}, {} blocks behind", head - n);
                return Ok(chain::load(&StateArgs { snapshot: Some(path), ..full }).await?.0);
            }
        }
    }
    Ok(chain::load(&full).await?.0)
}

/// Connect to the node, retrying while it starts up.
async fn connect(rpc: &str) -> Result<WsClient, String> {
    let started = Instant::now();
    loop {
        match ws_client(rpc).await {
            Ok(client) => return Ok(client),
            Err(e) if started.elapsed() < Duration::from_secs(600) => {
                log::info!("node at {rpc} not reachable yet ({e}), retrying");
                tokio::time::sleep(Duration::from_secs(10)).await;
            }
            Err(e) => return Err(format!("node at {rpc}: {e}")),
        }
    }
}

/// `serve`: follow the finalized chain and rewrite the output after every block.
pub async fn serve(state: StateArgs, out: PathBuf, days: u32) -> Result<(), String> {
    let client = connect(&state.rpc).await?;
    wait_synced(&client).await?;
    let (_, head) = chain::resolve_block(&client, None).await?;
    let mut ext = initial_state(&state, head).await?;
    let mut head_hash;
    let forecast: Arc<Mutex<Option<Forecast>>> = Default::default();
    let mut job: Option<JoinHandle<()>> = None;
    loop {
        // Import every block finalized since the last round.
        let (hash, head) = chain::resolve_block(&client, None).await?;
        if head <= ext.header.number {
            tokio::time::sleep(Duration::from_secs(2)).await;
            continue;
        }
        chain::check_spec_version(spec_version_at(&client, hash).await?)?;
        head_hash = import_range(&client, &mut ext, head).await?;

        if days > 0 && job.as_ref().is_none_or(|j| j.is_finished()) {
            job = Some(start_forecast(&mut ext, days, forecast.clone())?);
        }
        let t = Instant::now();
        let snapshot = ext.execute_with(metrics::collect);
        let meta = report::Meta {
            block_hash: format!("{head_hash:?}"),
            spec_version: VERSION.spec_version,
        };
        let doc = report::dtaostats_json(&snapshot, forecast.lock().expect("ok").as_ref(), &meta);
        report::write(&out, &doc)?;
        log::info!("#{}: metrics in {:.0?}", snapshot.block, t.elapsed());
    }
}
