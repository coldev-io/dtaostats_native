//! The externalities the runtime runs against: the block's state from the [`Store`],
//! with the runtime's own writes kept in memory on top.
//!
//! Writes go to the topmost layer; a storage transaction (`with_transaction`,
//! `with_storage_layer`) opens a layer that is dropped on rollback or folded into
//! the one below on commit. Nothing is ever written to the node.

use std::any::{Any, TypeId};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::hash::BuildHasherDefault;
use std::ops::Bound;

use rustc_hash::FxHasher;

use codec::{Compact, Decode, Encode};
use sp_externalities::{Extension, ExtensionStore, Extensions, Externalities, MultiRemovalResults};
use sp_storage::{ChildInfo, StateVersion, TrackedStorageKey};

use crate::store::Store;

/// Storage changes: a value, or `None` for a removed key.
pub type Changes = BTreeMap<Vec<u8>, Option<Vec<u8>>>;

/// Hash map with a fast hasher: storage keys are hashes already, so a cryptographic
/// hasher on top would only cost time (the runtime reads tens of thousands of keys a block).
pub type FastMap<K, V> = HashMap<K, V, BuildHasherDefault<FxHasher>>;

pub struct Ext<'a> {
    pub store: &'a mut Store,
    /// Every change so far, for lookups.
    changed: FastMap<Vec<u8>, Option<Vec<u8>>>,
    /// The same keys in order, for `next_storage_key`.
    changed_keys: BTreeSet<Vec<u8>>,
    /// One layer per open storage transaction, on top of `changed`.
    transactions: Vec<Changes>,
    extensions: Extensions,
}

impl<'a> Ext<'a> {
    pub fn new(store: &'a mut Store) -> Ext<'a> {
        Ext {
            store,
            changed: FastMap::default(),
            changed_keys: BTreeSet::new(),
            transactions: Vec::new(),
            extensions: Extensions::new(),
        }
    }

    /// The changes made, once every storage transaction is closed.
    pub fn into_changes(mut self) -> Changes {
        while !self.transactions.is_empty() {
            let _ = self.storage_commit_transaction();
        }
        let mut changed = self.changed;
        self.changed_keys.into_iter().map(|k| {
            let v = changed.remove(&k).flatten();
            (k, v)
        }).collect()
    }

    /// Run `f` with this state as the runtime's storage.
    pub fn execute<R>(&mut self, f: impl FnOnce() -> R) -> R {
        sp_externalities::set_and_run_with_externalities(self, f)
    }

    fn overlay(&self, key: &[u8]) -> Option<&Option<Vec<u8>>> {
        self.transactions.iter().rev().find_map(|layer| layer.get(key)).or_else(|| self.changed.get(key))
    }

    fn read(&mut self, key: &[u8]) -> Option<Vec<u8>> {
        match self.overlay(key) {
            Some(value) => value.clone(),
            None => self.store.get(key),
        }
    }

    fn write(&mut self, key: Vec<u8>, value: Option<Vec<u8>>) {
        match self.transactions.last_mut() {
            Some(top) => {
                top.insert(key, value);
            }
            None => self.commit_change(key, value),
        }
    }

    fn commit_change(&mut self, key: Vec<u8>, value: Option<Vec<u8>>) {
        if !self.changed.contains_key(&key) {
            self.changed_keys.insert(key.clone());
        }
        self.changed.insert(key, value);
    }

    /// The smallest key after `key` that any change touches.
    fn next_changed_key(&self, key: &[u8]) -> Option<Vec<u8>> {
        let after = (Bound::Excluded(key), Bound::Unbounded);
        self.transactions
            .iter()
            .filter_map(|layer| layer.range::<[u8], _>(after).next().map(|(k, _)| k))
            .chain(self.changed_keys.range::<[u8], _>(after).next())
            .min()
            .cloned()
    }

    /// Keys under `prefix` (in order), at most `limit` of them.
    fn keys_with_prefix(&mut self, prefix: &[u8], limit: Option<u32>) -> Vec<Vec<u8>> {
        let mut keys = Vec::new();
        if self.read(prefix).is_some() {
            keys.push(prefix.to_vec());
        }
        let mut cursor = prefix.to_vec();
        while limit.is_none_or(|l| keys.len() < l as usize) {
            match self.next_storage_key(&cursor) {
                Some(next) if next.starts_with(prefix) => {
                    cursor = next.clone();
                    keys.push(next);
                }
                _ => break,
            }
        }
        keys
    }
}

/// `items` with `item` appended, as `storage_append` works on a SCALE-encoded `Vec`.
fn append_item(items: Option<Vec<u8>>, item: Vec<u8>) -> Vec<u8> {
    if let Some(bytes) = items {
        let mut input = &bytes[..];
        if let Ok(Compact(len)) = Compact::<u32>::decode(&mut input) {
            let mut out = Compact(len + 1).encode();
            out.extend_from_slice(input);
            out.extend(item);
            return out;
        }
    }
    let mut out = Compact(1u32).encode();
    out.extend(item);
    out
}

impl Externalities for Ext<'_> {
    fn set_offchain_storage(&mut self, _key: &[u8], _value: Option<&[u8]>) {}

