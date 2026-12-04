//! dtaostats-native: dtaostats figures computed by running the subtensor runtime.
//!
//!   dtaostats-native run      loop: a dtaostats.json for the latest block, again and again
//!   dtaostats-native once     one block (the latest, or --block N)
//!   dtaostats-native verify   simulate one block and compare with the chain, byte for byte

mod remote;
mod report;
mod rpc;
mod sim;
mod verify;

use clap::{Parser, Subcommand};
use remote::{Backend, RemoteExt};
use report::Horizon;
use rpc::Rpc;
use serde_json::{json, Map};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

#[derive(Parser)]
#[command(version, about = "dtaostats figures from the subtensor runtime itself")]
struct Cli {
    #[command(subcommand)]
    command: Command,
    /// Subtensor node RPC (http(s):// or ws(s)://).
    #[arg(long, env = "DTAOSTATS_NODE", default_value = "http://localhost:9944", global = true)]
    node: String,
    /// Output directory.
    #[arg(long, env = "DTAOSTATS_OUT", default_value = "data", global = true)]
    out: PathBuf,
    /// Projection horizons, label=blocks,...
    #[arg(
        long,
        env = "DTAOSTATS_HORIZONS",
        default_value = "day=7200,week=50400,4week=201600",
        global = true
    )]
    horizons: String,
    /// State cache file: loaded if it exists (and is for the same block), saved after
    /// the run. For repeated runs on one block (tests, profiling) without the node.
    #[arg(long, global = true)]
    cache: Option<PathBuf>,
    /// run: projection workers per horizon, started staggered, so a horizon's figures are
    /// refreshed N times as often (a projection itself cannot be split).
    #[arg(long, env = "DTAOSTATS_WORKERS", default_value_t = 1, global = true)]
    workers: u32,
    /// Also keep blocks/<block>.json for the last N outputs (0: off).
    #[arg(long, env = "DTAOSTATS_HISTORY", default_value_t = 0, global = true)]
    history: usize,
}

#[derive(Subcommand)]
enum Command {
    /// A dtaostats.json for every new finalized block; projections refresh in the background.
    Run,
    /// One block.
    Once {
        #[arg(long)]
        block: Option<u64>,
    },
    /// Simulate block N from N-1 and compare the runtime's records with the chain's.
    Verify {
        #[arg(long)]
        block: Option<u64>,
    },
}

fn parse_horizons(s: &str) -> Vec<Horizon> {
    let mut v: Vec<Horizon> = s
        .split(',')
        .filter_map(|part| {
            let (label, blocks) = part.split_once('=')?;
            Some(Horizon {
                label: label.trim().into(),
                blocks: blocks.trim().parse().ok()?,
            })
        })
        .collect();
    v.sort_by_key(|h| h.blocks);
    v
}

fn assumptions() -> Map<String, serde_json::Value> {
    let mut extra = Map::new();
    extra.insert(
        "assumptions".into(),
        json!({
            "engine": format!("subtensor runtime spec {} (native), no transactions", node_subtensor_runtime::VERSION.spec_version),
            "actors": ["TAO/USD oracle keeps feeding its last price", "active validators keep their weights"],
            "root_claim": "none: root dividends stay in the beta baskets as stake",
        }),
    );
    extra
}

/// The node's head (or `block`) and a simulation positioned there.
fn start(cli: &Cli, block: Option<u64>) -> Result<(u64, u32, sim::Sim), String> {
    let rpc = Rpc::new(&cli.node);
    let (block, hash) = match block {
        Some(b) => (b, rpc.block_hash(b)?),
        None => rpc.finalized_head()?,
    };
    let spec = rpc.spec_version(&hash)?;
    if spec != node_subtensor_runtime::VERSION.spec_version {
        log::warn!(
            "chain runs spec {spec}, this build is spec {}: rebuild with the matching subtensor release (SUBTENSOR_REF)",
            node_subtensor_runtime::VERSION.spec_version
        );
    }
    let mut backend = Backend::new(rpc, hash);
    if let Some(path) = cli.cache.as_ref().filter(|p| p.exists()) {
        // A cache for another block is simply not used.
        match backend.load(path) {
            Ok(()) => log::info!("loaded state cache {}", path.display()),
            Err(e) => log::debug!("state cache not used: {e}"),
        }
    }
    Ok((block, spec, sim::Sim::new(RemoteExt::new(backend), block, true)?))
}

