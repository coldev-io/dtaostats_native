//! Externalities over a node's state, fetched lazily over RPC.
//!
//! The runtime runs natively against this: every storage read it makes is answered
//! from the simulation's own writes, else from a local cache, else from the node.
//! Only the state the runtime actually touches is downloaded, not the whole chain
//! state.
//!
//! Reads never wait on the network one key at a time. A read the cache cannot answer
//! is recorded and answered as absent; `RemoteExt::run` then discards that run,
//! fetches everything recorded in one batched request, and runs again, until a run
//! needs nothing new. Re-running costs microseconds, a round trip much more.
//!
//! Writes go to a stack of overlay layers, so the runtime's storage transactions
//! (`with_storage_layer`, dispatchables) commit and roll back as on chain.

use crate::rpc::Rpc;
use sp_core::storage::{ChildInfo, StateVersion, TrackedStorageKey};
use sp_externalities::{Error as ExtError, Extension, ExtensionStore, Externalities, MultiRemovalResults};
use std::any::{Any, TypeId};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::ops::Bound::{Excluded, Unbounded};
use std::time::{Duration, Instant};

const PAGE: u32 = 1000;

/// Keys are listed per storage item: the 32-byte pallet+item prefix, or the whole
/// key when shorter (a pallet prefix, `:code`).
fn scope(key: &[u8]) -> &[u8] {
    &key[..key.len().min(32)]
}

/// What is known about the node's state at one block.
pub struct Backend {
    rpc: Rpc,
    at: String,
    values: HashMap<Vec<u8>, Option<Vec<u8>>>,
    /// Keys known to exist.
    keys: BTreeMap<Vec<u8>, ()>,
    /// Listed ranges: (start, end] holds every existing key after `start` up to `end`
    /// (None: to the end of start's scope). Keyed by start.
    covered: BTreeMap<Vec<u8>, Option<Vec<u8>>>,
    /// First key of the whole state after the last key of a scope (None: end of state).
    successors: HashMap<Vec<u8>, Option<Vec<u8>>>,
    /// Scopes whose first page has been requested.
    items: BTreeSet<Vec<u8>>,
    pending_values: BTreeSet<Vec<u8>>,
    pending_pages: BTreeSet<Vec<u8>>,           // listing starts; prefix = scope(start)
    pending_successors: BTreeMap<Vec<u8>, Vec<u8>>, // scope -> key to search after
    pub fetched_values: u64,
    pub fetched_pages: u64,
    pub rounds: u64,
}

impl Backend {
    pub fn new(rpc: Rpc, at: String) -> Self {
        Backend {
            rpc,
            at,
            values: HashMap::new(),
            keys: BTreeMap::new(),
            covered: BTreeMap::new(),
            successors: HashMap::new(),
            items: BTreeSet::new(),
            pending_values: BTreeSet::new(),
            pending_pages: BTreeSet::new(),
            pending_successors: BTreeMap::new(),
            fetched_values: 0,
            fetched_pages: 0,
            rounds: 0,
        }
    }

    pub fn rpc(&self) -> &Rpc {
        &self.rpc
    }

    pub fn has_pending(&self) -> bool {
        !self.pending_values.is_empty() || !self.pending_pages.is_empty() || !self.pending_successors.is_empty()
    }

    /// The listed range in which the key after `key` is known: start <= key < end.
    fn covering(&self, key: &[u8]) -> Option<Option<Vec<u8>>> {
        let (start, end) = self.covered.range(..=key.to_vec()).next_back()?;
        let inside = match end {
            Some(end) => key < end.as_slice(),
            None => key.starts_with(scope(start)),
        };
        inside.then(|| end.clone())
    }

    /// Whether `key` lies in a listed range, so its existence is known: start < key <= end.
    fn listed(&self, key: &[u8]) -> bool {
        let Some((start, end)) = self.covered.range(..key.to_vec()).next_back() else {
            return false;
        };
        match end {
            Some(end) => key <= end.as_slice(),
            None => key.starts_with(scope(start)),
        }
    }

