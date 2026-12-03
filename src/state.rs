//! Chain state for the runtime to run on: `sp_externalities::Externalities` over a node's
//! state at one block hash, read on demand.
//!
//! Reads go to our own writes first (in transaction layers), then to a cache of the node's
//! state at that hash, then to the node. The cache (`Remote`) can be cloned and handed to
//! another thread, which then runs the runtime on the same state without asking again.
//!
//! - The first miss in a storage map lists the map. If it has fewer than 1,000 keys (every
//!   per-subnet map does), the whole map is loaded in two calls and later absent keys are
//!   answered locally.
//! - Key iteration (`next_storage_key`) pages keys from the node, 1,000 at a time, and keeps
//!   the ranges it has seen, so a map is listed only once per state.
//! - A node error cannot be returned through `Externalities`, so it panics with the reason.
//!   Callers catch it (`catch_unwind`) and carry on with the next block.

use crate::node::{self, Key, Node, PAGE, Val};
use sp_core::storage::{ChildInfo, StateVersion, TrackedStorageKey};
use sp_externalities::{Extension, ExtensionStore, Externalities, MultiRemovalResults};
use std::any::{Any, TypeId};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::ops::Bound::{Excluded, Unbounded};
use std::sync::OnceLock;

fn map_prefix(key: &[u8]) -> &[u8] {
    &key[..key.len().min(32)]
}

/// What we know of the node's state at one block hash.
#[derive(Clone, Default)]
pub struct Remote {
    pub at: String,
    pub values: HashMap<Key, Val>,
    /// Keys known to exist, from key pages.
    keys: BTreeSet<Key>,
    /// Key ranges already listed: start -> (last key listed, reached the end of the map).
    listed: BTreeMap<Key, (Key, bool)>,
    /// Maps tried for a whole-map load, and those that fitted (now fully local).
    tried_maps: HashSet<Key>,
    complete_maps: HashSet<Key>,
    /// All keys under a prefix, for prefix removal.
    under: HashMap<Key, Vec<Key>>,
}

impl Remote {
    pub fn new(at: &str) -> Self {
        Self { at: at.to_string(), ..Default::default() }
    }
}

#[derive(Default, Clone, Copy)]
pub struct Stats {
    pub reads: u64,
    /// Values read from the node one at a time.
    pub misses: u64,
    /// Key pages listed from the node.
    pub pages: u64,
}

pub struct Ext<'a> {
    node: &'a dyn Node,
    pub remote: Remote,
    /// Our writes: layer 0 is committed, one more per open transaction.
    layers: Vec<BTreeMap<Key, Val>>,
    /// Remember every key read from the node (to prefetch them for the next block).
    track: bool,
    pub touched: HashSet<Key>,
    pub stats: Stats,
}

/// Storage item names by their 32-byte prefix, from the runtime's metadata (for logs).
pub fn storage_name(prefix: &[u8]) -> String {
    static NAMES: OnceLock<HashMap<Key, String>> = OnceLock::new();
    let names = NAMES.get_or_init(|| {
        let mut out = HashMap::new();
        if let frame_support::__private::metadata::RuntimeMetadata::V14(md) = node_subtensor_runtime::Runtime::metadata().1 {
            for p in md.pallets {
                for e in p.storage.map(|s| s.entries.into_iter().map(move |e| (s.prefix.clone(), e))).into_iter().flatten() {
                    let k = [sp_core::twox_128(e.0.as_bytes()), sp_core::twox_128(e.1.name.as_bytes())].concat();
                    out.insert(k, format!("{}.{}", e.0, e.1.name));
                }
            }
        }
        out
    });
    names.get(map_prefix(prefix)).cloned().unwrap_or_else(|| hex::encode(map_prefix(prefix)))
}

impl<'a> Ext<'a> {
    pub fn new(node: &'a dyn Node, remote: Remote, track: bool) -> Self {
        Self {
            node,
            remote,
            layers: vec![BTreeMap::new()],
            track,
            touched: HashSet::new(),
            stats: Stats::default(),
        }
    }

