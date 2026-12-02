//! dtaostats.json / dtaostats.csv: the shape of today's files plus new fields.
//!
//! JSON keeps the top level `time`, `block`, `snNN` and the 15 original keys per
//! subnet, then adds named fields and a `summary`. CSV keeps the original columns
//! in their order (minus the undocumented takeover-model columns), then the new ones.

use std::{fs, io::Write, path::Path};

use serde_json::{Map, Value, json};

use crate::{
    forecast::{BLOCKS_PER_DAY, Outcome},
    measure::{Network, Subnet},
};

/// Forecast results available for a report.
#[derive(Default)]
pub struct Forecasts<'a> {
    pub from_block: Option<u64>,
    pub hold: &'a [Outcome],
    pub sell: &'a [Outcome],
}

fn at(outcomes: &[Outcome], days: u32) -> Option<&Outcome> {
    outcomes.iter().find(|o| o.blocks == days * BLOCKS_PER_DAY)
}

fn price_at(outcome: Option<&Outcome>, netuid: u16) -> Option<f64> {
    outcome?.subnets.iter().find(|s| s.netuid == netuid).map(|s| s.price)
}

/// Percent drop from `now` to `later` (negative: the price rose).
fn drop_pct(now: f64, later: Option<f64>) -> Option<f64> {
    later.filter(|_| now > 0.0).map(|p| (now - p) / now * 100.0)
}

fn yield_pct(outcome: Option<&Outcome>, s: &Subnet) -> Option<f64> {
    let paid = *outcome?.validator_alpha.get(&s.netuid)?;
    (s.alpha_staked > 0.0).then(|| paid / s.alpha_staked * 100.0)
}

fn combine(yield_pct: Option<f64>, drop_pct: Option<f64>) -> Option<f64> {
    Some(((1.0 + yield_pct? / 100.0) * (1.0 - drop_pct? / 100.0) - 1.0) * 100.0)
}

/// Every reported field of one subnet, in output order.
fn subnet_fields(s: &Subnet, f: &Forecasts) -> Vec<(&'static str, Value)> {
    let pool = s.pool();
    let held = s.alpha_held();
    let claims = s.dissolution_claims();
    let liq = if claims > 0.0 { s.tao_in / claims } else { 0.0 };
    let low = pool.low_price(held);
    let eq = pool.equilibrium(claims, s.dissolve_dilutes);
    let pct = |v: f64| if s.price > 0.0 { v / s.price * 100.0 } else { 0.0 };
    let (d1, d7, d28) = (at(f.hold, 1), at(f.hold, 7), at(f.hold, 28));
    let drop = |o| drop_pct(s.price, price_at(o, s.netuid));
    let (y1, y7, y28) = (yield_pct(d1, s), yield_pct(d7, s), yield_pct(at(f.hold, 28), s));
    let drop28_sell = drop_pct(s.price, price_at(at(f.sell, 28), s.netuid));
    let est = combine(y28, drop28_sell);
    vec![
        // the 15 keys of today's dtaostats.json, same meaning
        ("price", json!(s.price)),
        ("trading_price", json!(s.price)),
        ("low_price", json!(low)),
        ("tao_in", json!(s.tao_in)),
        ("alpha_in", json!(s.alpha_in)),
        ("alpha_out", json!(s.alpha_out)),
        ("alpha_held", json!(held)),
        ("alpha_burned", json!(s.alpha_burned())),
        ("alpha_ratio", json!(if held > 0.0 { s.alpha_in / held } else { 0.0 })),
        ("tao_locked", json!(pool.tao_locked(held))),
        ("tao_dereg_excess", json!(if s.dissolve_dilutes { 0.0 } else { pool.dereg_excess(claims) })),
        ("liq_price", json!(liq)),
        ("root_prop", json!(s.root_prop)),
        ("yield_4wpct", json!(est)),
        ("burnpct", json!(s.split[4] * s.miner_burned)),
        // additions
        ("netuid", json!(s.netuid)),
        ("name", json!(s.name)),
        ("symbol", json!(s.symbol)),
        ("registered_at", json!(s.registered_at)),
        ("moving_price", json!(s.moving_price)),
        ("mcap", json!(s.price * (s.alpha_in + held))),
        ("low_pct", json!(pct(low))),
        ("eq_price", json!(eq.map(|e| e.price))),
        ("eq_trade", json!(eq.map(|e| json!({"alpha": e.alpha, "tao": e.tao, "price": e.price})))),
        ("liq_pct", json!(pct(liq))),
        ("alpha_staked", json!(s.alpha_staked)),
        ("alpha_protocol", json!(s.alpha_protocol)),
        ("alpha_pending", json!(s.alpha_pending)),
        ("burned_pct", json!(if s.alpha_out > 0.0 { s.alpha_burned() / s.alpha_out * 100.0 } else { 0.0 })),
        ("yield_day", json!(y1)),
        ("yield_week", json!(y7)),
        ("yield_4w", json!(y28)),
        ("yield_year", json!(y1.map(|y| y * 365.0))),
        ("drop_day", json!(drop(d1))),
        ("drop_week", json!(drop(d7))),
        ("drop_4w", json!(drop(d28))),
        ("drop_4w_sell", json!(drop28_sell)),
        ("net_yield_4w", json!(combine(y28, drop(d28)))),
        ("est_yield_4w", json!(est)),
        ("miner_burn", json!(s.miner_burned * 100.0)),
        ("emission_split", json!({"burn": s.split[0], "recycle": s.split[1], "owner": s.split[2], "validator": s.split[3], "miner": s.split[4], "root": s.root_share, "gamma": s.gamma_share})),
        ("tao_emission", json!(s.tao_emission)),
        ("chain_buy_tao", json!(s.chain_buy_tao)),
        ("w_quote", json!(s.w_quote)),
        ("dereg_rank", json!(s.dereg_rank)),
        ("dereg_unfavorable", json!(s.dissolve_dilutes)),
        ("immunity_left_blocks", json!(s.immunity_left_blocks)),
    ]
}