    pub fn get(&mut self, key: &[u8]) -> Option<Vec<u8>> {
        if let Some(v) = self.values.get(key) {
            return v.clone();
        }
        if self.listed(key) && !self.keys.contains_key(key) {
            return None; // inside a listed range: the key does not exist
        }
        self.pending_values.insert(key.to_vec());
        // The first read of a storage item lists its first page too (small items whole).
        let item = scope(key).to_vec();
        if self.items.insert(item.clone()) {
            self.pending_pages.insert(item);
        }
        None
    }

    /// First key of the node's state after `key`.
    pub fn next_key(&mut self, key: &[u8]) -> Option<Vec<u8>> {
        let prefix = scope(key).to_vec();
        let mut from = key.to_vec();
        loop {
            let Some(end) = self.covering(&from) else {
                self.pending_pages.insert(from);
                return None;
            };
            let next = self.keys.range((Excluded(from.clone()), Unbounded)).next().map(|(k, _)| k.clone());
            match (next, end) {
                (Some(n), Some(e)) if n <= e => return Some(n),
                (Some(n), None) if n.starts_with(&prefix) => return Some(n),
                (_, Some(e)) => from = e, // continue after this range
                (_, None) => return self.successor(&prefix, &from),
            }
        }
    }

    /// The first key after the whole `prefix` scope, all of whose keys after `from`
    /// are known: one global key lookup per scope, cached.
    fn successor(&mut self, prefix: &[u8], from: &[u8]) -> Option<Vec<u8>> {
        if let Some(s) = self.successors.get(prefix) {
            return s.clone();
        }
        let last = self
            .keys
            .range(from.to_vec()..)
            .take_while(|(k, _)| k.starts_with(prefix))
            .last()
            .map_or(from.to_vec(), |(k, _)| k.clone());
        self.pending_successors.insert(prefix.to_vec(), last);
        None
    }

    /// Fetch everything the last run asked for, in batched requests.
    pub fn resolve(&mut self) -> Result<(), String> {
        self.rounds += 1;
        let t = Instant::now();
        let pages: Vec<Vec<u8>> = std::mem::take(&mut self.pending_pages).into_iter().collect();
        let successors: Vec<(Vec<u8>, Vec<u8>)> = std::mem::take(&mut self.pending_successors).into_iter().collect();
        let mut wanted: Vec<Vec<u8>> = std::mem::take(&mut self.pending_values).into_iter().collect();
        let queries: Vec<(Vec<u8>, Vec<u8>, u32)> = pages
            .iter()
            .map(|from| (scope(from).to_vec(), from.clone(), PAGE))
            .chain(successors.iter().map(|(_, last)| (vec![], last.clone(), 1)))
            .collect();
        let mut results = self.rpc.keys_after_many(&queries, &self.at)?.into_iter();
        for (from, page) in pages.iter().zip(results.by_ref()) {
            let complete = (page.len() as u32) < PAGE;
            for k in &page {
                self.keys.insert(k.clone(), ());
            }
            self.covered.insert(from.clone(), if complete { None } else { page.last().cloned() });
            // Values come along for small items (typically read whole); for large ones
            // only when read, since many walks need just the keys.
            if complete {
                wanted.extend(page);
            }
        }
        for ((prefix, _), found) in successors.into_iter().zip(results) {
            let next = found.into_iter().next();
            if let Some(k) = &next {
                self.keys.insert(k.clone(), ());
            }
            self.successors.insert(prefix, next);
        }
        self.fetched_pages += queries.len() as u64;
        wanted.retain(|k| !self.values.contains_key(k));
        wanted.sort();
        wanted.dedup();
        if !wanted.is_empty() {
            let values = self.rpc.storage(&wanted, &self.at)?;
            self.fetched_values += wanted.len() as u64;
            self.values.extend(wanted.into_iter().zip(values));
        }
        log::debug!("round {}: {} queries, {:.2}s", self.rounds, queries.len(), t.elapsed().as_secs_f64());
        Ok(())
    }

