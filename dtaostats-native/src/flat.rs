//! Flat in-memory externalities for forward simulation.
//!
//! The runtime normally runs on a trie-backed `TestExternalities`: every read of an
//! untouched key walks trie nodes and every block grows an overlay of changes.
//! Simulating weeks of blocks only needs a key-value view of storage, so this is:
//!
//! - an immutable, shared `Base` (the loaded chain state): sorted keys for ordered
//!   iteration plus a hash index for O(1) point reads;
//! - `own`: this state's committed changes on top of the base;
//! - `layers`: open storage transactions (swaps run inside them).
//!
//! `fork()` shares the base, so parallel scenarios cost only their own changes.
//! Storage roots are never needed for simulation and are not computed.

use std::{
    any::{Any, TypeId},
    cell::Cell,
    collections::{BTreeMap, BTreeSet, HashMap},
    ops::Bound,
    sync::Arc,
};

use codec::{Compact, CompactLen, Decode, Encode};
use sp_core::storage::{ChildInfo, StateVersion, TrackedStorageKey};
use sp_externalities::{Extension, ExtensionStore, Extensions, Externalities, MultiRemovalResults};

type Key = Vec<u8>;
type Changes = BTreeMap<Key, Option<Vec<u8>>>;
type Index = HashMap<Key, usize, ahash::RandomState>;

fn hasher() -> ahash::RandomState {
    ahash::RandomState::with_seeds(1, 2, 3, 4)
}

/// Committed changes on top of the base: hashed for point access, ordered keys for
/// iteration.
#[derive(Clone)]
struct Own {
    map: HashMap<Key, Option<Vec<u8>>, ahash::RandomState>,
    keys: BTreeSet<Key>,
}

impl Own {
    fn new() -> Self {
        Self { map: HashMap::with_hasher(hasher()), keys: BTreeSet::new() }
    }

    fn insert(&mut self, key: Key, value: Option<Vec<u8>>) {
        if !self.map.contains_key(&key) {
            self.keys.insert(key.clone());
        }
        self.map.insert(key, value);
    }
}

/// Loaded chain state: sorted pairs plus a hash index into them.
struct Base {
    keys: Vec<Key>,
    values: Vec<Vec<u8>>,
    index: Index,
}

impl Base {
    fn new(pairs: BTreeMap<Key, Vec<u8>>) -> Self {
        let (keys, values): (Vec<Key>, Vec<Vec<u8>>) = pairs.into_iter().unzip();
        let mut index = Index::with_capacity_and_hasher(keys.len(), hasher());
        for (i, key) in keys.iter().enumerate() {
            index.insert(key.clone(), i);
        }
        Self { keys, values, index }
    }

    fn get(&self, key: &[u8]) -> Option<&[u8]> {
        self.index.get(key).map(|&i| self.values[i].as_slice())
    }

    /// First key strictly greater than `key`. Iterations ask for the key after the one
    /// they were just given, so `cursor` (that key's position) usually answers in O(1).
    fn next_after(&self, key: &[u8], cursor: &Cell<usize>) -> Option<&Key> {
        let at = cursor.get();
        let i = if self.keys.get(at).is_some_and(|k| k.as_slice() == key) {
            at + 1
        } else {
            self.keys.partition_point(|k| k.as_slice() <= key)
        };
        cursor.set(i);
        self.keys.get(i)
    }
}

/// Storage for one simulation: shared base, own changes, open transactions.
pub struct FlatState {
    base: Arc<Base>,
    own: Own,
    layers: Vec<Changes>,
    extensions: Extensions,
    /// Position of the last base key handed out by `next_key`.
    cursor: Cell<usize>,
}

impl FlatState {
    pub fn new(pairs: BTreeMap<Key, Vec<u8>>) -> Self {
        Self { base: Arc::new(Base::new(pairs)), own: Own::new(), layers: Vec::new(), extensions: Extensions::new(), cursor: Cell::new(0) }
    }

    /// Number of keys in the loaded base.
    #[cfg(test)]
    pub fn base_len(&self) -> usize {
        self.base.keys.len()
    }

    /// Number of keys changed on top of the base.
    #[cfg(test)]
    pub fn changed_len(&self) -> usize {
        self.own.map.len()
    }

