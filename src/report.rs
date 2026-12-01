//! Output: the dtaostats.json document and diagnostics.

use std::{collections::BTreeMap, io::Write, path::Path};

use frame_support::traits::StorageInfoTrait;
use node_subtensor_runtime::AllPalletsWithSystem;
use serde_json::{Map, Value, json};

use crate::{metrics::Snapshot, sim::Forecast};

/// JSON number, or null for NaN/inf (JSON has no representation for those).
fn num(v: f64) -> Value {
    if v.is_finite() { json!(v) } else { Value::Null }
}

fn ratio(a: f64, b: f64) -> f64 {
    if b > 0.0 { a / b } else { f64::NAN }
}

/// The document served as dtaostats.json: `time`, `block`, then one `snNN` object per
/// subnet. The first 15 keys are those of the original site, same names and units;
/// the rest are additions a frontend may ignore.
pub fn dtaostats_json(s: &Snapshot, forecast: Option<&Forecast>) -> Value {
    let mut doc = Map::new();
    doc.insert("time".into(), json!(s.time));
    doc.insert("block".into(), json!(s.block));
    for n in &s.subnets {
        let held = n.alpha_held();
        let mut o = Map::new();
        let mut put = |k: &str, v: Value| {
            o.insert(k.to_string(), v);
        };
        put("price", num(n.price));
        put("trading_price", num(n.spot));
        put("low_price", num(n.low_price));
        put("tao_in", num(n.tao_in));
        put("alpha_in", num(n.alpha_in));
        put("alpha_out", num(n.alpha_out));
        put("alpha_held", num(held));
        put("alpha_burned", num((n.alpha_out - held).max(0.0)));
        put("alpha_ratio", num(ratio(n.alpha_in, held)));
        put("tao_locked", num(n.tao_locked));
        put("tao_dereg_excess", num(n.tao_dereg_excess));
        put("liq_price", num(ratio(n.tao_in, n.dereg_base)));
        put("root_prop", num(n.root_prop));
        let f = forecast.and_then(|f| f.subnets.get(&n.netuid));
        put("yield_4wpct", f.map_or(Value::Null, |f| num(100.0 * f.est_yield_4w)));
        put("burnpct", num(n.burn_fraction()));
        // --- additions ---
        put("registered_at", json!(n.registered_at));
        put("moving_price", num(n.moving_price));
        put("alpha_staked", num(n.alpha_staked));
        put("alpha_protocol", num(n.alpha_protocol));
        put("alpha_pending", num(n.alpha_pending));
        put("miner_burn", num(100.0 * n.miner_burned));
        put("emitting", json!(n.emitting));
        put("dereg_unfavorable", json!(n.dereg_unfavorable));
        put(
            "emission_split",
            json!(
                ["burn", "recycle", "owner", "validator", "miner"]
                    .iter()
                    .zip(n.split)
                    .map(|(k, v)| (k.to_string(), num(v)))
                    .collect::<Map<_, _>>()
            ),
        );
        if let Some(f) = f {
            for (day, y) in &f.yield_pct {
                put(&format!("yield_{day}d"), num(*y));
            }
            for (day, d) in &f.price_drop_pct {
                put(&format!("price_drop_{day}d"), num(*d));
            }
            put("net_yield_per_4week", num(100.0 * f.net_yield_4w));
            put("est_yield_per_4week", num(100.0 * f.est_yield_4w));
        }
        doc.insert(format!("sn{}", n.netuid), Value::Object(o));
    }
    Value::Object(doc)
}

/// Write atomically (temp file + rename) so a web server never serves half a file.
pub fn write(path: &Path, doc: &Value) -> Result<(), String> {
    let text = serde_json::to_string(doc).map_err(|e| e.to_string())?;
    if path == Path::new("-") {
        println!("{text}");
        return Ok(());
    }
    let tmp = path.with_extension("json.tmp");
    std::fs::File::create(&tmp)
        .and_then(|mut f| f.write_all(text.as_bytes()))
        .and_then(|_| std::fs::rename(&tmp, path))
        .map_err(|e| format!("writing {}: {e}", path.display()))?;
    log::info!("wrote {}", path.display());
    Ok(())
}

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