    /// Save what is known about the node's state to `path`.
    pub fn save(&self, path: &std::path::Path) -> std::io::Result<()> {
        use codec::Encode;
        let values: Vec<(&Vec<u8>, &Option<Vec<u8>>)> = self.values.iter().collect();
        let keys: Vec<&Vec<u8>> = self.keys.keys().collect();
        let covered: Vec<(&Vec<u8>, &Option<Vec<u8>>)> = self.covered.iter().collect();
        let items: Vec<&Vec<u8>> = self.items.iter().collect();
        let tmp = path.with_extension("tmp");
        std::fs::write(&tmp, (&self.at, values, keys, covered, items).encode())?;
        std::fs::rename(tmp, path)
    }

    /// Load a saved cache. Err if it is for another block.
    pub fn load(&mut self, path: &std::path::Path) -> Result<(), String> {
        use codec::Decode;
        type Saved = (String, Vec<(Vec<u8>, Option<Vec<u8>>)>, Vec<Vec<u8>>, Vec<(Vec<u8>, Option<Vec<u8>>)>, Vec<Vec<u8>>);
        let bytes = std::fs::read(path).map_err(|e| e.to_string())?;
        let (at, values, keys, covered, items) = Saved::decode(&mut &bytes[..]).map_err(|e| e.to_string())?;
        if at != self.at {
            return Err(format!("cache is for block {at}, not {}", self.at));
        }
        self.values.extend(values);
        self.keys.extend(keys.into_iter().map(|k| (k, ())));
        self.covered.extend(covered);
        self.items.extend(items);
        Ok(())
    }
}

thread_local! {
    static IN_RUN: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Do not print panics inside `RemoteExt::run`: a trial run may panic on state it has
/// not fetched yet and is then retried; a real panic is logged by `run` itself.
pub fn quiet_trial_panics() {
    let default = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        if !IN_RUN.with(|r| r.get()) {
            default(info)
        }
    }));
}

type Layer = BTreeMap<Vec<u8>, Option<Vec<u8>>>;

/// The externalities the runtime runs against: overlay layers over `Backend`.
pub struct RemoteExt {
    pub backend: Backend,
    /// layers[0] holds committed simulation changes; later ones are open transactions.
    layers: Vec<Layer>,
    /// Runtime transactions may not commit or roll back below this many layers.
    floor: usize,
    extensions: HashMap<TypeId, Box<dyn Extension>>,
    /// Time in complete (final) runs, i.e. pure execution, and the part of it spent
    /// inside these externalities.
    pub compute: Duration,
    pub ext_time: Duration,
    run_ext_time: Duration,
}

impl RemoteExt {
    pub fn new(backend: Backend) -> Self {
        RemoteExt {
            backend,
            layers: vec![Layer::new()],
            floor: 1,
            extensions: HashMap::new(),
            compute: Duration::ZERO,
            ext_time: Duration::ZERO,
            run_ext_time: Duration::ZERO,
        }
    }

    /// Effective overlay value: Some(Some(v)) set, Some(None) deleted, None untouched.
    fn overlay(&self, key: &[u8]) -> Option<Option<Vec<u8>>> {
        self.layers.iter().rev().find_map(|l| l.get(key).cloned())
    }

    fn top(&mut self) -> &mut Layer {
        self.layers.last_mut().expect("at least one layer")
    }

    /// Smallest key after `key` that the overlay sets (not deletes).
    fn next_overlay_key(&self, key: &[u8]) -> Option<Vec<u8>> {
        let mut best: Option<Vec<u8>> = None;
        for layer in &self.layers {
            for (k, _) in layer.range((Excluded(key.to_vec()), Unbounded)) {
                if best.as_ref().is_some_and(|b| k >= b) {
                    break;
                }
                if matches!(self.overlay(k), Some(Some(_))) {
                    best = Some(k.clone());
                    break;
                }
            }
        }
        best
    }