/// Network-wide numbers for the summary line.
fn summary(network: &Network, subnets: &[Subnet], f: &Forecasts, spec_version: u32, hash: &str) -> Value {
    let locked = |subnets: &[Subnet]| subnets.iter().map(|s| s.pool().tao_locked(s.alpha_held())).sum::<f64>();
    let tao_in: f64 = subnets.iter().map(|s| s.tao_in).sum();
    let locked_now = locked(subnets);
    let burned: f64 = subnets.iter().map(|s| s.alpha_out_emission * s.price * (s.split[0] + s.split[1] + s.split[4] * s.miner_burned)).sum();
    let day = f64::from(BLOCKS_PER_DAY);
    json!({
        "generator": concat!("dtaostats-native ", env!("CARGO_PKG_VERSION")),
        "spec_version": spec_version,
        "block_hash": hash,
        "block_emission": network.block_emission,
        "tao_in_total": tao_in,
        "tao_locked_total": locked_now,
        "chain_buy_tao_per_block": subnets.iter().map(|s| s.chain_buy_tao).sum::<f64>(),
        "burned_tao_per_block": burned,
        "locked_increase_tao_per_block": at(f.hold, 1).map(|o| (locked(&o.subnets) - locked_now) / day),
        "sold_tao_per_block": at(f.sell, 1).map(|o| o.sold_tao / day),
        "forecast_from_block": f.from_block,
        "scenarios": {"hold": "nobody trades; only the chain acts", "sell": "miners sell their incentive and root dividends are sold, at every epoch"},
    })
}

/// Build the JSON document.
pub fn json_document(network: &Network, subnets: &[Subnet], f: &Forecasts, spec_version: u32, hash: &str, now: f64) -> Value {
    let mut doc = Map::new();
    doc.insert("time".into(), json!(now));
    doc.insert("block".into(), json!(network.block));
    let mut ordered: Vec<&Subnet> = subnets.iter().collect();
    ordered.sort_by(|a, b| a.price.total_cmp(&b.price));
    for s in ordered {
        doc.insert(format!("sn{}", s.netuid), Value::Object(subnet_fields(s, f).into_iter().map(|(k, v)| (k.to_string(), v)).collect()));
    }
    doc.insert("summary".into(), summary(network, subnets, f, spec_version, hash));
    Value::Object(doc)
}

