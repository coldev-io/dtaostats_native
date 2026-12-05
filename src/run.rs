//! The block loop: one pair of files per finalized block, forecasts in the background.

use crate::backend::Store;
use crate::config::Config;
use crate::forecast::{self, ForecastResult, NextBlock};
use crate::rpc::Rpc;
use crate::sim::Chain;
use crate::{state, stats};
use sp_core::H256;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Instant, SystemTime, UNIX_EPOCH};


/// The latest complete forecast per scenario, and the one being computed.
#[derive(Default)]
struct Slot {
    complete: Option<ForecastResult>,
    partial: Option<ForecastResult>,
}

impl Slot {
    fn shown(&self) -> Option<ForecastResult> {
        self.complete.clone().or_else(|| self.partial.clone())
    }
}

#[derive(Clone)]
pub struct Forecasts {
    slots: Arc<Mutex<Vec<Slot>>>,
    running: Arc<std::sync::atomic::AtomicUsize>,
}

impl Forecasts {
    pub fn new(n: usize) -> Self {
        Forecasts {
            slots: Arc::new(Mutex::new((0..n).map(|_| Slot::default()).collect())),
            running: Default::default(),
        }
    }

    /// The shown result of each scenario, in config order.
    fn get(&self) -> Vec<Option<ForecastResult>> {
        self.slots.lock().expect("forecast lock").iter().map(|s| s.shown()).collect()
    }

    fn busy(&self) -> bool {
        self.running.load(std::sync::atomic::Ordering::SeqCst) > 0
    }

    /// Start both scenarios from `store` (block `n`) on their own threads and node connections.
    fn start(&self, cfg: &Config, store: &Store, n: u32, hash: H256) {
        let horizons: Vec<u32> = cfg.horizon_days.iter().map(|d| d * 7200).collect();
        for (i, sc) in cfg.scenarios.iter().cloned().enumerate() {
            let mut st = store.clone();
            st.rpc = Some(cfg.rpc());
            st.root_of_at = None;
            let slots = self.slots.clone();
            let running = self.running.clone();
            let hz = horizons.clone();
            running.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            std::thread::Builder::new()
                .name(format!("forecast-{i}"))
                .stack_size(64 << 20)
                .spawn(move || {
                    let s2 = slots.clone();
                    let label = sc.label();
                    let r = forecast::forecast(st, n, hash, &hz, sc, |p| {
                        let mut g = s2.lock().expect("forecast lock");
                        g[i].partial = Some(p.clone());
                        log::info!(
                            "forecast {} from #{}: {} blocks after {:.0} s ({:.0} blocks/s)",
                            p.scenario,
                            p.from_block,
                            p.points.last().map(|x| x.blocks).unwrap_or(0),
                            p.run_s,
                            p.blocks_per_s
                        );
                    });
                    let mut g = slots.lock().expect("forecast lock");
                    match r {
                        Ok(r) => {
                            g[i].complete = Some(r);
                            g[i].partial = None;
                        }
                        Err(e) => log::error!("forecast {label} from #{n} failed: {e}"),
                    }
                    running.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
                })
                .expect("spawn forecast thread");
        }
    }
}

pub struct BlockOut {
    pub json: String,
    pub csv: String,
    /// Daily price and yield paths of the shown forecasts (forecast.json).
    pub paths: String,
    pub subnets: usize,
    pub prefetch_s: f64,
    pub exec_s: f64,
    pub next_ms: f64,
}

