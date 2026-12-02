//! The drain observer of `run --drain-log`: the validator alpha drained at each epoch.
//!
//! In spec 497, run_coinbase (pallets/subtensor/src/coinbase/run_coinbase.rs) first accrues, for
//! every subnet it emits to, PendingValidatorEmission[n] += the validator slot after root's
//! carve-off (emit_to_subnets, rc:357-397; the write is the mutate at rc:394). Then drain_pending
//! (rc:68) walks every subnet: it first bumps BlocksSinceLastStep[n] (rc:479), and for each subnet
//! whose epoch runs it reads PendingValidatorEmission[n] and writes ZERO (rc:509-510). So the value
//! a zero write overwrites in the drain phase of block t is the validator alpha drained at t.
//!
//! `DrainExt` forwards every Externalities call unchanged to the inner externalities (the shape of
//! S4b's CountExt). For each write to a key under PendingValidatorEmission's 32-byte prefix (set,
//! clear, place) it records (netuid, old value read from the inner ext before the write, new
//! value). The block's first write under BlocksSinceLastStep's prefix marks the start of the drain
//! phase. Writes inside a storage transaction that is rolled back are dropped with it.
//! `analyze_block` turns one block's record into drain rows and checks it.

use sp_core::storage::{ChildInfo, StateVersion, TrackedStorageKey};
use sp_externalities::{Extension, ExtensionStore, Externalities, MultiRemovalResults};
use std::any::{Any, TypeId};
use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};

/// One recorded event, in the order the runtime did it.
#[derive(Clone, Debug, PartialEq)]
pub enum Ev {
    /// A write to PendingValidatorEmission[netuid]. Values in rao; an absent key reads as 0
    /// (ValueQuery, DefaultZeroAlpha); `removed` = the write deleted the key (new = 0).
    Write { netuid: u16, old: u64, new: u64, removed: bool },
    /// The block's first write under BlocksSinceLastStep (drain_pending, rc:479).
    PhaseMark,
    /// Anything else that touches the PendingValidatorEmission prefix (never expected).
    Unexpected(String),
}

/// One drain: block, netuid, the validator alpha drained (rao).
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
    pve: Vec<u8>,
    bsls: Vec<u8>,
    pub evs: Vec<Ev>,
    mark_pos: Option<usize>,
    tx: Vec<usize>,
    pub rolled_back: u64,
}

