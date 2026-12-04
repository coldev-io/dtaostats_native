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
use crate::output;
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

/// The latest forecasts of the two scenarios, as the workers finish horizons.
#[derive(Default)]
struct Forecasts {
    base: Option<Forecast>,
    selling: Option<Forecast>,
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
    let doc = output::build(net, forecasts.base.as_ref(), forecasts.selling.as_ref(), &meta(settings, read_seconds, usage));
    let paths = output::write(&doc, &settings.out, settings.keep).map_err(|e| RpcError(format!("writing {}: {e}", settings.out.display())))?;
    let age = |f: &Option<Forecast>| f.as_ref().map_or("none".into(), |f| format!("from block {}", f.from_block));
    log::info!(
        target: "dtaostats",
        "block {}: {} subnets | chain {read_seconds:.1}s ({}) | forecasts {} / {} | wrote {}",
        net.block,
        net.subnets.len(),
        usage.summary(),
        age(&forecasts.base),
        age(&forecasts.selling),
        paths.iter().map(|p| p.display().to_string()).collect::<Vec<_>>().join(", ")
    );
    Ok(())
}

/// One forecast from the state of block `hash`.
fn forecast_at(settings: &Settings, store: Option<Store>, header: &Header, hash: &str, scenario: Scenario, progress: impl FnMut(&Forecast)) -> Result<(Forecast, Store), RpcError> {
    let mut store = store_at(settings, store, hash)?;
    let days = settings.days.clone();
    let result = {
        let mut ext = Ext::new(&mut store);
        guarded(|| ext.execute(|| forecast::run(header, &days, scenario, progress)))?
    };
    Ok((result, store))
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
    let (net, store) = read_block(settings, None, &header, &hash)?;
    let read_seconds = started.elapsed().as_secs_f64();
    let usage = store.node.usage;
    let mut forecasts = Forecasts::default();
    if settings.forecasts {
        let mut store = Some(store);
        for scenario in settings.scenarios() {
            let (f, s) = forecast_at(settings, store.take(), &header, &hash, scenario, |_| {})?;
            if scenario.miners_sell { forecasts.selling = Some(f) } else { forecasts.base = Some(f) }
            store = Some(s);
        }
    }
    publish(settings, &net, &forecasts, read_seconds, &usage)
}

/// A worker that runs one scenario's forecast again and again, each time from the newest
/// finalized block, and shares each horizon as soon as it is reached.
fn forecast_worker(settings: Arc<Settings>, scenario: Scenario, shared: Arc<Mutex<Forecasts>>) {
    let mut store: Option<Store> = None;
    loop {
        let outcome = settings.node().and_then(|mut node| {
            let (hash, header) = head(&mut node, None)?;
            let publish_progress = |f: &Forecast| {
                if let Ok(mut all) = shared.lock() {
                    let slot = if scenario.miners_sell { &mut all.selling } else { &mut all.base };
                    // a newer run replaces the older one horizon by horizon
                    match slot {
                        Some(old) if old.from_block > f.from_block => {}
                        Some(old) if old.from_block == f.from_block => *old = f.clone(),
                        Some(old) => {
                            let mut merged = old.clone();
                            for (d, points) in &f.horizons {
                                merged.horizons.insert(*d, points.clone());
                            }
                            if f.horizons.len() == settings.days.len() {
                                merged = f.clone();
                            }
                            *old = merged;
                        }
                        None => *slot = Some(f.clone()),
                    }
                }
            };
            let (_, s) = forecast_at(&settings, store.take(), &header, &hash, scenario, publish_progress)?;
            store = Some(s);
            Ok(())
        });
        if let Err(e) = outcome {
            log::error!(target: "dtaostats", "forecast ({}) failed: {e}; starting again in 30s", forecast::scenario_name(scenario));
            store = None;
            std::thread::sleep(Duration::from_secs(30));
        }
    }
}

/// Write the files for every finalized block until stopped; forecasts run alongside.
pub fn run(settings: Settings) -> Result<(), RpcError> {
    let settings = Arc::new(settings);
    let shared = Arc::new(Mutex::new(Forecasts::default()));
    if settings.forecasts {
        for scenario in settings.scenarios() {
            let (s, f) = (settings.clone(), shared.clone());
            std::thread::Builder::new()
                .name(format!("forecast-{}", if scenario.miners_sell { "est" } else { "base" }))
                .spawn(move || forecast_worker(s, scenario, f))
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
                let forecasts = shared.lock().map(|f| Forecasts { base: f.base.clone(), selling: f.selling.clone() }).unwrap_or_default();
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
    let (f, store) = forecast_at(settings, None, &header, &hash, scenario, |_| {})?;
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
    use super::due_blocks;

    #[test]
    fn every_block_and_a_bounded_catch_up() {
        assert_eq!(due_blocks(None, 100), vec![100]);
        assert_eq!(due_blocks(Some(100), 100), Vec::<u64>::new());
        assert_eq!(due_blocks(Some(100), 102), vec![101, 102]);
        assert_eq!(due_blocks(Some(100), 110), vec![108, 109, 110]);
    }
}
