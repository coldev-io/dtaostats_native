//! In-memory externalities for running runtime code natively, with tracing
//! of the storage the code needs but that has not been loaded yet.
//!
//! The runtime reads and writes storage through `sp_io`, which forwards to
//! whatever `Externalities` is set for the current thread. `MemExt` keeps the
//! loaded chain state in a hash map (with an ordered key index for
//! iteration), nests storage transactions as overlay layers, and records two
//! kinds of gaps:
//!
//! * a read of a key that is neither loaded, nor known to be absent on chain,
//!   nor under a fully loaded prefix (`missing`);
//! * the start of an iteration over a prefix that is not fully loaded
//!   (`iterated`). frame-support iterators call `next_storage_key(prefix)`
//!   first, so the argument of a `next_storage_key` call that is not an
//!   existing key is the iterated prefix.
//!
//! With a `Source` the gaps are also filled in from the node on the spot.

use std::any::{Any, TypeId};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::hash::{BuildHasherDefault, Hasher};
use std::ops::Bound::{Excluded, Unbounded};

use codec::{Compact, Decode, Encode};
use sp_core::storage::{ChildInfo, StateVersion, TrackedStorageKey};
use sp_externalities::{Error, Extension, ExtensionStore, Extensions, Externalities, MultiRemovalResults};

pub type Key = Vec<u8>;
pub type Value = Vec<u8>;

/// Storage keys are mostly hash outputs already, so a cheap multiply-rotate
/// hash over 8-byte words (FxHash) spreads them well; SipHash costs several
/// times more per lookup and lookups dominate a run.
#[derive(Default, Clone, Copy)]
pub struct KeyHasher(u64);

impl Hasher for KeyHasher {
    fn write(&mut self, bytes: &[u8]) {
        const SEED: u64 = 0x51_7c_c1_b7_27_22_0a_95;
        let mut words = bytes.chunks_exact(8);
        for word in &mut words {
            let word = u64::from_le_bytes(word.try_into().expect("8-byte chunk"));
            self.0 = (self.0.rotate_left(5) ^ word).wrapping_mul(SEED);
        }
        for &byte in words.remainder() {
            self.0 = (self.0.rotate_left(5) ^ u64::from(byte)).wrapping_mul(SEED);
        }
    }

    fn finish(&self) -> u64 {
        self.0
    }
}

pub type KeyMap<V> = HashMap<Key, V, BuildHasherDefault<KeyHasher>>;
pub type KeySet = HashSet<Key, BuildHasherDefault<KeyHasher>>;

/// A set of key prefixes, answering "is this key under one of them?" with one
/// lookup per distinct prefix length (there are only a handful).
#[derive(Clone, Debug, Default)]
pub struct PrefixSet {
    prefixes: KeySet,
    lengths: BTreeSet<usize>,
}

impl PrefixSet {
    pub fn insert(&mut self, prefix: Key) {
        self.lengths.insert(prefix.len());
        self.prefixes.insert(prefix);
    }

    pub fn contains_key_of(&self, key: &[u8]) -> bool {
        self.lengths.iter().any(|&l| key.len() >= l && self.prefixes.contains(&key[..l]))
    }
}

/// What is known about the chain state behind the loaded keys.
#[derive(Clone, Debug, Default)]
pub struct Coverage {
    /// Keys fetched from the node that do not exist there.
    pub absent: KeySet,
    /// Prefixes whose keys were all fetched.
    pub prefixes: PrefixSet,
}

/// Gaps found while running: what to fetch before the next attempt.
#[derive(Clone, Debug, Default)]
pub struct Gaps {
    pub missing: BTreeSet<Key>,
    pub iterated: BTreeSet<Key>,
}

impl Gaps {
    pub fn is_empty(&self) -> bool {
        self.missing.is_empty() && self.iterated.is_empty()
    }
}

/// A storage map whose whole-map walks are answered with "no further key"
/// instead of being loaded (the runtime walks some large maps a page per
/// block to maintain indexes nothing here depends on).
#[derive(Clone, Debug)]
pub struct SkippedWalk {
    pub prefix: Key,
    /// Length of a complete key of the map: a walk resumed from a cursor
    /// starts there.
    pub full_key_len: usize,
}

impl SkippedWalk {
    /// A walk starts at the bare map prefix or at a complete key (a saved
    /// cursor); an iteration over part of the map (`iter_prefix`) starts at a
    /// partial key and is loaded like any other.
    fn applies_to(&self, key: &[u8]) -> bool {
        key.starts_with(&self.prefix) && (key.len() == self.prefix.len() || key.len() == self.full_key_len)
    }
}

