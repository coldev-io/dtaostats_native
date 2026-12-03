//! dtaostats-native: the dtaostats.io numbers from the subtensor runtime itself, every block.
//!
//! The runtime (pallet-subtensor and friends, at one release tag) is linked in as a native
//! library and run over the node's state, read on demand. See README.md.

mod horizon;
mod logger;
mod metrics;
mod node;
mod output;
mod snapshot;
mod state;
mod verify;

use horizon::{EpochModel, Job, Shared};
use node::{Node, Recorder, Replay, Rpc};
use state::{Ext, Remote};
use std::panic::AssertUnwindSafe;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

#[global_allocator]
static ALLOC: tikv_jemallocator::Jemalloc = tikv_jemallocator::Jemalloc;

const USAGE: &str = "usage: dtaostats-native [--once [BLOCK] | --verify BLOCK | --horizon DAYS [--miners] [--block BLOCK] [--trace NETUID] [--epoch held|void|refresh] | --health [SECONDS]]
                        [--record FILE | --replay FILE]

  (no mode)         follow finalised blocks and write OUTPUT_DIR/dtaostats.json and .csv for each
  --once [BLOCK]    write the files for one block (default: the finalised head), without horizons
  --verify BLOCK    run BLOCK's hooks from BLOCK-1 and require a byte-exact match with the chain
  --horizon DAYS    step one horizon once, report its speed, and write every subnet's drop at the
                    end of each day to OUTPUT_DIR/horizon_<job>_<root_selling>_<block>.csv
                    (--miners: miners sell too; --trace: log one subnet ten times on the way;
                     --epoch: how validators act (default: WEIGHTS; void is for measuring only))
  --health [SECS]   exit 0 if dtaostats.json is younger than SECS (default 300), for Docker
  --record FILE     with --once, --verify or --horizon: save every node answer to FILE
  --replay FILE     with --once or --verify: answer from FILE instead of a node; with --horizon:
                    answer from FILE first and ask the node for anything it lacks

settings (environment): NODE_URL, OUTPUT_DIR, HORIZON_DAYS, ROOT_SELLING, FOLLOW, WEIGHTS, LOG_LEVEL";

/// Blocks behind the head that the loop still catches up one by one; further back it jumps.
const MAX_CATCH_UP: u32 = 20;

struct Settings {
    node_url: String,
    output_dir: PathBuf,
    horizon_days: Vec<u32>,
    root_selling: String,
    /// "best": every new best head as it is imported; "finalized": finalised heads only.
    follow: String,
    /// How validators act in a horizon (README, "Simulating the actors").
    weights: EpochModel,
}

fn env(name: &str, default: &str) -> String {
    std::env::var(name).ok().filter(|v| !v.trim().is_empty()).unwrap_or_else(|| default.to_string())
}

fn settings() -> Result<Settings, String> {
    let days = env("HORIZON_DAYS", "1,7,28");
    let horizon_days: Vec<u32> = days
        .split(',')
        .map(|d| d.trim().parse::<u32>().ok().filter(|d| (1..=365).contains(d)))
        .collect::<Option<_>>()
        .filter(|v: &Vec<u32>| !v.is_empty() && v.windows(2).all(|w| w[0] < w[1]))
        .ok_or(format!("HORIZON_DAYS={days:?}: whole days from 1 to 365, ascending, no repeats"))?;
    let root_selling = env("ROOT_SELLING", "chain");
    if root_selling != "chain" && root_selling != "none" {
        return Err(format!("ROOT_SELLING={root_selling:?}: chain or none"));
    }
    let follow = env("FOLLOW", "best");
    if follow != "best" && follow != "finalized" {
        return Err(format!("FOLLOW={follow:?}: best or finalized"));
    }
    let weights = match env("WEIGHTS", "refresh").as_str() {
        "refresh" => EpochModel::Refresh,
        "held" => EpochModel::Held,
        other => return Err(format!("WEIGHTS={other:?}: refresh or held")),
    };
    Ok(Settings {
        weights,
        follow,
        node_url: env("NODE_URL", "ws://127.0.0.1:9944"),
        output_dir: PathBuf::from(env("OUTPUT_DIR", "./data")),
        horizon_days,
        root_selling,
    })
}