/// Current figures at the simulation's block (one exact snapshot, no projection).
fn current(sim: &mut sim::Sim) -> Result<(f64, BTreeMap<u16, report::Subnet>), String> {
    sim.ext.run(|| {
        (
            pallet_timestamp::Now::<node_subtensor_runtime::Runtime>::get() as f64 / 1000.0,
            report::read_subnets(true),
        )
    })
}

fn progress_logger(block: u64, total: u64, cache: Option<PathBuf>) -> impl FnMut(&sim::Sim) {
    let mut last = Instant::now();
    move |s: &sim::Sim| {
        if last.elapsed().as_secs() >= 60 {
            if let Some(path) = &cache {
                if let Err(e) = s.ext.backend.save(path) {
                    log::warn!("saving the state cache failed: {e}");
                }
            }
            let b = &s.ext.backend;
            log::info!(
                "projection from {block}: {} of {total} blocks, {:.1} ms/block execution ({:.0}% in storage access), {} values fetched in {} rounds",
                s.block - block,
                s.ext.compute.as_secs_f64() * 1000.0 / (s.block - block).max(1) as f64,
                100.0 * s.ext.ext_time.as_secs_f64() / s.ext.compute.as_secs_f64().max(1e-9),
                b.fetched_values,
                b.rounds
            );
            let [(t0, n0), (t1, n1)] = s.split;
            log::info!(
                "blocks without epoch: {n0} at {:.1} ms; with an epoch: {n1} at {:.1} ms",
                t0.as_secs_f64() * 1e3 / n0.max(1) as f64,
                t1.as_secs_f64() * 1e3 / n1.max(1) as f64
            );
            let hooks = sim::hook_times();
            if !hooks.is_empty() {
                let top: Vec<String> = hooks.iter().take(6).map(|(k, t)| format!("{k} {t:.1}s")).collect();
                log::info!("hook time (incl. trial runs): {}", top.join(", "));
            }
            last = Instant::now();
        }
    }
}

/// `once`: snapshot at one block and every horizon from it, in one simulation.
fn once(cli: &Cli, block: Option<u64>) -> Result<(), String> {
    let t0 = Instant::now();
    let horizons = parse_horizons(&cli.horizons);
    let (block, spec, mut sim) = start(cli, block)?;
    let (time, now) = current(&mut sim)?;
    let total = horizons.last().map_or(0, |h| h.blocks);
    let projections = report::project(&mut sim, &horizons, progress_logger(block, total, cli.cache.clone()))?;
    if let Some(path) = &cli.cache {
        sim.ext.backend.save(path).map_err(|e| e.to_string())?;
    }
    let projections: Vec<_> = projections.into_iter().map(Some).collect();
    let doc = report::document(block, time, spec, &now, &horizons, &projections, assumptions());
    write(&cli.out, block, &doc, cli.history).map_err(|e| e.to_string())?;
    log::info!(
        "block {block}: {} subnets, {total} blocks simulated ({} epochs, {:.1} ms/block execution), {} values fetched in {} rpc calls, {:.0}s",
        now.len(),
        sim.epochs,
        sim.ext.compute.as_secs_f64() * 1000.0 / total.max(1) as f64,
        sim.ext.backend.fetched_values,
        sim.ext.backend.rpc().calls.load(Ordering::Relaxed),
        t0.elapsed().as_secs_f64()
    );
    Ok(())
}

type Latest = Arc<Mutex<BTreeMap<String, report::Projection>>>;

/// Rough cost of a simulated block (s), only used to stagger workers: chain buys run
/// the pool's 256-bit power function for some 45 subnets in every block.
const EXPECTED_SECONDS_PER_BLOCK: f64 = 0.1;

/// Keep projecting `h` from the newest block; publish each result unless a newer one exists.
fn projection_worker(cli: &Cli, h: &Horizon, latest: &Latest) -> ! {
    loop {
        let attempt = start(cli, None).and_then(|(block, _, mut sim)| {
            let p = report::project(&mut sim, std::slice::from_ref(h), progress_logger(block, h.blocks, None))?;
            Ok((block, p.into_iter().next().expect("one horizon")))
        });
        match attempt {
            Ok((block, p)) => {
                log::info!("projection '{}' from block {block} done in {:.0}s", h.label, p.seconds);
                let mut latest = latest.lock().expect("lock");
                if latest.get(&h.label).is_none_or(|old| old.from_block < p.from_block) {
                    latest.insert(h.label.clone(), p);
                }
            }
            Err(e) => {
                log::error!("projection '{}': {e}; retrying in 30s", h.label);
                std::thread::sleep(Duration::from_secs(30));
            }
        }
    }
}