/// A map keyed by a counter that only grows (drand pulses by round, the
/// counter last in the key): entries past `last` are not published yet at
/// the snapshot, so their absence is the truth, not a gap.
#[derive(Clone, Debug)]
pub struct Unpublished {
    pub prefix: Key,
    pub last: u64,
}

impl Unpublished {
    fn covers(&self, key: &[u8]) -> bool {
        key.len() >= self.prefix.len() + 8
            && key.starts_with(&self.prefix)
            && key[key.len() - 8..].try_into().map(u64::from_le_bytes).is_ok_and(|n| n > self.last)
    }
}

/// Where a `MemExt` gets state it lacks while running: the node, at the
/// snapshot's block.
pub trait Source: Send {
    /// Values of `keys`, `None` where the chain has no value.
    fn values(&mut self, keys: &[Key]) -> anyhow::Result<Vec<Option<Value>>>;
    /// All keys under `prefix`.
    fn keys_under(&mut self, prefix: &[u8]) -> anyhow::Result<Vec<Key>>;
}

pub struct MemExt {
    /// State outside any transaction, and its keys in order for iteration.
    values: KeyMap<Value>,
    order: BTreeSet<Key>,
    layers: Vec<BTreeMap<Key, Option<Value>>>,
    /// Keys with no value on chain, or deleted by the run.
    absent: KeySet,
    /// Prefixes whose keys are all here: loaded, fetched, or cleared by the run.
    complete: PrefixSet,
    skipped: Vec<SkippedWalk>,
    unpublished: Vec<Unpublished>,
    /// How many walks were answered by `skipped`.
    pub walks_skipped: u64,
    /// Gaps are recorded either way; with a source they are also filled in
    /// on the spot, so a run stays exact while the plan is still learning.
    source: Option<Box<dyn Source>>,
    /// Calls made to `source`; reads it could not answer (after the first
    /// failure the source is dropped and further misses count here too).
    pub fetches: u64,
    pub fetch_failures: u64,
    detached: bool,
    pub gaps: Gaps,
    extensions: Extensions,
}

impl MemExt {
    pub fn new(state: &BTreeMap<Key, Value>, coverage: &Coverage) -> Self {
        let mut values = KeyMap::with_capacity_and_hasher(state.len(), Default::default());
        values.extend(state.iter().map(|(k, v)| (k.clone(), v.clone())));
        Self {
            values,
            order: state.keys().cloned().collect(),
            layers: Vec::new(),
            absent: coverage.absent.clone(),
            complete: coverage.prefixes.clone(),
            skipped: Vec::new(),
            unpublished: Vec::new(),
            walks_skipped: 0,
            source: None,
            fetches: 0,
            fetch_failures: 0,
            detached: false,
            gaps: Gaps::default(),
            extensions: Extensions::default(),
        }
    }

    pub fn skipping(mut self, walks: Vec<SkippedWalk>) -> Self {
        self.skipped = walks;
        self
    }

    pub fn skip_walk(&mut self, walk: SkippedWalk) {
        self.skipped.push(walk);
    }

    pub fn set_unpublished(&mut self, rules: Vec<Unpublished>) {
        self.unpublished = rules;
    }

    /// Fill gaps in from `source` from now on.
    pub fn set_source(&mut self, source: Box<dyn Source>) {
        self.source = Some(source);
    }

    /// Run `f` with this state as the thread's externalities.
    pub fn execute_with<R>(&mut self, f: impl FnOnce() -> R) -> R {
        sp_externalities::set_and_run_with_externalities(self, f)
    }

    /// Effective value: innermost transaction layer first, then the base.
    /// `None` = absent here; `Some(None)` = deleted in a layer.
    fn lookup(&self, key: &[u8]) -> Option<Option<&Value>> {
        for layer in self.layers.iter().rev() {
            if let Some(v) = layer.get(key) {
                return Some(v.as_ref());
            }
        }
        self.values.get(key).map(Some)
    }

    fn get(&mut self, key: &[u8]) -> Option<Value> {
        if let Some(v) = self.lookup(key) {
            return v.cloned();
        }
        if self.absent.contains(key) {
            return None;
        }
        if self.known(key) {
            // Remember it: ValueQuery reads of absent keys repeat every block.
            self.absent.insert(key.to_vec());
            return None;
        }
        self.gaps.missing.insert(key.to_vec());
        if self.source.is_some() {
            return self.fetch_value(key);
        }
        if self.detached {
            self.fetch_failures += 1;
        }
        // Recorded once; later reads of it answer from `absent`.
        self.absent.insert(key.to_vec());
        None
    }

