//! The drain observer: the pending emission drained at each epoch, per watched item.
//!
//! In spec 497, run_coinbase (pallets/subtensor/src/coinbase/run_coinbase.rs) first accrues, for
//! every subnet it emits to (emit_to_subnets, run_coinbase.rs:62 -> :289):
//! - PendingServerEmission[n] += the miner slot (the mutate at :379, every emitting subnet);
//! - PendingValidatorEmission[n] += the validator slot after root's carve-off (:394, every
//!   emitting subnet);
//! - PendingRootAlphaDivs[n] += root's share (:400), only while the root sell flag is on; with
//!   the flag off root's share is recycled at once (:405) and nothing accrues.
//!
//! Then drain_pending (:70 -> :458) walks every subnet: it first bumps BlocksSinceLastStep[n]
//! (:479), and for each subnet whose epoch runs it reads each pending and writes ZERO (:506-516).
//! So the value a zero write overwrites in the drain phase of block t is that item's alpha
//! drained at t.
//!
//! `DrainExt` forwards every Externalities call unchanged to the inner externalities. For each
//! write to a key under one of the watched 32-byte item prefixes (set, clear, place) it records
//! (item, netuid, old value read from the inner ext before the write, new value). The block's
//! first write under BlocksSinceLastStep's prefix marks the start of the drain phase. Writes
//! inside a storage transaction that is rolled back are dropped with it. `analyze_item` turns one
//! block's record into drain rows for one item and checks it.
//!
//! Optionally `DrainExt` also feeds a `ReadLog`: the reads of keys the seed never held.

use sp_core::storage::{ChildInfo, StateVersion, TrackedStorageKey};
use sp_externalities::{Extension, ExtensionStore, Externalities, MultiRemovalResults};
use std::any::{Any, TypeId};
use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet, HashSet};

/// Item index of PendingValidatorEmission in a trace built by `Trace::new`, and the first
/// item of the pending set.
pub const VALIDATOR: u8 = 0;
/// PendingServerEmission in the pending set.
pub const SERVER: u8 = 1;
/// PendingRootAlphaDivs in the pending set.
pub const ROOT: u8 = 2;

/// One watched storage item: its 32-byte prefix and the length of its keys. The netuid is the
/// key's last two bytes (Identity and Twox64Concat maps of NetUid both end with it).
#[derive(Clone, Debug)]
pub struct Watched {
    pub name: &'static str,
    pub prefix: Vec<u8>,
    pub key_len: usize,
}

/// One recorded event, in the order the runtime did it.
#[derive(Clone, Debug, PartialEq)]
pub enum Ev {
    /// A write to a watched item. Values in rao; an absent key reads as 0 (ValueQuery,
    /// DefaultZeroAlpha); `removed` = the write deleted the key (new = 0).
    Write { item: u8, netuid: u16, old: u64, new: u64, removed: bool },
    /// The block's first write under BlocksSinceLastStep (drain_pending, run_coinbase.rs:479).
    PhaseMark,
    /// Anything else that touches a watched prefix (never expected).
    Unexpected(String),
}

/// One drain: block, netuid, the alpha drained (rao).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DrainRow {
    pub block: u32,
    pub netuid: u16,
    pub drained_rao: u64,
}

/// The drain log (`run --drain-log <file>`): this header, then one `csv_row` per drain.
pub const CSV_HEADER: &str = "block,netuid,drained_rao";

pub fn csv_row(d: &DrainRow) -> String {
    format!("{},{},{}", d.block, d.netuid, d.drained_rao)
}

/// The record of the current block plus the transaction marks (shared by DrainExt and the run).
pub struct Trace {
    pub items: Vec<Watched>,
    bsls: Vec<u8>,
    pub evs: Vec<Ev>,
    mark_pos: Option<usize>,
    tx: Vec<usize>,
    pub rolled_back: u64,
}

impl Trace {
    /// The validator observer of `run --drain-log`: `pve`, `bsls` are the 32-byte prefixes of
    /// SubtensorModule.PendingValidatorEmission and SubtensorModule.BlocksSinceLastStep.
    pub fn new(pve: Vec<u8>, bsls: Vec<u8>) -> Self {
        Self::with_items(vec![Watched { name: "PendingValidatorEmission", prefix: pve, key_len: 34 }], bsls)
    }

    /// A trace over any watched items (item index = position in `items`).
    pub fn with_items(items: Vec<Watched>, bsls: Vec<u8>) -> Self {
        assert!(items.iter().all(|w| w.prefix.len() == 32) && bsls.len() == 32, "32-byte item prefixes");
        assert!(items.len() < 256, "item index fits a u8");
        Trace { items, bsls, evs: Vec::new(), mark_pos: None, tx: Vec::new(), rolled_back: 0 }
    }