/// `run`: one worker thread per horizon keeps re-projecting from the newest block;
/// the main loop writes a dtaostats.json for every new block with the current figures
/// and each horizon's latest finished projection.
fn run(cli: Arc<Cli>) -> ! {
    let horizons = parse_horizons(&cli.horizons);
    let latest: Latest = Arc::default();
    for (h, k) in horizons
        .iter()
        .flat_map(|h| (0..cli.workers.max(1)).map(move |k| (h.clone(), k)))
    {
        let (cli, latest) = (cli.clone(), latest.clone());
        // Stagger workers of one horizon over the expected length of a projection.
        let delay = EXPECTED_SECONDS_PER_BLOCK * h.blocks as f64 * k as f64 / cli.workers.max(1) as f64;
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_secs_f64(delay));
            projection_worker(&cli, &h, &latest)
        });
    }
    let mut last = None;
    loop {
        let result = start(&cli, None).and_then(|(block, spec, mut sim)| {
            if Some(block) == last {
                return Ok(block);
            }
            let t = Instant::now();
            let (time, now) = current(&mut sim)?;
            let done = latest.lock().expect("lock").clone();
            let projections: Vec<_> = horizons.iter().map(|h| done.get(&h.label).cloned()).collect();
            let doc = report::document(block, time, spec, &now, &horizons, &projections, assumptions());
            write(&cli.out, block, &doc, cli.history).map_err(|e| e.to_string())?;
            let ages: Vec<String> = horizons
                .iter()
                .zip(&projections)
                .map(|(h, p)| {
                    p.as_ref().map_or(format!("{} pending", h.label), |p| {
                        format!("{} from {}", h.label, p.from_block)
                    })
                })
                .collect();
            log::info!(
                "block {block}: {} subnets in {:.1}s; {}",
                now.len(),
                t.elapsed().as_secs_f64(),
                ages.join(", ")
            );
            Ok(block)
        });
        match result {
            Ok(b) => {
                last = Some(b);
                std::thread::sleep(Duration::from_secs(2));
            }
            Err(e) => {
                log::error!("{e}; retrying in 10s");
                std::thread::sleep(Duration::from_secs(10));
            }
        }
    }
}

fn write(out: &Path, block: u64, doc: &serde_json::Value, history: usize) -> std::io::Result<()> {
    std::fs::create_dir_all(out)?;
    let text = serde_json::to_string(doc)?;
    let atomic = |path: PathBuf, text: &str| -> std::io::Result<()> {
        let tmp = path.with_extension("tmp");
        std::fs::write(&tmp, text)?;
        std::fs::rename(tmp, path)
    };
    atomic(out.join("dtaostats.json"), &text)?;
    if history > 0 {
        let dir = out.join("blocks");
        std::fs::create_dir_all(&dir)?;
        atomic(dir.join(format!("{block}.json")), &text)?;
        let mut files: Vec<u64> = std::fs::read_dir(&dir)?
            .filter_map(|e| e.ok()?.path().file_stem()?.to_str()?.parse().ok())
            .collect();
        files.sort();
        for old in files.iter().take(files.len().saturating_sub(history)) {
            let _ = std::fs::remove_file(dir.join(format!("{old}.json")));
        }
    }
    Ok(())
}

fn main() {
    // The runtime's own logging is off by default: trial runs on incomplete state
    // (see remote.rs) log errors that are then discarded. RUST_LOG turns it on.
    if std::env::var("RUST_LOG").is_err() {
        std::env::set_var("RUST_LOG", "off,dtaostats_native=info");
    }
    env_logger::init();
    remote::quiet_trial_panics();
    let cli = Cli::parse();
    let code = match &cli.command {
        Command::Once { block } => once(&cli, *block).map(|_| 0),
        Command::Verify { block } => verify::run(&cli.node, *block),
        Command::Run => run(Arc::new(cli)),
    };
    match code {
        Ok(c) => std::process::exit(c),
        Err(e) => {
            log::error!("{e}");
            std::process::exit(2)
        }
    }
}
