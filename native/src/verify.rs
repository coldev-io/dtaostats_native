//! Simulate block N from the state at N-1 and compare, byte for byte, the storage the
//! runtime writes before any transaction with what the chain stored at N. User
//! transactions run after `on_initialize` and do not touch these items, so with the
//! same runtime and the same state they must be identical.

use crate::remote::{Backend, RemoteExt};
use crate::rpc::Rpc;
use crate::sim::Sim;
use frame_support::storage::generator::StorageMap as _;
use node_subtensor_runtime::Runtime;
use pallet_subtensor as st;
use subtensor_runtime_common::NetUid;

type KeyFn = fn(NetUid) -> Vec<u8>;

/// (name, key of the item for a subnet)
fn items() -> Vec<(&'static str, KeyFn)> {
    vec![
        ("SubnetTaoInEmission", |n| {
            st::SubnetTaoInEmission::<Runtime>::storage_map_final_key(n)
        }),
        ("SubnetAlphaInEmission", |n| {
            st::SubnetAlphaInEmission::<Runtime>::storage_map_final_key(n)
        }),
        ("SubnetAlphaOutEmission", |n| {
            st::SubnetAlphaOutEmission::<Runtime>::storage_map_final_key(n)
        }),
        ("SubnetExcessTao", |n| {
            st::SubnetExcessTao::<Runtime>::storage_map_final_key(n)
        }),
        ("SubnetMovingPrice", |n| {
            st::SubnetMovingPrice::<Runtime>::storage_map_final_key(n)
        }),
        ("SubnetProtocolAlpha", |n| {
            st::SubnetProtocolAlpha::<Runtime>::storage_map_final_key(n)
        }),
        ("PendingServerEmission", |n| {
            st::PendingServerEmission::<Runtime>::storage_map_final_key(n)
        }),
        ("PendingValidatorEmission", |n| {
            st::PendingValidatorEmission::<Runtime>::storage_map_final_key(n)
        }),
        ("PendingRootAlphaDivs", |n| {
            st::PendingRootAlphaDivs::<Runtime>::storage_map_final_key(n)
        }),
        ("PendingOwnerCut", |n| {
            st::PendingOwnerCut::<Runtime>::storage_map_final_key(n)
        }),
        ("RootProp", |n| st::RootProp::<Runtime>::storage_map_final_key(n)),
        ("MinerBurned", |n| st::MinerBurned::<Runtime>::storage_map_final_key(n)),
        ("LastEpochBlock", |n| {
            st::LastEpochBlock::<Runtime>::storage_map_final_key(n)
        }),
    ]
}

pub fn run(node: &str, block: Option<u64>) -> Result<i32, String> {
    let rpc = Rpc::new(node);
    let n = match block {
        Some(b) => b,
        None => rpc.finalized_head()?.0,
    };
    let parent = rpc.block_hash(n - 1)?;
    let at = rpc.block_hash(n)?;
    // No emulated actors: only what the chain itself does before transactions.
    let mut sim = Sim::new(RemoteExt::new(Backend::new(Rpc::new(node), parent)), n - 1, false)?;
    sim.step()?;
    let netuids: Vec<NetUid> = sim.ext.run(|| {
        st::NetworksAdded::<Runtime>::iter()
            .filter(|(n, a)| *a && !n.is_root())
            .map(|(n, _)| n)
            .collect()
    })?;
    println!(
        "block {n}: simulated from {} on {} subnets with the runtime (spec {})",
        n - 1,
        netuids.len(),
        node_subtensor_runtime::VERSION.spec_version
    );
    let mut all_ok = true;
    for (name, key) in items() {
        let keys: Vec<Vec<u8>> = netuids.iter().map(|&n| key(n)).collect();
        let ours: Vec<Option<Vec<u8>>> = sim.ext.run(|| {
            keys.iter()
                .map(|k| sp_io::storage::get(k).map(|b| b.to_vec()))
                .collect()
        })?;
        let chain = rpc.storage(&keys, &at)?;
        let diff: Vec<u16> = netuids
            .iter()
            .zip(ours.iter().zip(&chain))
            .filter(|(_, (a, b))| a != b)
            .map(|(n, _)| u16::from(*n))
            .collect();
        all_ok &= diff.is_empty();
        println!(
            "  {name:26} {:3}/{} identical{}",
            keys.len() - diff.len(),
            keys.len(),
            if diff.is_empty() {
                String::new()
            } else {
                format!("  differ: sn{:?}", diff)
            }
        );
    }
    Ok(if all_ok { 0 } else { 1 })
}
