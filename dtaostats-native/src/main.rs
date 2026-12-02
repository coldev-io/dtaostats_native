//! dtaostats-native: dtaostats.json / dtaostats.csv computed by the subtensor
//! runtime itself. The runtime crate of the deployed release is linked natively;
//! chain state is loaded into a flat key-value store; current metrics are read
//! through the runtime's storage types and getters; forecasts run the runtime's
//! own block hook forward, block by block.

mod flat;
mod forecast;
mod measure;
mod pool;
mod report;
mod state;

use std::{
    path::PathBuf,
    thread::JoinHandle,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use clap::Parser;
use forecast::{BLOCKS_PER_DAY, Outcome, Scenario};
use node_subtensor_runtime::{System, VERSION};

#[derive(Parser)]
#[command(version, about = "dtaostats.json computed by the subtensor runtime itself")]
struct Args {
    /// Subtensor node RPC endpoint (ws://, wss://, http:// or https://).
    #[arg(long, env = "DTAOSTATS_NODE", default_value = "ws://127.0.0.1:9944")]
    node: String,
    /// Read state from this try-runtime snapshot instead of the node (one report, then exit).
    #[arg(long, env = "DTAOSTATS_SNAPSHOT")]
    snapshot: Option<PathBuf>,
    /// Also save the state fetched from the node here, as a try-runtime snapshot.
    #[arg(long, env = "DTAOSTATS_CACHE")]
    cache: Option<PathBuf>,
    /// Output directory for dtaostats.json and dtaostats.csv.
    #[arg(long, env = "DTAOSTATS_OUT", default_value = "data")]
    out: PathBuf,
    /// Forecast horizons in days.
    #[arg(long, env = "DTAOSTATS_HORIZONS", value_delimiter = ',', default_value = "1,7,28")]
    horizons: Vec<u32>,
    /// Keep running: refresh the pools every finalized block and re-run forecasts.
    #[arg(long, env = "DTAOSTATS_FOLLOW")]
    follow: bool,
    /// Minutes between forecast runs in follow mode (a run starts when the previous ends).
    #[arg(long, env = "DTAOSTATS_FORECAST_EVERY", default_value_t = 30)]
    forecast_every: u64,
    /// Hours between full state reloads in follow mode.
    #[arg(long, env = "DTAOSTATS_RELOAD_HOURS", default_value_t = 24)]
    reload_hours: u64,
    /// Prove the fast engine exact: run this many blocks from --snapshot on the node's
    /// path (trie storage, arbitrary-precision math) and on ours, compare whole-state digests.
    #[arg(long, value_name = "BLOCKS")]
    self_check: Option<u32>,
}

/// Results of one forecast run.
struct ForecastRun {
    from_block: u64,
    hold: Vec<Outcome>,
    sell: Vec<Outcome>,
}

fn now() -> f64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs_f64()).unwrap_or(0.0)
}

/// Run both scenarios on forks of `state`, in parallel.
fn run_forecasts(state: &flat::FlatState, horizons: &[u32]) -> ForecastRun {
    let started = Instant::now();
    let mut blocks: Vec<u32> = horizons.iter().map(|d| d * BLOCKS_PER_DAY).collect();
    blocks.sort_unstable();
    blocks.dedup();
    let mut probe = state.fork();
    let from_block = probe.execute_with(|| u64::from(System::block_number()));
    let start = u32::try_from(from_block).unwrap_or(u32::MAX);
    let (hold_state, sell_state) = (state.fork(), state.fork());
    let blocks = &blocks;
    let (hold, sell) = std::thread::scope(|scope| {
        let hold = scope.spawn(move || forecast::run(hold_state, start, blocks, Scenario::Hold));
        let sell = scope.spawn(move || forecast::run(sell_state, start, blocks, Scenario::Sell));
        (hold.join().unwrap_or_default(), sell.join().unwrap_or_default())
    });
    log::info!("forecast from block {from_block}: {} days in {:.0}s", blocks.last().map_or(0, |b| b / BLOCKS_PER_DAY), started.elapsed().as_secs_f64());
    ForecastRun { from_block, hold, sell }
}

/// Measure `state` and write both files.
fn write_report(state: &mut flat::FlatState, forecast: Option<&ForecastRun>, hash: &str, out: &std::path::Path) -> Result<u64, String> {
    let started = Instant::now();
    let (network, subnets) = state.execute_with(measure::measure);
    let forecasts = report::Forecasts {
        from_block: forecast.map(|f| f.from_block),
        hold: forecast.map_or(&[], |f| &f.hold),
        sell: forecast.map_or(&[], |f| &f.sell),
    };
    let doc = report::json_document(&network, &subnets, &forecasts, VERSION.spec_version, hash, now());
    let json = serde_json::to_vec(&doc).map_err(|e| e.to_string())?;
    report::write_atomic(out, "dtaostats.json", &json).map_err(|e| format!("cannot write {}: {e}", out.display()))?;
    report::write_atomic(out, "dtaostats.csv", report::csv_document(&doc).as_bytes()).map_err(|e| e.to_string())?;
    log::info!(
        "block {}: {} subnets written to {} in {:.2}s (forecast from {})",
        network.block,
        subnets.len(),
        out.display(),
        started.elapsed().as_secs_f64(),
        forecast.map_or("-".into(), |f| f.from_block.to_string())
    );
    Ok(network.block)
}

