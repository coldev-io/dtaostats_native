//! Chain state at one pinned block, served to the runtime on demand.
//!
//! Every storage access of the runtime goes through substrate's `Externalities`
//! interface. `RemoteState` answers it: it starts empty and asks the node for whatever
//! the runtime code reads, at the pinned block hash, then keeps all later changes in
//! memory. The set of keys a run touched is recorded as a [`Plan`]; the next run
//! loads that plan in a few batched calls instead of discovering it key by key.
//!
//! This is what keeps the simulator independent of pallet internals: there is no
//! hand-written list of storage items to load, so a runtime upgrade that reads new
//! storage needs no change here.

use std::any::{Any, TypeId};
use std::collections::hash_map::Entry as MapEntry;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::hash::{BuildHasherDefault, Hasher};
use std::ops::Bound::{Excluded, Included, Unbounded};
use std::panic::{AssertUnwindSafe, catch_unwind};

use codec::{Compact, CompactLen, Decode, Encode};
use serde::{Deserialize, Serialize};
use sp_core::storage::{ChildInfo, StateVersion, TrackedStorageKey};
use sp_externalities::{Extension, ExtensionStore, Extensions, Externalities, MultiRemovalResults};

use crate::rpc::{self, KEYS_PER_PAGE, Node, RpcError};

/// Length of a storage item's prefix: twox128(pallet) ++ twox128(item).
pub const ITEM_PREFIX_LEN: usize = 32;

/// Keys a run read from the node, and prefixes it iterated. Loading a plan up front
/// replaces thousands of single-key round trips with a few batched ones.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Plan {
    /// Prefixes the runtime iterated; their key sets are listed afresh for every block.
    pub scans: Vec<String>,
    /// Individual keys the runtime read (present on chain or not).
    pub keys: Vec<String>,
}

impl Plan {
    pub fn is_empty(&self) -> bool {
        self.scans.is_empty() && self.keys.is_empty()
    }

    /// Everything any of `plans` asks for.
    pub fn union<'a>(plans: impl IntoIterator<Item = &'a Plan>) -> Plan {
        let (mut scans, mut keys) = (BTreeSet::new(), BTreeSet::new());
        for plan in plans {
            scans.extend(plan.scans.iter().cloned());
            keys.extend(plan.keys.iter().cloned());
        }
        Plan { scans: scans.into_iter().collect(), keys: keys.into_iter().collect() }
    }
}

/// What the node was asked for during one run.
#[derive(Clone, Copy, Debug, Default)]
pub struct StateStats {
    /// Keys loaded up front from the plan.
    pub preloaded: usize,
    /// Keys fetched one at a time because no plan covered them.
    pub faults: usize,
    /// Storage items mirrored whole because the plan lacked one of their keys.
    pub mirrored_items: usize,
}

#[derive(Clone, Debug)]
struct Entry {
    /// `None`: the key is known not to exist.
    value: Option<Vec<u8>>,
    /// Already noted in the plan being recorded.
    recorded: bool,
}

/// Key ranges whose remote keys are all mirrored locally, as disjoint `[start, end)`.
#[derive(Default)]
struct Coverage(BTreeMap<Vec<u8>, Vec<u8>>);

impl Coverage {
    /// End of the covered range containing `key`, if any.
    fn covered_until(&self, key: &[u8]) -> Option<&[u8]> {
        let (_, end) = self.0.range::<[u8], _>((Unbounded, Included(key))).next_back()?;
        (key < end.as_slice()).then_some(end.as_slice())
    }

    fn add(&mut self, mut start: Vec<u8>, mut end: Vec<u8>) {
        if start >= end {
            return;
        }
        if let Some((s, e)) = self.0.range::<[u8], _>((Unbounded, Included(start.as_slice()))).next_back()
            && e >= &start
        {
            start = s.clone();
        }
        let absorbed: Vec<Vec<u8>> = self
            .0
            .range::<[u8], _>((Included(start.as_slice()), Included(end.as_slice())))
            .map(|(s, _)| s.clone())
            .collect();
        for s in absorbed {
            if let Some(e) = self.0.remove(&s)
                && e > end
            {
                end = e;
            }
        }
        self.0.insert(start, end);
    }
}

/// Smallest byte string greater than every string that starts with `prefix`.
fn prefix_end(prefix: &[u8]) -> Vec<u8> {
    let mut end = prefix.to_vec();
    while let Some(last) = end.pop() {
        if last < 0xff {
            end.push(last + 1);
            return end;
        }
    }
    // `prefix` was empty or all 0xff: nothing sorts after it that we will ever see.
    vec![0xff; 256]
}