    fn fail(&self, what: &str, e: String) -> ! {
        panic!("node read failed ({what} at {}): {e}", self.remote.at)
    }

    /// Fetch many keys in batched calls (the keys the previous block read).
    pub fn prefetch(&mut self, keys: &[Key]) {
        let want: Vec<Key> = keys.iter().filter(|k| !self.remote.values.contains_key(*k)).cloned().collect();
        let got = node::values(self.node, &want, &self.remote.at).unwrap_or_else(|e| self.fail("prefetch", e));
        self.remote.values.extend(want.into_iter().zip(got));
    }

    fn remote_get(&mut self, key: &[u8]) -> Val {
        if self.track {
            self.touched.insert(key.to_vec());
        }
        if let Some(v) = self.remote.values.get(key) {
            return v.clone();
        }
        let prefix = map_prefix(key).to_vec();
        if prefix.len() == 32 && key.len() > 32 && self.remote.tried_maps.insert(prefix.clone()) {
            self.load_small_map(&prefix);
        }
        if self.remote.complete_maps.contains(&prefix) {
            let v = self.remote.values.get(key).cloned().flatten();
            self.remote.values.insert(key.to_vec(), v.clone());
            return v;
        }
        self.stats.misses += 1;
        let v = node::values(self.node, &[key.to_vec()], &self.remote.at)
            .unwrap_or_else(|e| self.fail(&format!("value of {}, key {}", storage_name(key), hex::encode(key)), e))
            .pop()
            .flatten();
        self.remote.values.insert(key.to_vec(), v.clone());
        v
    }

    /// First miss in a map: load all of it if it has fewer than one page of keys.
    fn load_small_map(&mut self, prefix: &[u8]) {
        self.stats.pages += 1;
        let page = node::keys(self.node, prefix, PAGE, None, &self.remote.at)
            .unwrap_or_else(|e| self.fail(&format!("keys of {}", storage_name(prefix)), e));
        if page.len() as u32 >= PAGE {
            return;
        }
        let want: Vec<Key> = page.iter().filter(|k| !self.remote.values.contains_key(*k)).cloned().collect();
        let got = node::values(self.node, &want, &self.remote.at).unwrap_or_else(|e| self.fail("values", e));
        self.remote.values.extend(want.into_iter().zip(got));
        let last = page.last().cloned().unwrap_or_else(|| prefix.to_vec());
        self.remote.listed.insert(prefix.to_vec(), (last, true));
        self.remote.keys.extend(page);
        self.remote.complete_maps.insert(prefix.to_vec());
    }

    fn overlay_get(&self, key: &[u8]) -> Option<&Val> {
        self.layers.iter().rev().find_map(|l| l.get(key))
    }

    fn get(&mut self, key: &[u8]) -> Val {
        self.stats.reads += 1;
        match self.overlay_get(key) {
            Some(v) => v.clone(),
            None => self.remote_get(key),
        }
    }

    fn put(&mut self, key: Key, val: Val) {
        self.layers.last_mut().expect("layer 0 always exists").insert(key, val);
    }

    /// Next key on the node after `key`, within `key`'s 32-byte map prefix.
    fn remote_next(&mut self, key: &[u8]) -> Option<Key> {
        let prefix = map_prefix(key).to_vec();
        if let Some((start, (end, complete))) = self.remote.listed.range(..=key.to_vec()).next_back()
            && map_prefix(start) == prefix.as_slice()
            && (key < end.as_slice() || *complete)
        {
            match self.remote.keys.range((Excluded(key.to_vec()), Unbounded)).next() {
                Some(n) if n.as_slice() <= end.as_slice() && n.starts_with(&prefix) => return Some(n.clone()),
                _ if *complete => return None,
                _ => {}
            }
        }
        self.stats.pages += 1;
        let page = node::keys(self.node, &prefix, PAGE, Some(key), &self.remote.at)
            .unwrap_or_else(|e| self.fail(&format!("keys of {} after {}", storage_name(&prefix), hex::encode(key)), e));
        let complete = (page.len() as u32) < PAGE;
        let end = page.last().cloned().unwrap_or_else(|| key.to_vec());
        let want: Vec<Key> = page.iter().filter(|k| !self.remote.values.contains_key(*k)).cloned().collect();
        if !want.is_empty() {
            let got = node::values(self.node, &want, &self.remote.at).unwrap_or_else(|e| self.fail("values", e));
            self.remote.values.extend(want.into_iter().zip(got));
        }
        let first = page.first().cloned();
        self.remote.keys.extend(page);
        self.remote.listed.insert(key.to_vec(), (end, complete));
        first
    }