    /// blake2-256 over every live (key, value) pair in key order: equal digests mean
    /// equal states. Used to prove simulations identical to the trie-backed runtime.
    pub fn digest(&self) -> [u8; 32] {
        assert!(self.layers.is_empty(), "digest inside an open storage transaction");
        let mut hasher = blake2b_simd::Params::new().hash_length(32).to_state();
        let mut own = self.own.keys.iter().peekable();
        let mut base = self.base.keys.iter().zip(&self.base.values).peekable();
        loop {
            let take_own = match (own.peek(), base.peek()) {
                (None, None) => break,
                (Some(_), None) => true,
                (None, Some(_)) => false,
                (Some(o), Some((b, _))) => o.as_slice() <= b.as_slice(),
            };
            let (key, value) = if take_own {
                let key = own.next().expect("peeked");
                if base.peek().is_some_and(|(b, _)| *b == key) {
                    base.next();
                }
                match self.own.map.get(key).and_then(Option::as_ref) {
                    Some(value) => (key, value),
                    None => continue,
                }
            } else {
                base.next().expect("peeked")
            };
            hasher.update(&(key.len() as u64).to_le_bytes());
            hasher.update(key);
            hasher.update(&(value.len() as u64).to_le_bytes());
            hasher.update(value);
        }
        let mut out = [0u8; 32];
        out.copy_from_slice(hasher.finalize().as_bytes());
        out
    }

    /// Run `f` with this state as the runtime's storage.
    pub fn execute_with<R>(&mut self, f: impl FnOnce() -> R) -> R {
        sp_externalities::set_and_run_with_externalities(self, f)
    }

    /// An independent state sharing this one's base (cheap; for scenarios).
    pub fn fork(&self) -> Self {
        assert!(self.layers.is_empty(), "fork inside an open storage transaction");
        Self { base: Arc::clone(&self.base), own: self.own.clone(), layers: Vec::new(), extensions: Extensions::new(), cursor: Cell::new(0) }
    }

    /// Write straight to committed state (used to refresh from a node between blocks).
    pub fn put_committed(&mut self, key: Key, value: Option<Vec<u8>>) {
        assert!(self.layers.is_empty(), "refresh inside an open storage transaction");
        self.own.insert(key, value);
    }

    fn get(&self, key: &[u8]) -> Option<&[u8]> {
        self.lookup(key)
    }

    fn lookup(&self, key: &[u8]) -> Option<&[u8]> {
        for changes in self.layers.iter().rev() {
            if let Some(value) = changes.get(key) {
                return value.as_deref();
            }
        }
        match self.own.map.get(key) {
            Some(value) => value.as_deref(),
            None => self.base.get(key),
        }
    }

    fn put(&mut self, key: Key, value: Option<Vec<u8>>) {
        match self.layers.last_mut() {
            Some(layer) => {
                layer.insert(key, value);
            }
            None => self.own.insert(key, value),
        }
    }

    /// Smallest live key strictly greater than `key`, across all levels.
    fn next_key(&self, key: &[u8]) -> Option<Key> {
        fn after(from: &[u8]) -> (Bound<&[u8]>, Bound<&[u8]>) {
            (Bound::Excluded(from), Bound::Unbounded)
        }
        let mut from = key.to_vec();
        loop {
            let mut best = self.base.next_after(&from, &self.cursor);
            if let Some(k) = self.own.keys.range::<[u8], _>(after(&from)).next() {
                if best.is_none_or(|b| k < b) {
                    best = Some(k);
                }
            }
            for changes in &self.layers {
                if let Some((k, _)) = changes.range::<[u8], _>(after(&from)).next() {
                    if best.is_none_or(|b| k < b) {
                        best = Some(k);
                    }
                }
            }
            let candidate = best?.clone();
            if self.lookup(&candidate).is_some() {
                return Some(candidate);
            }
            from = candidate; // deleted in a higher level
        }
    }

    /// Keys with `prefix`, starting at `cursor` (inclusive) when given.
    fn keys_with_prefix(&self, prefix: &[u8], cursor: Option<&[u8]>, limit: Option<u32>) -> (Vec<Key>, Option<Key>) {
        let start = cursor.unwrap_or(prefix).to_vec();
        let mut current = if self.lookup(&start).is_some() { Some(start) } else { self.next_key(&start) };
        let mut keys = Vec::new();
        while let Some(key) = current {
            if !key.starts_with(prefix) {
                break;
            }
            if limit.is_some_and(|l| keys.len() >= l as usize) {
                return (keys, Some(key));
            }
            current = self.next_key(&key);
            keys.push(key);
        }
        (keys, None)
    }
}

