//! dtaostats-native: dTAO statistics computed by the subtensor runtime itself.
//!
//! The chain state the runtime needs is loaded from a node (only the keys its
//! code touches, see `state.rs`). Every update reports that state and the
//! next block's emissions; two scenario workers run the runtime's
//! `block_step` forward block by block and publish day, week and four-week
//! projections as they get there (`project.rs`). Output: `dtaostats.json`
//! in the dtaostats schema 2.

mod ext;
mod fast;
mod names;
mod project;
mod report;
mod rpc;
mod sim;
mod state;

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::mpsc::{self, RecvTimeoutError};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use clap::Parser;
use codec::Decode;
use node_subtensor_runtime::Runtime;
use serde_json::{Value as Json, json};
use subtensor_runtime_common::NetUid;

use crate::project::{Projections, Shared};
use crate::rpc::Rpc;
use crate::sim::{FirstBlock, Run, Scenario};
use crate::state::{Plan, Snapshot};

#[global_allocator]
static ALLOCATOR: tikv_jemallocator::Jemalloc = tikv_jemallocator::Jemalloc;

#[derive(Parser, Debug)]
#[command(version, about)]
struct Args {
    /// Subtensor RPC endpoint (ws, wss, http or https).
    #[arg(long, env = "DTAOSTATS_NODE", default_value = "wss://entrypoint-finney.opentensor.ai:443")]
    node: String,
    /// Output directory for dtaostats.json.
    #[arg(long, env = "DTAOSTATS_OUT", default_value = "data")]
    out: PathBuf,
    /// Where the learned list of storage to load is kept between runs.
    #[arg(long, env = "DTAOSTATS_PLAN", default_value = "data/state-plan.json")]
    plan: PathBuf,
    /// Snapshot block (default: finalized head; older blocks need an archive node).
    #[arg(long)]
    block: Option<u64>,
    /// Keep running: a report for every new finalized block (checked every
    /// --interval seconds).
    #[arg(long = "loop", env = "DTAOSTATS_LOOP", value_parser = clap::builder::BoolishValueParser::new())]
    run_loop: bool,
    /// Seconds between checks for a new finalized block.
    #[arg(long, env = "DTAOSTATS_INTERVAL", default_value_t = 12)]
    interval: u64,
    /// Projection horizons in days; 1, 7 and 28 fill the page's columns.
    #[arg(long, env = "DTAOSTATS_HORIZONS", value_delimiter = ',', default_value = "1,7,28")]
    horizons: Vec<u64>,
    /// Blocks per step of the fast projections (1 = block by block).
    #[arg(long, env = "DTAOSTATS_STEP", default_value_t = 20)]
    step: u64,
    /// Also run the runtime's own block_step through every horizon in the
    /// background (exact, but minutes per simulated day) and report it under
    /// `exact` next to the fast projections.
    #[arg(long, env = "DTAOSTATS_EXACT", value_parser = clap::builder::BoolishValueParser::new())]
    exact: bool,
    /// Share of root dividends claimed and sold as they accrue (both scenarios).
    #[arg(long, default_value_t = 1.0)]
    root_sell_share: f64,
    /// Compare N one-block predictions with the chain and exit.
    #[arg(long, value_name = "N")]
    verify: Option<u64>,
}

fn snapshot(rpc: &mut Rpc, plan: &mut Plan, plan_path: &Path, block: Option<u64>) -> Result<Snapshot> {
    let hash = match block {
        Some(b) => rpc.block_hash(b)?,
        None => rpc.finalized_head()?,
    };
    let number = rpc.block_number(&hash)?;
    let probe = |snap: &Snapshot| {
        let mut gaps = sim::probe(snap, false);
        for more in [report::probe(snap), fast::Inputs::read(snap, None).1] {
            gaps.missing.extend(more.missing);
            gaps.iterated.extend(more.iterated);
        }
        gaps
    };
    let snap = state::discover(rpc, plan, plan_path, number, &hash, 12, probe)?;
    plan.save(plan_path)?;
    Ok(snap)
}

fn timestamp(rpc: &mut Rpc, hash: &str) -> Result<String> {
    let key = [sp_core::twox_128(b"Timestamp"), sp_core::twox_128(b"Now")].concat();
    let raw = rpc.values(&[key], hash)?.pop().flatten().unwrap_or_default();
    let ms = u64::decode(&mut raw.as_slice()).unwrap_or_default();
    let secs = (ms / 1000) as i64;
    // RFC 3339 without a date library: days since epoch -> civil date.
    let (days, rem) = (secs.div_euclid(86_400), secs.rem_euclid(86_400));
    let (y, m, d) = civil_from_days(days);
    Ok(format!("{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}Z", rem / 3600, rem % 3600 / 60, rem % 60))
}

