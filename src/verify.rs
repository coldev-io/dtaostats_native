//! `verify`: start real blocks from their parents' state with the linked runtime and
//! compare what it writes with what the chain stored.
//!
//! A node imports a block in three steps: the hooks (`on_initialize`, where the subtensor
//! block step runs the coinbase, epochs and moving prices), the block's extrinsics, and
//! `on_finalize`. This program only ever needs the first, so that is what is checked.
//! The per-block records of the coinbase are written by the hooks alone and must be
//! identical; other subtensor storage the hooks write can also be changed by the
//! block's extrinsics, so for those the check reports how many values agree.

use std::collections::BTreeMap;
use std::time::Instant;

use frame_support::traits::StorageInfoTrait;
use pallet_subtensor as st;
use sp_externalities::Externalities;
use subtensor_runtime_common::NetUid;

use crate::chain::{self, R};
use crate::ext::Ext;
use crate::rpc::{Node, RpcError};
use crate::store::{ITEM_PREFIX, Store};

type KeyFn = fn(NetUid) -> Vec<u8>;

/// Values only the hooks write: they must equal the chain's to the byte.
const HOOK_RECORDS: &[(&str, KeyFn)] = &[
    ("SubnetTaoInEmission", |n| st::SubnetTaoInEmission::<R>::hashed_key_for(n)),
    ("SubnetAlphaInEmission", |n| st::SubnetAlphaInEmission::<R>::hashed_key_for(n)),
    ("SubnetAlphaOutEmission", |n| st::SubnetAlphaOutEmission::<R>::hashed_key_for(n)),
    ("SubnetExcessTao", |n| st::SubnetExcessTao::<R>::hashed_key_for(n)),
    ("SubnetMovingPrice", |n| st::SubnetMovingPrice::<R>::hashed_key_for(n)),
    ("SubnetFastMovingPrice", |n| st::SubnetFastMovingPrice::<R>::hashed_key_for(n)),
    ("SubnetGammaPrice", |n| st::SubnetGammaPrice::<R>::hashed_key_for(n)),
    ("RootProp", |n| st::RootProp::<R>::hashed_key_for(n)),
    ("PendingServerEmission", |n| st::PendingServerEmission::<R>::hashed_key_for(n)),
    ("PendingValidatorEmission", |n| st::PendingValidatorEmission::<R>::hashed_key_for(n)),
    ("PendingRootAlphaDivs", |n| st::PendingRootAlphaDivs::<R>::hashed_key_for(n)),
    ("PendingOwnerCut", |n| st::PendingOwnerCut::<R>::hashed_key_for(n)),
    ("PendingGammaEmission", |n| st::PendingGammaEmission::<R>::hashed_key_for(n)),
    ("MinerBurned", |n| st::MinerBurned::<R>::hashed_key_for(n)),
    ("LastEpochBlock", |n| st::LastEpochBlock::<R>::hashed_key_for(n)),
];

/// "Pallet::Item" for each storage item prefix of the subtensor and swap pallets.
fn item_names() -> BTreeMap<Vec<u8>, String> {
    let mut infos = st::Pallet::<R>::storage_info();
    infos.extend(pallet_subtensor_swap::Pallet::<R>::storage_info());
    infos
        .into_iter()
        .map(|info| {
            let name = format!("{}::{}", String::from_utf8_lossy(&info.pallet_name), String::from_utf8_lossy(&info.storage_name));
            (info.prefix.to_vec(), name)
        })
        .collect()
}

#[derive(Default)]
struct Tally {
    identical: usize,
    differ: usize,
}

