//! The runtime's metadata hash (RFC-78, `CheckMetadataHash`).
//!
//! Wallets sign transactions with `CheckMetadataHash` enabled, which adds the hash of
//! the runtime metadata to the signed payload. The extension reads that hash from the
//! `RUNTIME_METADATA_HASH` variable at compile time; the wasm builder sets it, but we do
//! not build the wasm. So the hash is computed here from the native runtime's own
//! metadata, exactly as `substrate-wasm-builder` does, and `scripts/bump_subtensor.py`
//! writes it into `.cargo/config.toml` before the final build. Without it, importing a
//! block that contains such a transaction fails with `CannotLookup`.

use codec::Decode;
use frame_metadata::RuntimeMetadataPrefixed;
use merkleized_metadata::{ExtraInfo, generate_metadata_digest};
use node_subtensor_runtime::{Runtime, VERSION};

/// Token parameters subtensor passes to `enable_metadata_hash` (runtime/build.rs).
const TOKEN_SYMBOL: &str = "TAO";
const DECIMALS: u8 = 9;

/// Hash compiled into this binary, if any.
pub const COMPILED: Option<&str> = option_env!("RUNTIME_METADATA_HASH");

pub fn compute() -> Result<String, String> {
    let opaque = Runtime::metadata_at_version(15).ok_or("runtime has no metadata V15")?;
    let metadata = RuntimeMetadataPrefixed::decode(&mut &opaque[..])
        .map_err(|e| format!("decoding metadata: {e}"))?
        .1;
    let extra = ExtraInfo {
        spec_version: VERSION.spec_version,
        spec_name: VERSION.spec_name.to_string(),
        base58_prefix: <Runtime as frame_system::Config>::SS58Prefix::get().into(),
        decimals: DECIMALS,
        token_symbol: TOKEN_SYMBOL.into(),
    };
    let digest = generate_metadata_digest(&metadata, extra)?;
    Ok(format!("0x{}", sp_core::hexdisplay::HexDisplay::from(&digest.hash())))
}

/// Refuse to import blocks with a binary that would reject wallet-signed transactions.
pub fn check() -> Result<(), String> {
    let computed = compute()?;
    match COMPILED {
        Some(c) if c.eq_ignore_ascii_case(&computed) => Ok(()),
        other => Err(format!(
            "this build has RUNTIME_METADATA_HASH={other:?}, the runtime's is {computed}: \
             run scripts/bump_subtensor.py (or set it in .cargo/config.toml) and rebuild"
        )),
    }
}
