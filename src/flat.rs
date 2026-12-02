//! A flat key-value state backend for long simulations.
//!
//! `TestExternalities` keeps the state in a Merkle trie: every read walks trie nodes and
//! every block computes a new storage root. A forecast needs neither proofs nor roots,
//! only the values, so this backend keeps them in a `BTreeMap`. The runtime runs through
//! the same `sp_state_machine::Ext` (overlay, transactions, iteration) as in
//! `TestExternalities`; only the storage underneath differs. Storage roots are reported
//! as zero.
//!
//! The base state is shared (`Arc`) between scenarios; each `FlatExt` keeps its own
//! committed changes in `delta`, so a copy of the state is free.

use std::{
    collections::BTreeMap,
    ops::Bound::{Excluded, Included, Unbounded},
    sync::Arc,
};

use sp_core::storage::ChildInfo;
use sp_runtime::traits::BlakeTwo256;
use sp_state_machine::{
    Backend, BackendTransaction, IterArgs, OverlayedChanges, StorageIterator, StorageKey,
    StorageValue, UsageInfo,
};

type H = BlakeTwo256;
type Hash = sp_core::H256;
pub type Base = Arc<BTreeMap<StorageKey, StorageValue>>;

#[derive(Debug, Clone, Default)]
pub struct FlatBackend {
    base: Base,
    /// Committed changes on top of `base` (`None` = deleted).
    delta: BTreeMap<StorageKey, Option<StorageValue>>,
}

impl FlatBackend {
    fn get(&self, key: &[u8]) -> Option<&StorageValue> {
        match self.delta.get(key) {
            Some(v) => v.as_ref(),
            None => self.base.get(key),
        }
    }

    /// First key after `key` (or at it, if `inclusive`) that holds a value.
    fn next_key(&self, key: &[u8], inclusive: bool) -> Option<StorageKey> {
        let lower = |k: &[u8]| if inclusive { Included(k.to_vec()) } else { Excluded(k.to_vec()) };
        let mut from = lower(key);
        loop {
            let b = self.base.range((from.clone(), Unbounded)).next().map(|(k, _)| k);
            let d = self.delta.range((from.clone(), Unbounded)).next();
            match (b, d) {
                (None, None) => return None,
                (Some(b), None) => return Some(b.clone()),
                (b, Some((dk, dv))) => {
                    if b.is_some_and(|b| b < dk) {
                        return b.cloned();
                    }
                    if dv.is_some() {
                        return Some(dk.clone());
                    }
                    // Deleted in the delta: continue after it.
                    from = Excluded(dk.clone());
                }
            }
        }
    }
}

/// Iterator over a prefix, as required by [`Backend::raw_iter`].
pub struct FlatIter {
    prefix: Vec<u8>,
    cursor: Option<(StorageKey, bool)>,
    done: bool,
}

impl StorageIterator<H> for FlatIter {
    type Backend = FlatBackend;
    type Error = String;

    fn next_key(&mut self, backend: &FlatBackend) -> Option<Result<StorageKey, String>> {
        if self.done {
            return None;
        }
        let (from, inclusive) = self.cursor.take().unwrap_or((self.prefix.clone(), true));
        match backend.next_key(&from, inclusive).filter(|k| k.starts_with(&self.prefix)) {
            Some(k) => {
                self.cursor = Some((k.clone(), false));
                Some(Ok(k))
            }
            None => {
                self.done = true;
                None
            }
        }
    }

    fn next_pair(
        &mut self,
        backend: &FlatBackend,
    ) -> Option<Result<(StorageKey, StorageValue), String>> {
        let key = match self.next_key(backend)? {
            Ok(k) => k,
            Err(e) => return Some(Err(e)),
        };
        let value = backend.get(&key).cloned().unwrap_or_default();
        Some(Ok((key, value)))
    }

    fn was_complete(&self) -> bool {
        self.done
    }
}

impl Backend<H> for FlatBackend {
    type Error = String;
    type TrieBackendStorage = BackendTransaction<H>;
    type RawIter = FlatIter;