    /// The watched item a key belongs to.
    pub fn item_of(&self, key: &[u8]) -> Option<usize> {
        self.items.iter().position(|w| key.starts_with(&w.prefix))
    }

    /// The events since the last take (the block's record); the phase mark is reset with them.
    /// The second value is the depth of storage transactions still open (0 between blocks).
    pub fn take(&mut self) -> (Vec<Ev>, usize) {
        self.mark_pos = None;
        (std::mem::take(&mut self.evs), self.tx.len())
    }

    fn tx_start(&mut self) {
        self.tx.push(self.evs.len());
    }

    fn tx_commit(&mut self) {
        self.tx.pop().expect("a transaction mark for each open transaction");
    }

    /// A rolled-back transaction takes its events (and a phase mark among them) with it.
    fn tx_rollback(&mut self) {
        let at = self.tx.pop().expect("a transaction mark for each open transaction");
        self.rolled_back += (self.evs.len() - at) as u64;
        self.evs.truncate(at);
        if self.mark_pos.is_some_and(|p| p >= at) {
            self.mark_pos = None;
        }
    }

    pub fn on_write(&mut self, key: &[u8], old: Option<Option<Vec<u8>>>, new: Option<&[u8]>) {
        if let Some(i) = self.item_of(key) {
            let old = old.expect("old value read for a watched key");
            let w = &self.items[i];
            let len = key.len();
            let ev = match (len == w.key_len, u64_of(old.as_deref()), u64_of(new)) {
                (true, Some(o), Some(n)) => Ev::Write {
                    item: i as u8,
                    netuid: u16::from_le_bytes([key[len - 2], key[len - 1]]),
                    old: o,
                    new: n,
                    removed: new.is_none(),
                },
                (_, o, n) => Ev::Unexpected(format!(
                    "write on {} key_len={len} old_ok={} new_ok={}",
                    w.name,
                    o.is_some(),
                    n.is_some()
                )),
            };
            self.evs.push(ev);
        } else if key.starts_with(&self.bsls) && self.mark_pos.is_none() {
            self.mark_pos = Some(self.evs.len());
            self.evs.push(Ev::PhaseMark);
        }
    }
}

/// An absent value reads as 0 (ValueQuery); a present one must be a SCALE u64 (8 bytes LE).
fn u64_of(v: Option<&[u8]>) -> Option<u64> {
    match v {
        None => Some(0),
        Some(b) => <[u8; 8]>::try_from(b).ok().map(u64::from_le_bytes),
    }
}

/// The result of one block's check.
#[derive(Debug, Default)]
pub struct BlockResult {
    pub drains: Vec<DrainRow>,
    /// The accrual-phase writes: netuid -> (old, new).
    pub accrual: BTreeMap<u16, (u64, u64)>,
    pub accruals: u32,
    /// Accrual-phase writes that wrote 0 (0 -> 0): a zero accrual, not a drain.
    pub zero_accruals: u32,
    /// Drains whose block had no accrual write for that netuid (subnets outside the emit set:
    /// run_coinbase.rs:394 runs over subnets_to_emit_to only, drain_pending over every subnet).
    pub no_accrual: Vec<u16>,
    /// Human-readable trail of each drain: accrual old -> new, drain old -> 0.
    pub trails: Vec<String>,
    pub errors: Vec<String>,
}

/// Classify one block's record for PendingValidatorEmission (item 0 of the trace).
pub fn analyze_block(t: u32, evs: &[Ev], stepped: &[u16]) -> BlockResult {
    analyze_item(t, evs, stepped, VALIDATOR, "PendingValidatorEmission")
}

