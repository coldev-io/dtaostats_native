//! Running subtensor's runtime natively on remote state.
//!
//! `Chain` = an `sp_state_machine::OverlayedChanges` (the node's own change overlay with nested
//! transactions and storage appends) over a `RemoteBackend`. Inside `Chain::run` the runtime's
//! code is called directly (`Executive`, pallet functions, storage getters); every `sp_io` call
//! lands in `sp_state_machine::Ext`, exactly as when the node executes the runtime natively.

use crate::backend::{RemoteBackend, Store};
use codec::Encode;
use node_subtensor_runtime::{Executive, Header, Runtime, RuntimeCall, UncheckedExtrinsic};
use sp_core::H256;
use sp_runtime::{
    traits::{BlakeTwo256, Hash as _, Header as _},
    Digest, DigestItem,
};
use sp_state_machine::{Ext, OverlayedChanges};

thread_local! {
    /// Set during speculative runs, whose panics (on made-up absent values) are expected.
    static SPECULATING: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// True inside a speculative run (its runtime log lines are noise).
pub fn speculating() -> bool {
    SPECULATING.with(|s| s.get())
}

/// Install a panic hook that stays quiet for panics inside speculative runs.
pub fn install_panic_hook() {
    let default = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        if !SPECULATING.with(|s| s.get()) {
            default(info);
        }
    }));
}

/// Speculative rounds per block before falling back to one-by-one reads.
pub const SPEC_ROUNDS: usize = 40;

pub type Changes = Vec<(Vec<u8>, Option<Vec<u8>>)>;

pub struct Chain {
    pub backend: RemoteBackend,
    pub overlay: OverlayedChanges<BlakeTwo256>,
}

/// Aura slot duration of finney (ms).
pub const SLOT_MS: u64 = 12_000;

impl Chain {
    pub fn new(store: Store) -> Self {
        Chain { backend: RemoteBackend::new(store), overlay: OverlayedChanges::default() }
    }

    /// Run `f` with this chain's state as the externalities of the runtime.
    /// Node errors inside the runtime surface as panics in `Ext`; they are returned as `Err`.
    pub fn run<R>(&mut self, f: impl FnOnce() -> R) -> Result<R, String> {
        let base = self.overlay.transaction_depth();
        let overlay = &mut self.overlay;
        let backend = &self.backend;
        let _ = overlay.enter_runtime();
        let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let mut ext = Ext::new(overlay, backend, None);
            sp_externalities::set_and_run_with_externalities(&mut ext, f)
        }));
        // A panic can leave runtime transactions open; close them so the overlay stays usable.
        while self.overlay.transaction_depth() > base {
            let _ = self.overlay.rollback_transaction();
        }
        let _ = self.overlay.exit_runtime();
        res.map_err(|p| {
            if let Some(s) = p.downcast_ref::<String>() {
                s.clone()
            } else if let Some(s) = p.downcast_ref::<&str>() {
                s.to_string()
            } else {
                "runtime panicked".to_string()
            }
        })
    }

    /// Like `run`, but first runs `f` speculatively: reads the cache cannot answer are recorded
    /// (and treated as absent) instead of fetched one by one, fetched together in batched calls,
    /// and `f` runs again, until a run needs nothing new (that run's result is kept: it read only
    /// real values) or `rounds` is used up (then a normal run fetches the rest one by one).
    /// With a warm cache the first speculative run already reads nothing new: no extra cost.
    pub fn run_batched<R>(&mut self, rounds: usize, f: impl Fn() -> R) -> Result<R, String> {
        let can = self.backend.store.borrow().rpc.is_some() && !self.backend.store.borrow().sealed;
        if can {
            for round in 0..rounds {
                self.backend.store.borrow_mut().speculative = true;
                self.overlay.start_transaction();
                SPECULATING.with(|s| s.set(true));
                let r = self.run(&f);
                SPECULATING.with(|s| s.set(false));
                let (misses, faked) = {
                    let mut st = self.backend.store.borrow_mut();
                    st.speculative = false;
                    (st.speculative_misses(), st.take_spec_root_faked())
                };
                if misses == (0, 0) && r.is_ok() && !faked {
                    let _ = self.overlay.commit_transaction();
                    if round > 0 {
                        log::debug!("dtaostats: block read in {} batched rounds", round + 1);
                    }
                    return r;
                }
                log::debug!("dtaostats: speculative round {}: {} keys, {} key pages to fetch", round + 1, misses.0, misses.1);
                let _ = self.overlay.rollback_transaction();
                if misses == (0, 0) {
                    break;
                }
                self.backend.store.borrow_mut().resolve_speculation()?;
            }
        }
        self.run(f)
    }

    /// Top-level changes of the overlay (key, new value or None for a deletion), sorted.
    pub fn changes(&mut self) -> Changes {
        let mut v: Changes =
            self.overlay.changes_mut().map(|(k, val)| (k.clone(), val.value().cloned())).collect();
        v.sort();
        v
    }

    pub fn child_changes(&mut self) -> Vec<(Vec<u8>, Changes)> {
        let mut out = Vec::new();
        for (changes, info) in self.overlay.children_mut() {
            let ck = info.prefixed_storage_key().into_inner();
            let mut v: Changes = changes.map(|(k, val)| (k.clone(), val.value().cloned())).collect();
            v.sort();
            out.push((ck, v));
        }
        out
    }

    /// Fold the overlay into the backend's local layer (after a simulated block).
    pub fn commit(&mut self) {
        let top = self.changes();
        let children = self.child_changes();
        self.backend.store.borrow_mut().commit(top, children);
        self.overlay = OverlayedChanges::default();
    }
}

/// A digest with Aura's pre-runtime slot item, as block authors write it.
pub fn aura_digest(slot: u64) -> Digest {
    Digest { logs: vec![DigestItem::PreRuntime(sp_consensus_aura::AURA_ENGINE_ID, slot.encode())] }
}

/// The digest items the runtime sees while executing a block: the header's digest without seals.
pub fn pre_digest(h: &Header) -> Digest {
    Digest { logs: h.digest.logs.iter().filter(|l| !matches!(l, DigestItem::Seal(..))).cloned().collect() }
}

/// Header for executing a block (state root and extrinsics root are outputs, left zero).
pub fn exec_header(number: u32, parent_hash: H256, digest: Digest) -> Header {
    Header::new(number, Default::default(), Default::default(), parent_hash, digest)
}

pub fn header_hash(h: &Header) -> H256 {
    BlakeTwo256::hash_of(h)
}

/// The timestamp inherent for a slot (Aura requires `now / slot_duration == slot`).
pub fn timestamp_inherent(now_ms: u64) -> UncheckedExtrinsic {
    UncheckedExtrinsic::new_bare(RuntimeCall::Timestamp(pallet_timestamp::Call::set { now: now_ms }))
}

/// Everything a block does around its transactions, for blocks we make up (forecasts).
/// Runs inside `Chain::run`.
pub fn empty_block(number: u32, parent_hash: H256, slot: u64) -> Result<Header, String> {
    let header = exec_header(number, parent_hash, aura_digest(slot));
    Executive::initialize_block(&header);
    let r = Executive::apply_extrinsic(timestamp_inherent(slot.saturating_mul(SLOT_MS)));
    match r {
        Ok(Ok(())) => {}
        other => return Err(format!("timestamp inherent failed: {other:?}")),
    }
    Ok(Executive::finalize_block())
}

/// Current Aura slot stored on chain (runs inside `Chain::run`).
pub fn current_slot() -> u64 {
    *pallet_aura::CurrentSlot::<Runtime>::get()
}