    /// Every key on the node under `prefix` (for prefix removal).
    fn remote_keys_under(&mut self, prefix: &[u8]) -> Vec<Key> {
        if let Some(v) = self.remote.under.get(prefix) {
            return v.clone();
        }
        let mut out = Vec::new();
        let mut start: Option<Key> = None;
        loop {
            self.stats.pages += 1;
            let page = node::keys(self.node, prefix, PAGE, start.as_deref(), &self.remote.at)
                .unwrap_or_else(|e| self.fail(&format!("keys under {}", storage_name(prefix)), e));
            let n = page.len() as u32;
            start = page.last().cloned();
            out.extend(page);
            if n < PAGE {
                break;
            }
        }
        self.remote.under.insert(prefix.to_vec(), out.clone());
        out
    }

    /// Our committed writes (after a block: every key the hooks wrote).
    pub fn writes(&self) -> &BTreeMap<Key, Val> {
        &self.layers[0]
    }

    /// Drop our writes, back to the node's state.
    pub fn reset(&mut self) {
        self.layers = vec![BTreeMap::new()];
    }
}

impl ExtensionStore for Ext<'_> {
    fn extension_by_type_id(&mut self, _type_id: TypeId) -> Option<&mut dyn Any> {
        None
    }
    fn register_extension_with_type_id(&mut self, _t: TypeId, _e: Box<dyn Extension>) -> Result<(), sp_externalities::Error> {
        Err(sp_externalities::Error::ExtensionsAreNotSupported)
    }
    fn deregister_extension_by_type_id(&mut self, _t: TypeId) -> Result<(), sp_externalities::Error> {
        Err(sp_externalities::Error::ExtensionsAreNotSupported)
    }
}

// Child storage is not used by the subtensor hooks. If a future release starts to use it,
// these panic with a clear message and `--verify` fails, which is the upgrade test.
const NO_CHILD: &str = "child storage is not supported (see README, Limits)";