/// CSV column -> JSON field, in the original dtaostats.csv order.
const CSV_COLUMNS: &[(&str, &str)] = &[
    ("sn", "netuid"), ("registered_at", "registered_at"), ("price", "price"), ("low_price", "low_price"),
    ("low_price/price%", "low_pct"), ("eq_price", "eq_price"), ("tao_in", "tao_in"), ("alpha_in", "alpha_in"),
    ("alpha_out", "alpha_out"), ("alpha_held", "alpha_held"), ("alpha_protocol", "alpha_protocol"),
    ("alpha_burned", "alpha_burned"), ("alpha_in/alpha_held", "alpha_ratio"), ("alpha_burned%", "burned_pct"),
    ("tao_locked", "tao_locked"), ("tao_dereg_excess", "tao_dereg_excess"), ("liq_price", "liq_price"),
    ("liq_price/price%", "liq_pct"), ("root_prop", "root_prop"), ("yield_per_day%", "yield_day"),
    ("yield_per_week%", "yield_week"), ("yield_per_4week%", "yield_4w"), ("yield_per_year%", "yield_year"),
    ("price_drop_one_day%", "drop_day"), ("price_drop_one_week%", "drop_week"),
    ("price_drop_four_weeks%", "drop_4w"), ("net_yield_per_4week%", "net_yield_4w"), ("miner_burn", "miner_burn"),
    ("est_yield_per_4week%", "est_yield_4w"), ("w2", "w_quote"),
    // new columns
    ("moving_price", "moving_price"), ("alpha_staked", "alpha_staked"), ("alpha_pending", "alpha_pending"),
    ("drop_4w_sell%", "drop_4w_sell"), ("tao_emission", "tao_emission"), ("chain_buy_tao", "chain_buy_tao"),
    ("dereg_rank", "dereg_rank"), ("dereg_unfavorable", "dereg_unfavorable"), ("immunity_left_blocks", "immunity_left_blocks"),
    ("name", "name"),
];

fn csv_cell(v: Option<&Value>) -> String {
    match v {
        None | Some(Value::Null) => String::new(),
        Some(Value::Bool(b)) => if *b { "True" } else { "False" }.into(),
        Some(Value::String(s)) => format!("\"{}\"", s.replace('"', "\"\"")),
        Some(other) => other.to_string(),
    }
}

/// Build the CSV from the JSON document (one row per subnet, sorted by price).
pub fn csv_document(doc: &Value) -> String {
    let mut out = CSV_COLUMNS.iter().map(|(c, _)| *c).collect::<Vec<_>>().join(",");
    out.push('\n');
    if let Value::Object(map) = doc {
        for (key, row) in map {
            if !key.starts_with("sn") {
                continue;
            }
            let line: Vec<String> = CSV_COLUMNS.iter().map(|(_, field)| csv_cell(row.get(*field))).collect();
            out.push_str(&line.join(","));
            out.push('\n');
        }
    }
    out
}

/// Write `contents` to `dir/name` atomically (temp file + rename).
pub fn write_atomic(dir: &Path, name: &str, contents: &[u8]) -> std::io::Result<()> {
    fs::create_dir_all(dir)?;
    let tmp = dir.join(format!(".{name}.tmp"));
    let mut file = fs::File::create(&tmp)?;
    file.write_all(contents)?;
    file.sync_all()?;
    fs::rename(tmp, dir.join(name))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn combine_compounds_yield_and_drop() {
        // 2.5748 % yield and an 8.4891 % rise give the 11.28 % of today's site (sn93).
        let net = combine(Some(2.5748), Some(-8.4891)).unwrap();
        assert!((net - 11.2825).abs() < 1e-3);
        assert_eq!(combine(None, Some(1.0)), None);
    }

    #[test]
    fn csv_keeps_original_column_order() {
        assert_eq!(&CSV_COLUMNS[..3], &[("sn", "netuid"), ("registered_at", "registered_at"), ("price", "price")]);
        assert_eq!(CSV_COLUMNS[28].0, "est_yield_per_4week%");
    }

    #[test]
    fn csv_cells_follow_the_original_formats() {
        assert_eq!(csv_cell(Some(&json!(true))), "True");
        assert_eq!(csv_cell(Some(&Value::Null)), "");
        assert_eq!(csv_cell(Some(&json!("a\"b"))), "\"a\"\"b\"");
    }
}