/// Smallest byte string greater than `key`.
fn key_successor(key: &[u8]) -> Vec<u8> {
    let mut next = key.to_vec();
    next.push(0);
    next
}

fn item_prefix(key: &[u8]) -> &[u8] {
    &key[..key.len().min(ITEM_PREFIX_LEN)]
}

/// Storage keys are already hash-like, so a multiply-fold is enough and much cheaper
/// than SipHash on the hottest path of the simulation.
#[derive(Clone, Copy, Default)]
pub struct KeyHasher(u64);

impl Hasher for KeyHasher {
    fn write(&mut self, bytes: &[u8]) {
        for chunk in bytes.chunks(8) {
            let mut word = [0u8; 8];
            word[..chunk.len()].copy_from_slice(chunk);
            self.0 = (self.0.rotate_left(5) ^ u64::from_le_bytes(word)).wrapping_mul(0x517c_c1b7_2722_0a95);
        }
    }

    fn write_usize(&mut self, n: usize) {
        self.0 = (self.0.rotate_left(5) ^ n as u64).wrapping_mul(0x517c_c1b7_2722_0a95);
    }

    fn finish(&self) -> u64 {
        // Final avalanche so the table's bucket bits depend on every input bit.
        let h = (self.0 ^ (self.0 >> 31)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        h ^ (h >> 29)
    }
}

type KeyMap<V> = HashMap<Vec<u8>, V, BuildHasherDefault<KeyHasher>>;

pub struct RemoteState {
    at: String,
    entries: KeyMap<Entry>,
    /// Every key ever inserted into `entries`, ordered, for `next_storage_key`.
    order: BTreeSet<Vec<u8>>,
    coverage: Coverage,
    /// Item prefixes presented to the runtime as empty (see `sim::stubbed_items`).
    stubs: Vec<Vec<u8>>,
    /// Keys whose writes are dropped (see `sim::discarded_items`).
    discards: Vec<Vec<u8>>,
    /// Undo log for nested storage transactions: `(key, previous entry)`.
    journal: Vec<(Vec<u8>, Option<Entry>)>,
    transaction_marks: Vec<usize>,
    /// Items already mirrored or found too large to mirror.
    mirror_tried: HashSet<Vec<u8>>,
    /// Keys listed per item, to refuse walking huge maps.
    scanned_per_item: HashMap<Vec<u8>, usize>,
    max_scan_keys: usize,
    recorded_keys: Vec<Vec<u8>>,
    recorded_scans: BTreeSet<Vec<u8>>,
    stats: StateStats,
    extensions: Extensions,
    /// Set when the node failed mid-run; the run is then abandoned.
    failure: Option<RpcError>,
}

impl RemoteState {
    /// State of the block with hash `at`. `stubs` are item prefixes treated as empty,
    /// `discards` are key prefixes whose writes are dropped.
    pub fn new(at: String, stubs: Vec<Vec<u8>>, discards: Vec<Vec<u8>>, max_scan_keys: usize) -> Self {
        // A stubbed item counts as mirrored: nothing in it is ever asked of the node.
        let mut coverage = Coverage::default();
        for stub in &stubs {
            coverage.add(stub.clone(), prefix_end(stub));
        }
        let mut state = Self {
            at,
            entries: KeyMap::default(),
            order: BTreeSet::new(),
            coverage,
            stubs,
            discards,
            journal: Vec::new(),
            transaction_marks: Vec::new(),
            mirror_tried: HashSet::new(),
            scanned_per_item: HashMap::new(),
            max_scan_keys,
            recorded_keys: Vec::new(),
            recorded_scans: BTreeSet::new(),
            stats: StateStats::default(),
            extensions: Extensions::default(),
            failure: None,
        };
        // frame-support keeps its transaction depth under this key; it never exists on chain.
        state.insert_clean(b":transaction_level:".to_vec(), None);
        state
    }

    pub fn stats(&self) -> StateStats {
        self.stats
    }

    /// Runs `f` with this state as the runtime's storage, fetching what is missing
    /// through `rpc`. An error means the run must be abandoned: either the node failed
    /// in the middle of it or the runtime panicked, and the state is left half-written.
    pub fn execute<R>(&mut self, rpc: &mut dyn Node, f: impl FnOnce() -> R) -> Result<R, String> {
        let mut session = Session { state: self, rpc };
        let outcome =
            catch_unwind(AssertUnwindSafe(|| sp_externalities::set_and_run_with_externalities(&mut session, f)));
        outcome.map_err(|panic| match self.failure.take() {
            Some(error) => format!("state at {} is unavailable: {error}", self.at),
            None => {
                let reason = panic
                    .downcast_ref::<String>()
                    .cloned()
                    .or_else(|| panic.downcast_ref::<&str>().map(|text| text.to_string()))
                    .unwrap_or_else(|| "no message".into());
                format!("the runtime panicked: {reason}")
            }
        })
    }