impl Externalities for Ext<'_> {
    fn set_offchain_storage(&mut self, _key: &[u8], _value: Option<&[u8]>) {}

    fn storage(&mut self, key: &[u8]) -> Option<Vec<u8>> {
        self.get(key)
    }

    fn storage_hash(&mut self, key: &[u8]) -> Option<Vec<u8>> {
        self.get(key).map(|v| sp_core::hashing::blake2_256(&v).to_vec())
    }

    fn child_storage_hash(&mut self, _c: &ChildInfo, _key: &[u8]) -> Option<Vec<u8>> {
        panic!("{NO_CHILD}")
    }
    fn child_storage(&mut self, _c: &ChildInfo, _key: &[u8]) -> Option<Vec<u8>> {
        panic!("{NO_CHILD}")
    }

    /// Searches only within `key`'s own 32-byte storage prefix, which is how pallets iterate.
    fn next_storage_key(&mut self, key: &[u8]) -> Option<Vec<u8>> {
        let mut cursor = key.to_vec();
        loop {
            let remote = self.remote_next(&cursor);
            let local = self
                .layers
                .iter()
                .filter_map(|l| l.range((Excluded(cursor.clone()), Unbounded)).next().map(|(k, _)| k.clone()))
                .filter(|k| k.starts_with(map_prefix(key)))
                .min();
            let cand = match (remote, local) {
                (Some(a), Some(b)) => a.min(b),
                (a, b) => a.or(b)?,
            };
            if self.get(&cand).is_some() {
                return Some(cand);
            }
            cursor = cand; // deleted by us: keep looking
        }
    }

    fn next_child_storage_key(&mut self, _c: &ChildInfo, _key: &[u8]) -> Option<Vec<u8>> {
        panic!("{NO_CHILD}")
    }

    fn kill_child_storage(&mut self, _c: &ChildInfo, _l: Option<u32>, _cur: Option<&[u8]>) -> MultiRemovalResults {
        panic!("{NO_CHILD}")
    }

    fn clear_prefix(&mut self, prefix: &[u8], limit: Option<u32>, _cursor: Option<&[u8]>) -> MultiRemovalResults {
        let mut keys: BTreeSet<Key> = self.remote_keys_under(prefix).into_iter().collect();
        for l in &self.layers {
            keys.extend(l.range(prefix.to_vec()..).take_while(|(k, _)| k.starts_with(prefix)).map(|(k, _)| k.clone()));
        }
        let limit = limit.unwrap_or(u32::MAX) as usize;
        let mut removed = 0u32;
        let mut cursor = None;
        for (i, k) in keys.into_iter().enumerate() {
            if i >= limit {
                cursor = Some(k);
                break;
            }
            if self.get(&k).is_some() {
                removed += 1;
                self.put(k, None);
            }
        }
        MultiRemovalResults { maybe_cursor: cursor, backend: removed, unique: removed, loops: removed }
    }

    fn clear_child_prefix(&mut self, _c: &ChildInfo, _p: &[u8], _l: Option<u32>, _cur: Option<&[u8]>) -> MultiRemovalResults {
        panic!("{NO_CHILD}")
    }

    fn place_storage(&mut self, key: Vec<u8>, value: Option<Vec<u8>>) {
        self.put(key, value);
    }

    fn place_child_storage(&mut self, _c: &ChildInfo, _key: Vec<u8>, _value: Option<Vec<u8>>) {
        panic!("{NO_CHILD}")
    }

    /// Not a real root: the block hooks never ask for it (block import does, after them).
    fn storage_root(&mut self, _v: StateVersion) -> Vec<u8> {
        vec![0u8; 32]
    }

    fn child_storage_root(&mut self, _c: &ChildInfo, _v: StateVersion) -> Vec<u8> {
        panic!("{NO_CHILD}")
    }

    fn storage_append(&mut self, key: Vec<u8>, value: Vec<u8>) {
        use codec::{Compact, Decode, Encode};
        let current = self.get(&key).unwrap_or_default();
        let mut input = current.as_slice();
        let (len, rest) = match <Compact<u32>>::decode(&mut input) {
            Ok(Compact(n)) => (n, input.to_vec()),
            Err(_) => (0, Vec::new()),
        };
        let mut out = Compact(len + 1).encode();
        out.extend(rest);
        out.extend(value);
        self.put(key, Some(out));
    }

    fn storage_start_transaction(&mut self) {
        self.layers.push(BTreeMap::new());
    }

    fn storage_rollback_transaction(&mut self) -> Result<(), ()> {
        if self.layers.len() < 2 {
            return Err(());
        }
        self.layers.pop();
        Ok(())
    }

    fn storage_commit_transaction(&mut self) -> Result<(), ()> {
        if self.layers.len() < 2 {
            return Err(());
        }
        let top = self.layers.pop().expect("checked");
        self.layers.last_mut().expect("checked").extend(top);
        Ok(())
    }

    fn wipe(&mut self) {}
    fn commit(&mut self) {}
    fn read_write_count(&self) -> (u32, u32, u32, u32) {
        (0, 0, 0, 0)
    }
    fn reset_read_write_count(&mut self) {}
    fn get_whitelist(&self) -> Vec<TrackedStorageKey> {
        vec![]
    }
    fn set_whitelist(&mut self, _new: Vec<TrackedStorageKey>) {}
    fn get_read_and_written_keys(&self) -> Vec<(Vec<u8>, u32, u32, bool)> {
        vec![]
    }
}