    /// Run `f` against the node's state, as `TestExternalities::execute_with`, and keep
    /// its storage changes. `f` may run several times: a run that read state the cache
    /// did not have is rolled back, the missing state fetched in one batch, and `f` run
    /// again. So `f` must have no effects outside storage.
    pub fn run<R>(&mut self, f: impl Fn() -> R) -> Result<R, String> {
        let entry = self.layers.len();
        loop {
            self.layers.push(Layer::new());
            let floor = std::mem::replace(&mut self.floor, entry + 1);
            self.run_ext_time = Duration::ZERO;
            IN_RUN.with(|r| r.set(true));
            let started = Instant::now();
            let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                sp_externalities::set_and_run_with_externalities(self, &f)
            }));
            let elapsed = started.elapsed();
            IN_RUN.with(|r| r.set(false));
            self.floor = floor;
            if self.backend.has_pending() {
                self.layers.truncate(entry);
                self.backend.resolve()?;
                continue;
            }
            let r = match r {
                Ok(r) => r,
                Err(panic) => {
                    self.layers.truncate(entry);
                    let msg = panic
                        .downcast_ref::<String>()
                        .map(String::as_str)
                        .or_else(|| panic.downcast_ref::<&str>().copied())
                        .unwrap_or("?");
                    log::error!("runtime panicked with complete state: {msg}");
                    std::panic::resume_unwind(panic)
                }
            };
            if self.layers.len() != entry + 1 {
                self.layers.truncate(entry);
                return Err("the runtime left a storage transaction open".into());
            }
            self.compute += elapsed;
            self.ext_time += self.run_ext_time;
            let trial = self.layers.pop().expect("pushed above");
            self.top().extend(trial);
            return Ok(r);
        }
    }

    fn timed<R>(&mut self, f: impl FnOnce(&mut Self) -> R) -> R {
        let t = Instant::now();
        let r = f(self);
        self.run_ext_time += t.elapsed();
        r
    }
}

impl ExtensionStore for RemoteExt {
    fn extension_by_type_id(&mut self, type_id: TypeId) -> Option<&mut dyn Any> {
        self.extensions.get_mut(&type_id).map(|e| e.as_mut_any())
    }

    fn register_extension_with_type_id(&mut self, type_id: TypeId, extension: Box<dyn Extension>) -> Result<(), ExtError> {
        self.extensions.insert(type_id, extension);
        Ok(())
    }

    fn deregister_extension_by_type_id(&mut self, type_id: TypeId) -> Result<(), ExtError> {
        self.extensions.remove(&type_id).map(|_| ()).ok_or(ExtError::ExtensionIsNotRegistered(type_id))
    }
}

impl Externalities for RemoteExt {
    fn set_offchain_storage(&mut self, _key: &[u8], _value: Option<&[u8]>) {}

    fn storage(&mut self, key: &[u8]) -> Option<Vec<u8>> {
        self.timed(|s| match s.overlay(key) {
            Some(v) => v,
            None => s.backend.get(key),
        })
    }

    fn storage_hash(&mut self, key: &[u8]) -> Option<Vec<u8>> {
        self.storage(key).map(|v| sp_core::hashing::blake2_256(&v).to_vec())
    }