    /// Whether the absence of `key` from the state is the chain's truth.
    fn known(&self, key: &[u8]) -> bool {
        self.absent.contains(key)
            || self.complete.contains_key_of(key)
            || self.unpublished.iter().any(|u| u.covers(key))
    }

    /// The node could not answer, most likely because it no longer keeps the
    /// snapshot's block: stop asking. Later misses are answered as absent and
    /// counted, so the run goes on at full speed and says how much it lacked.
    fn fetch_failed(&mut self, err: &anyhow::Error) {
        log::warn!("fetching missing state failed, carrying on without the node: {err:#}");
        self.fetch_failures += 1;
        self.source = None;
        self.detached = true;
    }

    fn insert_base(&mut self, key: Key, value: Value) {
        self.absent.remove(&key);
        if !self.values.contains_key(&key) {
            self.order.insert(key.clone());
        }
        self.values.insert(key, value);
    }

    fn fetch_value(&mut self, key: &[u8]) -> Option<Value> {
        let source = self.source.as_mut()?;
        self.fetches += 1;
        match source.values(&[key.to_vec()]) {
            Ok(mut values) => match values.pop().flatten() {
                Some(v) => {
                    self.insert_base(key.to_vec(), v.clone());
                    Some(v)
                }
                None => {
                    self.absent.insert(key.to_vec());
                    None
                }
            },
            Err(err) => {
                self.fetch_failed(&err);
                self.absent.insert(key.to_vec());
                None
            }
        }
    }

    /// Load every key under `prefix` that the run has not written or deleted.
    fn fetch_prefix(&mut self, prefix: &[u8]) {
        let Some(mut source) = self.source.take() else { return };
        match self.load_prefix(source.as_mut(), prefix) {
            Ok(()) => self.source = Some(source),
            Err(err) => self.fetch_failed(&err),
        }
        self.complete.insert(prefix.to_vec());
    }

    fn load_prefix(&mut self, source: &mut dyn Source, prefix: &[u8]) -> anyhow::Result<()> {
        self.fetches += 1;
        let new: Vec<Key> =
            source.keys_under(prefix)?.into_iter().filter(|k| self.lookup(k).is_none() && !self.known(k)).collect();
        if new.is_empty() {
            return Ok(());
        }
        self.fetches += 1;
        let values = source.values(&new)?;
        for (k, v) in new.into_iter().zip(values) {
            if let Some(v) = v {
                self.insert_base(k, v);
            }
        }
        Ok(())
    }

    fn put(&mut self, key: Key, value: Option<Value>) {
        match self.layers.last_mut() {
            Some(layer) => {
                layer.insert(key, value);
            }
            None => match value {
                Some(v) => self.insert_base(key, v),
                None => {
                    if self.values.remove(&key).is_some() {
                        self.order.remove(&key);
                    }
                    self.absent.insert(key);
                }
            },
        }
    }

    /// Smallest key strictly greater than `key` that has a value.
    fn next_key(&self, key: &[u8]) -> Option<Key> {
        let mut cursor = key.to_vec();
        loop {
            let mut candidate: Option<&Key> =
                self.order.range::<[u8], _>((Excluded(cursor.as_slice()), Unbounded)).next();
            for layer in &self.layers {
                if let Some((k, _)) = layer.range::<[u8], _>((Excluded(cursor.as_slice()), Unbounded)).next() {
                    if candidate.is_none_or(|c| k < c) {
                        candidate = Some(k);
                    }
                }
            }
            let next = candidate?.clone();
            if matches!(self.lookup(&next), Some(Some(_))) {
                return Some(next);
            }
            cursor = next;
        }
    }

    fn keys_with_prefix(&self, prefix: &[u8]) -> Vec<Key> {
        let mut keys = Vec::new();
        let mut cursor = prefix.to_vec();
        if matches!(self.lookup(prefix), Some(Some(_))) {
            keys.push(prefix.to_vec());
        }
        while let Some(next) = self.next_key(&cursor) {
            if !next.starts_with(prefix) {
                break;
            }
            keys.push(next.clone());
            cursor = next;
        }
        keys
    }

    fn commit_layer(&mut self) -> Result<(), ()> {
        let top = self.layers.pop().ok_or(())?;
        for (k, v) in top {
            self.put(k, v);
        }
        Ok(())
    }
}

