//! A `sp_state_machine::Backend` over a node's storage at one block, read on demand.
//!
//! The runtime runs natively on top of `sp_state_machine::Ext` (the same overlay, transaction
//! and append logic the node uses), with this backend underneath:
//!
//! * `local`   - changes committed by blocks we ran ourselves (forecasts), newest state wins;
//! * `remote`  - values read from the node at block `at` (a cache);
//! * key pages - `state_getKeysPaged` pages, remembered as covered key ranges, so iteration and
//!   reads of absent keys inside a covered range need no further call.
//!
//! Everything the runtime touches is recorded, so the next block can prefetch the same keys and
//! key ranges in a handful of batched calls (`prefetch`).

use crate::rpc::Rpc;
use sp_core::{storage::ChildInfo, H256};
use sp_runtime::traits::BlakeTwo256;
use sp_state_machine::{
    backend::{Backend, BackendTransaction, IterArgs, StorageIterator},
    StorageKey, StorageValue, TrieBackendStorage, UsageInfo,
};
use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::ops::Bound;

/// Keys per `state_getKeysPaged` page.
pub const PAGE_KEYS: u32 = 1000;
/// Keys listed when a speculative run first misses in a storage map.
pub const PROBE_KEYS: u32 = 128;
/// Keys per `state_queryStorageAt` call.
pub const KEYS_PER_CALL: usize = 1000;
/// Keys whose values are fetched together when one key of a fetched page misses.
const VALUE_RUN: usize = 1000;

/// Upper end of a covered key range.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Hi {
    /// Up to and including this key.
    Incl(Vec<u8>),
    /// Every key below this one (the end of a prefix).
    Excl(Vec<u8>),
    /// Every key.
    Inf,
}

impl Hi {
    fn contains(&self, k: &[u8]) -> bool {
        match self {
            Hi::Incl(h) => k <= h.as_slice(),
            Hi::Excl(h) => k < h.as_slice(),
            Hi::Inf => true,
        }
    }
}

/// The smallest key greater than every key that starts with `p` (None: no such key).
pub fn prefix_end(p: &[u8]) -> Option<Vec<u8>> {
    let mut v = p.to_vec();
    while let Some(last) = v.pop() {
        if last < 0xff {
            v.push(last + 1);
            return Some(v);
        }
    }
    None
}

#[derive(Default, Debug, Clone)]
pub struct Counters {
    /// Values fetched from the node.
    pub values: u64,
    /// Single-key misses (each one round trip).
    pub misses: u64,
    /// Key pages fetched.
    pub pages: u64,
}

#[derive(Default, Clone)]
pub struct Store {
    pub rpc: Option<Rpc>,
    pub at: H256,
    local: BTreeMap<Vec<u8>, Option<Vec<u8>>>,
    local_child: HashMap<Vec<u8>, BTreeMap<Vec<u8>, Option<Vec<u8>>>>,
    remote: HashMap<Vec<u8>, Option<Vec<u8>>>,
    remote_child: HashMap<(Vec<u8>, Vec<u8>), Option<Vec<u8>>>,
    remote_keys: BTreeSet<Vec<u8>>,
    /// Keys known to exist whose value was not fetched yet.
    unvalued: BTreeSet<Vec<u8>>,
    /// Covered ranges: (lo, hi) means every remote key k with lo < k and hi.contains(k) is known.
    covered: BTreeMap<Vec<u8>, Hi>,
    /// Keys read from the node (for the next block's prefetch).
    pub read_keys: HashSet<Vec<u8>>,
    /// Page requests made: (prefix, start).
    pub read_pages: Vec<(Vec<u8>, Vec<u8>, u32)>,
    pub counters: Counters,
    /// Keys the runtime read in this block (prefetched for the next one).
    used: HashSet<Vec<u8>>,
    /// Covered ranges (by low end) the runtime used.
    used_lo: HashSet<Vec<u8>>,
    /// Speculative run: misses are recorded (and answered "absent") instead of fetched, so a
    /// whole block's reads can be fetched in a few batched rounds (see `Chain::run_batched`).
    pub speculative: bool,
    spec_keys: BTreeSet<Vec<u8>>,
    spec_pages: Vec<(Vec<u8>, Vec<u8>, u32)>,
    spec_root_faked: bool,
    spec_probe: HashSet<Vec<u8>>,
    /// Storage-map prefixes already listed once.
    probed: HashSet<Vec<u8>>,
    /// Per large map: (sub-range listings, keys they found).
    subprobe: HashMap<Vec<u8>, (u64, u64)>,
    /// Remote reads are refused (offline tests): an unknown key is an error.
    pub sealed: bool,
    /// State root of `at`. When set, `storage_root` computes the real trie root of the state
    /// after our changes (from read proofs), as the node does; else it answers zero.
    pub root_of_at: Option<H256>,
    proof_nodes: HashSet<Vec<u8>>,
    proved_keys: HashSet<Vec<u8>>,
}