    // Subtensor's state has no child tries in the paths simulated here.
    fn child_storage_hash(&mut self, _: &ChildInfo, _: &[u8]) -> Option<Vec<u8>> {
        None
    }
    fn child_storage(&mut self, _: &ChildInfo, _: &[u8]) -> Option<Vec<u8>> {
        None
    }
    fn next_child_storage_key(&mut self, _: &ChildInfo, _: &[u8]) -> Option<Vec<u8>> {
        None
    }
    fn kill_child_storage(&mut self, _: &ChildInfo, _: Option<u32>, _: Option<&[u8]>) -> MultiRemovalResults {
        MultiRemovalResults { maybe_cursor: None, backend: 0, unique: 0, loops: 0 }
    }
    fn clear_child_prefix(&mut self, _: &ChildInfo, _: &[u8], _: Option<u32>, _: Option<&[u8]>) -> MultiRemovalResults {
        MultiRemovalResults { maybe_cursor: None, backend: 0, unique: 0, loops: 0 }
    }
    fn place_child_storage(&mut self, _: &ChildInfo, _: Vec<u8>, _: Option<Vec<u8>>) {}
    fn child_storage_root(&mut self, _: &ChildInfo, _: StateVersion) -> Vec<u8> {
        vec![0; 32]
    }

    fn next_storage_key(&mut self, key: &[u8]) -> Option<Vec<u8>> {
        self.timed(|s| {
            // Next key of the node's state that the simulation has not deleted...
            let mut from = key.to_vec();
            let backend = loop {
                match s.backend.next_key(&from) {
                    Some(k) if matches!(s.overlay(&k), Some(None)) => from = k,
                    other => break other,
                }
            };
            // ...or a key the simulation created, whichever comes first.
            match (backend, s.next_overlay_key(key)) {
                (Some(b), Some(o)) => Some(b.min(o)),
                (b, o) => b.or(o),
            }
        })
    }

    /// As `OverlayedChanges` + backend in polkadot-sdk: keys set by the simulation are
    /// cleared without counting against the limit; up to `maybe_limit` keys of the
    /// node's state are cleared from `maybe_cursor` (or the prefix) on, and a cursor is
    /// returned when keys remain.
    fn clear_prefix(&mut self, prefix: &[u8], maybe_limit: Option<u32>, maybe_cursor: Option<&[u8]>) -> MultiRemovalResults {
        let mut unique = 0u32;
        let overlay_keys: Vec<Vec<u8>> = self
            .layers
            .iter()
            .flat_map(|l| l.range(prefix.to_vec()..).take_while(|(k, _)| k.starts_with(prefix)).map(|(k, _)| k.clone()))
            .collect::<BTreeSet<_>>()
            .into_iter()
            .filter(|k| matches!(self.overlay(k), Some(Some(_))))
            .collect();
        for k in overlay_keys {
            self.place_storage(k, None);
            unique += 1;
        }
        let (mut backend, mut loops) = (0u32, 0u32);
        let mut key = maybe_cursor.unwrap_or(prefix).to_vec();
        if maybe_cursor.is_none() && maybe_limit != Some(0) && self.backend.get(prefix).is_some() {
            self.place_storage(prefix.to_vec(), None);
            backend += 1;
            unique += 1;
        }
        loop {
            if maybe_limit.is_some_and(|l| backend >= l) {
                return MultiRemovalResults { maybe_cursor: Some(key), backend, unique, loops };
            }
            match self.backend.next_key(&key) {
                Some(k) if k.starts_with(prefix) => {
                    loops += 1;
                    if !matches!(self.overlay(&k), Some(None)) {
                        self.place_storage(k.clone(), None);
                        backend += 1;
                        unique += 1;
                    }
                    key = k;
                }
                _ => return MultiRemovalResults { maybe_cursor: None, backend, unique, loops },
            }
        }
    }

    fn place_storage(&mut self, key: Vec<u8>, value: Option<Vec<u8>>) {
        self.timed(|s| {
            s.top().insert(key, value);
        })
    }

    /// The state root is never needed: blocks are not sealed.
    fn storage_root(&mut self, _: StateVersion) -> Vec<u8> {
        vec![0; 32]
    }