/// `sp_io::storage::append`: the stored value is a SCALE `Vec<T>` and `item`
/// one encoded `T`.
fn append_item(current: Option<Value>, item: Value) -> Value {
    if let Some(mut existing) = current {
        let mut input = existing.as_slice();
        if let Ok(Compact(len)) = Compact::<u32>::decode(&mut input) {
            let header = existing.len() - input.len();
            let mut out = Compact(len.saturating_add(1)).encode();
            out.extend_from_slice(&existing[header..]);
            out.extend_from_slice(&item);
            return out;
        }
        existing.clear();
    }
    let mut out = Compact(1u32).encode();
    out.extend_from_slice(&item);
    out
}

impl Externalities for MemExt {
    fn set_offchain_storage(&mut self, _key: &[u8], _value: Option<&[u8]>) {}

    fn storage(&mut self, key: &[u8]) -> Option<Vec<u8>> {
        self.get(key)
    }

    fn storage_hash(&mut self, key: &[u8]) -> Option<Vec<u8>> {
        self.get(key).map(|v| sp_core::hashing::blake2_256(&v).to_vec())
    }

    fn child_storage_hash(&mut self, _child: &ChildInfo, _key: &[u8]) -> Option<Vec<u8>> {
        None
    }

    fn child_storage(&mut self, _child: &ChildInfo, _key: &[u8]) -> Option<Vec<u8>> {
        None
    }

    fn next_storage_key(&mut self, key: &[u8]) -> Option<Vec<u8>> {
        if !self.complete.contains_key_of(key) && self.skipped.iter().any(|w| w.applies_to(key)) {
            self.walks_skipped += 1;
            return None;
        }
        let is_existing = matches!(self.lookup(key), Some(Some(_)));
        if !is_existing && !self.known(key) {
            self.gaps.iterated.insert(key.to_vec());
            self.fetch_prefix(key);
        }
        self.next_key(key)
    }

    fn next_child_storage_key(&mut self, _child: &ChildInfo, _key: &[u8]) -> Option<Vec<u8>> {
        None
    }

    fn kill_child_storage(
        &mut self,
        _child: &ChildInfo,
        _limit: Option<u32>,
        _cursor: Option<&[u8]>,
    ) -> MultiRemovalResults {
        MultiRemovalResults { maybe_cursor: None, backend: 0, unique: 0, loops: 0 }
    }

    fn clear_prefix(&mut self, prefix: &[u8], maybe_limit: Option<u32>, _cursor: Option<&[u8]>) -> MultiRemovalResults {
        if !self.known(prefix) {
            self.fetch_prefix(prefix);
        }
        let keys = self.keys_with_prefix(prefix);
        let limit = maybe_limit.map_or(usize::MAX, |l| l as usize);
        let removed = keys.len().min(limit);
        for k in keys.iter().take(removed) {
            self.put(k.clone(), None);
        }
        if removed == keys.len() {
            // Whatever the chain holds under this prefix is gone too.
            self.complete.insert(prefix.to_vec());
        }
        let cursor = (removed < keys.len()).then(|| keys[removed].clone());
        let n = removed as u32;
        MultiRemovalResults { maybe_cursor: cursor, backend: n, unique: n, loops: n }
    }

    fn clear_child_prefix(
        &mut self,
        _child: &ChildInfo,
        _prefix: &[u8],
        _limit: Option<u32>,
        _cursor: Option<&[u8]>,
    ) -> MultiRemovalResults {
        MultiRemovalResults { maybe_cursor: None, backend: 0, unique: 0, loops: 0 }
    }

    fn place_storage(&mut self, key: Vec<u8>, value: Option<Vec<u8>>) {
        self.put(key, value);
    }

    fn place_child_storage(&mut self, _child: &ChildInfo, _key: Vec<u8>, _value: Option<Vec<u8>>) {}

    fn storage_root(&mut self, _version: StateVersion) -> Vec<u8> {
        vec![0u8; 32]
    }

    fn child_storage_root(&mut self, _child: &ChildInfo, _version: StateVersion) -> Vec<u8> {
        vec![0u8; 32]
    }

    fn storage_append(&mut self, key: Vec<u8>, value: Vec<u8>) {
        let current = self.get(&key);
        let next = append_item(current, value);
        self.put(key, Some(next));
    }

    fn storage_start_transaction(&mut self) {
        self.layers.push(BTreeMap::new());
    }

    fn storage_rollback_transaction(&mut self) -> Result<(), ()> {
        self.layers.pop().map(|_| ()).ok_or(())
    }

