//! Reading blocks, running forecasts and writing the files: one block (`once`) or every
//! finalized block (`run`), with the forecasts renewed on worker threads.

use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use node_subtensor_runtime::Header;
use serde_json::json;

use crate::chain;
use crate::ext::Ext;
use crate::forecast::{self, Forecast, Scenario};
use crate::output::{self, Runs};
use crate::report::{self, Network};
use crate::rpc::{Node, RpcError};
use crate::store::{NodeUnavailable, Store};

pub struct Settings {
    pub node_url: String,
    pub min_interval: Duration,
    pub out: PathBuf,
    pub days: Vec<u32>,
    pub root_selling: f64,
    pub keep: usize,
    /// Items with at most this many keys are read whole.
    pub whole_item_limit: usize,
    pub forecasts: bool,
}

impl Settings {
    fn node(&self) -> Result<Node, RpcError> {
        let mut node = Node::new(&self.node_url)?;
        node.min_interval = self.min_interval;
        Ok(node)
    }

    fn scenarios(&self) -> [Scenario; 2] {
        [
            Scenario { root_selling: self.root_selling, miners_sell: false },
            Scenario { root_selling: self.root_selling, miners_sell: true },
        ]
    }
}

/// The newest forecast of each horizon, per scenario, as the workers reach them.
#[derive(Clone, Default)]
struct Forecasts {
    base: Runs,
    selling: Runs,
}

impl Forecasts {
    /// Keep every horizon `f` has reached, unless a run from a newer block already has it.
    fn offer(&mut self, f: &Forecast) {
        let runs = if f.scenario.miners_sell { &mut self.selling } else { &mut self.base };
        for (&days, points) in &f.horizons {
            if runs.get(&days).is_some_and(|old| old.from_block > f.from_block) {
                continue;
            }
            let start = f.start.clone();
            runs.insert(days, Forecast { horizons: [(days, points.clone())].into(), start, ..*f });
        }
    }

    /// "1d from 9649415, 7d none, ..." for the log line.
    fn ages(&self, days: &[u32]) -> String {
        days.iter()
            .map(|d| match (self.base.get(d), self.selling.get(d)) {
                (Some(b), Some(s)) if b.from_block == s.from_block => format!("{d}d {}", b.from_block),
                (b, s) => {
                    let at = |f: Option<&Forecast>| f.map_or("-".to_string(), |f| f.from_block.to_string());
                    format!("{d}d {}/{}", at(b), at(s))
                }
            })
            .collect::<Vec<_>>()
            .join(", ")
    }
}

/// Run `f` on a store, turning a node failure inside the runtime into an error.
fn guarded<T>(f: impl FnOnce() -> T) -> Result<T, RpcError> {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(f)).map_err(|payload| match payload.downcast::<NodeUnavailable>() {
        Ok(e) => RpcError(e.0),
        Err(other) => {
            let message = other
                .downcast_ref::<String>()
                .cloned()
                .or_else(|| other.downcast_ref::<&str>().map(|s| s.to_string()))
                .unwrap_or_else(|| "runtime panicked".into());
            RpcError(format!("runtime: {message}"))
        }
    })
}

/// A store at `hash`, warmed with the keys a previous store read.
fn store_at(settings: &Settings, previous: Option<Store>, hash: &str) -> Result<Store, RpcError> {
    match previous {
        Some(old) if old.at == hash => Ok(old),
        Some(old) => {
            let keys = old.read_keys();
            let mut store = old.moved_to(hash.to_string());
            store.prefetch(keys)?;
            Ok(store)
        }
        None => Ok(Store::new(settings.node()?, hash.to_string(), settings.whole_item_limit)),
    }
}

/// The figures of block `hash`: the runtime reads them from the block's state.
fn read_block(settings: &Settings, store: Option<Store>, header: &Header, hash: &str) -> Result<(Network, Store), RpcError> {
    let mut store = store_at(settings, store, hash)?;
    let spec = node_subtensor_runtime::VERSION.spec_version;
    let number = header.number as u64;
    let net = {
        let mut ext = Ext::new(&mut store);
        guarded(|| ext.execute(|| report::read(number, hash, spec)))?
    };
    Ok((net, store))
}

