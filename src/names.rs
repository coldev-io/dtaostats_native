//! Readable names for raw storage keys ("SubtensorModule::Weights"), taken
//! from the runtime's own storage info. Used for logging only.

use std::collections::BTreeMap;
use std::sync::OnceLock;

use frame_support::traits::StorageInfoTrait;
use node_subtensor_runtime::AllPalletsWithSystem;

/// pallet prefix + item prefix (2 × twox128).
const ITEM_PREFIX_LEN: usize = 32;

fn table() -> &'static BTreeMap<Vec<u8>, String> {
    static TABLE: OnceLock<BTreeMap<Vec<u8>, String>> = OnceLock::new();
    TABLE.get_or_init(|| {
        AllPalletsWithSystem::storage_info()
            .into_iter()
            .map(|info| {
                let name = format!(
                    "{}::{}",
                    String::from_utf8_lossy(&info.pallet_name),
                    String::from_utf8_lossy(&info.storage_name)
                );
                (info.prefix, name)
            })
            .collect()
    })
}

/// The storage item `key` belongs to, or the key's first bytes in hex.
pub fn item(key: &[u8]) -> String {
    key.get(..ITEM_PREFIX_LEN)
        .and_then(|prefix| table().get(prefix))
        .cloned()
        .unwrap_or_else(|| format!("0x{}", hex::encode(&key[..key.len().min(ITEM_PREFIX_LEN)])))
}

/// Number of keys per storage item, largest first.
pub fn tally<'a>(keys: impl IntoIterator<Item = &'a Vec<u8>>) -> Vec<(String, usize)> {
    let mut counts: BTreeMap<String, usize> = BTreeMap::new();
    for key in keys {
        *counts.entry(item(key)).or_default() += 1;
    }
    let mut counts: Vec<_> = counts.into_iter().collect();
    counts.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    counts
}

/// "A::X 120, B::Y 40, ... (+3 more)" for a log line.
pub fn summary(counts: &[(String, usize)], shown: usize) -> String {
    let mut parts: Vec<String> = counts.iter().take(shown).map(|(name, n)| format!("{name} {n}")).collect();
    if counts.len() > shown {
        parts.push(format!("(+{} more)", counts.len() - shown));
    }
    parts.join(", ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_runtime_items() {
        let key = [sp_core::twox_128(b"SubtensorModule"), sp_core::twox_128(b"SubnetTAO")].concat();
        assert_eq!(item(&key), "SubtensorModule::SubnetTAO");
        assert!(item(&[0u8; 40]).starts_with("0x00"));
    }

    #[test]
    fn tally_sorts_by_count() {
        let a = [sp_core::twox_128(b"SubtensorModule"), sp_core::twox_128(b"Keys")].concat();
        let b = [sp_core::twox_128(b"SubtensorModule"), sp_core::twox_128(b"Uids")].concat();
        let keys = vec![a.clone(), [a.clone(), vec![1]].concat(), b];
        let counts = tally(&keys);
        assert_eq!(counts[0], ("SubtensorModule::Keys".to_string(), 2));
        assert_eq!(summary(&counts, 1), "SubtensorModule::Keys 2, (+1 more)");
    }
}
