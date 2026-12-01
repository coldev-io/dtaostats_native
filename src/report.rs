//! Output: diagnostics about the loaded state.

use std::collections::BTreeMap;

use frame_support::traits::StorageInfoTrait;
use node_subtensor_runtime::AllPalletsWithSystem;

/// Keys and bytes per storage item of the loaded state (run inside externalities).
pub fn print_storage_stats() {
    let names: BTreeMap<Vec<u8>, String> = AllPalletsWithSystem::storage_info()
        .into_iter()
        .map(|i| {
            let name = format!(
                "{}::{}",
                String::from_utf8_lossy(&i.pallet_name),
                String::from_utf8_lossy(&i.storage_name)
            );
            (i.prefix, name)
        })
        .collect();
    let mut stats: BTreeMap<String, (u64, u64)> = BTreeMap::new();
    let mut key = Vec::new();
    while let Some(next) = sp_io::storage::next_key(&key) {
        let len = sp_io::storage::read(&next, &mut [], 0).unwrap_or_default() as u64;
        let name = next
            .get(..32)
            .and_then(|p| names.get(p).cloned())
            .unwrap_or_else(|| "(other)".into());
        let e = stats.entry(name).or_default();
        e.0 += 1;
        e.1 += len + next.len() as u64;
        key = next;
    }
    let mut rows: Vec<_> = stats.into_iter().collect();
    rows.sort_by_key(|(_, (_, bytes))| std::cmp::Reverse(*bytes));
    for (name, (keys, bytes)) in rows {
        println!("{keys:>10} keys {:>10.1} MB  {name}", bytes as f64 / 1e6);
    }
}