/// Compute one block's files. Returns them and the store (for the next block's prefetch).
pub fn compute_block(
    cfg: &Config,
    rpc: &Rpc,
    n: u32,
    hash: H256,
    warm: Option<&Store>,
    fc: &Forecasts,
    start_forecast: bool,
) -> Result<(BlockOut, Store), String> {
    let t0 = Instant::now();
    let store = match warm {
        Some(w) => w.prefetch_for(hash)?,
        None => Store::new(Some(rpc.clone()), hash),
    };
    let prefetch_s = t0.elapsed().as_secs_f64();
    let t1 = Instant::now();
    let mut chain = Chain::new(store);
    let (raw, spec) = chain.run_batched(crate::sim::SPEC_ROUNDS, || (state::chain(), node_subtensor_runtime::VERSION.spec_version))?;
    if raw.block != n {
        return Err(format!("state says block {} for #{n}", raw.block));
    }
    // A clean copy of the state cache (before the next-block run touches the overlay) seeds the
    // forecasts.
    if start_forecast && cfg.forecast && !fc.busy() {
        let st = chain.backend.store.borrow().clone();
        fc.start(cfg, &st, n, hash);
    }
    let next: Option<NextBlock> = if !cfg.next_block {
        None
    } else {
        match forecast::next_block(&mut chain, n, hash) {
            Ok(nb) => Some(nb),
            Err(e) => {
                log::warn!("block #{n}: next-block run failed: {e}");
                None
            }
        }
    };
    let exec_s = t1.elapsed().as_secs_f64();
    let settings = cfg.settings();
    let fcs = fc.get();
    let labelled: Vec<(String, Option<&ForecastResult>)> =
        cfg.scenarios.iter().zip(fcs.iter()).map(|(s, f)| (s.label(), f.as_ref())).collect();
    let f_root = fcs.iter().flatten().next().cloned();
    let marks = stats::dereg_marks(&raw, raw.prune_candidate, raw.network_immunity_period);
    let rows = stats::rows(&raw, &settings, &labelled, &marks);
    let totals = stats::totals(&raw, &rows, next.as_ref());
    let now = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs_f64()).unwrap_or(0.0);
    let hash_s = crate::rpc::hex_h256(&hash);
    let meta = serde_json::json!({
        "generator": format!("dtaostats-native {}", env!("CARGO_PKG_VERSION")),
        "subtensor": include_str!("../SUBTENSOR_TAG").trim(),
        "block_timestamp_ms": raw.timestamp_ms,
        "alpha_out": format!("{:?}", cfg.alpha_out).to_lowercase(),
        "root_sell_flag_next": next.as_ref().map(|x| x.root_sell_flag),
        "forecast_scenarios": cfg.scenarios,
        "forecast_horizons_reached": f_root.as_ref().map(|f| f.points.iter().map(|p| p.blocks).collect::<Vec<_>>()),
        "forecast_run_s": f_root.as_ref().map(|f| f.run_s),
    });
    let m = stats::Meta {
        time: now,
        block: n,
        hash: &hash_s,
        spec_version: spec,
        forecast_from: f_root.as_ref().map(|f| f.from_block),
        extra: meta,
    };
    let labels: Vec<String> = cfg.scenarios.iter().map(|s| s.label()).collect();
    let json = stats::json(&rows, &totals, next.as_ref(), &settings, &labels, &m);
    let csv = stats::csv(&rows, next.as_ref(), &settings, &labels);
    let paths = stats::forecast_paths(&labelled);
    let store = std::mem::take(&mut *chain.backend.store.borrow_mut());
    Ok((
        BlockOut {
            json,
            csv,
            paths,
            subnets: rows.len(),
            prefetch_s,
            exec_s,
            next_ms: next.as_ref().map(|x| x.exec_ms).unwrap_or(0.0),
        },
        store,
    ))
}

fn write_atomic(path: &Path, data: &str) -> std::io::Result<()> {
    let tmp = path.with_extension("tmp");
    std::fs::write(&tmp, data)?;
    std::fs::rename(&tmp, path)
}

pub fn write_files(cfg: &Config, n: u32, out: &BlockOut) -> std::io::Result<()> {
    let dir = &cfg.out_dir;
    std::fs::create_dir_all(dir.join("blocks"))?;
    write_atomic(&dir.join("blocks").join(format!("dtaostats-{n}.json")), &out.json)?;
    if cfg.archive_csv {
        write_atomic(&dir.join("blocks").join(format!("dtaostats-{n}.csv")), &out.csv)?;
    }
    write_atomic(&dir.join("forecast.json"), &out.paths)?;
    // The CSV first, so a reader that sees a new JSON also finds its CSV.
    write_atomic(&dir.join("dtaostats.csv"), &out.csv)?;
    write_atomic(&dir.join("dtaostats.json"), &out.json)?;
    if cfg.keep_blocks > 0 && n as u64 > cfg.keep_blocks {
        for ext in ["json", "csv"] {
            let old = dir.join("blocks").join(format!("dtaostats-{}.{ext}", n as u64 - cfg.keep_blocks));
            let _ = std::fs::remove_file(old);
        }
    }
    Ok(())
}