/// The node URL as scheme, host and port only, so a key in a paid URL never reaches the log.
fn safe_url(url: &str) -> String {
    let (scheme, rest) = url.split_once("://").unwrap_or(("", url));
    let host = rest.split(['/', '?', '#']).next().unwrap_or("");
    let host = host.rsplit('@').next().unwrap_or(host);
    format!("{scheme}://{host}")
}

/// The horizon runs: one per horizon with root selling as set, plus 28 days with the miners
/// selling too (for the est 4-week yield). 28 days always runs, for the 4-week yields.
fn jobs(days: &[u32], epoch: EpochModel) -> Vec<Job> {
    let mut all: Vec<u32> = days.to_vec();
    if !all.contains(&metrics::FOUR_WEEKS) {
        all.push(metrics::FOUR_WEEKS);
    }
    all.sort_unstable();
    let mut out: Vec<Job> = all.into_iter().map(|days| Job { days, miners_sell: false, epoch }).collect();
    out.push(Job { days: metrics::FOUR_WEEKS, miners_sell: true, epoch });
    out
}

fn now_s() -> f64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs_f64()
}

fn panic_text(e: Box<dyn std::any::Any + Send>) -> String {
    e.downcast_ref::<String>().cloned().or_else(|| e.downcast_ref::<&str>().map(|s| s.to_string())).unwrap_or_else(|| "panic".into())
}

/// What one block's read produced.
struct BlockRun {
    snap: snapshot::Snapshot,
    remote: Remote,
    touched: Vec<node::Key>,
    misses: u64,
    pages: u64,
    read_s: f64,
}

/// Read the state the stats need at `hash`, prefetching the keys the last block read.
fn read_block(node: &dyn Node, hash: &str, learned: &[node::Key]) -> Result<BlockRun, String> {
    let t = Instant::now();
    let mut ext = Ext::new(node, Remote::new(hash), true);
    let snap = std::panic::catch_unwind(AssertUnwindSafe(|| {
        ext.prefetch(learned);
        sp_externalities::set_and_run_with_externalities(&mut ext, snapshot::read)
    }))
    .map_err(panic_text)?;
    let touched = ext.touched.drain().collect();
    Ok(BlockRun {
        snap,
        misses: ext.stats.misses,
        pages: ext.stats.pages,
        remote: std::mem::take(&mut ext.remote),
        touched,
        read_s: t.elapsed().as_secs_f64(),
    })
}

/// Turn finished horizon runs into the drops the metrics take, and their info for the JSON.
fn horizon_state(shared: &Shared, jobs: &[Job]) -> (metrics::Drops, Vec<output::HorizonInfo>) {
    let done = shared.done.lock().expect("lock").clone();
    let mut drops = metrics::Drops::default();
    let mut info = Vec::new();
    for job in jobs {
        let d = done.get(&job.name());
        if let Some(d) = d {
            if job.miners_sell {
                drops.root_and_miners = Some(d.drops.clone());
            } else {
                drops.root.insert(job.days, d.drops.clone());
            }
        }
        info.push(output::HorizonInfo {
            name: job.name(),
            days: job.days,
            miners_sell: job.miners_sell,
            from_block: d.map(|d| d.from_block),
            run_s: d.map(|d| d.run_s),
        });
    }
    (drops, info)
}

/// Write the pair of files for one snapshot.
fn write(s: &Settings, snap: &snapshot::Snapshot, drops: &metrics::Drops, horizons: &[output::HorizonInfo]) -> Result<metrics::Totals, String> {
    let (rows, totals) = metrics::compute(snap, drops, &s.horizon_days, s.root_selling == "chain");
    let json = output::to_json(&output::Doc {
        time: now_s(),
        block: snap.block,
        block_time: snap.time,
        spec_version: snap.spec_version,
        horizon_days: &s.horizon_days,
        root_selling: &s.root_selling,
        rows: &rows,
        totals: &totals,
        horizons,
    });
    let csv = output::to_csv(&rows, &s.horizon_days);
    std::fs::create_dir_all(&s.output_dir).map_err(|e| format!("{}: {e}", s.output_dir.display()))?;
    output::write_files(&s.output_dir, &[("dtaostats.json", &json), ("dtaostats.csv", &csv)]).map_err(|e| format!("write: {e}"))?;
    Ok(totals)
}