pub struct RemoteBackend {
    pub store: RefCell<Store>,
}

impl std::fmt::Debug for RemoteBackend {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "RemoteBackend(at={:?})", self.store.borrow().at)
    }
}

impl Store {
    pub fn new(rpc: Option<Rpc>, at: H256) -> Self {
        Store { rpc, at, ..Default::default() }
    }

    fn rpc(&self) -> Result<&Rpc, String> {
        if self.sealed {
            return Err("state read outside the recorded snapshot (offline mode)".into());
        }
        self.rpc.as_ref().ok_or_else(|| "no node configured".to_string())
    }

    fn known_absent(&mut self, k: &[u8]) -> bool {
        // k is absent if some covered range strictly contains it and it is not a known key.
        let mut found: Option<Vec<u8>> = None;
        for (lo, hi) in self.covered.range::<[u8], _>((Bound::Unbounded, Bound::Excluded(k))).rev().take(64) {
            if lo.as_slice() < k && hi.contains(k) {
                found = Some(lo.clone());
                break;
            }
        }
        match found {
            Some(lo) => {
                self.used_lo.insert(lo);
                !self.remote_keys.contains(k)
            }
            None => false,
        }
    }

    fn remember_value(&mut self, k: Vec<u8>, v: Option<Vec<u8>>) {
        self.unvalued.remove(&k);
        if v.is_some() {
            self.remote_keys.insert(k.clone());
        }
        self.remote.insert(k, v);
    }

    /// Value at the remote block.
    fn remote_value(&mut self, k: &[u8]) -> Result<Option<Vec<u8>>, String> {
        if !self.used.contains(k) {
            self.used.insert(k.to_vec());
        }
        if let Some(v) = self.remote.get(k) {
            return Ok(v.clone());
        }
        if self.speculative {
            if self.unvalued.contains(k) || !self.known_absent(k) {
                self.spec_keys.insert(k.to_vec());
                // First miss in this storage map: list it too, so that later reads of absent
                // keys in a small map (per-block keys in forecasts) are answered locally.
                if k.len() > 32 && !minimal() {
                    let p = k[..32].to_vec();
                    if !self.probed.contains(&p) && !self.spec_probe.contains(&p) {
                        self.spec_probe.insert(p.clone());
                        // A short page: enough to cover a small map, cheap for a large one.
                        self.spec_pages.push((p.clone(), p, PROBE_KEYS));
                    }
                }
            }
            return Ok(None);
        }
        if self.unvalued.contains(k) && !minimal() {
            // Fetch this key and the next known keys whose values we do not have: an iteration
            // over a map reads them in this order.
            let run: Vec<Vec<u8>> = self
                .unvalued
                .range::<[u8], _>((Bound::Included(k), Bound::Unbounded))
                .take(VALUE_RUN)
                .cloned()
                .collect();
            let vals = self.rpc()?.storage_many(&run, self.at, KEYS_PER_CALL)?;
            self.counters.values += run.len() as u64;
            for (key, v) in run.into_iter().zip(vals) {
                self.remember_value(key, v);
            }
            self.read_keys.insert(k.to_vec());
            return Ok(self.remote.get(k).cloned().flatten());
        }
        if self.known_absent(k) {
            if std::env::var_os("CHECK_ABSENT").is_some() {
                let v = self.rpc()?.storage_many(&[k.to_vec()], self.at, 1)?.pop().flatten();
                if v.is_some() {
                    eprintln!("BUG: key 0x{} answered absent but exists", hex::encode(k));
                }
            }
            return Ok(None);
        }
        // First miss in a storage map: list the map. A small map (one page) is then answered
        // locally, its values fetched together on the next miss; a large one is remembered and
        // read key by key.
        if k.len() > 32 && self.rpc.is_some() && !self.sealed && !minimal() {
            let p = k[..32].to_vec();
            if self.probed.insert(p.clone()) {
                self.fetch_page(&p, &p)?;
                return self.remote_value(k);
            }
            // A large map: many subtensor maps are keyed by netuid first (Identity, 2 bytes),
            // and the runtime then reads a whole subnet's entries (epochs). List that sub-range
            // once; maps where this does not pay off (few keys per sub-range) stop trying.
            if k.len() > 34 {
                let sp = k[..34].to_vec();
                let stats = self.subprobe.entry(p.clone()).or_insert((0, 0));
                let useful = stats.0 < 4 || stats.1 >= 4 * stats.0;
                if useful && self.probed.insert(sp.clone()) {
                    let before = self.remote_keys.len();
                    self.fetch_page(&sp, &sp)?;
                    let got = self.remote_keys.len() - before;
                    let st = self.subprobe.entry(p).or_insert((0, 0));
                    st.0 += 1;
                    st.1 += got as u64;
                    return self.remote_value(k);
                }
            }
        }
        let v = self.rpc()?.storage_many(&[k.to_vec()], self.at, 1)?.pop().flatten();
        self.counters.values += 1;
        self.counters.misses += 1;
        self.read_keys.insert(k.to_vec());
        self.remember_value(k.to_vec(), v.clone());
        Ok(v)
    }