    fn storage(&self, key: &[u8]) -> Result<Option<StorageValue>, String> {
        Ok(self.get(key).cloned())
    }
    fn storage_hash(&self, key: &[u8]) -> Result<Option<Hash>, String> {
        Ok(self.get(key).map(|v| sp_core::blake2_256(v).into()))
    }
    fn closest_merkle_value(
        &self,
        _: &[u8],
    ) -> Result<Option<sp_trie::MerkleValue<Hash>>, String> {
        Ok(None)
    }
    fn child_closest_merkle_value(
        &self,
        _: &ChildInfo,
        _: &[u8],
    ) -> Result<Option<sp_trie::MerkleValue<Hash>>, String> {
        Ok(None)
    }
    // Subtensor keeps no state in child tries.
    fn child_storage(&self, _: &ChildInfo, _: &[u8]) -> Result<Option<StorageValue>, String> {
        Ok(None)
    }
    fn child_storage_hash(&self, _: &ChildInfo, _: &[u8]) -> Result<Option<Hash>, String> {
        Ok(None)
    }
    fn next_storage_key(&self, key: &[u8]) -> Result<Option<StorageKey>, String> {
        Ok(self.next_key(key, false))
    }
    fn next_child_storage_key(&self, _: &ChildInfo, _: &[u8]) -> Result<Option<StorageKey>, String> {
        Ok(None)
    }
    fn storage_root<'a>(
        &self,
        _: impl Iterator<Item = (&'a [u8], Option<&'a [u8]>)>,
        _: sp_core::storage::StateVersion,
    ) -> (Hash, BackendTransaction<H>) {
        (Hash::zero(), Default::default())
    }
    fn child_storage_root<'a>(
        &self,
        _: &ChildInfo,
        _: impl Iterator<Item = (&'a [u8], Option<&'a [u8]>)>,
        _: sp_core::storage::StateVersion,
    ) -> (Hash, bool, BackendTransaction<H>) {
        (Hash::zero(), true, Default::default())
    }
    fn raw_iter(&self, args: IterArgs) -> Result<FlatIter, String> {
        if args.child_info.is_some() {
            return Err("child tries are not supported".into());
        }
        let prefix = args.prefix.unwrap_or_default().to_vec();
        let cursor = args.start_at.map(|s| (s.to_vec(), !args.start_at_exclusive));
        Ok(FlatIter { prefix, cursor, done: false })
    }
    fn register_overlay_stats(&self, _: &sp_state_machine::StateMachineStats) {}
    fn usage_info(&self) -> UsageInfo {
        UsageInfo::empty()
    }
}

/// A state the simulation can run blocks on: the trie-backed state loaded from the chain,
/// or a [`FlatExt`].
pub trait State {
    fn execute_with<R>(&mut self, f: impl FnOnce() -> R) -> R;
    /// Fold the pending changes into the backend (between chunks of blocks).
    fn commit(&mut self);
}

impl State for sp_state_machine::TestExternalities<H> {
    fn execute_with<R>(&mut self, f: impl FnOnce() -> R) -> R {
        sp_state_machine::TestExternalities::execute_with(self, f)
    }
    fn commit(&mut self) {
        self.commit_all().expect("in-memory commit cannot fail");
    }
}

impl State for crate::chain::Ext {
    fn execute_with<R>(&mut self, f: impl FnOnce() -> R) -> R {
        State::execute_with(&mut self.inner_ext, f)
    }
    fn commit(&mut self) {
        State::commit(&mut self.inner_ext)
    }
}

/// Externalities over a [`FlatBackend`]: what `TestExternalities` is to the trie backend.
pub struct FlatExt {
    backend: FlatBackend,
    overlay: OverlayedChanges<H>,
}

impl FlatExt {
    pub fn new(base: Base) -> Self {
        Self { backend: FlatBackend { base, delta: BTreeMap::new() }, overlay: Default::default() }
    }

}

impl State for FlatExt {
    fn execute_with<R>(&mut self, f: impl FnOnce() -> R) -> R {
        let mut ext = sp_state_machine::Ext::new(&mut self.overlay, &self.backend, None);
        sp_externalities::set_and_run_with_externalities(&mut ext, f)
    }

    fn commit(&mut self) {
        for (key, change) in self.overlay.changes_mut() {
            self.backend.delta.insert(key.clone(), change.value().cloned());
        }
        self.overlay = Default::default();
    }
}

/// Every key/value of a loaded trie state, as the shared base of [`FlatExt`]s.
pub fn base_from(ext: &mut sp_state_machine::TestExternalities<H>) -> Result<Base, String> {
    ext.commit_all()?;
    let mut map = BTreeMap::new();
    for pair in ext.backend.pairs(Default::default()).map_err(|e| e.to_string())? {
        let (k, v) = pair.map_err(|e| e.to_string())?;
        map.insert(k, v);
    }
    Ok(Arc::new(map))
}