fn meta(settings: &Settings, read_seconds: f64, usage: &crate::rpc::Usage) -> output::Meta {
    output::Meta {
        generator: format!("dtaostats-native {}", env!("CARGO_PKG_VERSION")),
        root_selling: settings.root_selling,
        horizons: settings.days.clone(),
        read_seconds,
        node: json!({"requests": usage.requests, "calls": usage.calls, "bytes": usage.bytes}),
    }
}

fn publish(settings: &Settings, net: &Network, forecasts: &Forecasts, read_seconds: f64, usage: &crate::rpc::Usage) -> Result<(), RpcError> {
    let doc = output::build(net, &forecasts.base, &forecasts.selling, &meta(settings, read_seconds, usage));
    let paths = output::write(&doc, &settings.out, settings.keep).map_err(|e| RpcError(format!("writing {}: {e}", settings.out.display())))?;
    log::info!(
        target: "dtaostats",
        "block {}: {} subnets | chain {read_seconds:.1}s ({}) | forecasts from {} | wrote {}",
        net.block,
        net.subnets.len(),
        usage.summary(),
        forecasts.ages(&settings.days),
        paths.iter().map(|p| p.display().to_string()).collect::<Vec<_>>().join(", ")
    );
    Ok(())
}

/// One scenario's forecast from the state `store` holds (the block of `header`), to the
/// longest of `days`, timed from `started`.
fn forecast_on(
    store: &mut Store,
    header: &Header,
    scenario: Scenario,
    days: &[u32],
    started: Instant,
    progress: impl FnMut(&Forecast),
) -> Result<Forecast, RpcError> {
    let mut ext = Ext::new(store);
    guarded(|| ext.execute(|| forecast::run(header, days, scenario, started, progress)))
}

/// Both scenarios from the state `store` holds, side by side. The second one runs on a copy
/// of everything `store` has read, so the start state comes from the node once for both.
/// Each horizon reached goes to `shared`. Afterwards `store` also holds what the second
/// scenario read, for the next run's prefetch.
fn forecast_both(
    settings: &Settings,
    store: &mut Store,
    header: &Header,
    days: &[u32],
    started: Instant,
    shared: &Mutex<Forecasts>,
) -> Result<(), RpcError> {
    let [first, second] = settings.scenarios();
    let mut copy = store.fork()?;
    let offer = |f: &Forecast| {
        if let Ok(mut all) = shared.lock() {
            all.offer(f);
        }
    };
    let horizon = days.last().copied().unwrap_or(0);
    let (a, b) = std::thread::scope(|scope| {
        let other = std::thread::Builder::new()
            .name(format!("forecast-{horizon}d-est"))
            .spawn_scoped(scope, || forecast_on(&mut copy, header, second, days, started, offer));
        let a = forecast_on(store, header, first, days, started, offer);
        let b = match other {
            Ok(handle) => handle.join().unwrap_or_else(|_| Err(RpcError("forecast thread panicked".into()))),
            Err(e) => Err(RpcError(format!("starting a forecast thread: {e}"))),
        };
        (a, b)
    });
    store.absorb(copy);
    a.and(b).map(|_| ())
}

fn head(node: &mut Node, block: Option<u64>) -> Result<(String, Header), RpcError> {
    let hash = match block {
        Some(n) => node.block_hash(n)?,
        None => node.finalized_head()?,
    };
    let header = chain::header(node, &hash)?;
    Ok((hash, header))
}

/// The files for one block (the finalized head by default), forecasts included when set.
pub fn once(settings: &Settings, block: Option<u64>) -> Result<(), RpcError> {
    let mut node = settings.node()?;
    let (hash, header) = head(&mut node, block)?;
    let started = Instant::now();
    let (net, mut store) = read_block(settings, None, &header, &hash)?;
    let read_seconds = started.elapsed().as_secs_f64();
    let usage = store.node.usage;
    let shared = Mutex::new(Forecasts::default());
    if settings.forecasts {
        forecast_both(settings, &mut store, &header, &settings.days, Instant::now(), &shared)?;
    }
    let forecasts = shared.into_inner().unwrap_or_default();
    publish(settings, &net, &forecasts, read_seconds, &usage)
}