pub fn follow(cfg: &Config) -> i32 {
    let rpc = cfg.rpc();
    log::info!(
        "start: node={} out={} horizons={:?}d forecast={} alpha_out={:?} runtime spec {} ({})",
        crate::rpc::redact(&cfg.node_url),
        cfg.out_dir.display(),
        cfg.horizon_days,
        cfg.forecast,
        cfg.alpha_out,
        node_subtensor_runtime::VERSION.spec_version,
        include_str!("../SUBTENSOR_TAG").trim()
    );
    let fc = Forecasts::new(cfg.scenarios.len());
    let mut warm: Option<Store> = None;
    let mut last: Option<u32> = None;
    let mut spec_warned = 0u32;
    loop {
        let head = rpc.finalized_head().and_then(|h| rpc.header(h).map(|hd| (h, hd.number)));
        let (head_hash, head_n) = match head {
            Ok(x) => x,
            Err(e) => {
                log::warn!("node: {e}; retrying");
                std::thread::sleep(std::time::Duration::from_secs(5));
                continue;
            }
        };
        if last.map(|l| head_n <= l).unwrap_or(false) {
            std::thread::sleep(std::time::Duration::from_millis(cfg.poll_ms));
            continue;
        }
        // Every finalized block in order, unless far behind (then jump to the head).
        let todo: Vec<u32> = match last {
            Some(l) if head_n - l <= cfg.catchup_max => (l + 1..=head_n).collect(),
            Some(l) => {
                log::warn!("{} blocks behind; jumping to #{head_n}", head_n - l);
                vec![head_n]
            }
            None => vec![head_n],
        };
        for n in todo {
            let hash = if n == head_n {
                head_hash
            } else {
                match rpc.block_hash(n as u64) {
                    Ok(Some(h)) => h,
                    _ => continue,
                }
            };
            match rpc.runtime_version(hash) {
                Ok((_, spec)) if spec != node_subtensor_runtime::VERSION.spec_version => {
                    if spec_warned % 100 == 0 {
                        log::error!(
                            "block #{n} runs runtime spec {spec}, this build links spec {}: rebuild with the matching SUBTENSOR_TAG; files not updated",
                            node_subtensor_runtime::VERSION.spec_version
                        );
                    }
                    spec_warned += 1;
                    last = Some(n);
                    continue;
                }
                _ => {}
            }
            let t = Instant::now();
            let posts0 = rpc.stats.snapshot();
            let w = if last.map(|l| l + 1) == Some(n) { warm.as_ref() } else { None };
            match compute_block(cfg, &rpc, n, hash, w, &fc, true) {
                Ok((out, st)) => {
                    let tw = Instant::now();
                    if let Err(e) = write_files(cfg, n, &out) {
                        log::error!("writing files: {e}");
                    }
                    let posts1 = rpc.stats.snapshot();
                    log::info!(
                        "block #{n}: {} subnets, prefetch {:.2}s, state+hooks {:.2}s (next-block hooks {:.0} ms), write {:.3}s, total {:.2}s, node posts {}, {:.1} MB",
                        out.subnets,
                        out.prefetch_s,
                        out.exec_s,
                        out.next_ms,
                        tw.elapsed().as_secs_f64(),
                        t.elapsed().as_secs_f64(),
                        posts1.0 - posts0.0,
                        (posts1.2 - posts0.2) as f64 / 1e6
                    );
                    warm = Some(st);
                }
                Err(e) => {
                    log::error!("block #{n} failed: {e}");
                    warm = None;
                }
            }
            last = Some(n);
        }
    }
}

pub fn once(cfg: &Config, block: Option<u64>) -> i32 {
    let rpc = cfg.rpc();
    let hash = match block {
        Some(b) => match rpc.block_hash(b) {
            Ok(Some(h)) => h,
            other => {
                log::error!("block {b}: {other:?}");
                return 1;
            }
        },
        None => match rpc.finalized_head() {
            Ok(h) => h,
            Err(e) => {
                log::error!("{e}");
                return 1;
            }
        },
    };
    let n = match rpc.header(hash) {
        Ok(h) => h.number,
        Err(e) => {
            log::error!("{e}");
            return 1;
        }
    };
    let fc = Forecasts::new(cfg.scenarios.len());
    let t = Instant::now();
    let (out, st) = match compute_block(cfg, &rpc, n, hash, None, &fc, true) {
        Ok(x) => x,
        Err(e) => {
            log::error!("block #{n}: {e}");
            return 1;
        }
    };
    log::info!("block #{n}: state and next-block hooks in {:.2}s", t.elapsed().as_secs_f64());
    let mut out = out;
    if cfg.forecast {
        while fc.busy() {
            std::thread::sleep(std::time::Duration::from_millis(500));
        }
        // Recompute the files with the finished forecasts (state is cached: no new reads).
        match compute_block(cfg, &rpc, n, hash, Some(&st), &fc, false) {
            Ok((o, _)) => out = o,
            Err(e) => log::warn!("{e}"),
        }
    }
    if let Err(e) = write_files(cfg, n, &out) {
        log::error!("writing files: {e}");
        return 1;
    }
    log::info!("wrote {} for #{n} in {:.1}s", cfg.out_dir.display(), t.elapsed().as_secs_f64());
    0
}