    /// Loads everything a previous run needed, in batches.
    pub fn preload(&mut self, rpc: &mut dyn Node, plan: &Plan) -> rpc::Result<()> {
        for prefix in plan.scans.iter().filter_map(|p| rpc::from_hex(p)) {
            if self.is_stubbed(&prefix) {
                continue;
            }
            self.scan_range(rpc, &prefix, Some(&prefix))?;
            self.recorded_scans.insert(prefix);
        }
        let wanted: Vec<Vec<u8>> = plan
            .keys
            .iter()
            .filter_map(|k| rpc::from_hex(k))
            .filter(|k| !self.entries.contains_key(k) && self.coverage.covered_until(k).is_none())
            .collect();
        let values = rpc.storage_many(&wanted, &self.at)?;
        self.stats.preloaded += wanted.len();
        for (key, value) in wanted.into_iter().zip(values) {
            self.insert_clean(key, value);
        }
        Ok(())
    }

    /// Mirrors whole every small storage item the plan has a key of. For a run that
    /// outlasts the node's memory of its block: a key of such an item that the last run
    /// did not need (another subnet's, say) could otherwise be missed when it is too late
    /// to fetch it.
    pub fn preload_items(&mut self, rpc: &mut dyn Node, plan: &Plan) -> rpc::Result<()> {
        let items: BTreeSet<Vec<u8>> = plan
            .keys
            .iter()
            .filter_map(|key| rpc::from_hex(key))
            .filter(|key| key.len() >= ITEM_PREFIX_LEN)
            .map(|key| item_prefix(&key).to_vec())
            .collect();
        items.iter().try_for_each(|item| self.mirror_item(rpc, item))
    }

    /// The keys and prefixes this run read, for the next run to preload.
    pub fn plan(&self) -> Plan {
        Plan {
            scans: self.recorded_scans.iter().map(|p| rpc::to_hex(p)).collect(),
            keys: self.recorded_keys.iter().map(|k| rpc::to_hex(k)).collect(),
        }
    }

    fn is_stubbed(&self, key: &[u8]) -> bool {
        self.stubs.iter().any(|stub| key.starts_with(stub))
    }

    fn is_discarded(&self, key: &[u8]) -> bool {
        self.discards.iter().any(|prefix| key.starts_with(prefix))
    }

    /// Unwraps a node answer. `Externalities` cannot return errors, so a failure is kept
    /// aside and unwinds to `execute`, which reports it.
    fn remote<T>(&mut self, result: rpc::Result<T>) -> T {
        match result {
            Ok(value) => value,
            Err(error) => {
                self.failure = Some(error);
                panic!("node request failed");
            }
        }
    }

    /// Inserts a value as read from the node, never replacing what is already local.
    fn insert_clean(&mut self, key: Vec<u8>, value: Option<Vec<u8>>) {
        if let MapEntry::Vacant(slot) = self.entries.entry(key) {
            self.order.insert(slot.key().clone());
            slot.insert(Entry { value, recorded: false });
        }
    }