/// Howard Hinnant's days-to-civil algorithm.
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (yoe + era * 400 + i64::from(m <= 2), m, d)
}

fn write_atomic(path: &Path, bytes: &[u8]) -> Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(".tmp");
    let tmp = PathBuf::from(tmp);
    std::fs::write(&tmp, bytes)?;
    std::fs::rename(&tmp, path).with_context(|| format!("writing {}", path.display()))
}

/// The current state: a snapshot and what the runtime does in the next block.
struct Current {
    snap: Arc<Snapshot>,
    state: report::State,
    first: FirstBlock,
    fast: Projections,
    timestamp: String,
}

/// Load the state at `block` (default: finalized head), run the next block
/// exactly and project every horizon with the fast model.
fn current(
    rpc: &mut Rpc,
    args: &Args,
    plan: &mut Plan,
    horizons: &[(String, u64)],
    block: Option<u64>,
) -> Result<Current> {
    let started = Instant::now();
    let calls_before = rpc.stats.calls;
    let snap = snapshot(rpc, plan, &args.plan, block)?;
    let mut run = Run::new(&snap, Scenario::Chain);
    run.next_block_only();
    run.fetch_from(snap.source(rpc));
    run.advance_to(1).map_err(|e| anyhow::anyhow!("the runtime failed on block {}: {e}", snap.block + 1))?;
    let (state, reads) = report::read(&snap, Some(snap.source(rpc)));
    let (inputs, inputs_read) = fast::Inputs::read(&snap, Some(snap.source(rpc)));
    if plan.absorb(&run.take_gaps()) + plan.absorb(&reads) + plan.absorb(&inputs_read) > 0 {
        plan.save(&args.plan)?;
    }
    let timestamp = timestamp(rpc, &snap.hash)?;
    let loaded = started.elapsed().as_secs_f64();
    let fast = fast::project(&inputs, &scenarios(args), args.step, horizons);
    log::info!(
        "block {}: {} entries loaded in {:.1} s ({} RPC calls), projections in {:.2} s",
        snap.block,
        snap.keys_loaded,
        loaded,
        rpc.stats.calls - calls_before,
        started.elapsed().as_secs_f64() - loaded
    );
    Ok(Current { snap: Arc::new(snap), state, first: run.first().clone(), fast, timestamp })
}

fn scenarios(args: &Args) -> [Scenario; 2] {
    let root_sell_share = args.root_sell_share;
    [Scenario::MinersHold { root_sell_share }, Scenario::MinersSell { root_sell_share }]
}

/// State only long runs need (every epoch's inputs, the basket queue), kept
/// next to the per-block plan.
fn projection_plan_path(args: &Args) -> PathBuf {
    args.plan.with_file_name("projection-plan.json")
}

fn settings(args: &Args, horizons: &[(String, u64)]) -> Json {
    json!({
        "engine": "subtensor runtime (native)",
        "step_blocks": args.step,
        "horizon_blocks": horizons.last().map_or(0, |(_, b)| *b),
        "horizons": horizons.iter().map(|(name, b)| (name.clone(), json!(b))).collect::<serde_json::Map<_, _>>(),
        "scenarios": scenarios(args).iter().map(|s| s.name()).collect::<Vec<_>>(),
        "root_sell_share": args.root_sell_share,
    })
}

fn write_report(args: &Args, horizons: &[(String, u64)], now: &Current, shared: Option<&Shared>) -> Result<()> {
    let exact = shared.map(|s| s.projections.lock().expect("projections lock").clone());
    let doc = report::build(
        &now.snap,
        &now.state,
        &now.timestamp,
        &now.first,
        horizons,
        &now.fast,
        exact.as_ref(),
        settings(args, horizons),
    );
    let path = args.out.join("dtaostats.json");
    write_atomic(&path, &serde_json::to_vec(&doc)?)?;
    write_atomic(&args.out.join("dtaostats.csv"), report::csv(&doc).as_bytes())?;
    log::debug!("wrote {} and dtaostats.csv", path.display());
    Ok(())
}

/// Report every new finalized block (state, next block, fast projections).
/// With `--exact`, scenario workers also run the runtime's own block_step
/// through every horizon and the report is rewritten when one lands.
/// Without `--loop`, one report (and, with `--exact`, until those are done).
/// What to do when the node cannot be used: the node is all the tool talks to.
fn node_hint(url: &str) -> String {
    format!(
        "cannot use the node at {url}: point DTAOSTATS_NODE (or --node) at your subtensor node, for \
         example ws://host.docker.internal:9944 for a node on this host; the node is the only thing \
         contacted at runtime"
    )
}