/// Append one SCALE-encoded `item` to a SCALE-encoded `Vec` in `storage`,
/// starting a new single-item vector when `storage` does not decode as one.
fn append_item(storage: &mut Vec<u8>, mut item: Vec<u8>) {
    match Compact::<u32>::decode(&mut &storage[..]).map(|c| c.0) {
        Ok(old) if !storage.is_empty() => {
            let old_prefix = Compact::<u32>::compact_len(&old);
            storage.splice(0..old_prefix, Compact(old.saturating_add(1)).encode());
            storage.append(&mut item);
        }
        _ => {
            *storage = Compact(1u32).encode();
            storage.append(&mut item);
        }
    }
}

const NO_REMOVAL: MultiRemovalResults = MultiRemovalResults { maybe_cursor: None, backend: 0, unique: 0, loops: 0 };

impl Externalities for FlatState {
    fn set_offchain_storage(&mut self, _key: &[u8], _value: Option<&[u8]>) {}

    fn storage(&mut self, key: &[u8]) -> Option<Vec<u8>> {
        self.get(key).map(<[u8]>::to_vec)
    }

    fn storage_hash(&mut self, key: &[u8]) -> Option<Vec<u8>> {
        self.get(key).map(|v| sp_core::blake2_256(v).to_vec())
    }

    fn child_storage_hash(&mut self, _child: &ChildInfo, _key: &[u8]) -> Option<Vec<u8>> {
        None
    }

    fn child_storage(&mut self, _child: &ChildInfo, _key: &[u8]) -> Option<Vec<u8>> {
        None
    }

    fn next_storage_key(&mut self, key: &[u8]) -> Option<Vec<u8>> {
        self.next_key(key)
    }

    fn next_child_storage_key(&mut self, _child: &ChildInfo, _key: &[u8]) -> Option<Vec<u8>> {
        None
    }

    fn kill_child_storage(&mut self, _child: &ChildInfo, _limit: Option<u32>, _cursor: Option<&[u8]>) -> MultiRemovalResults {
        NO_REMOVAL
    }

    fn clear_prefix(&mut self, prefix: &[u8], limit: Option<u32>, cursor: Option<&[u8]>) -> MultiRemovalResults {
        let (keys, maybe_cursor) = self.keys_with_prefix(prefix, cursor, limit);
        let removed = u32::try_from(keys.len()).unwrap_or(u32::MAX);
        for key in keys {
            self.put(key, None);
        }
        MultiRemovalResults { maybe_cursor, backend: removed, unique: removed, loops: removed }
    }

    fn clear_child_prefix(&mut self, _child: &ChildInfo, _prefix: &[u8], _limit: Option<u32>, _cursor: Option<&[u8]>) -> MultiRemovalResults {
        NO_REMOVAL
    }

    fn place_storage(&mut self, key: Vec<u8>, value: Option<Vec<u8>>) {
        self.put(key, value);
    }

    fn place_child_storage(&mut self, _child: &ChildInfo, _key: Vec<u8>, _value: Option<Vec<u8>>) {}

    fn storage_root(&mut self, _version: StateVersion) -> Vec<u8> {
        vec![0; 32]
    }

    fn child_storage_root(&mut self, _child: &ChildInfo, _version: StateVersion) -> Vec<u8> {
        vec![0; 32]
    }

    fn storage_append(&mut self, key: Vec<u8>, value: Vec<u8>) {
        let mut current = self.get(&key).map(<[u8]>::to_vec).unwrap_or_default();
        append_item(&mut current, value);
        self.put(key, Some(current));
    }

    fn storage_start_transaction(&mut self) {
        self.layers.push(Changes::new());
    }

    fn storage_rollback_transaction(&mut self) -> Result<(), ()> {
        self.layers.pop().map(|_| ()).ok_or(())
    }

    fn storage_commit_transaction(&mut self) -> Result<(), ()> {
        let top = self.layers.pop().ok_or(())?;
        for (key, value) in top {
            self.put(key, value);
        }
        Ok(())
    }

    fn wipe(&mut self) {
        self.layers.clear();
    }

    fn commit(&mut self) {}

    fn read_write_count(&self) -> (u32, u32, u32, u32) {
        (0, 0, 0, 0)
    }

    fn reset_read_write_count(&mut self) {}

    fn get_whitelist(&self) -> Vec<TrackedStorageKey> {
        Vec::new()
    }

    fn set_whitelist(&mut self, _new: Vec<TrackedStorageKey>) {}

    fn get_read_and_written_keys(&self) -> Vec<(Vec<u8>, u32, u32, bool)> {
        Vec::new()
    }
}