/// A worker that forecasts one horizon again and again, each time from the newest finalized
/// block, and offers every horizon it reaches on the way. With a worker per horizon, a short
/// horizon is renewed as often as its own length allows instead of waiting for the longest.
fn forecast_worker(settings: Arc<Settings>, horizon: u32, shared: Arc<Mutex<Forecasts>>) {
    lower_priority();
    let days: Vec<u32> = settings.days.iter().copied().filter(|&d| d <= horizon).collect();
    let mut store: Option<Store> = None;
    loop {
        let outcome = settings.node().and_then(|mut node| {
            let (hash, header) = head(&mut node, None)?;
            // a run's times include reading its start state
            let started = Instant::now();
            let mut state = store_at(&settings, store.take(), &hash)?;
            forecast_both(&settings, &mut state, &header, &days, started, &shared)?;
            store = Some(state);
            Ok(())
        });
        if let Err(e) = outcome {
            log::error!(target: "dtaostats", "forecast to {horizon} days failed: {e}; starting again in 30s");
            store = None;
            std::thread::sleep(Duration::from_secs(30));
        }
    }
}

/// Forecast threads give way to the per-block update: nice +10. On Linux the nice value
/// belongs to the thread (and threads it starts inherit it), so this lowers only the worker.
fn lower_priority() {
    // SAFETY: nice() on the calling thread; raising one's own nice value needs no privilege
    unsafe {
        libc::nice(10);
    }
}

/// Write the files for every finalized block until stopped; forecasts run alongside.
pub fn run(settings: Settings) -> Result<(), RpcError> {
    let settings = Arc::new(settings);
    let shared = Arc::new(Mutex::new(Forecasts::default()));
    if settings.forecasts {
        for &horizon in &settings.days {
            let (s, f) = (settings.clone(), shared.clone());
            std::thread::Builder::new()
                .name(format!("forecast-{horizon}d"))
                .spawn(move || forecast_worker(s, horizon, f))
                .map_err(|e| RpcError(format!("starting a forecast worker: {e}")))?;
        }
    }
    let mut node = settings.node()?;
    let mut store: Option<Store> = None;
    let mut last: Option<u64> = None;
    loop {
        let step = (|| -> Result<usize, RpcError> {
            let (_, head_header) = head(&mut node, None)?;
            let due = due_blocks(last, head_header.number as u64);
            for &number in &due {
                let hash = node.block_hash(number)?;
                let header = chain::header(&mut node, &hash)?;
                let started = Instant::now();
                let before = store.as_ref().map(|s| s.node.usage).unwrap_or_default();
                let (net, s) = read_block(&settings, store.take(), &header, &hash)?;
                let usage = s.node.usage.since(&before);
                store = Some(s);
                let forecasts = shared.lock().map(|f| f.clone()).unwrap_or_default();
                publish(&settings, &net, &forecasts, started.elapsed().as_secs_f64(), &usage)?;
                last = Some(number);
            }
            Ok(due.len())
        })();
        if let Err(e) = step {
            log::error!(target: "dtaostats", "update failed: {e}; trying again with the next block");
            store = None;
        }
        // one small request every two seconds to see whether a new block is final
        std::thread::sleep(Duration::from_secs(2));
    }
}

/// Whether `dir/dtaostats.json` was written less than `age` ago.
pub fn fresh(dir: &std::path::Path, age: Duration) -> bool {
    std::fs::metadata(dir.join("dtaostats.json"))
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.elapsed().ok())
        .is_some_and(|elapsed| elapsed < age)
}

/// Started as root (a container's default), continue as the owner of the output
/// directory: the files then belong to whoever owns it, and nothing keeps running as
/// root. A root-owned directory leaves things as they are.
pub fn drop_root(dir: &std::path::Path) {
    use std::os::unix::fs::MetadataExt;
    // SAFETY: plain libc calls on the current process, before any thread is started
    if unsafe { libc::geteuid() } != 0 || std::fs::create_dir_all(dir).is_err() {
        return;
    }
    let Ok(meta) = std::fs::metadata(dir) else { return };
    if meta.uid() == 0 {
        return;
    }
    let ok = unsafe { libc::setgroups(0, std::ptr::null()) == 0 && libc::setgid(meta.gid()) == 0 && libc::setuid(meta.uid()) == 0 };
    if ok {
        log::info!(target: "dtaostats", "running as uid {}, the owner of {}", meta.uid(), dir.display());
    } else {
        log::warn!(target: "dtaostats", "could not switch to the owner of {}; still running as root", dir.display());
    }
}

