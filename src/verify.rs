//! `verify`: re-execute real blocks natively from their parent's state and compare with the chain.
//!
//! For block N:
//!  1. state = the node's state at N-1 (read on demand);
//!  2. run the block exactly as an author/importer does: `Executive::initialize_block` (all
//!     `on_initialize` hooks: subtensor's `block_step` = coinbase, epochs, ...), every extrinsic
//!     of N through `Executive::apply_extrinsic`, then `Executive::finalize_block` (`on_idle`,
//!     `on_finalize`);
//!  3. compare every storage key the run wrote with the chain's value at N (byte for byte),
//!     the events of each phase (hooks / each extrinsic / finalization) with `System::Events`
//!     at N, and the post-state trie root (computed from a read proof at N-1 plus our changes)
//!     with N's header `state_root`.
//!
//! The root equality proves that no key the chain changed was missed: the whole state after
//! our native run is the chain's state at N.

use crate::backend::Store;
use crate::names::Names;
use crate::rpc::Rpc;
use crate::sim::{self, Chain};
use codec::{Decode, Encode};
use node_subtensor_runtime::{Executive, RuntimeEvent, UncheckedExtrinsic};
use serde::Serialize;
use sp_core::H256;
use std::collections::BTreeMap;
use std::time::Instant;

type Records = Vec<frame_system::EventRecord<RuntimeEvent, H256>>;

#[derive(Serialize, Default, Debug)]
pub struct BlockReport {
    pub block: u32,
    pub hash: String,
    pub extrinsics: usize,
    pub keys_written: usize,
    pub keys_written_by_hooks: usize,
    pub keys_equal: usize,
    pub keys_different: Vec<String>,
    pub events: usize,
    pub hook_events: usize,
    pub events_equal: bool,
    pub event_mismatch: Option<String>,
    pub hook_records_equal: bool,
    /// Subnets whose coinbase/epoch storage (all SubtensorModule keys ending in the netuid)
    /// were written by the hooks.
    pub subnets_touched_by_hooks: usize,
    pub state_root_chain: String,
    pub state_root_native: Option<String>,
    pub state_root_equal: Option<bool>,
    pub state_root_note: Option<String>,
    /// Batched prefetch of the keys the previous block read (0 for the first block).
    pub prefetch_s: f64,
    /// Time waiting for the node during execution (includes the prefetch).
    pub read_s: f64,
    pub exec_s: f64,
    pub compare_s: f64,
    pub node_posts: u64,
    pub pass: bool,
}

fn phase_name(p: &frame_system::Phase) -> String {
    match p {
        frame_system::Phase::Initialization => "hooks".into(),
        frame_system::Phase::ApplyExtrinsic(i) => format!("extrinsic {i}"),
        frame_system::Phase::Finalization => "finalization".into(),
    }
}

