//! Storage key -> "Pallet::Item" names, from the runtime's own metadata.

use codec::{Decode, Encode};
use std::collections::HashMap;

pub struct Names {
    map: HashMap<[u8; 32], String>,
}

impl Names {
    pub fn new() -> Self {
        let mut map = HashMap::new();
        let bytes = node_subtensor_runtime::Runtime::metadata().encode();
        if let Ok(meta) = frame_metadata::RuntimeMetadataPrefixed::decode(&mut &bytes[..]) {
            if let frame_metadata::RuntimeMetadata::V14(m) = meta.1 {
                for p in m.pallets {
                    if let Some(s) = p.storage {
                        let ph = sp_core::twox_128(s.prefix.as_bytes());
                        for e in s.entries {
                            let mut k = [0u8; 32];
                            k[..16].copy_from_slice(&ph);
                            k[16..].copy_from_slice(&sp_core::twox_128(e.name.as_bytes()));
                            map.insert(k, format!("{}::{}", s.prefix, e.name));
                        }
                    }
                }
            }
        }
        Names { map }
    }

    pub fn of(&self, key: &[u8]) -> String {
        if key.starts_with(b":") {
            return String::from_utf8_lossy(key).to_string();
        }
        if key.len() >= 32 {
            let mut k = [0u8; 32];
            k.copy_from_slice(&key[..32]);
            if let Some(n) = self.map.get(&k) {
                return n.clone();
            }
        }
        format!("0x{}", hex::encode(&key[..key.len().min(32)]))
    }
}