    pub fn storage(&mut self, k: &[u8]) -> Result<Option<Vec<u8>>, String> {
        if let Some(v) = self.local.get(k) {
            return Ok(v.clone());
        }
        self.remote_value(k)
    }

    /// Fetch one page of keys after `start` within `prefix` and record the covered range.
    fn fetch_page(&mut self, prefix: &[u8], start: &[u8]) -> Result<(), String> {
        self.fetch_page_n(prefix, start, PAGE_KEYS)
    }

    fn fetch_page_n(&mut self, prefix: &[u8], start: &[u8], count: u32) -> Result<(), String> {
        let keys = self.rpc()?.keys_paged(prefix, count, start, self.at)?;
        self.counters.pages += 1;
        self.read_pages.push((prefix.to_vec(), start.to_vec(), count));
        self.add_page(prefix, start, keys, count);
        Ok(())
    }

    fn add_page(&mut self, prefix: &[u8], start: &[u8], keys: Vec<Vec<u8>>, count: u32) {
        let hi = if keys.len() as u32 >= count {
            Hi::Incl(keys.last().cloned().unwrap_or_default())
        } else {
            match prefix_end(prefix) {
                Some(e) => Hi::Excl(e),
                None => Hi::Inf,
            }
        };
        for k in keys {
            if !self.remote.contains_key(&k) {
                self.unvalued.insert(k.clone());
            }
            self.remote_keys.insert(k);
        }
        // The page starts after `start`, but keys between `prefix` and `start` are not covered.
        let lo = if start.is_empty() || start < prefix { prefix.to_vec() } else { start.to_vec() };
        // A covered range starting at `prefix` must still answer whether `prefix` itself exists:
        // keep lo exclusive, and let `remote_value` answer that key.
        match self.covered.get(&lo) {
            Some(old) if old.contains_hi(&hi) => {}
            _ => {
                self.covered.insert(lo, hi);
            }
        }
    }

    /// The upper end of a covered range in which keys after `k` are known (lo <= k < hi).
    fn covering_after(&mut self, k: &[u8]) -> Option<Hi> {
        let mut found = None;
        for (lo, hi) in self.covered.range::<[u8], _>((Bound::Unbounded, Bound::Included(k))).rev().take(64) {
            let beyond = match hi {
                Hi::Incl(h) => k < h.as_slice(),
                Hi::Excl(e) => k < e.as_slice(),
                Hi::Inf => true,
            };
            if lo.as_slice() <= k && beyond {
                found = Some((lo.clone(), hi.clone()));
                break;
            }
        }
        let (lo, hi) = found?;
        self.used_lo.insert(lo);
        Some(hi)
    }