    /// Mirrors the remote keys that sort strictly after `after` inside `after`'s storage
    /// item, with their values, one listing page at a time: until everything under
    /// `until_prefix` is covered, or (`None`) until one page has been added.
    fn scan_range(&mut self, rpc: &mut dyn Node, after: &[u8], until_prefix: Option<&[u8]>) -> rpc::Result<()> {
        let item = item_prefix(after).to_vec();
        let item_end = prefix_end(&item);
        let target_end = until_prefix.map(prefix_end);
        let mut cursor = key_successor(after);
        let mut pages = 0;
        loop {
            if let Some(end) = self.coverage.covered_until(&cursor) {
                cursor = end.to_vec();
            }
            let done = match &target_end {
                Some(target) => cursor >= *target,
                None => pages > 0,
            };
            if done || cursor >= item_end {
                return Ok(());
            }
            // `state_getKeysPaged` lists keys strictly after its start key. A cursor of the
            // form `key ++ 0x00` is "right after key", so start at `key`. Any other cursor
            // is the end of a covered prefix: check that boundary key itself, then list on.
            let start = match cursor.split_last() {
                Some((0, key)) => key.to_vec(),
                _ => {
                    if !self.entries.contains_key(&cursor) {
                        let value = rpc.storage_many(std::slice::from_ref(&cursor), &self.at)?.pop().flatten();
                        self.insert_clean(cursor.clone(), value);
                    }
                    cursor.clone()
                }
            };
            let keys = rpc.keys_paged(&item, &start, &self.at)?;
            pages += 1;
            let listed = self.scanned_per_item.entry(item.clone()).or_default();
            *listed += keys.len();
            if *listed > self.max_scan_keys {
                return Err(RpcError::Protocol(format!(
                    "refusing to walk storage item {}: more than {} keys. If the runtime now iterates a \
                     per-account map, add it to sim::stubbed_items; otherwise raise --max-scan-keys",
                    rpc::to_hex(&item),
                    self.max_scan_keys
                )));
            }
            let covered_end = match keys.last() {
                Some(last) if keys.len() == KEYS_PER_PAGE => key_successor(last),
                _ => item_end.clone(),
            };
            let missing: Vec<Vec<u8>> = keys.into_iter().filter(|k| !self.entries.contains_key(k)).collect();
            let values = rpc.storage_many(&missing, &self.at)?;
            for (key, value) in missing.into_iter().zip(values) {
                self.insert_clean(key, value);
            }
            self.coverage.add(cursor.clone(), covered_end.clone());
            cursor = covered_end;
        }
    }

    /// Mirrors a storage item whole if it has fewer than `KEYS_PER_PAGE` keys, as most
    /// do: they are keyed by netuid. A larger one (a per-account map) is left alone.
    fn mirror_item(&mut self, rpc: &mut dyn Node, item: &[u8]) -> rpc::Result<()> {
        if self.coverage.covered_until(item).is_some() || !self.mirror_tried.insert(item.to_vec()) {
            return Ok(());
        }
        let keys = rpc.keys_paged(item, item, &self.at)?;
        if keys.len() >= KEYS_PER_PAGE {
            return Ok(());
        }
        // A plain value's key is the item prefix itself and is not listed "after" it.
        let missing: Vec<Vec<u8>> =
            keys.into_iter().chain([item.to_vec()]).filter(|key| !self.entries.contains_key(key)).collect();
        let values = rpc.storage_many(&missing, &self.at)?;
        for (key, value) in missing.into_iter().zip(values) {
            self.insert_clean(key, value);
        }
        self.coverage.add(item.to_vec(), prefix_end(item));
        self.stats.mirrored_items += 1;
        Ok(())
    }

    /// Brings a key that is not local yet. No plan covered it, so its whole item comes
    /// with it where that is small, rather than one round trip per subnet later.
    fn fetch(&mut self, rpc: &mut dyn Node, key: &[u8]) -> rpc::Result<()> {
        if self.coverage.covered_until(key).is_some() {
            return Ok(());
        }
        if key.len() >= ITEM_PREFIX_LEN {
            self.mirror_item(rpc, item_prefix(key))?;
        }
        if !self.entries.contains_key(key) && self.coverage.covered_until(key).is_none() {
            let value = rpc.storage_many(&[key.to_vec()], &self.at)?.pop().flatten();
            self.stats.faults += 1;
            self.insert_clean(key.to_vec(), value);
        }
        Ok(())
    }

    /// Value of a key the runtime read that is not local yet.
    fn fault(&mut self, rpc: &mut dyn Node, key: &[u8]) -> Option<Vec<u8>> {
        if let Err(error) = self.fetch(rpc, key) {
            // A node that prunes may have dropped the block by now. The key stays in the
            // plan, so that the next run asks for it at its start.
            self.recorded_keys.push(key.to_vec());
            self.remote::<()>(Err(error));
        }
        // Covered and still not local: the key does not exist. Remember that.
        self.insert_clean(key.to_vec(), None);
        self.read_local(key).flatten()
    }

    /// Value of a local key (`Some(None)`: known absent), noting it in the plan.
    fn read_local(&mut self, key: &[u8]) -> Option<Option<Vec<u8>>> {
        let entry = self.entries.get_mut(key)?;
        if !entry.recorded {
            entry.recorded = true;
            if !self.stubs.iter().any(|stub| key.starts_with(stub)) {
                self.recorded_keys.push(key.to_vec());
            }
        }
        Some(entry.value.clone())
    }