/// Check `count` blocks ending at `last` (the finalized head when `None`). True when every
/// hook record of every subnet is identical.
pub fn run(node: Node, last: Option<u64>, count: u64, whole_item_limit: usize) -> Result<bool, RpcError> {
    let mut node = node;
    let head = match last {
        Some(n) => n,
        None => {
            let hash = node.finalized_head()?;
            chain::header(&mut node, &hash)?.number as u64
        }
    };
    let names = item_names();
    let mut store: Option<Store> = None;
    let mut all_ok = true;
    for number in head + 1 - count..=head {
        let hash = node.block_hash(number)?;
        let header = chain::header(&mut node, &hash)?;
        let parent = format!("{:?}", header.parent_hash);
        let mut s = match store.take() {
            Some(s) => s.moved_to(parent.clone()),
            None => Store::new(node_clone(&node)?, parent.clone(), whole_item_limit),
        };
        let started = Instant::now();
        let before = s.node.usage;
        let (written, records) = {
            let mut ext = Ext::new(&mut s);
            let netuids = ext.execute(|| {
                chain::initialize_block(&header);
                chain::subnets()
            });
            let records: Vec<(&str, NetUid, Vec<u8>, Option<Vec<u8>>)> = netuids
                .iter()
                .flat_map(|&n| HOOK_RECORDS.iter().map(move |(name, key)| (*name, n, key(n))))
                .map(|(name, n, key)| {
                    let ours = ext.storage(&key);
                    (name, n, key, ours)
                })
                .collect();
            (ext.into_changes(), records)
        };
        let seconds = started.elapsed().as_secs_f64();

        // the chain's values at the block, for the records and for every subtensor/swap key written
        let pallets = [sp_core::twox_128(b"SubtensorModule"), sp_core::twox_128(b"Swap")];
        let other: Vec<Vec<u8>> = written.keys().filter(|k| pallets.iter().any(|p| k.starts_with(p))).cloned().collect();
        let record_keys: Vec<Vec<u8>> = records.iter().map(|r| r.2.clone()).collect();
        let chain_records = node.values(&record_keys, &hash)?;
        let chain_other = node.values(&other, &hash)?;

        let mut per_record: BTreeMap<&str, Tally> = BTreeMap::new();
        let mut examples = Vec::new();
        for ((name, netuid, _, ours), theirs) in records.iter().zip(&chain_records) {
            let t = per_record.entry(name).or_default();
            if ours == theirs {
                t.identical += 1;
            } else {
                t.differ += 1;
                if examples.len() < 5 {
                    examples.push(format!("{name} of subnet {netuid}"));
                }
            }
        }
        let mut per_item: BTreeMap<String, Tally> = BTreeMap::new();
        for (key, theirs) in other.iter().zip(&chain_other) {
            let name = names.get(&key[..ITEM_PREFIX.min(key.len())]).cloned().unwrap_or_else(|| "?".into());
            let t = per_item.entry(name).or_default();
            if written.get(key).cloned().flatten() == *theirs {
                t.identical += 1;
            } else {
                t.differ += 1;
            }
        }

        let ok = per_record.values().all(|t| t.differ == 0);
        all_ok &= ok;
        log::info!(
            "verify block {number}: hooks run in {seconds:.1}s on {} values read from the node ({}): {}",
            s.stats.values,
            s.node.usage.since(&before).summary(),
            if ok { "every hook record identical" } else { "MISMATCH" }
        );
        for (name, t) in &per_record {
            log::info!("  {name:<26} {:>3}/{} subnets identical", t.identical, t.identical + t.differ);
        }
        if !examples.is_empty() {
            log::warn!("  differ: {}", examples.join(", "));
        }
        let (same, total) = per_item.values().fold((0, 0), |(a, b), t| (a + t.identical, b + t.identical + t.differ));
        log::info!("  all subtensor and swap values the hooks wrote: {same}/{total} equal the chain's after the whole block");
        for (name, t) in per_item.iter().filter(|(_, t)| t.differ > 0) {
            log::info!("    {name}: {} of {} differ (also changed by the block's extrinsics)", t.differ, t.identical + t.differ);
        }
        store = Some(s);
    }
    Ok(all_ok)
}

fn node_clone(node: &Node) -> Result<Node, RpcError> {
    let mut copy = Node::new(node.url())?;
    copy.min_interval = node.min_interval;
    Ok(copy)
}