    /// Smallest remote key greater than `k`.
    fn remote_next(&mut self, k: &[u8]) -> Result<Option<Vec<u8>>, String> {
        let mut k = k.to_vec();
        for _ in 0..1_000_000 {
            let Some(hi) = self.covering_after(&k) else {
                // A key we do not know as an existing key is an iteration prefix
                // (`iter_prefix`): list exactly that range. A known key is a continuation:
                // list onwards within its storage item.
                let p = if k.len() > 32 && !self.remote_keys.contains(&k) { k.clone() } else { page_prefix(&k) };
                if self.speculative {
                    self.spec_pages.push((p, k, PAGE_KEYS));
                    return Ok(None);
                }
                self.fetch_page(&p, &k)?;
                continue;
            };
            let cand = self
                .remote_keys
                .range::<[u8], _>((Bound::Excluded(k.as_slice()), Bound::Unbounded))
                .next()
                .cloned();
            if let Some(c) = cand {
                if hi.contains(&c) {
                    return Ok(Some(c));
                }
            }
            match hi {
                Hi::Inf => return Ok(None),
                // h is a known key above k, so `cand` found it; kept for safety.
                Hi::Incl(h) => k = h,
                Hi::Excl(e) => {
                    // No key in (k, e): the next key is e itself if it exists, else after e.
                    if self.remote_value(&e)?.is_some() {
                        return Ok(Some(e));
                    }
                    // The next key lies beyond this prefix: ask for exactly one key, anywhere.
                    if self.covering_after(&e).is_none() {
                        if self.speculative {
                            self.spec_pages.push((Vec::new(), e, 1));
                            return Ok(None);
                        }
                        self.fetch_page_n(&[], &e, 1)?;
                    }
                    k = e;
                }
            }
        }
        Err("key iteration did not converge".into())
    }