fn check_spec(snap: &snapshot::Snapshot) -> Result<(), String> {
    let native = node_subtensor_runtime::VERSION.spec_version;
    if snap.spec_version == native {
        Ok(())
    } else {
        Err(format!(
            "block {} runs spec {}, this build is spec {native}: keeping the last files; rebuild with the matching SUBTENSOR_TAG",
            snap.block, snap.spec_version
        ))
    }
}

/// Follow new heads (best or finalised, as FOLLOW says) for ever.
fn follow(s: &Settings) -> ! {
    let best = s.follow == "best";
    let jobs = jobs(&s.horizon_days, s.weights);
    let shared = Arc::new(Shared::default());
    horizon::spawn(jobs.clone(), shared.clone(), s.node_url.clone(), s.root_selling == "chain");
    let rpc = Rpc::new(&s.node_url);
    let mut heads = node::Heads::new(&s.node_url, best);
    // The last block written, and its hash.
    let mut last: Option<(u32, String)> = None;
    let mut learned: Vec<node::Key> = Vec::new();
    loop {
        let head = match heads.next() {
            Ok(h) => h,
            Err(e) => {
                log::error!(target: "dtaostats", "waiting for blocks: {e}");
                std::thread::sleep(Duration::from_secs(3));
                continue;
            }
        };
        // A best head can be replaced (a short reorg). Then the last block written is no longer
        // on the best chain: say so once, and carry on from the new head.
        let mut replaced = false;
        if best && let Some((l, lh)) = &last {
            match node::block_hash(&rpc, *l) {
                Ok(now) if now != *lh => {
                    log::warn!(target: "dtaostats", "block={l} replaced: was {lh}, now {now}");
                    replaced = true;
                }
                Ok(_) => {}
                Err(e) => log::warn!(target: "dtaostats", "block={l} could not be rechecked: {e}"),
            }
        }
        let from = match &last {
            Some((l, _)) if head <= *l && !replaced => continue,
            Some((l, _)) if head <= *l => head,
            Some((l, _)) if head - l <= MAX_CATCH_UP => if replaced { *l } else { l + 1 },
            Some((l, _)) => {
                log::warn!(target: "dtaostats", "{} blocks behind: jumping to {head}", head - l);
                head
            }
            None => head,
        };
        for block in from..=head {
            match one_block(s, &rpc, block, &mut learned, &shared, &jobs) {
                Ok(hash) => last = Some((block, hash)),
                Err(e) => {
                    log::error!(target: "dtaostats", "block={block} failed: {e}");
                    break;
                }
            }
        }
    }
}

fn one_block(s: &Settings, rpc: &Rpc, block: u32, learned: &mut Vec<node::Key>, shared: &Shared, jobs: &[Job]) -> Result<String, String> {
    let t = Instant::now();
    let (calls0, wait0) = rpc.usage();
    let hash = node::block_hash(rpc, block)?;
    let run = read_block(rpc, &hash, learned)?;
    check_spec(&run.snap)?;
    *learned = run.touched;
    let t_write = Instant::now();
    let (drops, info) = horizon_state(shared, jobs);
    let totals = write(s, &run.snap, &drops, &info)?;
    let write_s = t_write.elapsed().as_secs_f64();
    let (calls1, wait1) = rpc.usage();
    let subnets = metrics::listed(&run.snap).len();
    *shared.latest.lock().expect("lock") = Some(Arc::new(horizon::Base { block, remote: run.remote }));
    let horizons: Vec<String> = info.iter().map(|h| format!("{}@{}", h.name, h.from_block.map_or("-".into(), |b| b.to_string()))).collect();
    log::info!(
        target: "dtaostats",
        "block={block} head={} subnets={subnets} read_s={:.3} write_s={:.3} total_s={:.3} node_calls={} node_wait_s={:.3} misses={} pages={} age_s={:.1} dereg={} root_sells={} horizons={}",
        s.follow,
        run.read_s,
        write_s,
        t.elapsed().as_secs_f64(),
        calls1 - calls0,
        wait1 - wait0,
        run.misses,
        run.pages,
        now_s() - run.snap.time,
        run.snap.dereg.map_or("-".into(), |n| n.to_string()),
        totals.root_sells,
        horizons.join(",")
    );
    Ok(hash)
}