    fn write(&mut self, key: Vec<u8>, value: Option<Vec<u8>>) {
        if self.is_discarded(&key) {
            return;
        }
        let in_transaction = !self.transaction_marks.is_empty();
        match self.entries.entry(key) {
            MapEntry::Occupied(mut slot) => {
                if in_transaction {
                    self.journal.push((slot.key().clone(), Some(slot.get().clone())));
                }
                slot.get_mut().value = value;
            }
            MapEntry::Vacant(slot) => {
                if in_transaction {
                    self.journal.push((slot.key().clone(), None));
                }
                self.order.insert(slot.key().clone());
                // Written before ever being read: nothing to fetch for it next time.
                slot.insert(Entry { value, recorded: true });
            }
        }
    }

    /// First existing local key after `key`.
    fn next_local(&self, key: &[u8]) -> Option<&Vec<u8>> {
        self.order
            .range::<[u8], _>((Excluded(key), Unbounded))
            .find(|k| self.entries.get(*k).is_some_and(|e| e.value.is_some()))
    }

    /// Value of `key`, from memory or else from the node.
    fn read(&mut self, rpc: &mut dyn Node, key: &[u8]) -> Option<Vec<u8>> {
        match self.read_local(key) {
            Some(value) => value,
            None => self.fault(rpc, key),
        }
    }

    fn next_key(&mut self, rpc: &mut dyn Node, key: &[u8]) -> Option<Vec<u8>> {
        let item_end = prefix_end(item_prefix(key));
        let after = key_successor(key);
        loop {
            let candidate = self.next_local(key).cloned();
            let covered_end = self.coverage.covered_until(&after).map(<[u8]>::to_vec);
            match (&candidate, &covered_end) {
                // Everything up to the candidate is mirrored, so it is the true next key.
                (Some(next), Some(end)) if next < end => return candidate,
                // The rest of this item is mirrored. A key beyond it may not be the true
                // next key of the whole state, but callers only iterate within an item.
                (_, Some(end)) if *end >= item_end => return candidate,
                _ => {}
            }
            if covered_end.is_none() && !self.is_stubbed(key) {
                // First step of an iteration: frame passes the iteration prefix itself.
                self.recorded_scans.insert(key.to_vec());
            }
            let scanned = self.scan_range(rpc, key, None);
            self.remote(scanned);
        }
    }

    fn append(&mut self, rpc: &mut dyn Node, key: Vec<u8>, element: Vec<u8>) {
        if self.is_discarded(&key) {
            return;
        }
        // The value is a SCALE `Vec<T>`: bump its compact length and add the encoded item.
        let current = self.read(rpc, &key).unwrap_or_default();
        let appended = match Compact::<u32>::decode(&mut &current[..]) {
            Ok(Compact(len)) => {
                let old_prefix = Compact::<u32>::compact_len(&len);
                let mut out = Compact(len.saturating_add(1)).encode();
                out.extend_from_slice(&current[old_prefix..]);
                out.extend_from_slice(&element);
                out
            }
            // Empty or not a list: start a new one-element list, as substrate does.
            Err(_) => {
                let mut out = Compact(1u32).encode();
                out.extend_from_slice(&element);
                out
            }
        };
        self.write(key, Some(appended));
    }

    fn clear(&mut self, rpc: &mut dyn Node, prefix: &[u8], maybe_limit: Option<u32>) -> MultiRemovalResults {
        let end = prefix_end(prefix);
        let mirrored = self.coverage.covered_until(&key_successor(prefix)).is_some_and(|e| e >= end.as_slice());
        if !mirrored {
            self.recorded_scans.insert(prefix.to_vec());
            let scanned = self.scan_range(rpc, prefix, Some(prefix));
            self.remote(scanned);
        }
        let limit = maybe_limit.unwrap_or(u32::MAX) as usize;
        let mut doomed: Vec<Vec<u8>> = Vec::new();
        // The prefix can itself be a key (a plain value); iteration only looks after it.
        if self.read(rpc, prefix).is_some() {
            doomed.push(prefix.to_vec());
        }
        let mut more = false;
        let mut cursor = prefix.to_vec();
        while let Some(next) = self.next_local(&cursor).filter(|k| k.starts_with(prefix)).cloned() {
            if doomed.len() >= limit {
                more = true;
                break;
            }
            cursor = next.clone();
            doomed.push(next);
        }
        let removed = doomed.len() as u32;
        for key in doomed {
            self.write(key, None);
        }
        MultiRemovalResults {
            maybe_cursor: more.then(|| prefix.to_vec()),
            backend: removed,
            unique: removed,
            loops: removed,
        }
    }