/// Classify one block's record for one watched item. `stepped`: the netuids with
/// LastMechansimStepBlock == t after the step (written for every drained netuid,
/// run_coinbase.rs:574). Rules (each failure is an error line):
/// - before the phase mark (accrual phase): one write per netuid at most, new >= old, never a
///   remove;
/// - after it (drain phase): one write per netuid at most, and it must write zero (or remove):
///   that write is the drain, and the value it overwrites (old) is the drained alpha;
/// - when the netuid also had an accrual in t, the trail is [x -> x+acc] then [x+acc -> 0]:
///   the drain's old value equals the accrual's new value;
/// - the drained netuids equal `stepped`, one to one.
pub fn analyze_item(t: u32, evs: &[Ev], stepped: &[u16], item: u8, name: &str) -> BlockResult {
    let mut r = BlockResult::default();
    let mut drain_phase = false;
    let mut drained: BTreeSet<u16> = BTreeSet::new();
    for ev in evs {
        match ev {
            Ev::PhaseMark => {
                if drain_phase {
                    r.errors.push(format!("block {t}: second phase mark"));
                }
                drain_phase = true;
            }
            Ev::Unexpected(s) => r.errors.push(format!("block {t}: unexpected access to a watched item: {s}")),
            Ev::Write { item: i, .. } if *i != item => {}
            Ev::Write { netuid, old, new, removed, .. } if !drain_phase => {
                if *removed || new < old {
                    r.errors.push(format!("block {t} netuid {netuid}: {name} accrual-phase write {old} -> {new} removed={removed}"));
                }
                if r.accrual.insert(*netuid, (*old, *new)).is_some() {
                    r.errors.push(format!("block {t} netuid {netuid}: {name} second accrual write"));
                }
                r.accruals += 1;
                if *new == 0 {
                    r.zero_accruals += 1;
                }
            }
            Ev::Write { netuid, old, new, removed, .. } => {
                // The zero-write rule: a drain-phase write of zero (or a remove) is the drain, and
                // the value it overwrites is the drained alpha.
                if *new != 0 {
                    r.errors.push(format!("block {t} netuid {netuid}: {name} drain-phase write {old} -> {new} is not a zero write"));
                    continue;
                }
                if !drained.insert(*netuid) {
                    r.errors.push(format!("block {t} netuid {netuid}: {name} second drain write"));
                    continue;
                }
                let row = DrainRow { block: t, netuid: *netuid, drained_rao: *old };
                let how = if *removed { " (remove)" } else { "" };
                match r.accrual.get(netuid) {
                    Some(&(a_old, a_new)) => {
                        if row.drained_rao != a_new {
                            r.errors.push(format!(
                                "block {t} netuid {netuid}: {name} drained {} != the accrual's new value {a_new}",
                                row.drained_rao
                            ));
                        }
                        r.trails.push(format!(
                            "block={t} netuid={netuid} accrual={a_old}->{a_new} drain={old}->0{how} drained_rao={}",
                            row.drained_rao
                        ));
                    }
                    None => {
                        r.no_accrual.push(*netuid);
                        r.trails.push(format!(
                            "block={t} netuid={netuid} accrual=none drain={old}->0{how} drained_rao={}",
                            row.drained_rao
                        ));
                    }
                }
                r.drains.push(row);
            }
        }
    }
    let stepped: BTreeSet<u16> = stepped.iter().copied().collect();
    if stepped != drained {
        let only_drain: Vec<&u16> = drained.difference(&stepped).collect();
        let only_step: Vec<&u16> = stepped.difference(&drained).collect();
        r.errors.push(format!(
            "block {t}: {name} drains vs LastMechansimStepBlock == t differ: drained only {only_drain:?}, stepped only {only_step:?}"
        ));
    }
    r
}

/// Run totals; `rows` holds the drain rows not yet written to the log.
#[derive(Default)]
pub struct RunTotals {
    pub rows: Vec<DrainRow>,
    pub drains: u64,
    pub drain_blocks: u64,
    pub netuids: BTreeSet<u16>,
    /// Drains per netuid, for the run-level check against the epochs that ran.
    pub per_netuid: BTreeMap<u16, u64>,
    pub drained_rao: u128,
    pub accruals: u64,
    pub zero_accruals: u64,
    pub no_accrual: u64,
    pub no_accrual_netuids: BTreeSet<u16>,
    pub trails: Vec<String>,
    pub n_errors: u64,
    pub errors: Vec<String>,
}

impl RunTotals {
    pub fn add(&mut self, r: BlockResult, keep_trails: bool) {
        self.drain_blocks += u64::from(!r.drains.is_empty());
        self.accruals += u64::from(r.accruals);
        self.zero_accruals += u64::from(r.zero_accruals);
        self.no_accrual += r.no_accrual.len() as u64;
        self.no_accrual_netuids.extend(r.no_accrual.iter().copied());
        for d in &r.drains {
            self.drains += 1;
            self.netuids.insert(d.netuid);
            *self.per_netuid.entry(d.netuid).or_default() += 1;
            self.drained_rao += u128::from(d.drained_rao);
        }
        self.rows.extend(r.drains);
        if keep_trails {
            self.trails.extend(r.trails);
        }
        for e in r.errors {
            self.error(e);
        }
    }

    /// Count every error; keep the first 20 lines.
    pub fn error(&mut self, e: String) {
        self.n_errors += 1;
        if self.errors.len() < 20 {
            self.errors.push(e);
        }
    }
}