    fn storage(&mut self, key: &[u8]) -> Option<Vec<u8>> {
        self.read(key)
    }

    fn storage_hash(&mut self, key: &[u8]) -> Option<Vec<u8>> {
        self.read(key).map(|v| sp_core::hashing::blake2_256(&v).to_vec())
    }

    fn child_storage_hash(&mut self, _child_info: &ChildInfo, _key: &[u8]) -> Option<Vec<u8>> {
        None
    }

    fn child_storage(&mut self, _child_info: &ChildInfo, _key: &[u8]) -> Option<Vec<u8>> {
        None
    }

    fn next_storage_key(&mut self, key: &[u8]) -> Option<Vec<u8>> {
        let mut cursor = key.to_vec();
        loop {
            let candidate = match (self.store.next_key(&cursor), self.next_changed_key(&cursor)) {
                (Some(a), Some(b)) => a.min(b),
                (a, b) => a.or(b)?,
            };
            // a key from the block's state counts unless a change removed it
            if self.overlay(&candidate).is_none_or(|value| value.is_some()) {
                return Some(candidate);
            }
            cursor = candidate;
        }
    }

    fn next_child_storage_key(&mut self, _child_info: &ChildInfo, _key: &[u8]) -> Option<Vec<u8>> {
        None
    }

    fn kill_child_storage(&mut self, _: &ChildInfo, _: Option<u32>, _: Option<&[u8]>) -> MultiRemovalResults {
        MultiRemovalResults { maybe_cursor: None, backend: 0, unique: 0, loops: 0 }
    }

    fn clear_prefix(&mut self, prefix: &[u8], limit: Option<u32>, _cursor: Option<&[u8]>) -> MultiRemovalResults {
        let keys = self.keys_with_prefix(prefix, limit);
        let removed = keys.len() as u32;
        let more = limit.is_some_and(|l| removed >= l);
        let last = keys.last().cloned();
        for key in keys {
            self.write(key, None);
        }
        MultiRemovalResults { maybe_cursor: if more { last } else { None }, backend: removed, unique: removed, loops: removed }
    }

    fn clear_child_prefix(&mut self, _: &ChildInfo, _: &[u8], _: Option<u32>, _: Option<&[u8]>) -> MultiRemovalResults {
        MultiRemovalResults { maybe_cursor: None, backend: 0, unique: 0, loops: 0 }
    }

    fn place_storage(&mut self, key: Vec<u8>, value: Option<Vec<u8>>) {
        self.write(key, value);
    }

    fn place_child_storage(&mut self, _: &ChildInfo, _: Vec<u8>, _: Option<Vec<u8>>) {}

    fn storage_root(&mut self, _state_version: StateVersion) -> Vec<u8> {
        // No trie is kept, so there is no real root; nothing this program runs needs one.
        vec![0u8; 32]
    }

    fn child_storage_root(&mut self, _: &ChildInfo, _: StateVersion) -> Vec<u8> {
        vec![0u8; 32]
    }

    fn storage_append(&mut self, key: Vec<u8>, value: Vec<u8>) {
        let items = self.read(&key);
        self.write(key, Some(append_item(items, value)));
    }

    fn storage_start_transaction(&mut self) {
        self.transactions.push(Changes::new());
    }

    fn storage_rollback_transaction(&mut self) -> Result<(), ()> {
        self.transactions.pop().map(|_| ()).ok_or(())
    }

    fn storage_commit_transaction(&mut self) -> Result<(), ()> {
        let top = self.transactions.pop().ok_or(())?;
        match self.transactions.last_mut() {
            Some(below) => below.extend(top),
            None => {
                for (key, value) in top {
                    self.commit_change(key, value);
                }
            }
        }
        Ok(())
    }

    fn wipe(&mut self) {}

    fn commit(&mut self) {}

    fn read_write_count(&self) -> (u32, u32, u32, u32) {
        (0, 0, 0, 0)
    }

    fn reset_read_write_count(&mut self) {}

    fn get_whitelist(&self) -> Vec<TrackedStorageKey> {
        Vec::new()
    }

    fn set_whitelist(&mut self, _: Vec<TrackedStorageKey>) {}

    fn get_read_and_written_keys(&self) -> Vec<(Vec<u8>, u32, u32, bool)> {
        Vec::new()
    }
}

impl ExtensionStore for Ext<'_> {
    fn extension_by_type_id(&mut self, type_id: TypeId) -> Option<&mut dyn Any> {
        self.extensions.get_mut(type_id)
    }

    fn register_extension_with_type_id(
        &mut self,
        type_id: TypeId,
        extension: Box<dyn Extension>,
    ) -> Result<(), sp_externalities::Error> {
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

    #[test]
    fn append_extends_a_scale_vec() {
        let items = vec![1u32, 2].encode();
        let appended = append_item(Some(items), 3u32.encode());
        assert_eq!(Vec::<u32>::decode(&mut &appended[..]).unwrap(), vec![1, 2, 3]);
        let first = append_item(None, 7u32.encode());
        assert_eq!(Vec::<u32>::decode(&mut &first[..]).unwrap(), vec![7]);
    }
}