fn run(rpc: &mut Rpc, args: &Args, plan: &mut Plan) -> Result<()> {
    let horizons = project::horizons(&args.horizons);
    anyhow::ensure!(!horizons.is_empty(), "--horizons needs at least one horizon of a day or more");
    let shared = Arc::new(Shared::new(projection_plan_path(args))?);
    let exact = args.exact.then_some(&*shared);
    let mut now = current(rpc, args, plan, &horizons, args.block).with_context(|| node_hint(rpc.url()))?;
    let first_block = now.snap.block;
    write_report(args, &horizons, &now, exact)?;
    log::info!("wrote {}", args.out.join("dtaostats.json").display());
    if !args.run_loop && !args.exact {
        return Ok(());
    }

    let (events, landed) = mpsc::channel();
    let keep_open = (!args.exact).then(|| events.clone());
    if args.exact {
        shared.publish_snapshot(now.snap.clone());
        for scenario in scenarios(args) {
            let (horizons, rpc, shared, events) = (horizons.clone(), rpc.clone(), shared.clone(), events.clone());
            let once = !args.run_loop;
            std::thread::Builder::new()
                .name(scenario.name().into())
                .spawn(move || project::work(scenario, horizons, rpc, shared, events, once))?;
        }
    }
    drop(events);

    // No signal handling needed: output is written atomically, so stopping the
    // process at any point leaves the last complete dtaostats.json in place.
    let interval = Duration::from_secs(args.interval);
    let mut next = Instant::now() + interval;
    loop {
        match landed.recv_timeout(next.saturating_duration_since(Instant::now())) {
            Ok(()) => {
                write_report(args, &horizons, &now, exact)?;
                let done = shared.projections.lock().expect("projections lock").complete_since(
                    first_block,
                    scenarios(args).len(),
                    &horizons,
                );
                if !args.run_loop && done {
                    log::info!("exact projections done; wrote {}", args.out.join("dtaostats.json").display());
                    return Ok(());
                }
            }
            Err(RecvTimeoutError::Timeout) => {
                next = Instant::now() + interval;
                if !args.run_loop {
                    continue;
                }
                match rpc.finalized_head().and_then(|h| rpc.block_number(&h)) {
                    Ok(head) if head != now.snap.block => match current(rpc, args, plan, &horizons, Some(head)) {
                        Ok(fresh) => {
                            now = fresh;
                            if args.exact {
                                shared.publish_snapshot(now.snap.clone());
                            }
                            write_report(args, &horizons, &now, exact)?;
                        }
                        Err(e) => log::error!("update failed: {e:#}"),
                    },
                    Ok(_) => log::debug!("no new finalized block"),
                    Err(e) => log::error!("node unreachable: {e:#}"),
                }
            }
            Err(RecvTimeoutError::Disconnected) => bail!("the projection workers stopped"),
        }
        let _ = &keep_open;
    }
}