/// The run-level check: with the observer on, the drains seen per netuid must equal the epochs
/// that ran per netuid (LastMechansimStepBlock == t after each block, counted without the
/// observer). Returns one error line per netuid that differs.
pub fn drains_vs_epochs(drains: &BTreeMap<u16, u64>, epochs: &BTreeMap<u16, u64>) -> Vec<String> {
    let keys: BTreeSet<u16> = drains.keys().chain(epochs.keys()).copied().collect();
    keys.into_iter()
        .filter_map(|n| {
            let (d, e) = (drains.get(&n).copied().unwrap_or(0), epochs.get(&n).copied().unwrap_or(0));
            (d != e).then(|| format!("netuid {n}: {d} drain(s) seen, {e} epoch(s) ran"))
        })
        .collect()
}

/// Reads of keys the seed never held. A read counts when its key is not in the seed (neither
/// present nor read-and-absent), not under a prefix the seed read in full, not written or
/// cleared earlier in the run, and the log is on (the harness turns it on around chain code
/// only). Iterations (next_key) are counted apart, per item.
pub struct ReadLog {
    seed_keys: HashSet<Vec<u8>>,
    full: Vec<Vec<u8>>,
    written: HashSet<Vec<u8>>,
    cleared: Vec<Vec<u8>>,
    pub on: bool,
    pub block: u32,
    /// The width of a block range in the per-range counts.
    pub range: u32,
    pub first: u32,
    /// Per item (its 32-byte prefix, or the whole key when shorter).
    pub items: BTreeMap<Vec<u8>, ItemReads>,
}

#[derive(Default, Debug)]
pub struct ItemReads {
    pub reads: u64,
    pub keys: BTreeSet<Vec<u8>>,
    pub first_block: u32,
    pub last_block: u32,
    /// Range start block -> reads.
    pub by_range: BTreeMap<u32, u64>,
    pub iters: u64,
}

impl ReadLog {
    /// `seed_keys`: every key the run started with (the seed's keys, null ones included, and the
    /// harness's own setup keys); `full`: the prefixes the seed read in full; `first`: the first
    /// simulated block; `range`: the width of a block range.
    pub fn new(seed_keys: HashSet<Vec<u8>>, full: Vec<Vec<u8>>, first: u32, range: u32) -> Self {
        assert!(range > 0, "block range width");
        ReadLog {
            seed_keys,
            full,
            written: HashSet::new(),
            cleared: Vec::new(),
            on: false,
            block: first,
            range,
            first,
            items: BTreeMap::new(),
        }
    }

    fn covered(&self, key: &[u8]) -> bool {
        self.seed_keys.contains(key)
            || self.written.contains(key)
            || self.full.iter().any(|p| key.starts_with(p))
            || self.cleared.iter().any(|p| key.starts_with(p))
    }

    fn entry(&mut self, key: &[u8]) -> &mut ItemReads {
        let id = key[..key.len().min(32)].to_vec();
        let b = self.block;
        self.items.entry(id).or_insert_with(|| ItemReads { first_block: b, last_block: b, ..Default::default() })
    }

    pub fn on_read(&mut self, key: &[u8]) {
        if !self.on || self.covered(key) {
            return;
        }
        let b = self.block;
        let start = self.first + (b - self.first) / self.range * self.range;
        let e = self.entry(key);
        e.reads += 1;
        e.keys.insert(key.to_vec());
        e.last_block = b;
        *e.by_range.entry(start).or_default() += 1;
    }

    pub fn on_iter(&mut self, key: &[u8]) {
        if !self.on || self.full.iter().any(|p| key.starts_with(p)) {
            return;
        }
        self.entry(key).iters += 1;
    }

    pub fn on_write(&mut self, key: &[u8]) {
        if !self.seed_keys.contains(key) && !self.written.contains(key) {
            self.written.insert(key.to_vec());
        }
    }

    pub fn on_clear_prefix(&mut self, prefix: &[u8]) {
        if !self.cleared.iter().any(|p| p.as_slice() == prefix) {
            self.cleared.push(prefix.to_vec());
        }
    }
}

/// Forwards every Externalities / ExtensionStore call to `inner` unchanged. The only extra work:
/// before a write under a watched prefix, a read of the old value from `inner` and a push to
/// `tr`; with `rl`, each read and write is also reported to the unseeded-read log.
pub struct DrainExt<'a> {
    pub inner: &'a mut dyn Externalities,
    pub tr: &'a RefCell<Trace>,
    pub rl: Option<&'a RefCell<ReadLog>>,
}

impl DrainExt<'_> {
    /// The old value, read from the inner ext before the write; None when the key is not watched.
    fn old_if_watched(&mut self, key: &[u8]) -> Option<Option<Vec<u8>>> {
        let watched = self.tr.borrow().item_of(key).is_some();
        watched.then(|| self.inner.storage(key))
    }

    fn note_read(&mut self, key: &[u8]) {
        if let Some(rl) = self.rl {
            rl.borrow_mut().on_read(key);
        }
    }

    fn note_write(&mut self, key: &[u8]) {
        if let Some(rl) = self.rl {
            rl.borrow_mut().on_write(key);
        }
    }
}