    fn rollback(&mut self) -> Result<(), ()> {
        let mark = self.transaction_marks.pop().ok_or(())?;
        while self.journal.len() > mark {
            if let Some((key, previous)) = self.journal.pop() {
                match previous {
                    Some(entry) => {
                        self.entries.insert(key, entry);
                    }
                    None => {
                        self.entries.remove(&key);
                    }
                }
            }
        }
        Ok(())
    }

    fn commit(&mut self) -> Result<(), ()> {
        let mark = self.transaction_marks.pop().ok_or(())?;
        // The undo records stay for an enclosing transaction; without one they are moot.
        if self.transaction_marks.is_empty() {
            self.journal.truncate(mark);
        }
        Ok(())
    }
}

/// A [`RemoteState`] with the connection it fetches through: what the runtime sees.
struct Session<'a> {
    state: &'a mut RemoteState,
    rpc: &'a mut dyn Node,
}

impl Externalities for Session<'_> {
    fn storage(&mut self, key: &[u8]) -> Option<Vec<u8>> {
        self.state.read(self.rpc, key)
    }

    fn storage_hash(&mut self, key: &[u8]) -> Option<Vec<u8>> {
        self.storage(key).map(|value| sp_core::hashing::blake2_256(&value).to_vec())
    }

    fn next_storage_key(&mut self, key: &[u8]) -> Option<Vec<u8>> {
        self.state.next_key(self.rpc, key)
    }

    fn place_storage(&mut self, key: Vec<u8>, value: Option<Vec<u8>>) {
        self.state.write(key, value);
    }

    fn storage_append(&mut self, key: Vec<u8>, element: Vec<u8>) {
        self.state.append(self.rpc, key, element);
    }

    fn clear_prefix(
        &mut self,
        prefix: &[u8],
        maybe_limit: Option<u32>,
        _maybe_cursor: Option<&[u8]>,
    ) -> MultiRemovalResults {
        self.state.clear(self.rpc, prefix, maybe_limit)
    }

    fn storage_start_transaction(&mut self) {
        self.state.transaction_marks.push(self.state.journal.len());
    }

    fn storage_rollback_transaction(&mut self) -> Result<(), ()> {
        self.state.rollback()
    }

    fn storage_commit_transaction(&mut self) -> Result<(), ()> {
        self.state.commit()
    }

    fn storage_root(&mut self, _state_version: StateVersion) -> Vec<u8> {
        // Only block production needs a state root; the simulator never seals blocks.
        vec![0; 32]
    }

    fn wipe(&mut self) {
        unimplemented!("wipe is only used by benchmarks");
    }

    fn commit(&mut self) {
        unimplemented!("commit is only used by benchmarks");
    }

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

    fn set_offchain_storage(&mut self, _key: &[u8], _value: Option<&[u8]>) {}

    // Child tries hold smart-contract storage only; the emission path never touches them.
    fn child_storage(&mut self, _child_info: &ChildInfo, _key: &[u8]) -> Option<Vec<u8>> {
        None
    }

    fn child_storage_hash(&mut self, _child_info: &ChildInfo, _key: &[u8]) -> Option<Vec<u8>> {
        None
    }

    fn next_child_storage_key(&mut self, _child_info: &ChildInfo, _key: &[u8]) -> Option<Vec<u8>> {
        None
    }

    fn place_child_storage(&mut self, _child_info: &ChildInfo, _key: Vec<u8>, _value: Option<Vec<u8>>) {
        unimplemented!("child storage is not simulated");
    }

    fn kill_child_storage(
        &mut self,
        _child_info: &ChildInfo,
        _maybe_limit: Option<u32>,
        _maybe_cursor: Option<&[u8]>,
    ) -> MultiRemovalResults {
        unimplemented!("child storage is not simulated");
    }

    fn clear_child_prefix(
        &mut self,
        _child_info: &ChildInfo,
        _prefix: &[u8],
        _maybe_limit: Option<u32>,
        _maybe_cursor: Option<&[u8]>,
    ) -> MultiRemovalResults {
        unimplemented!("child storage is not simulated");
    }

    fn child_storage_root(&mut self, _child_info: &ChildInfo, _state_version: StateVersion) -> Vec<u8> {
        unimplemented!("child storage is not simulated");
    }
}