    /// Smallest key greater than `k` in the merged (remote + local) state.
    pub fn next_key(&mut self, k: &[u8]) -> Result<Option<Vec<u8>>, String> {
        let mut r = self.remote_next(k)?;
        while let Some(rk) = r.clone() {
            match self.local.get(&rk) {
                Some(None) => r = self.remote_next(&rk)?,
                _ => break,
            }
        }
        let l = self
            .local
            .range::<[u8], _>((Bound::Excluded(k), Bound::Unbounded))
            .find(|(_, v)| v.is_some())
            .map(|(k, _)| k.clone());
        Ok(match (r, l) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        })
    }

    pub fn child_storage(&mut self, child: &ChildInfo, k: &[u8]) -> Result<Option<Vec<u8>>, String> {
        let ck = child.prefixed_storage_key().into_inner();
        if let Some(m) = self.local_child.get(&ck) {
            if let Some(v) = m.get(k) {
                return Ok(v.clone());
            }
        }
        let id = (ck.clone(), k.to_vec());
        if let Some(v) = self.remote_child.get(&id) {
            return Ok(v.clone());
        }
        let v = self.rpc()?.call(
            "childstate_getStorage",
            serde_json::json!([crate::rpc::to_hex(&ck), crate::rpc::to_hex(k), crate::rpc::hex_h256(&self.at)]),
        )?;
        let v = match v.as_str() {
            Some(s) => Some(crate::rpc::from_hex(s)?),
            None => None,
        };
        self.counters.misses += 1;
        self.remote_child.insert(id, v.clone());
        Ok(v)
    }

    pub fn next_child_key(&mut self, child: &ChildInfo, k: &[u8]) -> Result<Option<Vec<u8>>, String> {
        let ck = child.prefixed_storage_key().into_inner();
        let v = self.rpc()?.call(
            "childstate_getKeysPaged",
            serde_json::json!([crate::rpc::to_hex(&ck), "0x", 1, crate::rpc::to_hex(k), crate::rpc::hex_h256(&self.at)]),
        )?;
        let mut r = v
            .as_array()
            .and_then(|a| a.first())
            .and_then(|x| x.as_str())
            .map(crate::rpc::from_hex)
            .transpose()?;
        if let Some(m) = self.local_child.get(&ck) {
            let l = m
                .range::<[u8], _>((Bound::Excluded(k), Bound::Unbounded))
                .find(|(_, v)| v.is_some())
                .map(|(k, _)| k.clone());
            r = match (r, l) {
                (Some(a), Some(b)) => Some(a.min(b)),
                (a, b) => a.or(b),
            };
        }
        Ok(r)
    }

    /// Make a block's changes part of the state (forecast steps).
    pub fn commit(
        &mut self,
        top: Vec<(Vec<u8>, Option<Vec<u8>>)>,
        children: Vec<(Vec<u8>, Vec<(Vec<u8>, Option<Vec<u8>>)>)>,
    ) {
        for (k, v) in top {
            self.local.insert(k, v);
        }
        for (ck, ch) in children {
            let m = self.local_child.entry(ck).or_default();
            for (k, v) in ch {
                m.insert(k, v);
            }
        }
    }

    /// Misses recorded by a speculative run: (keys, pages).
    pub fn speculative_misses(&self) -> (usize, usize) {
        (self.spec_keys.len(), self.spec_pages.len())
    }

    /// The speculative run asked for a storage root (answered with a placeholder).
    pub fn take_spec_root_faked(&mut self) -> bool {
        std::mem::take(&mut self.spec_root_faked)
    }

    /// Fetch what a speculative run missed, in batched calls.
    pub fn resolve_speculation(&mut self) -> Result<(), String> {
        let rpc = self.rpc()?.clone();
        for p in std::mem::take(&mut self.spec_probe) {
            self.probed.insert(p);
        }
        let mut pages = std::mem::take(&mut self.spec_pages);
        pages.sort();
        pages.dedup();
        if !pages.is_empty() {
            let reqs: Vec<(Vec<u8>, u32, Vec<u8>)> = pages.iter().map(|(p, st, n)| (p.clone(), *n, st.clone())).collect();
            let answers = rpc.keys_paged_many(&reqs, self.at)?;
            self.counters.pages += pages.len() as u64;
            for ((p, st, n), keys) in pages.into_iter().zip(answers) {
                self.add_page(&p, &st, keys, n);
                self.read_pages.push((p, st, n));
            }
        }
        let keys: Vec<Vec<u8>> =
            std::mem::take(&mut self.spec_keys).into_iter().filter(|k| !self.remote.contains_key(k)).collect();
        if std::env::var_os("SPEC_TRACE").is_some() {
            for k in &keys {
                eprintln!("spec-miss key 0x{}", hex::encode(k));
            }
        }
        if !keys.is_empty() {
            let vals = rpc.storage_many(&keys, self.at, KEYS_PER_CALL)?;
            self.counters.values += keys.len() as u64;
            for (k, v) in keys.into_iter().zip(vals) {
                self.remember_value(k, v);
            }
        }
        Ok(())
    }

    /// Trie root of the state at `at` with `delta` applied, from read proofs of the changed keys
    /// (plus the neighbours a deletion needs when a branch node collapses).
    pub fn trie_root(&mut self, delta: &[(Vec<u8>, Option<Vec<u8>>)]) -> Result<H256, String> {
        use sp_trie::{LayoutV1, StorageProof};
        let parent_root = self.root_of_at.ok_or("no parent root")?;
        let rpc = self.rpc()?.clone();
        let mut want: Vec<Vec<u8>> =
            delta.iter().map(|(k, _)| k.clone()).filter(|k| !self.proved_keys.contains(k)).collect();
        let deleted: Vec<Vec<u8>> = delta
            .iter()
            .filter(|(k, v)| v.is_none() && !self.proved_keys.contains(k))
            .map(|(k, _)| k.clone())
            .collect();
        if !deleted.is_empty() {
            let reqs: Vec<(Vec<u8>, u32, Vec<u8>)> = deleted.iter().map(|k| (Vec::new(), 1, k.clone())).collect();
            for page in rpc.keys_paged_many(&reqs, self.at)? {
                want.extend(page);
            }
        }
        let fetch = |keys: &[Vec<u8>], st: &mut Store| -> Result<(), String> {
            for chunk in keys.chunks(1000) {
                for n in rpc.read_proof(chunk, st.at)? {
                    st.proof_nodes.insert(n);
                }
                st.proved_keys.extend(chunk.iter().cloned());
            }
            Ok(())
        };
        fetch(&want, self)?;
        let all_deleted: Vec<Vec<u8>> = delta.iter().filter(|(_, v)| v.is_none()).map(|(k, _)| k.clone()).collect();
        for _ in 0..200 {
            let proof = StorageProof::new(self.proof_nodes.iter().cloned());
            let mut db = proof.into_memory_db::<BlakeTwo256>();
            let d: Vec<(&[u8], Option<&[u8]>)> = delta.iter().map(|(k, v)| (k.as_slice(), v.as_deref())).collect();
            match sp_trie::delta_trie_root::<LayoutV1<BlakeTwo256>, _, _, _, _, _>(&mut db, parent_root, d, None, None) {
                Ok(root) => return Ok(root),
                Err(e) => {
                    // A node the proofs did not contain (a branch collapsing after a deletion
                    // needs its remaining child). Find its position in the trie and ask for a
                    // read proof of a key through it: that proof contains the node.
                    let trie_db::TrieError::IncompleteDatabase(missing) = *e else {
                        return Err(format!("state root not computable from read proofs: {e:?}"));
                    };
                    let Some(path) = find_node_path(&self.proof_nodes, parent_root, missing) else {
                        return Err(format!("state root: node {missing:?} not reachable in the proofs"));
                    };
                    let mut key = Vec::with_capacity(path.len() / 2 + 1);
                    for pair in path.chunks(2) {
                        key.push((pair[0] << 4) | pair.get(1).copied().unwrap_or(0));
                    }
                    let _ = all_deleted.len();
                    let before = self.proof_nodes.len();
                    fetch(&[key], self)?;
                    if self.proof_nodes.len() == before {
                        return Err(format!("state root: no proof for node {missing:?}"));
                    }
                }
            }
        }
        Err("state root not computable".into())
    }


    /// A store for another block that starts with the keys and key ranges this one used, fetched
    /// again at `at` in a few batched calls.
    pub fn prefetch_for(&self, at: H256) -> Result<Store, String> {
        let rpc = self.rpc()?.clone();
        let mut s = Store::new(Some(rpc.clone()), at);
        s.probed = self.probed.clone();
        s.subprobe = self.subprobe.clone();
        // Key pages the runtime used (they also tell which keys exist).
        let lo_of = |p: &[u8], st: &[u8]| if st.is_empty() || st < p { p.to_vec() } else { st.to_vec() };
        let pages: Vec<(Vec<u8>, Vec<u8>, u32)> = self
            .read_pages
            .iter()
            .filter(|(p, st, _)| self.used_lo.contains(&lo_of(p, st)))
            .cloned()
            .collect();
        let reqs: Vec<(Vec<u8>, u32, Vec<u8>)> = pages.iter().map(|(p, st, n)| (p.clone(), *n, st.clone())).collect();
        let answers = rpc.keys_paged_many(&reqs, at)?;
        for ((p, st, n), keys) in pages.iter().zip(answers) {
            s.add_page(p, st, keys, *n);
            s.read_pages.push((p.clone(), st.clone(), *n));
        }
        // Values: every key the runtime read last time, plus the keys of those pages that were
        // read last time or are new since.
        let mut want: BTreeSet<Vec<u8>> = self.used.iter().cloned().collect();
        want.extend(
            s.unvalued
                .iter()
                .filter(|k| self.used.contains(*k) || !self.remote_keys.contains(*k))
                .cloned(),
        );
        let want: Vec<Vec<u8>> = want.into_iter().collect();
        let vals = rpc.storage_many(&want, at, KEYS_PER_CALL)?;
        s.counters.values += want.len() as u64;
        for (k, v) in want.into_iter().zip(vals) {
            s.remember_value(k, v);
        }
        Ok(s)
    }


}