/// Most blocks a late update catches up on; older ones are skipped.
const MAX_CATCH_UP: u64 = 3;

/// The blocks to write now that `head` is final: every block since `last`, the newest
/// `MAX_CATCH_UP` after a stall.
fn due_blocks(last: Option<u64>, head: u64) -> Vec<u64> {
    match last {
        None => vec![head],
        Some(last) if head <= last => vec![],
        Some(last) => {
            let first = (last + 1).max(head.saturating_sub(MAX_CATCH_UP - 1));
            if first > last + 1 {
                log::warn!(target: "dtaostats", "skipping blocks {}-{}: more than {MAX_CATCH_UP} behind", last + 1, first - 1);
            }
            (first..=head).collect()
        }
    }
}

/// Measure a forecast: run one scenario from the head for the given days and report timings.
pub fn measure(settings: &Settings, block: Option<u64>) -> Result<(), RpcError> {
    let mut node = settings.node()?;
    let (hash, header) = head(&mut node, block)?;
    let scenario = settings.scenarios()[0];
    let started = Instant::now();
    let mut store = Store::new(node, hash.clone(), settings.whole_item_limit);
    let f = forecast_on(&mut store, &header, scenario, &settings.days, started, |_| {})?;
    log::info!(
        target: "dtaostats",
        "forecast from block {}: {:.1}s in all, {} values read ({}), horizons {:?}",
        f.from_block,
        started.elapsed().as_secs_f64(),
        store.stats.values,
        store.node.usage.summary(),
        f.horizons.keys().collect::<Vec<_>>()
    );
    for netuid in [64u16, 72, 3, 51] {
        if let (Some(s), Some((d, h))) = (f.start.get(&netuid), f.horizons.iter().next_back()) {
            if let Some(p) = h.get(&netuid) {
                log::info!(
                    target: "dtaostats",
                    "  sn{netuid}: price {:.6} -> {:.6} after {d} days ({:+.2}%), staker yield {:.3}%",
                    s.price,
                    p.price,
                    (p.price / s.price - 1.0) * 100.0,
                    p.staker_yield * 100.0
                );
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::forecast::Point;

    fn run(from_block: u64, days: &[u32], price: f64) -> Forecast {
        let point = |p: f64| [(3u16, Point { price: p, ..Point::default() })].into_iter().collect::<std::collections::HashMap<_, _>>();
        Forecast {
            scenario: Scenario { root_selling: 1.0, miners_sell: false },
            from_block,
            start: point(1.0),
            horizons: days.iter().map(|&d| (d, point(price))).collect(),
            seconds: 1.0,
        }
    }

    #[test]
    fn each_horizon_keeps_its_newest_run() {
        let mut all = Forecasts::default();
        all.offer(&run(100, &[1, 7, 28], 0.5)); // a long run that started at block 100
        all.offer(&run(150, &[1], 0.9)); // a newer short one
        all.offer(&run(120, &[1, 7], 0.7)); // older than the 1-day run, newer for 7 days
        let from = |d: u32| all.base.get(&d).map(|f| (f.from_block, f.horizons.len(), f.horizons[&d][&3].price));
        assert_eq!(from(1), Some((150, 1, 0.9)));
        assert_eq!(from(7), Some((120, 1, 0.7)));
        assert_eq!(from(28), Some((100, 1, 0.5)));
        assert!(all.selling.is_empty());
        assert_eq!(all.ages(&[1, 7, 28]), "1d 150/-, 7d 120/-, 28d 100/-");
    }

    #[test]
    fn every_block_and_a_bounded_catch_up() {
        assert_eq!(due_blocks(None, 100), vec![100]);
        assert_eq!(due_blocks(Some(100), 100), Vec::<u64>::new());
        assert_eq!(due_blocks(Some(100), 102), vec![101, 102]);
        assert_eq!(due_blocks(Some(100), 110), vec![108, 109, 110]);
    }
}