pub fn verify_block(
    rpc: &Rpc,
    number: u32,
    names: &Names,
    root_check: bool,
    warm: Option<&Store>,
) -> Result<(BlockReport, Store), String> {
    let posts0 = rpc.stats.snapshot().0;
    let hash = rpc.block_hash(number as u64)?.ok_or_else(|| format!("block {number} unknown to the node"))?;
    let (header, xts) = rpc.block(hash)?;
    let parent = header.parent_hash;
    let parent_header = rpc.header(parent)?;
    let mut rep = BlockReport {
        block: number,
        hash: crate::rpc::hex_h256(&hash),
        extrinsics: xts.len(),
        state_root_chain: crate::rpc::hex_h256(&header.state_root),
        ..Default::default()
    };

    let mut uxts = Vec::with_capacity(xts.len());
    for (i, x) in xts.iter().enumerate() {
        uxts.push(UncheckedExtrinsic::decode(&mut &x[..]).map_err(|e| format!("extrinsic {i} does not decode: {e}"))?);
    }

    let micros0 = rpc.stats.snapshot().3;
    let t0 = Instant::now();
    let t_pre = Instant::now();
    let mut store = match warm {
        Some(w) => w.prefetch_for(parent)?,
        None => Store::new(Some(rpc.clone()), parent),
    };
    let prefetch_s = t_pre.elapsed().as_secs_f64();
    if root_check {
        store.root_of_at = Some(parent_header.state_root);
    }
    let mut chain = Chain::new(store);
    let exec_header = sim::exec_header(number, parent, sim::pre_digest(&header));
    // Phase 1: hooks.
    chain.run_batched(crate::sim::SPEC_ROUNDS, || Executive::initialize_block(&exec_header))?;
    let hook_changes = chain.changes();
    rep.keys_written_by_hooks = hook_changes.len();
    let st_prefix = sp_core::twox_128(b"SubtensorModule");
    let mut touched = std::collections::BTreeSet::new();
    for (k, _) in &hook_changes {
        if k.starts_with(&st_prefix) && k.len() == 34 {
            touched.insert(u16::from_le_bytes([k[32], k[33]]));
        }
    }
    rep.subnets_touched_by_hooks = touched.len();
    // Phase 2 and 3: extrinsics and finalization.
    let results = chain.run_batched(crate::sim::SPEC_ROUNDS, || {
        let mut out = Vec::new();
        for x in uxts.iter().cloned() {
            out.push(Executive::apply_extrinsic(x));
        }
        let h = Executive::finalize_block();
        (out, h)
    })?;
    for (i, r) in results.0.iter().enumerate() {
        if r.is_err() {
            return Err(format!("extrinsic {i} was invalid in the native run: {r:?} (0x{})", hex::encode(&xts[i][..xts[i].len().min(200)])));
        }
    }
    let exec_total = t0.elapsed().as_secs_f64();
    let (posts_exec, _, _, micros) = rpc.stats.snapshot();
    let _ = posts_exec;
    rep.read_s = (micros - micros0) as f64 / 1e6;
    rep.prefetch_s = prefetch_s;
    rep.exec_s = (exec_total - rep.read_s).max(0.0);

    // Compare written keys with the chain at N.
    let t1 = Instant::now();
    let changes = chain.changes();
    if !chain.child_changes().is_empty() {
        rep.state_root_note = Some("block changed child tries; root check skipped".into());
    }
    rep.keys_written = changes.len();
    let keys: Vec<Vec<u8>> = changes.iter().map(|(k, _)| k.clone()).collect();
    let on_chain = rpc.storage_many(&keys, hash, crate::backend::KEYS_PER_CALL)?;
    let mut by_item: BTreeMap<String, usize> = BTreeMap::new();
    for ((k, ours), theirs) in changes.iter().zip(on_chain.iter()) {
        if ours == theirs {
            rep.keys_equal += 1;
        } else {
            *by_item.entry(names.of(k)).or_default() += 1;
            if rep.keys_different.len() < 20 {
                rep.keys_different.push(format!(
                    "{} key=0x{} native={} chain={}",
                    names.of(k),
                    hex::encode(k),
                    ours.as_ref().map(|v| format!("0x{}", hex::encode(&v[..v.len().min(64)]))).unwrap_or("none".into()),
                    theirs.as_ref().map(|v| format!("0x{}", hex::encode(&v[..v.len().min(64)]))).unwrap_or("none".into()),
                ));
            }
        }
    }
    if !by_item.is_empty() {
        rep.keys_different.insert(0, format!("by item: {by_item:?}"));
    }

    // Events, phase by phase.
    let events_key = [sp_core::twox_128(b"System"), sp_core::twox_128(b"Events")].concat();
    let ours_ev: Records = changes
        .iter()
        .find(|(k, _)| *k == events_key)
        .and_then(|(_, v)| v.clone())
        .map(|v| Records::decode(&mut &v[..]).unwrap_or_default())
        .unwrap_or_default();
    let theirs_ev: Records = rpc
        .storage_many(&[events_key.clone()], hash, 1)?
        .pop()
        .flatten()
        .map(|v| Records::decode(&mut &v[..]).unwrap_or_default())
        .unwrap_or_default();
    rep.events = theirs_ev.len();
    rep.hook_events = theirs_ev.iter().filter(|e| e.phase == frame_system::Phase::Initialization).count();
    let ours_hook: Vec<_> = ours_ev.iter().filter(|e| e.phase == frame_system::Phase::Initialization).collect();
    let theirs_hook: Vec<_> = theirs_ev.iter().filter(|e| e.phase == frame_system::Phase::Initialization).collect();
    rep.hook_records_equal = ours_hook.len() == theirs_hook.len()
        && ours_hook.iter().zip(theirs_hook.iter()).all(|(a, b)| a.encode() == b.encode());
    rep.events_equal = ours_ev.encode() == theirs_ev.encode();
    if !rep.events_equal {
        let n = ours_ev.len().max(theirs_ev.len());
        for i in 0..n {
            let a = ours_ev.get(i);
            let b = theirs_ev.get(i);
            if a.map(|x| x.encode()) != b.map(|x| x.encode()) {
                rep.event_mismatch = Some(format!(
                    "record {i} ({}): native {:?} / chain {:?}",
                    b.or(a).map(|x| phase_name(&x.phase)).unwrap_or_default(),
                    a.map(|x| &x.event),
                    b.map(|x| &x.event)
                ));
                break;
            }
        }
    }

    if root_check && rep.state_root_note.is_none() {
        // The header `Executive::finalize_block` returned carries the root the runtime asked for
        // through `sp_io::storage::root`, computed by the backend from read proofs.
        let root = results.1.state_root;
        rep.state_root_native = Some(crate::rpc::hex_h256(&root));
        rep.state_root_equal = Some(root == header.state_root);
    }
    rep.compare_s = t1.elapsed().as_secs_f64();
    rep.node_posts = rpc.stats.snapshot().0 - posts0;
    rep.pass = rep.keys_different.is_empty()
        && rep.events_equal
        && rep.hook_records_equal
        && rep.state_root_equal.unwrap_or(true);
    let store = std::mem::take(&mut *chain.backend.store.borrow_mut());
    Ok((rep, store))
}