impl ExtensionStore for Session<'_> {
    fn extension_by_type_id(&mut self, type_id: TypeId) -> Option<&mut dyn Any> {
        self.state.extensions.get_mut(type_id)
    }

    fn register_extension_with_type_id(
        &mut self,
        type_id: TypeId,
        extension: Box<dyn Extension>,
    ) -> Result<(), sp_externalities::Error> {
        self.state.extensions.register_with_type_id(type_id, extension)
    }

    fn deregister_extension_by_type_id(&mut self, type_id: TypeId) -> Result<(), sp_externalities::Error> {
        if self.state.extensions.deregister(type_id) {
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
    fn prefix_end_skips_trailing_ff() {
        assert_eq!(prefix_end(&[1, 2]), vec![1, 3]);
        assert_eq!(prefix_end(&[1, 0xff]), vec![2]);
        assert!(prefix_end(&[0xff, 0xff]) > vec![0xff, 0xff, 0xff]);
    }

    #[test]
    fn coverage_merges_touching_and_overlapping_ranges() {
        let mut coverage = Coverage::default();
        coverage.add(vec![10], vec![20]);
        coverage.add(vec![30], vec![40]);
        assert_eq!(coverage.covered_until(&[15]), Some(&[20u8][..]));
        assert_eq!(coverage.covered_until(&[20]), None);
        assert_eq!(coverage.covered_until(&[5]), None);
        // Touches the first range and overlaps the second.
        coverage.add(vec![20], vec![35]);
        assert_eq!(coverage.0.len(), 1);
        assert_eq!(coverage.covered_until(&[10]), Some(&[40u8][..]));
        assert_eq!(coverage.covered_until(&[39, 255]), Some(&[40u8][..]));
        assert_eq!(coverage.covered_until(&[40]), None);
    }

    #[test]
    fn key_hasher_spreads_netuid_suffixes() {
        use std::hash::BuildHasher;
        let build = BuildHasherDefault::<KeyHasher>::default();
        let mut buckets = HashSet::new();
        for netuid in 0u16..256 {
            let mut key = vec![0xab; 32];
            key.extend_from_slice(&netuid.to_le_bytes());
            buckets.insert(build.hash_one(&key) & 0x3ff);
        }
        // 256 keys into 1024 buckets: a decent hash leaves well over half of them distinct.
        assert!(buckets.len() > 180, "only {} distinct buckets", buckets.len());
    }

    // The tests below run storage accesses through a `RemoteState`, as the runtime does,
    // against a node holding two storage items: a map of three entries and a plain value.

    use frame_support::storage::{TransactionOutcome, unhashed, with_transaction};
    use sp_runtime::DispatchError;

    use crate::rpc::fake::FakeNode;

    const MAP: [u8; ITEM_PREFIX_LEN] = [1; ITEM_PREFIX_LEN];
    const PLAIN: [u8; ITEM_PREFIX_LEN] = [2; ITEM_PREFIX_LEN];

    fn map_key(entry: u8) -> Vec<u8> {
        [&MAP[..], &[entry]].concat()
    }

    fn recorded() -> FakeNode {
        let mut node = FakeNode::default();
        node.values.extend((1..=3).map(|entry| (map_key(entry), vec![entry])));
        node.values.insert(PLAIN.to_vec(), vec![9]);
        node
    }

    fn empty(stubs: Vec<Vec<u8>>, discards: Vec<Vec<u8>>, max_scan_keys: usize) -> RemoteState {
        RemoteState::new("0x00".into(), stubs, discards, max_scan_keys)
    }

    #[test]
    fn a_missing_key_brings_its_whole_item() {
        let (mut node, mut state) = (recorded(), empty(vec![], vec![], 100));
        let read = state
            .execute(&mut node, || {
                (unhashed::get_raw(&map_key(1)), unhashed::get_raw(&map_key(4)), unhashed::get_raw(&PLAIN))
            })
            .unwrap();
        assert_eq!(read, (Some(vec![1]), None, Some(vec![9])));
        // One listing per item; the values of the map's three entries and of the two item keys.
        assert_eq!((node.listings, node.reads), (2, 5));
        assert_eq!(state.stats().mirrored_items, 2);

        // The rest of both items is now known without asking.
        let mut silent = FakeNode::default();
        let again =
            state.execute(&mut silent, || (unhashed::get_raw(&map_key(3)), unhashed::get_raw(&map_key(7)))).unwrap();
        assert_eq!(again, (Some(vec![3]), None));
        assert_eq!((silent.listings, silent.reads), (0, 0));
    }

    #[test]
    fn the_keys_one_run_read_are_the_plan_of_the_next() {
        let (mut node, mut first) = (recorded(), empty(vec![], vec![], 100));
        first
            .execute(&mut node, || {
                unhashed::get_raw(&map_key(2));
                unhashed::get_raw(&map_key(5));
                unhashed::get_raw(&PLAIN);
            })
            .unwrap();
        let plan = first.plan();
        assert_eq!((plan.keys.len(), plan.scans.len()), (3, 0));

        // Loaded in one batch, present or not, and then never asked for again.
        let (mut node, mut second) = (recorded(), empty(vec![], vec![], 100));
        second.preload(&mut node, &plan).unwrap();
        assert_eq!((node.listings, node.reads, second.stats().preloaded), (0, 3, 3));
        let read =
            second.execute(&mut node, || (unhashed::get_raw(&map_key(2)), unhashed::get_raw(&map_key(5)))).unwrap();
        assert_eq!(read, (Some(vec![2]), None));
        assert_eq!((node.listings, node.reads), (0, 3));
    }

    #[test]
    fn a_long_run_takes_whole_items_up_front() {
        let plan = Plan { scans: vec![], keys: vec![rpc::to_hex(&map_key(2)), rpc::to_hex(&PLAIN)] };
        let (mut node, mut state) = (recorded(), empty(vec![], vec![], 100));
        state.preload(&mut node, &plan).unwrap();
        state.preload_items(&mut node, &plan).unwrap();
        // The two planned keys, then per item one listing and whatever of it was not planned.
        assert_eq!((node.listings, node.reads, state.stats().mirrored_items), (2, 5, 2));

        // Entries of the map that the plan did not name are local too.
        let mut silent = FakeNode::default();
        let read =
            state.execute(&mut silent, || (unhashed::get_raw(&map_key(3)), unhashed::get_raw(&map_key(8)))).unwrap();
        assert_eq!(read, (Some(vec![3]), None));
        assert_eq!((silent.listings, silent.reads), (0, 0));
    }

    #[test]
    fn a_key_the_node_could_not_give_stays_in_the_plan() {
        let mut state = empty(vec![], vec![], 100);
        let mut gone = FakeNode { down: true, ..recorded() };
        let failed = state.execute(&mut gone, || unhashed::get_raw(&map_key(2))).unwrap_err();
        assert!(failed.contains("unavailable"), "{failed}");
        assert_eq!(state.plan().keys, [rpc::to_hex(&map_key(2))]);
    }

    #[test]
    fn writes_stay_local_and_roll_back_with_their_transaction() {
        let (mut node, mut state) = (recorded(), empty(vec![], vec![], 100));
        let seen = state
            .execute(&mut node, || {
                unhashed::put_raw(&map_key(1), &[100]);
                let inside = with_transaction(|| {
                    unhashed::put_raw(&map_key(1), &[101]);
                    unhashed::kill(&map_key(2));
                    unhashed::put_raw(&map_key(8), &[8]);
                    TransactionOutcome::Rollback(Ok::<_, DispatchError>(unhashed::get_raw(&map_key(2))))
                });
                (inside, unhashed::get_raw(&map_key(1)), unhashed::get_raw(&map_key(2)), unhashed::get_raw(&map_key(8)))
            })
            .unwrap();
        // Inside, the killed key is gone. After the rollback only the earlier write remains,
        // and what was never read is fetched as the node has it.
        assert_eq!(seen, (Ok(None), Some(vec![100]), Some(vec![2]), None));
    }

    #[test]
    fn stubbed_items_are_empty_and_discarded_writes_vanish() {
        let (mut node, mut state) = (recorded(), empty(vec![MAP.to_vec()], vec![PLAIN.to_vec()], 100));
        let seen = state
            .execute(&mut node, || {
                unhashed::put_raw(&PLAIN, &[77]);
                (unhashed::get_raw(&map_key(1)), sp_io::storage::next_key(&MAP), unhashed::get_raw(&PLAIN))
            })
            .unwrap();
        assert_eq!(seen, (None, None, Some(vec![9])));
        // The stubbed map was never asked of the node, and is not in the plan either.
        assert_eq!((node.listings, node.reads), (1, 1));
        assert_eq!(state.plan().keys, [rpc::to_hex(&PLAIN)]);
    }

    #[test]
    fn a_map_larger_than_allowed_is_not_walked() {
        let (mut node, mut state) = (recorded(), empty(vec![], vec![], 2));
        let outcome = state.execute(&mut node, || sp_io::storage::next_key(&MAP));
        assert!(outcome.unwrap_err().contains("refusing to walk storage item"));
        // Within the limit the iteration works, one page at a time.
        let (mut node, mut state) = (recorded(), empty(vec![], vec![], 3));
        let walked = state.execute(&mut node, || {
            let first = sp_io::storage::next_key(&MAP)?;
            sp_io::storage::next_key(&first)
        });
        assert_eq!(walked, Ok(Some(map_key(2))));
        assert_eq!(state.plan().scans, [rpc::to_hex(&MAP)]);
    }
}
