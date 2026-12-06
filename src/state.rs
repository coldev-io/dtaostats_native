//! Loading the part of the chain state the runtime code actually uses.
//!
//! A `Plan` lists the keys and prefixes to load. It starts empty and grows
//! from the gaps `MemExt` records while the simulation runs (`discover`); it
//! is saved to disk so later runs load the right state straight away. A run
//! that still finds gaps (a code path the discovery did not take) logs them
//! and adds them to the plan for the next update.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::Arc;
use std::time::Instant;

use anyhow::{Context, Result};
use serde_json::json;

use crate::ext::{Coverage, Gaps, Key, PrefixSet, Source, Value};
use crate::names;
use crate::rpc::Rpc;

#[derive(Clone, Debug, Default)]
pub struct Plan {
    pub keys: BTreeSet<Key>,
    pub prefixes: BTreeSet<Key>,
}

impl Plan {
    pub fn load(path: &Path) -> Result<Self> {
        if !path.exists() {
            return Ok(Self::default());
        }
        let doc: serde_json::Value = serde_json::from_slice(&std::fs::read(path)?)?;
        let list = |name: &str| -> Result<BTreeSet<Key>> {
            doc[name]
                .as_array()
                .into_iter()
                .flatten()
                .map(|v| Ok(hex::decode(v.as_str().unwrap_or_default())?))
                .collect()
        };
        Ok(Self { keys: list("keys")?, prefixes: list("prefixes")? })
    }

    pub fn save(&self, path: &Path) -> Result<()> {
        let doc = json!({
            "keys": self.keys.iter().map(hex::encode).collect::<Vec<_>>(),
            "prefixes": self.prefixes.iter().map(hex::encode).collect::<Vec<_>>(),
        });
        let tmp = path.with_extension("tmp");
        std::fs::write(&tmp, serde_json::to_vec(&doc)?)?;
        std::fs::rename(&tmp, path).with_context(|| format!("writing {}", path.display()))
    }

    /// Add what a run was missing; returns how many entries were new.
    pub fn absorb(&mut self, gaps: &Gaps) -> usize {
        let before = self.keys.len() + self.prefixes.len();
        self.prefixes.extend(gaps.iterated.iter().cloned());
        let mut listed = PrefixSet::default();
        for p in &self.prefixes {
            listed.insert(p.clone());
        }
        self.keys.extend(gaps.missing.iter().filter(|k| !listed.contains_key_of(k)).cloned());
        self.keys.len() + self.prefixes.len() - before
    }

    pub fn is_empty(&self) -> bool {
        self.keys.is_empty() && self.prefixes.is_empty()
    }
}

/// Chain state at one block, restricted to a plan.
#[derive(Clone)]
pub struct Snapshot {
    pub block: u64,
    pub hash: String,
    pub state: BTreeMap<Key, Value>,
    pub coverage: Arc<Coverage>,
    pub keys_loaded: usize,
}

/// The node at the snapshot's block, for reads the plan did not foresee.
struct NodeSource {
    rpc: Rpc,
    at: String,
}

impl Source for NodeSource {
    fn values(&mut self, keys: &[Key]) -> Result<Vec<Option<Value>>> {
        self.rpc.values(keys, &self.at)
    }

    fn keys_under(&mut self, prefix: &[u8]) -> Result<Vec<Key>> {
        Ok(self.rpc.keys_under(&[prefix.to_vec()], &self.at)?.pop().unwrap_or_default())
    }
}

impl Snapshot {
    /// A source that reads the node at this snapshot's block.
    pub fn source(&self, rpc: &Rpc) -> Box<dyn Source> {
        Box::new(NodeSource { rpc: rpc.clone(), at: self.hash.clone() })
    }

    pub fn empty(block: u64, hash: String) -> Self {
        Self { block, hash, state: BTreeMap::new(), coverage: Arc::default(), keys_loaded: 0 }
    }

    /// Load (more of) the plan into this snapshot.
    pub fn load(&mut self, rpc: &mut Rpc, keys: &BTreeSet<Key>, prefixes: &BTreeSet<Key>) -> Result<()> {
        let started = Instant::now();
        let mut coverage = (*self.coverage).clone();
        let mut wanted: Vec<Key> = keys.iter().filter(|k| !self.state.contains_key(*k)).cloned().collect();
        let (listed, covered) = list_keys(rpc, prefixes, &self.hash)?;
        if !listed.is_empty() {
            log::debug!("listed {} keys: {}", listed.len(), names::summary(&names::tally(&listed), 8));
        }
        wanted.extend(listed.into_iter().filter(|k| !self.state.contains_key(k)));
        for prefix in covered {
            coverage.prefixes.insert(prefix);
        }
        wanted.sort();
        wanted.dedup();
        let values = rpc.values(&wanted, &self.hash)?;
        for (k, v) in wanted.into_iter().zip(values) {
            match v {
                Some(v) => {
                    self.state.insert(k, v);
                }
                None => {
                    coverage.absent.insert(k);
                }
            }
        }
        self.keys_loaded = self.state.len();
        self.coverage = Arc::new(coverage);
        log::debug!(
            "loaded {} keys, {} prefixes -> {} values in {:.1} s",
            keys.len(),
            prefixes.len(),
            self.keys_loaded,
            started.elapsed().as_secs_f64()
        );
        Ok(())
    }
}

/// Sibling prefixes of one storage item (for example `Weights` of every
/// subnet) from which listing the whole item is tried instead.
const WHOLE_ITEM_FROM: usize = 8;
/// pallet prefix + item prefix (2 × twox128).
const ITEM_PREFIX_LEN: usize = 32;