impl ExtensionStore for DrainExt<'_> {
    fn extension_by_type_id(&mut self, type_id: TypeId) -> Option<&mut dyn Any> {
        self.inner.extension_by_type_id(type_id)
    }
    fn register_extension_with_type_id(
        &mut self,
        type_id: TypeId,
        extension: Box<dyn Extension>,
    ) -> Result<(), sp_externalities::Error> {
        self.inner.register_extension_with_type_id(type_id, extension)
    }
    fn deregister_extension_by_type_id(&mut self, type_id: TypeId) -> Result<(), sp_externalities::Error> {
        self.inner.deregister_extension_by_type_id(type_id)
    }
}

impl Externalities for DrainExt<'_> {
    fn set_offchain_storage(&mut self, key: &[u8], value: Option<&[u8]>) {
        self.inner.set_offchain_storage(key, value)
    }
    fn storage(&mut self, key: &[u8]) -> Option<Vec<u8>> {
        self.note_read(key);
        self.inner.storage(key)
    }
    fn storage_hash(&mut self, key: &[u8]) -> Option<Vec<u8>> {
        self.note_read(key);
        self.inner.storage_hash(key)
    }
    fn child_storage_hash(&mut self, child_info: &ChildInfo, key: &[u8]) -> Option<Vec<u8>> {
        self.inner.child_storage_hash(child_info, key)
    }
    fn child_storage(&mut self, child_info: &ChildInfo, key: &[u8]) -> Option<Vec<u8>> {
        self.inner.child_storage(child_info, key)
    }
    fn set_storage(&mut self, key: Vec<u8>, value: Vec<u8>) {
        let old = self.old_if_watched(&key);
        self.tr.borrow_mut().on_write(&key, old, Some(&value));
        self.note_write(&key);
        self.inner.set_storage(key, value)
    }
    fn set_child_storage(&mut self, child_info: &ChildInfo, key: Vec<u8>, value: Vec<u8>) {
        self.inner.set_child_storage(child_info, key, value)
    }
    fn clear_storage(&mut self, key: &[u8]) {
        let old = self.old_if_watched(key);
        self.tr.borrow_mut().on_write(key, old, None);
        self.note_write(key);
        self.inner.clear_storage(key)
    }
    fn clear_child_storage(&mut self, child_info: &ChildInfo, key: &[u8]) {
        self.inner.clear_child_storage(child_info, key)
    }
    fn exists_storage(&mut self, key: &[u8]) -> bool {
        self.note_read(key);
        self.inner.exists_storage(key)
    }
    fn exists_child_storage(&mut self, child_info: &ChildInfo, key: &[u8]) -> bool {
        self.inner.exists_child_storage(child_info, key)
    }
    fn next_storage_key(&mut self, key: &[u8]) -> Option<Vec<u8>> {
        if let Some(rl) = self.rl {
            rl.borrow_mut().on_iter(key);
        }
        self.inner.next_storage_key(key)
    }
    fn next_child_storage_key(&mut self, child_info: &ChildInfo, key: &[u8]) -> Option<Vec<u8>> {
        self.inner.next_child_storage_key(child_info, key)
    }
    fn kill_child_storage(
        &mut self,
        child_info: &ChildInfo,
        maybe_limit: Option<u32>,
        maybe_cursor: Option<&[u8]>,
    ) -> MultiRemovalResults {
        self.inner.kill_child_storage(child_info, maybe_limit, maybe_cursor)
    }
    fn clear_prefix(
        &mut self,
        prefix: &[u8],
        maybe_limit: Option<u32>,
        maybe_cursor: Option<&[u8]>,
    ) -> MultiRemovalResults {
        {
            let mut tr = self.tr.borrow_mut();
            let n = prefix.len().min(32);
            if let Some(i) = tr.items.iter().position(|w| prefix[..n] == w.prefix[..n]) {
                let name = tr.items[i].name;
                tr.evs.push(Ev::Unexpected(format!("clear_prefix on {name} len={}", prefix.len())));
            }
        }
        if let Some(rl) = self.rl {
            rl.borrow_mut().on_clear_prefix(prefix);
        }
        self.inner.clear_prefix(prefix, maybe_limit, maybe_cursor)
    }
    fn clear_child_prefix(
        &mut self,
        child_info: &ChildInfo,
        prefix: &[u8],
        maybe_limit: Option<u32>,
        maybe_cursor: Option<&[u8]>,
    ) -> MultiRemovalResults {
        self.inner.clear_child_prefix(child_info, prefix, maybe_limit, maybe_cursor)
    }
    fn place_storage(&mut self, key: Vec<u8>, value: Option<Vec<u8>>) {
        let old = self.old_if_watched(&key);
        self.tr.borrow_mut().on_write(&key, old, value.as_deref());
        self.note_write(&key);
        self.inner.place_storage(key, value)
    }
    fn place_child_storage(&mut self, child_info: &ChildInfo, key: Vec<u8>, value: Option<Vec<u8>>) {
        self.inner.place_child_storage(child_info, key, value)
    }
    fn storage_root(&mut self, state_version: StateVersion) -> Vec<u8> {
        self.inner.storage_root(state_version)
    }
    fn child_storage_root(&mut self, child_info: &ChildInfo, state_version: StateVersion) -> Vec<u8> {
        self.inner.child_storage_root(child_info, state_version)
    }
    fn storage_append(&mut self, key: Vec<u8>, value: Vec<u8>) {
        {
            let mut tr = self.tr.borrow_mut();
            if let Some(i) = tr.item_of(&key) {
                let name = tr.items[i].name;
                tr.evs.push(Ev::Unexpected(format!("storage_append on {name}")));
            }
        }
        self.note_write(&key);
        self.inner.storage_append(key, value)
    }
    fn storage_start_transaction(&mut self) {
        self.tr.borrow_mut().tx_start();
        self.inner.storage_start_transaction()
    }
    fn storage_rollback_transaction(&mut self) -> Result<(), ()> {
        let r = self.inner.storage_rollback_transaction();
        if r.is_ok() {
            self.tr.borrow_mut().tx_rollback();
        }
        r
    }
    fn storage_commit_transaction(&mut self) -> Result<(), ()> {
        let r = self.inner.storage_commit_transaction();
        if r.is_ok() {
            self.tr.borrow_mut().tx_commit();
        }
        r
    }
    fn storage_index_transaction(&mut self, index: u32, hash: &[u8], size: u32) {
        self.inner.storage_index_transaction(index, hash, size)
    }
    fn storage_renew_transaction_index(&mut self, index: u32, hash: &[u8]) {
        self.inner.storage_renew_transaction_index(index, hash)
    }
    fn wipe(&mut self) {
        self.inner.wipe()
    }
    fn commit(&mut self) {
        self.inner.commit()
    }
    fn read_write_count(&self) -> (u32, u32, u32, u32) {
        self.inner.read_write_count()
    }
    fn reset_read_write_count(&mut self) {
        self.inner.reset_read_write_count()
    }
    fn get_whitelist(&self) -> Vec<TrackedStorageKey> {
        self.inner.get_whitelist()
    }
    fn set_whitelist(&mut self, new: Vec<TrackedStorageKey>) {
        self.inner.set_whitelist(new)
    }
    fn proof_size(&self) -> Option<u32> {
        self.inner.proof_size()
    }
    fn get_read_and_written_keys(&self) -> Vec<(Vec<u8>, u32, u32, bool)> {
        self.inner.get_read_and_written_keys()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn w(netuid: u16, old: u64, new: u64) -> Ev {
        Ev::Write { item: VALIDATOR, netuid, old, new, removed: false }
    }

    #[test]
    fn accrual_then_drain_gives_the_accrual_new_value() {
        // netuid 7: 100 -> 150 (accrual of 50), then 150 -> 0 (the drain). netuid 8: accrual only.
        let evs = [w(7, 100, 150), w(8, 5, 9), Ev::PhaseMark, w(7, 150, 0)];
        let r = analyze_block(1000, &evs, &[7]);
        assert!(r.errors.is_empty(), "{:?}", r.errors);
        assert_eq!(r.drains, vec![DrainRow { block: 1000, netuid: 7, drained_rao: 150 }]);
        assert_eq!((r.accruals, r.zero_accruals), (2, 0));
        assert!(r.no_accrual.is_empty());
    }

    #[test]
    fn zero_accrual_is_not_a_drain() {
        // netuid 9 accrues 0 on 0 pending (0 -> 0) before the phase mark: not a drain.
        let evs = [w(9, 0, 0), Ev::PhaseMark];
        let r = analyze_block(1001, &evs, &[]);
        assert!(r.errors.is_empty(), "{:?}", r.errors);
        assert!(r.drains.is_empty());
        assert_eq!(r.zero_accruals, 1);
    }

    #[test]
    fn drain_without_accrual_and_remove() {
        // A subnet outside the emit set: no accrual write; its drain is a remove of 42.
        let evs = [Ev::PhaseMark, Ev::Write { item: VALIDATOR, netuid: 57, old: 42, new: 0, removed: true }];
        let r = analyze_block(1002, &evs, &[57]);
        assert!(r.errors.is_empty(), "{:?}", r.errors);
        assert_eq!(r.drains, vec![DrainRow { block: 1002, netuid: 57, drained_rao: 42 }]);
        assert_eq!(r.no_accrual, vec![57]);
    }

    #[test]
    fn check_failures() {
        // Nonzero write in the drain phase: the zero-write rule rejects it even when
        // LastMechansimStepBlock says netuid 3 stepped (that check then fails too).
        let e = analyze_block(1, &[Ev::PhaseMark, w(3, 5, 6)], &[3]).errors;
        assert!(e.iter().any(|x| x.contains("is not a zero write")), "{e:?}");
        assert_eq!(e.len(), 2, "{e:?}");
        // Accrual that decreases.
        assert_eq!(analyze_block(1, &[w(3, 6, 5)], &[]).errors.len(), 1);
        // Drained value differs from the accrual's new value.
        assert_eq!(analyze_block(1, &[w(3, 5, 6), Ev::PhaseMark, w(3, 7, 0)], &[3]).errors.len(), 1);
        // A drain with no LastMechansimStepBlock == t, and a step with no drain.
        assert_eq!(analyze_block(1, &[w(3, 5, 6), Ev::PhaseMark, w(3, 6, 0)], &[]).errors.len(), 1);
        assert_eq!(analyze_block(1, &[w(3, 5, 6), Ev::PhaseMark], &[3]).errors.len(), 1);
        // Unexpected access.
        assert_eq!(analyze_block(1, &[Ev::Unexpected("x".into())], &[]).errors.len(), 1);
    }

    #[test]
    fn trace_records_and_rolls_back() {
        let pve = [1u8; 32].to_vec();
        let bsls = [2u8; 32].to_vec();
        let mut tr = Trace::new(pve.clone(), bsls.clone());
        let key = |p: &[u8], n: u16| [p.to_vec(), n.to_le_bytes().to_vec()].concat();
        tr.on_write(&key(&pve, 4), Some(Some(10u64.to_le_bytes().to_vec())), Some(&15u64.to_le_bytes()));
        // A write inside a rolled-back transaction is dropped with its phase mark; a committed
        // nested transaction keeps its events.
        tr.tx_start();
        tr.on_write(&key(&bsls, 4), None, Some(&1u64.to_le_bytes()));
        assert_eq!(tr.evs.len(), 2);
        tr.tx_rollback();
        tr.tx_start();
        tr.tx_commit();
        tr.on_write(&key(&bsls, 4), None, Some(&1u64.to_le_bytes()));
        tr.on_write(&key(&bsls, 5), None, Some(&1u64.to_le_bytes()));
        tr.on_write(&key(&pve, 4), Some(Some(15u64.to_le_bytes().to_vec())), Some(&0u64.to_le_bytes()));
        let (evs, open) = tr.take();
        assert_eq!(open, 0);
        assert_eq!(tr.rolled_back, 1);
        assert_eq!(evs, vec![w(4, 10, 15), Ev::PhaseMark, w(4, 15, 0)]);
        // A value that is not 8 bytes is unexpected.
        tr.on_write(&key(&pve, 4), Some(None), Some(&[0u8; 4]));
        assert!(matches!(tr.take().0[..], [Ev::Unexpected(_)]));
    }

    #[test]
    fn accrual_phase_remove_is_an_error() {
        // A remove before the phase mark is never an accrual, even when the value was 0.
        let rm = Ev::Write { item: VALIDATOR, netuid: 3, old: 0, new: 0, removed: true };
        let e = analyze_block(1, &[rm, Ev::PhaseMark], &[]).errors;
        assert_eq!(e.len(), 1, "{e:?}");
        assert!(e[0].contains("accrual-phase write 0 -> 0 removed=true"), "{e:?}");
    }

    #[test]
    fn items_are_analyzed_apart() {
        // Server (item 1) and root (item 2) writes of netuid 7 in one block: each item's drain
        // is its own accrual's new value; the validator item sees no write of netuid 7.
        let s = |old, new| Ev::Write { item: SERVER, netuid: 7, old, new, removed: false };
        let r = |old, new| Ev::Write { item: ROOT, netuid: 7, old, new, removed: false };
        let evs = [s(0, 11), r(5, 9), Ev::PhaseMark, s(11, 0), r(9, 0)];
        let srv = analyze_item(50, &evs, &[7], SERVER, "PendingServerEmission");
        assert!(srv.errors.is_empty(), "{:?}", srv.errors);
        assert_eq!(srv.drains, vec![DrainRow { block: 50, netuid: 7, drained_rao: 11 }]);
        assert_eq!(srv.accrual.get(&7), Some(&(0, 11)));
        let root = analyze_item(50, &evs, &[7], ROOT, "PendingRootAlphaDivs");
        assert!(root.errors.is_empty(), "{:?}", root.errors);
        assert_eq!(root.drains, vec![DrainRow { block: 50, netuid: 7, drained_rao: 9 }]);
        // The validator item saw no drain of netuid 7, yet it stepped: an error.
        assert_eq!(analyze_block(50, &evs, &[7]).errors.len(), 1);
    }

    #[test]
    fn drains_must_match_epochs_per_netuid() {
        let m = |v: &[(u16, u64)]| v.iter().copied().collect::<BTreeMap<u16, u64>>();
        assert!(drains_vs_epochs(&m(&[(1, 3), (2, 1)]), &m(&[(1, 3), (2, 1)])).is_empty());
        // An observer that saw nothing (never wired) against epochs that ran.
        let e = drains_vs_epochs(&m(&[]), &m(&[(1, 3), (2, 1)]));
        assert_eq!(e, vec!["netuid 1: 0 drain(s) seen, 3 epoch(s) ran", "netuid 2: 0 drain(s) seen, 1 epoch(s) ran"]);
        assert_eq!(drains_vs_epochs(&m(&[(4, 1)]), &m(&[])).len(), 1);
    }

    /// DrainExt over a real (empty) TestExternalities: every write path of a watched key is
    /// recorded with the old value read from the inner ext; other keys are not.
    #[test]
    fn drain_ext_records_set_clear_and_place() {
        let watched = [9u8; 32].to_vec();
        let bsls = [8u8; 32].to_vec();
        let key = |n: u16| [watched.clone(), n.to_le_bytes().to_vec()].concat();
        let tr = RefCell::new(Trace::with_items(
            vec![Watched { name: "W", prefix: watched.clone(), key_len: 34 }],
            bsls.clone(),
        ));
        let mut t = sp_io::TestExternalities::new_empty();
        let mut e = t.ext();
        let mut de = DrainExt { inner: &mut e, tr: &tr, rl: None };
        // An absent key: its old value reads as 0.
        de.set_storage(key(1), 40u64.to_le_bytes().to_vec());
        de.set_storage(key(1), 45u64.to_le_bytes().to_vec());
        de.set_storage([bsls.clone(), vec![1, 0]].concat(), 1u64.to_le_bytes().to_vec());
        // A clear (StorageMap::remove) and a place of None are removes of the old value.
        de.clear_storage(&key(1));
        de.set_storage(key(2), 7u64.to_le_bytes().to_vec());
        de.place_storage(key(2), None);
        // An unwatched key is not recorded.
        de.set_storage([7u8; 34].to_vec(), vec![1]);
        let (evs, open) = tr.borrow_mut().take();
        assert_eq!(open, 0);
        let wr = |netuid, old, new, removed| Ev::Write { item: 0, netuid, old, new, removed };
        assert_eq!(
            evs,
            vec![
                wr(1, 0, 40, false),
                wr(1, 40, 45, false),
                Ev::PhaseMark,
                wr(1, 45, 0, true),
                wr(2, 0, 7, false),
                wr(2, 7, 0, true),
            ]
        );
        // The writes reached the inner ext.
        assert_eq!(de.storage(&key(1)), None);
        assert_eq!(de.storage(&[7u8; 34]), Some(vec![1]));
    }

    #[test]
    fn read_log_counts_only_unseeded_reads() {
        let seeded: HashSet<Vec<u8>> = [vec![1u8; 34], vec![2u8; 34]].into_iter().collect();
        let full = vec![[3u8; 32].to_vec()];
        let mut rl = ReadLog::new(seeded, full, 100, 10);
        rl.on_read(&[5u8; 34]); // off: not counted
        rl.on = true;
        rl.on_read(&[1u8; 34]); // in the seed
        rl.on_read(&[3u8; 40]); // under a prefix read in full
        rl.block = 101;
        rl.on_read(&[5u8; 34]);
        rl.on_read(&[5u8; 34]);
        rl.block = 112;
        rl.on_read(&[5u8; 33]);
        rl.on_write(&[6u8; 34]);
        rl.on_read(&[6u8; 34]); // written by the run first
        rl.on_clear_prefix(&[4u8; 32]);
        rl.on_read(&[4u8; 36]); // cleared by the run
        rl.on_iter(&[5u8; 32]);
        rl.on_iter(&[3u8; 32]); // a full prefix: not counted
        assert_eq!(rl.items.len(), 1);
        let it = &rl.items[&[5u8; 32].to_vec()];
        assert_eq!((it.reads, it.keys.len(), it.first_block, it.last_block, it.iters), (3, 2, 101, 112, 1));
        assert_eq!(it.by_range.iter().map(|(a, b)| (*a, *b)).collect::<Vec<_>>(), vec![(100, 2), (110, 1)]);
    }
}