/// Stop early with a clear message when the chain runs a different runtime.
async fn check_runtime(node: &state::Node, hash: sp_core::H256) -> Result<(), String> {
    let on_chain = node.spec_version(hash).await?;
    if on_chain != VERSION.spec_version {
        return Err(format!(
            "the chain runs spec {on_chain}, this build links spec {}: rebuild with SUBTENSOR_TAG=v{on_chain}",
            VERSION.spec_version
        ));
    }
    Ok(())
}

async fn self_check(args: &Args, blocks: u32) -> Result<(), String> {
    let path = args.snapshot.clone().ok_or("--self-check needs --snapshot")?;
    let hex = |d: [u8; 32]| d.iter().map(|b| format!("{b:02x}")).collect::<String>();

    let mut loaded = state::load(&state::Source::Snapshot(path.clone())).await?;
    let start = loaded.block;
    #[cfg(feature = "fast-math")]
    safe_bigmath::fast_pow::set_enabled(true);
    let t = Instant::now();
    loaded.state.execute_with(|| (1..=blocks).for_each(|i| forecast::step(start + i)));
    let fast_s = t.elapsed().as_secs_f64();
    let fast = loaded.state.digest();
    drop(loaded);

    #[cfg(feature = "fast-math")]
    safe_bigmath::fast_pow::set_enabled(false);
    let mut ext = state::load_trie(&path).await?;
    let t = Instant::now();
    ext.execute_with(|| (1..=blocks).for_each(|i| forecast::step(start + i)));
    let node_s = t.elapsed().as_secs_f64();
    let reference = state::trie_digest(&mut ext)?;

    log::info!("node path (trie, exact math): {blocks} blocks in {node_s:.1}s, state digest {}", hex(reference));
    log::info!("fast path (flat, fast math):  {blocks} blocks in {fast_s:.1}s, state digest {}", hex(fast));
    if fast != reference {
        return Err("self-check FAILED: the fast path ended in a different state".into());
    }
    log::info!("self-check passed: identical state after {blocks} blocks, {:.1}x faster", node_s / fast_s);
    Ok(())
}

async fn once(args: &Args) -> Result<(), String> {
    let source = match &args.snapshot {
        Some(path) => state::Source::Snapshot(path.clone()),
        None => {
            let node = state::Node::connect(&args.node).await?;
            let (_, hash) = node.finalized().await?;
            check_runtime(&node, hash).await?;
            state::Source::Node { uri: args.node.clone(), at: Some(hash), cache: args.cache.clone() }
        }
    };
    let mut loaded = state::load(&source).await?;
    let run = run_forecasts(&loaded.state, &args.horizons);
    write_report(&mut loaded.state, Some(&run), &format!("{:?}", loaded.hash), &args.out)?;
    Ok(())
}

async fn follow(args: &Args) -> Result<(), String> {
    let node = state::Node::connect(&args.node).await?;
    let source = state::Source::Node { uri: args.node.clone(), at: None, cache: args.cache.clone() };
    let mut loaded = state::load(&source).await?;
    let mut loaded_at = Instant::now();
    let mut current = loaded.block;
    let mut latest: Option<ForecastRun> = None;
    let mut running: Option<JoinHandle<ForecastRun>> = None;
    let mut last_start: Option<Instant> = None;
    let every = Duration::from_secs(args.forecast_every.saturating_mul(60));
    loop {
        if running.as_ref().is_some_and(|h| h.is_finished()) {
            latest = running.take().and_then(|h| h.join().ok());
        }
        if running.is_none() && last_start.is_none_or(|t| t.elapsed() >= every) {
            let fork = loaded.state.fork();
            let horizons = args.horizons.clone();
            last_start = Some(Instant::now());
            running = Some(std::thread::spawn(move || run_forecasts(&fork, &horizons)));
        }
        let (number, hash) = match node.finalized().await {
            Ok(head) => head,
            Err(e) => {
                log::warn!("node unavailable ({e}); retrying");
                tokio::time::sleep(Duration::from_secs(6)).await;
                continue;
            }
        };
        if number == current {
            tokio::time::sleep(Duration::from_secs(3)).await;
            continue;
        }
        check_runtime(&node, hash).await?;
        if loaded_at.elapsed() >= Duration::from_secs(args.reload_hours.saturating_mul(3600)) {
            loaded = state::load(&state::Source::Node { uri: args.node.clone(), at: Some(hash), cache: args.cache.clone() }).await?;
            loaded_at = Instant::now();
        } else {
            let changed = node.refresh_hot(&mut loaded.state, &loaded.hot_keys, hash).await?;
            log::debug!("block {number}: {changed} pool keys refreshed");
        }
        current = number;
        if let Err(e) = write_report(&mut loaded.state, latest.as_ref(), &format!("{hash:?}"), &args.out) {
            log::error!("block {number}: {e}");
        }
    }
}

#[tokio::main]
async fn main() {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info,runtime=warn")).init();
    let args = Args::parse();
    log::info!("dtaostats-native {} (runtime spec {})", env!("CARGO_PKG_VERSION"), VERSION.spec_version);
    let result = match (args.self_check, args.follow && args.snapshot.is_none()) {
        (Some(blocks), _) => self_check(&args, blocks).await,
        (None, true) => follow(&args).await,
        (None, false) => once(&args).await,
    };
    if let Err(e) = result {
        log::error!("{e}");
        std::process::exit(1);
    }
}