/// List the keys under `prefixes`; returns the keys and the prefixes they
/// cover. Where many prefixes share a storage item, the whole item is listed
/// in as many calls as listing them one by one would take at least (one
/// each); if the item is larger, the prefixes are listed one by one after
/// all. Public nodes limit storage scans, so the number of calls matters.
fn list_keys(rpc: &mut Rpc, prefixes: &BTreeSet<Key>, at: &str) -> Result<(Vec<Key>, Vec<Key>)> {
    let mut by_item: BTreeMap<&[u8], Vec<&Key>> = BTreeMap::new();
    for p in prefixes {
        let item = if p.len() > ITEM_PREFIX_LEN { &p[..ITEM_PREFIX_LEN] } else { p.as_slice() };
        by_item.entry(item).or_default().push(p);
    }
    let mut first: Vec<(Key, usize)> = Vec::new();
    let mut groups: Vec<Vec<&Key>> = Vec::new();
    for (item, members) in by_item {
        if members.len() >= WHOLE_ITEM_FROM {
            first.push((item.to_vec(), members.len()));
            groups.push(members);
        } else {
            first.extend(members.into_iter().map(|p| (p.clone(), usize::MAX)));
        }
    }
    let mut keys = Vec::new();
    let mut covered = Vec::new();
    let mut fallback: Vec<Key> = Vec::new();
    let mut group = groups.into_iter();
    for ((prefix, cap), listed) in first.iter().zip(rpc.keys_under_capped(&first, at)?) {
        let members = if *cap == usize::MAX { None } else { group.next() };
        match listed {
            Some(listed) => {
                keys.extend(listed);
                covered.push(prefix.clone());
            }
            None => {
                let members = members.unwrap_or_default();
                log::debug!("{} is large: listing {} parts of it instead", names::item(prefix), members.len());
                fallback.extend(members.into_iter().cloned());
            }
        }
    }
    for (prefix, listed) in fallback.iter().zip(rpc.keys_under(&fallback, at)?) {
        keys.extend(listed);
        covered.push(prefix.clone());
    }
    Ok((keys, covered))
}

thread_local! {
    static PROBING: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Run `f` as a discovery probe: runtime code runs on incomplete state on
/// purpose, so what it logs meanwhile (on this thread) is not news.
pub fn probing<R>(f: impl FnOnce() -> R) -> R {
    struct Reset;
    impl Drop for Reset {
        fn drop(&mut self) {
            PROBING.with(|p| p.set(false));
        }
    }
    PROBING.with(|p| p.set(true));
    let _reset = Reset;
    f()
}

pub fn is_probing() -> bool {
    PROBING.with(|p| p.get())
}

/// The logger: drops the runtime's log lines while this thread is probing.
pub struct QuietProbes<L>(pub L);

impl<L: log::Log> log::Log for QuietProbes<L> {
    fn enabled(&self, metadata: &log::Metadata) -> bool {
        self.0.enabled(metadata)
    }

    fn log(&self, record: &log::Record) {
        let ours = record.target().starts_with(env!("CARGO_CRATE_NAME"));
        if ours || !is_probing() {
            self.0.log(record);
        }
    }

    fn flush(&self) {
        self.0.flush();
    }
}

/// Load the plan at `hash`, then let `probe` run the simulation code and
/// fetch whatever it was missing, until nothing is (at most `rounds` times).
/// The plan is saved to `plan_path` after every round.
pub fn discover(
    rpc: &mut Rpc,
    plan: &mut Plan,
    plan_path: &Path,
    block: u64,
    hash: &str,
    rounds: usize,
    mut probe: impl FnMut(&Snapshot) -> Gaps,
) -> Result<Snapshot> {
    let mut snap = Snapshot::empty(block, hash.to_string());
    snap.load(rpc, &plan.keys, &plan.prefixes)?;
    for round in 1..=rounds {
        let gaps = probing(|| probe(&snap));
        if gaps.is_empty() {
            log::info!("state complete after {round} probe(s): {} keys", snap.keys_loaded);
            return Ok(snap);
        }
        log::info!(
            "probe {round}: {} missing keys, {} iterated prefixes; fetching",
            gaps.missing.len(),
            gaps.iterated.len()
        );
        log::debug!("missing: {}", names::summary(&names::tally(&gaps.missing), 8));
        log::debug!("iterated: {}", names::summary(&names::tally(&gaps.iterated), 8));
        plan.absorb(&gaps);
        plan.save(plan_path)?;
        let keys: BTreeSet<Key> = gaps.missing.iter().cloned().collect();
        snap.load(rpc, &keys, &gaps.iterated)?;
    }
    log::info!("plan still growing after {rounds} probes: remaining reads are fetched while running");
    Ok(snap)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plan_learns_gaps_and_round_trips() {
        let mut plan = Plan::default();
        let gaps = Gaps {
            missing: [b"a1".to_vec(), b"p17".to_vec(), b"zz".to_vec()].into(),
            iterated: [b"p1".to_vec()].into(),
        };
        assert_eq!(plan.absorb(&gaps), 3, "a1, zz and the prefix p1");
        assert!(!plan.keys.contains(b"p17".as_slice()), "keys under a listed prefix come with it");
        assert_eq!(plan.absorb(&gaps), 0, "nothing new the second time");

        let path = std::env::temp_dir().join(format!("dtaostats-plan-{}.json", std::process::id()));
        plan.save(&path).unwrap();
        let loaded = Plan::load(&path).unwrap();
        std::fs::remove_file(&path).unwrap();
        assert_eq!((loaded.keys, loaded.prefixes), (plan.keys, plan.prefixes));
    }
}