impl ExtensionStore for FlatState {
    fn extension_by_type_id(&mut self, type_id: TypeId) -> Option<&mut dyn Any> {
        self.extensions.get_mut(type_id)
    }

    fn register_extension_with_type_id(&mut self, type_id: TypeId, extension: Box<dyn Extension>) -> Result<(), sp_externalities::Error> {
        self.extensions.register_with_type_id(type_id, extension)
    }

    fn deregister_extension_by_type_id(&mut self, type_id: TypeId) -> Result<(), sp_externalities::Error> {
        if self.extensions.deregister(type_id) {
            Ok(())
        } else {
            Err(sp_externalities::Error::ExtensionIsNotRegistered(type_id))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn state(pairs: &[(&[u8], &[u8])]) -> FlatState {
        FlatState::new(pairs.iter().map(|(k, v)| (k.to_vec(), v.to_vec())).collect())
    }

    #[test]
    fn writes_shadow_the_base_and_deletes_hide_it() {
        let mut s = state(&[(b"a", b"1")]);
        s.set_storage(b"b".to_vec(), b"2".to_vec());
        s.clear_storage(b"a");
        assert_eq!(s.storage(b"a"), None);
        assert_eq!(s.storage(b"b"), Some(b"2".to_vec()));
        assert_eq!((s.base_len(), s.changed_len()), (1, 2));
    }

    #[test]
    fn rollback_discards_and_commit_keeps_nested_changes() {
        let mut s = state(&[(b"a", b"1")]);
        s.storage_start_transaction();
        s.set_storage(b"a".to_vec(), b"2".to_vec());
        s.storage_start_transaction();
        s.clear_storage(b"a");
        assert_eq!(s.storage(b"a"), None);
        s.storage_rollback_transaction().unwrap();
        assert_eq!(s.storage(b"a"), Some(b"2".to_vec()));
        s.storage_commit_transaction().unwrap();
        assert_eq!(s.storage(b"a"), Some(b"2".to_vec()));
        assert!(s.storage_commit_transaction().is_err());
    }

    #[test]
    fn next_key_merges_levels_and_skips_deleted_keys() {
        let mut s = state(&[(b"a", b"1"), (b"b", b"2"), (b"c", b"3")]);
        s.clear_storage(b"c");
        s.storage_start_transaction();
        s.clear_storage(b"b");
        s.set_storage(b"bb".to_vec(), b"4".to_vec());
        assert_eq!(s.next_storage_key(b""), Some(b"a".to_vec()));
        assert_eq!(s.next_storage_key(b"a"), Some(b"bb".to_vec()));
        assert_eq!(s.next_storage_key(b"bb"), None);
    }

    #[test]
    fn clear_prefix_respects_limit_and_cursor() {
        let mut s = state(&[(b"p1", b""), (b"p2", b""), (b"p3", b""), (b"q", b"")]);
        let first = s.clear_prefix(b"p", Some(2), None);
        assert_eq!(first.unique, 2);
        assert_eq!(first.maybe_cursor, Some(b"p3".to_vec()));
        let rest = s.clear_prefix(b"p", None, first.maybe_cursor.as_deref());
        assert_eq!((rest.unique, rest.maybe_cursor), (1, None));
        assert_eq!(s.next_storage_key(b""), Some(b"q".to_vec()));
    }

    #[test]
    fn storage_append_extends_scale_vectors() {
        let mut s = state(&[]);
        s.storage_append(b"v".to_vec(), 7u8.encode());
        s.storage_append(b"v".to_vec(), 9u8.encode());
        let decoded = Vec::<u8>::decode(&mut &s.storage(b"v").unwrap()[..]).unwrap();
        assert_eq!(decoded, vec![7, 9]);
    }

    #[test]
    fn digest_depends_only_on_live_pairs() {
        let mut a = state(&[(b"a", b"1"), (b"b", b"2")]);
        let b = state(&[(b"a", b"1"), (b"c", b"3")]);
        assert_ne!(a.digest(), b.digest());
        a.clear_storage(b"b");
        a.set_storage(b"c".to_vec(), b"3".to_vec());
        assert_eq!(a.digest(), b.digest());
    }

    #[test]
    fn forks_share_the_base_but_not_changes() {
        let mut s = state(&[(b"a", b"1")]);
        let mut f = s.fork();
        f.set_storage(b"a".to_vec(), b"2".to_vec());
        assert_eq!(s.storage(b"a"), Some(b"1".to_vec()));
        assert_eq!(f.storage(b"a"), Some(b"2".to_vec()));
    }
}