impl Hi {
    fn contains_hi(&self, other: &Hi) -> bool {
        match (self, other) {
            (Hi::Inf, _) => true,
            (_, Hi::Inf) => false,
            (Hi::Incl(a), Hi::Incl(b)) => b <= a,
            (Hi::Excl(a), Hi::Excl(b)) => b <= a,
            (Hi::Incl(a), Hi::Excl(b)) => b <= a,
            (Hi::Excl(a), Hi::Incl(b)) => b < a,
        }
    }
}

/// Nibble path from `root` to the node with hash `target`, walking the decoded proof nodes.
fn find_node_path(nodes: &HashSet<Vec<u8>>, root: H256, target: H256) -> Option<Vec<u8>> {
    use trie_db::node::{Node, NodeHandle};
    use trie_db::NodeCodec as _;
    let by_hash: HashMap<H256, &Vec<u8>> = nodes.iter().map(|n| (H256::from(sp_core::blake2_256(n)), n)).collect();
    let mut queue: std::collections::VecDeque<(Vec<u8>, Vec<u8>)> = std::collections::VecDeque::new();
    queue.push_back((by_hash.get(&root)?.to_vec(), Vec::new()));
    while let Some((data, path)) = queue.pop_front() {
        let Ok(node) = sp_trie::NodeCodec::<BlakeTwo256>::decode(&data) else { continue };
        let mut base = path.clone();
        let children = match node {
            Node::NibbledBranch(partial, children, _) => {
                for i in 0..partial.len() {
                    base.push(partial.at(i));
                }
                children
            }
            Node::Branch(children, _) => children,
            _ => continue,
        };
        for (i, c) in children.iter().enumerate() {
            let mut p = base.clone();
            p.push(i as u8);
            match c {
                Some(NodeHandle::Hash(h)) => {
                    let h = H256::from_slice(h);
                    if h == target {
                        return Some(p);
                    }
                    if let Some(d) = by_hash.get(&h) {
                        queue.push_back((d.to_vec(), p));
                    }
                }
                Some(NodeHandle::Inline(d)) => queue.push_back((d.to_vec(), p)),
                None => {}
            }
        }
    }
    None
}

