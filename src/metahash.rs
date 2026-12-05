//! The RFC-78 metadata hash that `frame-metadata-hash-extension` (CheckMetadataHash) needs.
//!
//! The official runtime is built with `metadata-hash`, which bakes this hash in at compile time
//! (`RUNTIME_METADATA_HASH`). Our native build has no wasm step, so `scripts/build.sh` builds once,
//! asks this binary for the hash of the runtime's own metadata, and builds again with it set.
//! Without it, signed transactions in mode `Enabled` fail with `CannotLookup` (only `verify`
//! replays transactions; the statistics never need it).

use codec::{Decode, Encode};

pub fn compute() -> Result<[u8; 32], String> {
    use node_subtensor_runtime::{Runtime, VERSION};
    let bytes = Runtime::metadata_at_version(15).ok_or("no metadata V15")?;
    let bytes: Vec<u8> = bytes.encode();
    let bytes = Vec::<u8>::decode(&mut &bytes[..]).map_err(|e| e.to_string())?;
    let meta = frame_metadata::RuntimeMetadataPrefixed::decode(&mut &bytes[..]).map_err(|e| e.to_string())?.1;
    let extra = merkleized_metadata::ExtraInfo {
        spec_version: VERSION.spec_version,
        spec_name: VERSION.spec_name.to_string(),
        base58_prefix: 42,
        decimals: 9,
        token_symbol: "TAO".into(),
    };
    Ok(merkleized_metadata::generate_metadata_digest(&meta, extra).map_err(|e| e.to_string())?.hash())
}

/// The hash compiled into this binary, if any.
pub fn compiled() -> Option<&'static str> {
    option_env!("RUNTIME_METADATA_HASH")
}