impl Trace {
    /// `pve`, `bsls`: the 32-byte prefixes of SubtensorModule.PendingValidatorEmission and
    /// SubtensorModule.BlocksSinceLastStep.
    pub fn new(pve: Vec<u8>, bsls: Vec<u8>) -> Self {
        assert!(pve.len() == 32 && bsls.len() == 32, "32-byte item prefixes");
        Trace { pve, bsls, evs: Vec::new(), mark_pos: None, tx: Vec::new(), rolled_back: 0 }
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

    fn on_write(&mut self, key: &[u8], old: Option<Option<Vec<u8>>>, new: Option<&[u8]>) {
        if key.starts_with(&self.pve) {
            let old = old.expect("old value read for a PendingValidatorEmission key");
            let ev = match (key.len(), u64_of(old.as_deref()), u64_of(new)) {
                (34, Some(o), Some(n)) => Ev::Write {
                    netuid: u16::from_le_bytes([key[32], key[33]]),
                    old: o,
                    new: n,
                    removed: new.is_none(),
                },
                (len, o, n) => Ev::Unexpected(format!("write key_len={len} old_ok={} new_ok={}", o.is_some(), n.is_some())),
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
    pub accruals: u32,
    /// Accrual-phase writes that wrote 0 (0 -> 0): a zero accrual, not a drain.
    pub zero_accruals: u32,
    /// Drains whose block had no accrual write for that netuid (subnets outside the emit set:
    /// rc:394 runs over subnets_to_emit_to only, drain_pending over every subnet).
    pub no_accrual: Vec<u16>,
    /// Human-readable trail of each drain: accrual old -> new, drain old -> 0.
    pub trails: Vec<String>,
    pub errors: Vec<String>,
}

/// Classify one block's record. `stepped`: the netuids with LastMechansimStepBlock == t after the
/// step (written for every drained netuid, rc:574). Rules (each failure is an error line):
/// - before the phase mark (accrual phase): one write per netuid at most, new >= old;
/// - after it (drain phase): one write per netuid at most, and it must write zero (or remove):
///   that write is the drain, and the value it overwrites (old) is the drained alpha;
/// - when the netuid also had an accrual in t, the trail is [x -> x+acc] then [x+acc -> 0]:
///   the drain's old value equals the accrual's new value;
/// - the drained netuids equal `stepped`, one to one.
pub fn analyze_block(t: u32, evs: &[Ev], stepped: &[u16]) -> BlockResult {
    let mut r = BlockResult::default();
    let mut drain_phase = false;
    let mut accrual: BTreeMap<u16, (u64, u64)> = BTreeMap::new();
    let mut drained: BTreeSet<u16> = BTreeSet::new();
    for ev in evs {
        match ev {
            Ev::PhaseMark => {
                if drain_phase {
                    r.errors.push(format!("block {t}: second phase mark"));
                }
                drain_phase = true;
            }
            Ev::Unexpected(s) => r.errors.push(format!("block {t}: unexpected PendingValidatorEmission access: {s}")),
            Ev::Write { netuid, old, new, removed } if !drain_phase => {
                if *removed || new < old {
                    r.errors.push(format!("block {t} netuid {netuid}: accrual-phase write {old} -> {new} removed={removed}"));
                }
                if accrual.insert(*netuid, (*old, *new)).is_some() {
                    r.errors.push(format!("block {t} netuid {netuid}: second accrual write"));
                }
                r.accruals += 1;
                if *new == 0 {
                    r.zero_accruals += 1;
                }
            }
            Ev::Write { netuid, old, new, removed } => {
                // The zero-write rule: a drain-phase write of zero (or a remove) is the drain, and
                // the value it overwrites is the drained alpha.
                if *new != 0 {
                    r.errors.push(format!("block {t} netuid {netuid}: drain-phase write {old} -> {new} is not a zero write"));
                    continue;
                }
                if !drained.insert(*netuid) {
                    r.errors.push(format!("block {t} netuid {netuid}: second drain write"));
                    continue;
                }
                let row = DrainRow { block: t, netuid: *netuid, drained_rao: *old };
                match accrual.get(netuid) {
                    Some(&(a_old, a_new)) => {
                        if row.drained_rao != a_new {
                            r.errors.push(format!(
                                "block {t} netuid {netuid}: drained {} != the accrual's new value {a_new}",
                                row.drained_rao
                            ));
                        }
                        r.trails.push(format!(
                            "block={t} netuid={netuid} accrual={a_old}->{a_new} drain={old}->0{} drained_rao={}",
                            if *removed { " (remove)" } else { "" },
                            row.drained_rao
                        ));
                    }
                    None => {
                        r.no_accrual.push(*netuid);
                        r.trails.push(format!(
                            "block={t} netuid={netuid} accrual=none drain={old}->0{} drained_rao={}",
                            if *removed { " (remove)" } else { "" },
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
            "block {t}: drains vs LastMechansimStepBlock == t differ: drained only {only_drain:?}, stepped only {only_step:?}"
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

/// Forwards every Externalities / ExtensionStore call to `inner` unchanged. The only extra work:
/// before a write under one of the two watched prefixes, a read of the old value from `inner`
/// (PendingValidatorEmission only), and a push to `tr`.
pub struct DrainExt<'a> {
    pub inner: &'a mut dyn Externalities,
    pub tr: &'a RefCell<Trace>,
}

impl DrainExt<'_> {
    /// The old value, read from the inner ext before the write; None when the key is not watched.
    fn old_if_pve(&mut self, key: &[u8]) -> Option<Option<Vec<u8>>> {
        let watched = key.starts_with(&self.tr.borrow().pve);
        watched.then(|| self.inner.storage(key))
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
        self.inner.storage(key)
    }
    fn storage_hash(&mut self, key: &[u8]) -> Option<Vec<u8>> {
        self.inner.storage_hash(key)
    }
    fn child_storage_hash(&mut self, child_info: &ChildInfo, key: &[u8]) -> Option<Vec<u8>> {
        self.inner.child_storage_hash(child_info, key)
    }
    fn child_storage(&mut self, child_info: &ChildInfo, key: &[u8]) -> Option<Vec<u8>> {
        self.inner.child_storage(child_info, key)
    }
    fn set_storage(&mut self, key: Vec<u8>, value: Vec<u8>) {
        let old = self.old_if_pve(&key);
        self.tr.borrow_mut().on_write(&key, old, Some(&value));
        self.inner.set_storage(key, value)
    }
    fn set_child_storage(&mut self, child_info: &ChildInfo, key: Vec<u8>, value: Vec<u8>) {
        self.inner.set_child_storage(child_info, key, value)
    }
    fn clear_storage(&mut self, key: &[u8]) {
        let old = self.old_if_pve(key);
        self.tr.borrow_mut().on_write(key, old, None);
        self.inner.clear_storage(key)
    }
    fn clear_child_storage(&mut self, child_info: &ChildInfo, key: &[u8]) {
        self.inner.clear_child_storage(child_info, key)
    }
    fn exists_storage(&mut self, key: &[u8]) -> bool {
        self.inner.exists_storage(key)
    }
    fn exists_child_storage(&mut self, child_info: &ChildInfo, key: &[u8]) -> bool {
        self.inner.exists_child_storage(child_info, key)
    }
    fn next_storage_key(&mut self, key: &[u8]) -> Option<Vec<u8>> {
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
            if prefix[..n] == tr.pve[..n] {
                tr.evs.push(Ev::Unexpected(format!("clear_prefix len={}", prefix.len())));
            }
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
        let old = self.old_if_pve(&key);
        self.tr.borrow_mut().on_write(&key, old, value.as_deref());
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
            if key.starts_with(&tr.pve) {
                tr.evs.push(Ev::Unexpected("storage_append".into()));
            }
        }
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
        Ev::Write { netuid, old, new, removed: false }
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
        let evs = [Ev::PhaseMark, Ev::Write { netuid: 57, old: 42, new: 0, removed: true }];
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
}