/// --once: one block's files, no horizons.
fn once(s: &Settings, node: &dyn Node, block: Option<u32>) -> Result<(), String> {
    let hash = match block {
        Some(b) => node::block_hash(node, b)?,
        None => node::finalized_head(node)?,
    };
    let run = read_block(node, &hash, &[])?;
    check_spec(&run.snap)?;
    let (drops, info) = horizon_state(&Shared::default(), &jobs(&s.horizon_days, s.weights));
    let totals = write(s, &run.snap, &drops, &info)?;
    let (calls, wait) = node.usage();
    log::info!(
        target: "dtaostats",
        "block={} subnets={} read_s={:.3} node_calls={calls} node_wait_s={wait:.3} misses={} pages={} dereg={} root_sells={} (no horizons with --once)",
        run.snap.block,
        metrics::listed(&run.snap).len(),
        run.read_s,
        run.misses,
        run.pages,
        run.snap.dereg.map_or("-".into(), |n| n.to_string()),
        totals.root_sells
    );
    Ok(())
}

/// --horizon: run one horizon once from a block and report how fast it went.
fn horizon_once(
    s: &Settings,
    rpc: &dyn Node,
    days: u32,
    miners: bool,
    block: Option<u32>,
    trace: Option<u16>,
    epoch: EpochModel,
) -> Result<(), String> {
    let hash = match block {
        Some(b) => node::block_hash(rpc, b)?,
        None => node::finalized_head(rpc)?,
    };
    let run = read_block(rpc, &hash, &[])?;
    check_spec(&run.snap)?;
    let base = horizon::Base { block: run.snap.block, remote: run.remote };
    let job = Job { days, miners_sell: miners, epoch };
    let (done, stats, reads) =
        std::panic::catch_unwind(AssertUnwindSafe(|| horizon::run(rpc, &base, &job, s.root_selling == "chain", trace, true))).map_err(panic_text)?;
    let blocks = days * metrics::BLOCKS_PER_DAY;
    log::info!(
        target: "dtaostats",
        "horizon {} from={} blocks={blocks} run_s={:.1} blocks_per_s={:.0} ms_per_block={:.2} {} node_reads={reads} last_read_step={}",
        job.name(),
        done.from_block,
        done.run_s,
        blocks as f64 / done.run_s,
        1000.0 * done.run_s / blocks as f64,
        horizon::stats_text(&stats),
        stats.last_read_step
    );
    let mut top: Vec<(&u16, &f64)> = done.drops.iter().collect();
    top.sort_by(|a, b| b.1.abs().partial_cmp(&a.1.abs()).unwrap_or(std::cmp::Ordering::Equal));
    let shown: Vec<String> = top.iter().take(10).map(|(n, d)| format!("sn{n}={d:.3}%")).collect();
    log::info!(target: "dtaostats", "largest drops: {}", shown.join(" "));
    // Every subnet's drop at the end of each day, for comparison with Part 2.
    let model = match job.epoch {
        EpochModel::Held => "",
        EpochModel::Void => "_void",
        EpochModel::Refresh => "_refresh",
    };
    let path = s.output_dir.join(format!("horizon_{}_{}{model}_{}.csv", job.name(), s.root_selling, done.from_block));
    let mut csv = String::from("netuid");
    for d in 1..=done.by_day.len() {
        csv.push_str(&format!(",day{d}"));
    }
    csv.push('\n');
    for n in done.drops.keys() {
        csv.push_str(&n.to_string());
        for day in &done.by_day {
            csv.push_str(&day.get(n).map_or(String::new(), |d| format!(",{d}")));
        }
        csv.push('\n');
    }
    std::fs::create_dir_all(&s.output_dir).and_then(|_| std::fs::write(&path, csv)).map_err(|e| format!("{}: {e}", path.display()))?;
    log::info!(target: "dtaostats", "daily drops written to {}", path.display());
    Ok(())
}