    fn storage_commit_transaction(&mut self) -> Result<(), ()> {
        self.commit_layer()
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

    fn set_whitelist(&mut self, _new: Vec<TrackedStorageKey>) {}

    fn get_read_and_written_keys(&self) -> Vec<(Vec<u8>, u32, u32, bool)> {
        Vec::new()
    }
}

impl ExtensionStore for MemExt {
    fn extension_by_type_id(&mut self, type_id: TypeId) -> Option<&mut dyn Any> {
        self.extensions.get_mut(type_id)
    }

    fn register_extension_with_type_id(&mut self, type_id: TypeId, extension: Box<dyn Extension>) -> Result<(), Error> {
        self.extensions.register_with_type_id(type_id, extension)
    }

    fn deregister_extension_by_type_id(&mut self, type_id: TypeId) -> Result<(), Error> {
        if self.extensions.deregister(type_id) { Ok(()) } else { Err(Error::ExtensionIsNotRegistered(type_id)) }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ext(pairs: &[(&[u8], &[u8])]) -> MemExt {
        let base = pairs.iter().map(|(k, v)| (k.to_vec(), v.to_vec())).collect();
        MemExt::new(&base, &Coverage::default())
    }

    #[test]
    fn deleted_keys_are_not_gaps() {
        let mut e = ext(&[(b"a", b"1")]);
        e.place_storage(b"a".to_vec(), None);
        assert_eq!(e.storage(b"a"), None);
        assert!(e.gaps.is_empty());
    }

    struct Chain(BTreeMap<Key, Value>);

    impl Source for Chain {
        fn values(&mut self, keys: &[Key]) -> anyhow::Result<Vec<Option<Value>>> {
            Ok(keys.iter().map(|k| self.0.get(k).cloned()).collect())
        }
        fn keys_under(&mut self, prefix: &[u8]) -> anyhow::Result<Vec<Key>> {
            Ok(self.0.keys().filter(|k| k.starts_with(prefix)).cloned().collect())
        }
    }

    #[test]
    fn gaps_are_fetched_from_the_source() {
        let chain = Chain(
            [(b"a".to_vec(), b"1".to_vec()), (b"p1".to_vec(), b"x".to_vec()), (b"p2".to_vec(), b"y".to_vec())].into(),
        );
        let mut e = ext(&[]);
        e.set_source(Box::new(chain));
        assert_eq!(e.storage(b"a"), Some(b"1".to_vec()));
        assert_eq!(e.storage(b"zz"), None);
        e.place_storage(b"p2".to_vec(), Some(b"new".to_vec()));
        assert_eq!(e.next_storage_key(b"p"), Some(b"p1".to_vec()));
        assert_eq!(e.storage(b"p2"), Some(b"new".to_vec()), "a fetch never overwrites a write");
        assert_eq!(e.next_storage_key(b"p1"), Some(b"p2".to_vec()));
        assert_eq!(e.gaps.missing.len(), 2, "gaps are still recorded for the plan");
        let fetches = e.fetches;
        assert_eq!(e.storage(b"zz"), None);
        assert_eq!(e.fetches, fetches, "known absent keys are not fetched again");
    }

    #[test]
    fn unpublished_entries_are_absent_not_missing() {
        let mut e = ext(&[]);
        e.set_unpublished(vec![Unpublished { prefix: b"pulse".to_vec(), last: 100 }]);
        let round = |n: u64| [b"pulse".as_slice(), &n.to_le_bytes()].concat();
        assert_eq!(e.storage(&round(101)), None);
        assert!(e.gaps.is_empty(), "a future round is not a gap");
        assert_eq!(e.storage(&round(100)), None);
        assert!(e.gaps.missing.contains(&round(100)), "a published round is real data");
    }

    struct Gone;

    impl Source for Gone {
        fn values(&mut self, _keys: &[Key]) -> anyhow::Result<Vec<Option<Value>>> {
            anyhow::bail!("State already discarded")
        }
        fn keys_under(&mut self, _prefix: &[u8]) -> anyhow::Result<Vec<Key>> {
            anyhow::bail!("State already discarded")
        }
    }

    #[test]
    fn a_node_that_lost_the_block_is_asked_once() {
        let mut e = ext(&[]);
        e.set_source(Box::new(Gone));
        for key in [b"a", b"b", b"c"] {
            assert_eq!(e.storage(key), None);
        }
        assert_eq!(e.storage(b"a"), None);
        assert_eq!(e.fetches, 1, "the source is dropped after the first failure");
        assert_eq!(e.fetch_failures, 3, "each distinct missing key is counted once");
    }

    #[test]
    fn whole_map_walks_can_be_skipped() {
        let walk = SkippedWalk { prefix: b"m".to_vec(), full_key_len: 4 };
        let mut e = ext(&[(b"m123", b"x"), (b"m124", b"x")]).skipping(vec![walk]);
        assert_eq!(e.next_storage_key(b"m"), None, "walk from the map prefix");
        assert_eq!(e.next_storage_key(b"m123"), None, "walk resumed from a cursor");
        assert_eq!(e.walks_skipped, 2);
        assert_eq!(e.next_storage_key(b"m12"), Some(b"m123".to_vec()), "partial prefix still iterates");
        assert!(e.gaps.iterated.contains(b"m12".as_slice()));
    }

    #[test]
    fn transactions_nest_and_roll_back() {
        let mut e = ext(&[(b"a", b"1")]);
        e.storage_start_transaction();
        e.place_storage(b"a".to_vec(), Some(b"2".to_vec()));
        e.storage_start_transaction();
        e.place_storage(b"a".to_vec(), None);
        assert_eq!(e.storage(b"a"), None);
        e.storage_rollback_transaction().unwrap();
        assert_eq!(e.storage(b"a"), Some(b"2".to_vec()));
        e.storage_commit_transaction().unwrap();
        assert_eq!(e.storage(b"a"), Some(b"2".to_vec()));
        assert!(e.storage_commit_transaction().is_err(), "no transaction left open");
    }

    #[test]
    fn next_key_skips_deleted_and_merges_layers() {
        let mut e = ext(&[(b"a1", b"x"), (b"a2", b"x"), (b"a4", b"x")]);
        e.storage_start_transaction();
        e.place_storage(b"a2".to_vec(), None);
        e.place_storage(b"a3".to_vec(), Some(b"y".to_vec()));
        assert_eq!(e.next_storage_key(b"a1"), Some(b"a3".to_vec()));
        assert_eq!(e.next_storage_key(b"a3"), Some(b"a4".to_vec()));
        assert_eq!(e.next_storage_key(b"a4"), None);
    }

    #[test]
    fn misses_and_iterations_are_recorded() {
        let mut e = ext(&[(b"p1", b"x")]);
        assert_eq!(e.storage(b"q"), None);
        let _ = e.next_storage_key(b"p");
        assert!(e.gaps.missing.contains(b"q".as_slice()));
        assert!(e.gaps.iterated.contains(b"p".as_slice()));
        // Continuing from an existing key is not a new iteration.
        e.gaps = Gaps::default();
        let _ = e.next_storage_key(b"p1");
        assert!(e.gaps.is_empty());
    }

    #[test]
    fn coverage_suppresses_known_gaps() {
        let mut cov = Coverage::default();
        cov.absent.insert(b"q".to_vec());
        cov.prefixes.insert(b"p".to_vec());
        cov.prefixes.insert(b"p1zz".to_vec()); // nested, longer prefixes do not hide shorter ones
        let mut e = MemExt::new(&BTreeMap::new(), &cov);
        assert_eq!(e.storage(b"q"), None);
        assert_eq!(e.storage(b"p9"), None);
        let _ = e.next_storage_key(b"p");
        assert!(e.gaps.is_empty());
    }

    #[test]
    fn append_extends_a_scale_vec() {
        let mut e = ext(&[]);
        e.storage_append(b"v".to_vec(), 7u8.encode());
        e.storage_append(b"v".to_vec(), 9u8.encode());
        let v = e.storage(b"v").unwrap();
        assert_eq!(Vec::<u8>::decode(&mut v.as_slice()).unwrap(), vec![7, 9]);
    }

    #[test]
    fn clear_prefix_respects_limit() {
        let mut e = ext(&[(b"k1", b"x"), (b"k2", b"x"), (b"k3", b"x"), (b"m", b"x")]);
        let r = e.clear_prefix(b"k", Some(2), None);
        assert_eq!((r.backend, r.maybe_cursor.is_some()), (2, true));
        let r = e.clear_prefix(b"k", None, None);
        assert_eq!((r.backend, r.maybe_cursor), (1, None));
        assert_eq!(e.storage(b"m"), Some(b"x".to_vec()));
        // Reads under a fully cleared prefix are not gaps.
        e.gaps = Gaps::default();
        assert_eq!(e.storage(b"k9"), None);
        assert!(e.gaps.is_empty());
    }
}