    /// Append an encoded item to a SCALE `Vec` value (events, ...).
    fn storage_append(&mut self, key: Vec<u8>, item: Vec<u8>) {
        use codec::{Compact, Decode, Encode};
        let current = self.storage(&key).unwrap_or_default();
        let mut input = &current[..];
        let (len, rest) = match Compact::<u32>::decode(&mut input) {
            Ok(Compact(len)) => (len, input),
            Err(_) => (0, &[][..]),
        };
        let mut value = Compact(len + 1).encode();
        value.extend_from_slice(rest);
        value.extend_from_slice(&item);
        self.place_storage(key, Some(value));
    }

    fn storage_start_transaction(&mut self) {
        self.layers.push(Layer::new());
    }

    fn storage_rollback_transaction(&mut self) -> Result<(), ()> {
        if self.layers.len() <= self.floor {
            return Err(());
        }
        self.layers.pop();
        Ok(())
    }

    fn storage_commit_transaction(&mut self) -> Result<(), ()> {
        if self.layers.len() <= self.floor {
            return Err(());
        }
        let top = self.layers.pop().expect("checked");
        self.top().extend(top);
        Ok(())
    }

    fn wipe(&mut self) {
        self.layers.truncate(1);
        self.layers[0].clear();
    }
    fn commit(&mut self) {}
    fn read_write_count(&self) -> (u32, u32, u32, u32) {
        (0, 0, 0, 0)
    }
    fn reset_read_write_count(&mut self) {}
    fn get_whitelist(&self) -> Vec<TrackedStorageKey> {
        vec![]
    }
    fn set_whitelist(&mut self, _: Vec<TrackedStorageKey>) {}
    fn get_read_and_written_keys(&self) -> Vec<(Vec<u8>, u32, u32, bool)> {
        vec![]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ITEM: [u8; 32] = [7; 32];
    const NEXT_ITEM: [u8; 32] = [8; 32];

    fn key(suffix: &[u8]) -> Vec<u8> {
        [&ITEM[..], suffix].concat()
    }

    /// A backend that never contacts a node, with `ITEM` fully listed.
    fn backend(entries: &[(&[u8], &[u8])]) -> Backend {
        let mut b = Backend::new(Rpc::new("http://127.0.0.1:9"), "0x00".into());
        for (k, v) in entries {
            b.keys.insert(key(k), ());
            b.values.insert(key(k), Some(v.to_vec()));
        }
        b.covered.insert(ITEM.to_vec(), None);
        b.items.insert(ITEM.to_vec());
        b.successors.insert(ITEM.to_vec(), Some(NEXT_ITEM.to_vec()));
        b
    }

    fn ext(entries: &[(&[u8], &[u8])]) -> RemoteExt {
        RemoteExt::new(backend(entries))
    }

    fn keys_in_item(e: &mut RemoteExt) -> Vec<Vec<u8>> {
        let (mut seen, mut k) = (vec![], ITEM.to_vec());
        while let Some(next) = e.next_storage_key(&k) {
            if !next.starts_with(&ITEM) {
                break;
            }
            seen.push(next[32..].to_vec());
            k = next;
        }
        seen
    }

    #[test]
    fn reads_known_and_absent_keys_without_the_node() {
        let mut e = ext(&[(b"a", b"1")]);
        assert_eq!(e.storage(&key(b"a")), Some(b"1".to_vec()));
        assert_eq!(e.storage(&key(b"zz")), None); // listed item: known absent
        assert!(!e.backend.has_pending());
    }

    #[test]
    fn transactions_commit_and_roll_back() {
        let mut e = ext(&[(b"a", b"1")]);
        e.storage_start_transaction();
        e.set_storage(key(b"a"), b"2".to_vec());
        e.storage_start_transaction();
        e.clear_storage(&key(b"a"));
        assert_eq!(e.storage(&key(b"a")), None);
        e.storage_rollback_transaction().unwrap();
        assert_eq!(e.storage(&key(b"a")), Some(b"2".to_vec()));
        e.storage_commit_transaction().unwrap();
        assert_eq!(e.storage(&key(b"a")), Some(b"2".to_vec()));
        assert!(e.storage_commit_transaction().is_err()); // nothing open
    }

    #[test]
    fn iteration_merges_node_keys_and_simulation_changes() {
        let mut e = ext(&[(b"a", b"1"), (b"c", b"3"), (b"e", b"5")]);
        e.set_storage(key(b"b"), b"2".to_vec()); // created
        e.clear_storage(&key(b"c")); // deleted
        assert_eq!(keys_in_item(&mut e), vec![b"a".to_vec(), b"b".to_vec(), b"e".to_vec()]);
    }

    #[test]
    fn iteration_continues_past_the_end_of_an_item() {
        let mut e = ext(&[(b"a", b"1")]);
        assert_eq!(e.next_storage_key(&key(b"a")), Some(NEXT_ITEM.to_vec()));
    }

    #[test]
    fn a_range_ending_at_a_key_does_not_loop() {
        let mut b = Backend::new(Rpc::new("http://127.0.0.1:9"), "0x00".into());
        for s in [&b"a"[..], b"b", b"c"] {
            b.keys.insert(key(s), ());
        }
        b.covered.insert(ITEM.to_vec(), Some(key(b"b")));
        b.covered.insert(key(b"b"), None);
        assert_eq!(b.next_key(&key(b"b")), Some(key(b"c")));
        assert_eq!(b.next_key(&key(b"c")), None); // the item's successor is not known yet
        assert!(b.has_pending());
    }

    #[test]
    fn unknown_state_is_recorded_not_fetched() {
        let mut b = Backend::new(Rpc::new("http://127.0.0.1:9"), "0x00".into());
        assert_eq!(b.get(&key(b"x")), None);
        assert_eq!(b.next_key(&ITEM), None);
        assert!(b.has_pending());
    }

    #[test]
    fn clear_prefix_honours_limit_and_cursor() {
        let mut e = ext(&[(b"p1", b"1"), (b"p2", b"2"), (b"p3", b"3"), (b"q", b"4")]);
        e.set_storage(key(b"p9"), b"9".to_vec()); // created by the simulation
        let r = e.clear_prefix(&key(b"p"), Some(2), None);
        assert_eq!((r.backend, r.unique), (2, 3)); // p9 cleared without counting
        assert_eq!(e.storage(&key(b"p3")), Some(b"3".to_vec()));
        let r = e.clear_prefix(&key(b"p"), None, r.maybe_cursor.as_deref());
        assert_eq!(r.backend, 1);
        assert!(r.maybe_cursor.is_none());
        assert_eq!(keys_in_item(&mut e), vec![b"q".to_vec()]);
    }

    #[test]
    fn storage_append_extends_a_vec() {
        use codec::{Decode, Encode};
        let mut e = ext(&[]);
        e.storage_append(key(b"v"), 5u32.encode());
        e.storage_append(key(b"v"), 6u32.encode());
        let v: Vec<u32> = Decode::decode(&mut &e.storage(&key(b"v")).unwrap()[..]).unwrap();
        assert_eq!(v, vec![5, 6]);
    }

    #[test]
    fn a_failed_run_leaves_no_writes_behind() {
        let mut e = ext(&[(b"a", b"1")]);
        let k = key(b"a");
        // A rollback with no transaction of its own open panics, as in polkadot-sdk;
        // the run's writes must be gone afterwards.
        let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            e.run(|| {
                sp_io::storage::set(&k, b"2");
                sp_io::storage::rollback_transaction();
            })
        }));
        assert!(r.is_err());
        assert_eq!(e.storage(&k), Some(b"1".to_vec()));
        assert_eq!(e.run(|| sp_io::storage::get(&k).map(|b| b.to_vec())), Ok(Some(b"1".to_vec())));
    }
}