fn health(s: &Settings, max_age: u64) -> bool {
    let path = s.output_dir.join("dtaostats.json");
    std::fs::metadata(&path)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|m| SystemTime::now().duration_since(m).ok())
        .is_some_and(|age| age.as_secs() <= max_age)
}

fn fail(msg: &str) -> ! {
    log::error!(target: "dtaostats", "{msg}");
    std::process::exit(2);
}

fn main() {
    let _ = rustls::crypto::ring::default_provider().install_default();
    logger::init();
    let args: Vec<String> = std::env::args().skip(1).collect();
    let flag = |name: &str| args.iter().position(|a| a == name);
    let value = |name: &str| flag(name).and_then(|i| args.get(i + 1)).filter(|v| !v.starts_with("--")).cloned();
    let number = |name: &str| value(name).map(|v| v.parse::<u32>().unwrap_or_else(|_| fail(&format!("{name} {v}: not a number"))));

    if flag("--help").is_some() || flag("-h").is_some() {
        println!("{USAGE}");
        return;
    }
    let s = settings().unwrap_or_else(|e| fail(&e));
    if flag("--health").is_some() {
        std::process::exit(if health(&s, number("--health").unwrap_or(300).into()) { 0 } else { 1 });
    }

    // The node: live, recorded or replayed.
    let rpc = Rpc::new(&s.node_url);
    let replay = value("--replay").map(|p| Replay::load(&p).unwrap_or_else(|e| fail(&e)));
    let recorder = value("--record").map(|_| Recorder { inner: &rpc, log: Default::default() });
    let node: &dyn Node = match (&replay, &recorder) {
        (Some(r), _) => r,
        (None, Some(r)) => r,
        _ => &rpc,
    };
    let save = || {
        if let (Some(r), Some(p)) = (&recorder, value("--record")) {
            r.save(&p).unwrap_or_else(|e| fail(&e));
            log::info!(target: "dtaostats", "recorded {} node answers to {p}", r.log.borrow().len());
        }
    };

    if flag("--verify").is_some() {
        let block = number("--verify").unwrap_or_else(|| fail("--verify needs a block number"));
        let pass = match std::panic::catch_unwind(AssertUnwindSafe(|| verify::run(node, block))) {
            Ok(Ok(pass)) => pass,
            Ok(Err(e)) => fail(&e),
            Err(e) => fail(&panic_text(e)),
        };
        save();
        std::process::exit(if pass { 0 } else { 1 });
    }
    if flag("--once").is_some() {
        once(&s, node, number("--once")).unwrap_or_else(|e| fail(&e));
        save();
        return;
    }
    if flag("--horizon").is_some() {
        let days = number("--horizon").unwrap_or_else(|| fail("--horizon needs a number of days"));
        // A replayed horizon falls back to the node for any read the recording lacks.
        let fallback = replay.map(|r| r.or(&rpc));
        let node: &dyn Node = match (&fallback, &recorder) {
            (Some(f), _) => f,
            (None, Some(r)) => r,
            _ => &rpc,
        };
        let epoch = match value("--epoch") {
            None => s.weights,
            Some(text) => EpochModel::parse(&text).unwrap_or_else(|| fail("--epoch must be held, void or refresh")),
        };
        horizon_once(&s, node, days, flag("--miners").is_some(), number("--block"), number("--trace").map(|n| n as u16), epoch)
            .unwrap_or_else(|e| fail(&e));
        save();
        return;
    }
    if !args.is_empty() {
        fail(&format!("unknown arguments {args:?}\n{USAGE}"));
    }

    log::info!(
        target: "dtaostats",
        "start spec={} node={} output_dir={} horizon_days={} root_selling={} follow={} weights={} horizon_jobs={}",
        node_subtensor_runtime::VERSION.spec_version,
        safe_url(&s.node_url),
        s.output_dir.display(),
        s.horizon_days.iter().map(|d| d.to_string()).collect::<Vec<_>>().join(","),
        s.root_selling,
        s.follow,
        if s.weights == EpochModel::Refresh { "refresh" } else { "held" },
        jobs(&s.horizon_days, s.weights).iter().map(Job::name).collect::<Vec<_>>().join(",")
    );
    follow(&s);
}
