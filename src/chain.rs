//! The runtime linked into this program, and how blocks are started with it.

use codec::Decode;
use node_subtensor_runtime::{Executive, Header, Runtime};
use pallet_subtensor as subtensor;
use sp_runtime::generic::{Digest, DigestItem};
use sp_runtime::traits::Header as _;
use subtensor_runtime_common::NetUid;

use crate::rpc::{Node, RpcError, from_hex};

pub type R = Runtime;
pub type Subtensor = subtensor::Pallet<R>;

/// A block header as the node returns it, decoded into the runtime's type.
pub fn header(node: &mut Node, hash: &str) -> Result<Header, RpcError> {
    let raw = node.header(hash)?;
    let h256 = |field: &str| -> Result<sp_core::H256, RpcError> {
        let bytes = from_hex(raw[field].as_str().unwrap_or_default())?;
        if bytes.len() != 32 {
            return Err(RpcError(format!("header {field}: {} bytes", bytes.len())));
        }
        Ok(sp_core::H256::from_slice(&bytes))
    };
    let number = u32::from_str_radix(raw["number"].as_str().unwrap_or_default().trim_start_matches("0x"), 16)
        .map_err(|e| RpcError(format!("header number: {e}")))?;
    let mut logs = Vec::new();
    for log in raw["digest"]["logs"].as_array().into_iter().flatten() {
        let bytes = from_hex(log.as_str().unwrap_or_default())?;
        logs.push(DigestItem::decode(&mut &bytes[..]).map_err(|e| RpcError(format!("digest item: {e}")))?);
    }
    Ok(Header::new(number, h256("extrinsicsRoot")?, h256("stateRoot")?, h256("parentHash")?, Digest { logs }))
}

/// Start `header`'s block on its parent's state as a node does before it applies the
/// block's extrinsics: `frame_system` records the number, parent and digest (the digest
/// names the block author, who is paid swap fees), then every pallet's `on_initialize`
/// runs, the subtensor block step among them. Must run inside `Ext::execute`.
pub fn initialize_block(header: &Header) {
    Executive::initialize_block(header);
}

/// Every subnet but root, from the runtime's own list.
pub fn subnets() -> Vec<NetUid> {
    Subtensor::get_all_subnet_netuids().into_iter().filter(|n| !n.is_root()).collect()
}