/// FETCH=minimal: fetch exactly the keys the runtime reads (no map listing, no read-ahead).
/// Slower against a remote node, but the smallest recordings (offline test fixtures).
fn minimal() -> bool {
    static M: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *M.get_or_init(|| std::env::var("FETCH").map(|v| v == "minimal").unwrap_or(false))
}

/// The prefix used to page keys after `k`: the storage item (32 bytes: pallet and item hash)
/// when `k` is inside one, else `k` up to 16 bytes (a pallet) or nothing.
fn page_prefix(k: &[u8]) -> Vec<u8> {
    if k.len() >= 32 {
        k[..32].to_vec()
    } else if k.len() >= 16 {
        k[..16].to_vec()
    } else {
        Vec::new()
    }
}

impl RemoteBackend {
    pub fn new(store: Store) -> Self {
        RemoteBackend { store: RefCell::new(store) }
    }
}

pub struct RawIter {
    prefix: Vec<u8>,
    cursor: Option<Vec<u8>>,
    first: Option<Vec<u8>>,
    done: bool,
    child: Option<ChildInfo>,
}

impl RawIter {
    fn advance(&mut self, b: &RemoteBackend) -> Option<Result<Vec<u8>, String>> {
        if self.done {
            return None;
        }
        if let Some(f) = self.first.take() {
            let exists = match &self.child {
                None => b.store.borrow_mut().storage(&f),
                Some(c) => b.store.borrow_mut().child_storage(c, &f),
            };
            match exists {
                Ok(Some(_)) => {
                    self.cursor = Some(f.clone());
                    return Some(Ok(f));
                }
                Ok(None) => self.cursor = Some(f),
                Err(e) => return Some(Err(e)),
            }
        }
        let cur = self.cursor.clone().unwrap_or_else(|| self.prefix.clone());
        let next = match &self.child {
            None => b.store.borrow_mut().next_key(&cur),
            Some(c) => b.store.borrow_mut().next_child_key(c, &cur),
        };
        match next {
            Ok(Some(k)) if k.starts_with(&self.prefix) => {
                self.cursor = Some(k.clone());
                Some(Ok(k))
            }
            Ok(_) => {
                self.done = true;
                None
            }
            Err(e) => {
                self.done = true;
                Some(Err(e))
            }
        }
    }
}

impl StorageIterator<BlakeTwo256> for RawIter {
    type Backend = RemoteBackend;
    type Error = String;

    fn next_key(&mut self, backend: &RemoteBackend) -> Option<Result<StorageKey, String>> {
        self.advance(backend)
    }

    fn next_pair(&mut self, backend: &RemoteBackend) -> Option<Result<(StorageKey, StorageValue), String>> {
        loop {
            let k = match self.advance(backend)? {
                Ok(k) => k,
                Err(e) => return Some(Err(e)),
            };
            let v = match &self.child {
                None => backend.store.borrow_mut().storage(&k),
                Some(c) => backend.store.borrow_mut().child_storage(c, &k),
            };
            match v {
                Ok(Some(v)) => return Some(Ok((k, v))),
                Ok(None) => continue,
                Err(e) => return Some(Err(e)),
            }
        }
    }