/// Predict block N+1 from N with the runtime - the whole block, epochs
/// included - and compare with what the chain stored, value for value. Any
/// difference means the loaded state is incomplete or the build does not
/// match the chain's runtime.
fn verify(rpc: &mut Rpc, args: &Args, plan: &mut Plan, count: u64) -> Result<bool> {
    const ITEMS: [&str; 5] = ["TAO injected", "alpha injected", "chain buy TAO", "alpha emitted", "moving price"];
    let finalized = rpc.finalized_head().with_context(|| node_hint(rpc.url()))?;
    let head = rpc.block_number(&finalized)?;
    let start = args.block.unwrap_or(head - count);
    let mut all_ok = true;
    let extra_path = projection_plan_path(args);
    let mut extra = Plan::load(&extra_path)?;
    for b in start..start + count {
        // The per-block plan leaves out what epochs read: probe the whole
        // block and load that in batches (it goes into the projection plan).
        let mut snap = snapshot(rpc, plan, &args.plan, Some(b))?;
        for _ in 0..8 {
            let gaps = state::probing(|| sim::probe(&snap, true));
            if gaps.is_empty() {
                break;
            }
            extra.absorb(&gaps);
            snap.load(rpc, &gaps.missing, &gaps.iterated)?;
        }
        extra.save(&extra_path)?;
        let mut run = Run::new(&snap, Scenario::Chain);
        run.fetch_from(snap.source(rpc));
        run.advance_to(1).map_err(|e| anyhow::anyhow!("the runtime failed on block {}: {e}", b + 1))?;
        if extra.absorb(&run.take_gaps()) > 0 {
            extra.save(&extra_path)?;
        }
        let first = run.first();
        let next = rpc.block_hash(b + 1)?;

        let ids: Vec<u16> = first.tao_in_emission.keys().copied().collect();
        let mut keys: Vec<Vec<u8>> = Vec::with_capacity(ids.len() * ITEMS.len() + 1);
        for &id in &ids {
            let n = NetUid::from(id);
            keys.push(pallet_subtensor::SubnetTaoInEmission::<Runtime>::hashed_key_for(n));
            keys.push(pallet_subtensor::SubnetAlphaInEmission::<Runtime>::hashed_key_for(n));
            keys.push(pallet_subtensor::SubnetExcessTao::<Runtime>::hashed_key_for(n));
            keys.push(pallet_subtensor::SubnetAlphaOutEmission::<Runtime>::hashed_key_for(n));
            keys.push(pallet_subtensor::SubnetMovingPrice::<Runtime>::hashed_key_for(n));
        }
        keys.push(pallet_subtensor::EmissionGateBar::<Runtime>::hashed_key().to_vec());
        let values = rpc.values(&keys, &next)?;
        let decode = |v: &Option<Vec<u8>>, wide: bool| -> i128 {
            let mut input = v.as_deref().unwrap_or_default();
            if wide {
                i128::decode(&mut input).unwrap_or(0)
            } else {
                u64::decode(&mut input).map(i128::from).unwrap_or(0)
            }
        };

        let mut differ = [0usize; ITEMS.len()];
        for (row, &id) in ids.iter().enumerate() {
            let predicted = [
                i128::from(first.tao_in_emission[&id]),
                i128::from(first.alpha_in_emission[&id]),
                i128::from(first.excess_tao[&id]),
                i128::from(first.alpha_out_emission[&id]),
                first.moving_price_bits[&id],
            ];
            for (col, name) in ITEMS.iter().enumerate() {
                let chain = decode(&values[row * ITEMS.len() + col], col == 4);
                if predicted[col] != chain {
                    differ[col] += 1;
                    log::warn!("verify {b}->{}: sn{id} {name}: predicted {}, chain {chain}", b + 1, predicted[col]);
                }
            }
        }
        for (col, name) in ITEMS.iter().enumerate() {
            log::info!("verify {b}->{}  {name:<15} {} subnets, {} differ", b + 1, ids.len(), differ[col]);
        }
        let bar_chain = decode(values.last().expect("gate bar requested"), true) as u128;
        let bar_ok = bar_chain == first.gate_bar_bits;
        log::info!("verify {b}->{}  {:<15} {}", b + 1, "gate bar", if bar_ok { "equal" } else { "differs" });
        all_ok &= differ.iter().all(|d| *d == 0) && bar_ok;
    }
    Ok(all_ok)
}

fn main() -> Result<()> {
    // The runtime's own log lines are mostly noise outside a node (the
    // discovery probes run it on incomplete state on purpose): errors only.
    let filter = "info,runtime=error,pallet_subtensor=error,pallet_subtensor_swap=error";
    // sp_io opens a tracing span around every storage call; with no tracing
    // subscriber each one is forwarded to `log`. A subscriber that wants
    // nothing switches them off (a measurable share of a run otherwise).
    let _ = tracing::subscriber::set_global_default(tracing::subscriber::NoSubscriber::default());
    let logger = env_logger::Builder::from_env(env_logger::Env::default().default_filter_or(filter))
        .format_target(false)
        .build();
    log::set_max_level(logger.filter());
    log::set_boxed_logger(Box::new(state::QuietProbes(logger))).expect("logger set once");
    // Probes run runtime code on incomplete state and may panic on purpose
    // (caught there); only report panics that happen outside of them.
    let report_panic = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        if state::is_probing() {
            if let Some(at) = info.location() {
                log::debug!("probe panicked at {}:{}", at.file(), at.line());
            }
        } else {
            report_panic(info);
        }
    }));
    let args = Args::parse();
    let mut rpc = Rpc::new(&args.node)?;
    let mut plan = Plan::load(&args.plan)?;
    log::info!(
        "dtaostats-native {}, node {}, state plan: {} keys + {} prefixes",
        env!("CARGO_PKG_VERSION"),
        rpc.url(),
        plan.keys.len(),
        plan.prefixes.len()
    );

    if let Some(n) = args.verify {
        let ok = verify(&mut rpc, &args, &mut plan, n)?;
        std::process::exit(if ok { 0 } else { 1 });
    }
    run(&mut rpc, &args, &mut plan)
}