pub fn forecast_timing(cfg: &Config, blocks: u32, from: Option<u64>) -> i32 {
    let rpc = cfg.rpc();
    let head = match from {
        Some(b) => rpc.block_hash(b).and_then(|h| h.ok_or_else(|| format!("block {b} unknown"))),
        None => rpc.finalized_head(),
    };
    let hash = match head {
        Ok(h) => h,
        Err(e) => {
            log::error!("{e}");
            return 1;
        }
    };
    let n = rpc.header(hash).map(|h| h.number).unwrap_or(0);
    let t = Instant::now();
    let mut chain = Chain::new(Store::new(Some(rpc.clone()), hash));
    match forecast::next_block(&mut chain, n, hash) {
        Ok(nb) => log::info!("next block #{}: {:.1}s cold (hooks {:.1} ms)", n + 1, t.elapsed().as_secs_f64(), nb.exec_ms),
        Err(e) => {
            log::error!("{e}");
            return 1;
        }
    }
    let store = std::mem::take(&mut *chain.backend.store.borrow_mut());
    let mut warm = Chain::new(store.clone());
    if let Ok(nb) = forecast::next_block(&mut warm, n, hash) {
        log::info!("next block #{} again, state cached: hooks {:.1} ms", n + 1, nb.exec_ms);
    }
    let hz = [blocks / 4, blocks / 2, blocks];
    for sc in cfg.scenarios.iter().cloned() {
        let r = forecast::forecast(store.clone(), n, hash, &hz, sc, |p| {
            log::info!("  {}: {} blocks after {:.1}s ({:.0} blocks/s)", p.scenario, p.points.last().map(|x| x.blocks).unwrap_or(0), p.run_s, p.blocks_per_s);
        });
        match r {
            Ok(r) => {
                for netuid in [1u16, 49, 64, 72, 86] {
                    log::info!(
                        "  {} sn{netuid}: price drop % at {:?} blocks: {:?}",
                        r.scenario,
                        hz,
                        hz.iter().map(|h| r.drop_pct(netuid, *h).map(|x| (x * 1e4).round() / 1e4)).collect::<Vec<_>>()
                    );
                }
                log::info!("  {}: swap errors {}", r.scenario, r.swap_errors);
            }
            Err(e) => {
                log::error!("forecast: {e}");
                return 1;
            }
        }
    }
    0
}

pub fn health(cfg: &Config, max_age: u64) -> i32 {
    let p = cfg.out_dir.join("dtaostats.json");
    match std::fs::metadata(&p).and_then(|m| m.modified()) {
        Ok(t) if t.elapsed().map(|e| e.as_secs() <= max_age).unwrap_or(false) => 0,
        _ => 1,
    }
}

/// `bench BLOCK`: time the parts of the block hooks (development aid).
pub fn bench(cfg: &Config, block: u64) -> i32 {
    let rpc = cfg.rpc();
    let hash = match rpc.block_hash(block) {
        Ok(Some(h)) => h,
        other => {
            log::error!("block {block}: {other:?}");
            return 1;
        }
    };
    let warm = std::env::var("BENCH_WARM").ok().and_then(|v| v.parse().ok()).unwrap_or(400);
    let blocks = std::env::var("BENCH_BLOCKS").ok().and_then(|v| v.parse().ok()).unwrap_or(30);
    match forecast::bench(Store::new(Some(rpc), hash), block as u32, hash, warm, blocks) {
        Ok(()) => 0,
        Err(e) => {
            log::error!("{e}");
            1
        }
    }
}