    fn was_complete(&self) -> bool {
        self.done
    }
}

/// Trie node storage is never used: this backend has no trie.
pub struct NoTrie;
impl TrieBackendStorage<BlakeTwo256> for NoTrie {
    fn get(
        &self,
        _key: &H256,
        _prefix: (&[u8], Option<u8>),
    ) -> Result<Option<sp_trie::DBValue>, sp_state_machine::DefaultError> {
        Ok(None)
    }
}

impl Backend<BlakeTwo256> for RemoteBackend {
    type Error = String;
    type TrieBackendStorage = NoTrie;
    type RawIter = RawIter;

    fn storage(&self, key: &[u8]) -> Result<Option<StorageValue>, String> {
        self.store.borrow_mut().storage(key)
    }

    fn storage_hash(&self, key: &[u8]) -> Result<Option<H256>, String> {
        Ok(self.storage(key)?.map(|v| sp_core::blake2_256(&v).into()))
    }

    fn closest_merkle_value(&self, _key: &[u8]) -> Result<Option<sp_trie::MerkleValue<H256>>, String> {
        Err("closest_merkle_value is not available on a remote backend".into())
    }

    fn child_closest_merkle_value(
        &self,
        _child_info: &ChildInfo,
        _key: &[u8],
    ) -> Result<Option<sp_trie::MerkleValue<H256>>, String> {
        Err("child_closest_merkle_value is not available on a remote backend".into())
    }

    fn child_storage(&self, child_info: &ChildInfo, key: &[u8]) -> Result<Option<StorageValue>, String> {
        self.store.borrow_mut().child_storage(child_info, key)
    }

    fn child_storage_hash(&self, child_info: &ChildInfo, key: &[u8]) -> Result<Option<H256>, String> {
        Ok(self.child_storage(child_info, key)?.map(|v| sp_core::blake2_256(&v).into()))
    }

    fn next_storage_key(&self, key: &[u8]) -> Result<Option<StorageKey>, String> {
        self.store.borrow_mut().next_key(key)
    }

    fn next_child_storage_key(&self, child_info: &ChildInfo, key: &[u8]) -> Result<Option<StorageKey>, String> {
        self.store.borrow_mut().next_child_key(child_info, key)
    }

    fn storage_root<'a>(
        &self,
        delta: impl Iterator<Item = (&'a [u8], Option<&'a [u8]>)>,
        _state_version: sp_core::storage::StateVersion,
    ) -> (H256, BackendTransaction<BlakeTwo256>) {
        let mut st = self.store.borrow_mut();
        if st.root_of_at.is_none() || !st.local.is_empty() {
            return (H256::zero(), Default::default());
        }
        if st.speculative {
            // No proofs in a speculative run: the run cannot be kept (see `speculative_misses`).
            st.spec_root_faked = true;
            return (H256::zero(), Default::default());
        }
        let delta: Vec<(Vec<u8>, Option<Vec<u8>>)> =
            delta.map(|(k, v)| (k.to_vec(), v.map(|v| v.to_vec()))).collect();
        let root = st.trie_root(&delta).expect("state root from read proofs");
        (root, Default::default())
    }

    fn child_storage_root<'a>(
        &self,
        _child_info: &ChildInfo,
        _delta: impl Iterator<Item = (&'a [u8], Option<&'a [u8]>)>,
        _state_version: sp_core::storage::StateVersion,
    ) -> (H256, bool, BackendTransaction<BlakeTwo256>) {
        (H256::zero(), false, Default::default())
    }

    fn raw_iter(&self, args: IterArgs) -> Result<RawIter, String> {
        let prefix = args.prefix.map(|p| p.to_vec()).unwrap_or_default();
        let (first, cursor) = match args.start_at {
            Some(s) if args.start_at_exclusive => (None, Some(s.to_vec())),
            Some(s) => (Some(s.to_vec()), None),
            None => (Some(prefix.clone()), None),
        };
        Ok(RawIter { prefix, cursor, first, done: false, child: args.child_info })
    }

    fn register_overlay_stats(&self, _stats: &sp_state_machine::StateMachineStats) {}

    fn usage_info(&self) -> UsageInfo {
        UsageInfo::empty()
    }
}
