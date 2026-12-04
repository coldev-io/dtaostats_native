//! `dtaostats.json` and `dtaostats.csv`, in the formats of dtaostats.io and of the
//! Python backend: the original JSON keys in their order, the 48 original CSV columns
//! in their order, then the added fields.

use std::collections::BTreeMap;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use serde_json::{Map, Value, json};

use crate::forecast::{Forecast, Point};
use crate::report::{Network, Subnet};
use crate::takeover;

/// Subnets older than dTAO count from its launch block, as dtaostats.io reports them.
const DTAO_LAUNCH_BLOCK: u64 = 4_920_350;

/// The figures of one simulated horizon for one subnet, in %.
#[derive(Clone, Copy, Debug, Default)]
pub struct HorizonFigures {
    pub yield_pct: f64,
    pub price_drop: f64,
    pub net_yield: f64,
    pub est_price_drop: f64,
    pub est_yield: f64,
    pub locked: f64,
}

fn pct_change(start: f64, end: f64) -> f64 {
    if start > 0.0 { (start - end) / start * 100.0 } else { 0.0 }
}

/// One scenario's newest forecast for each horizon: days -> the run that reached it. Each
/// horizon keeps the start state of its own run, so its changes are measured from there.
pub type Runs = BTreeMap<u32, Forecast>;

/// A subnet's start and end point in the run that reached `days`.
fn span(runs: &Runs, days: u32, netuid: u16) -> Option<(&Point, &Point)> {
    let run = runs.get(&days)?;
    Some((run.start.get(&netuid)?, run.horizons.get(&days)?.get(&netuid)?))
}

/// Per day, the figures of `netuid` from the two forecast scenarios.
pub fn horizon_figures(netuid: u16, base: &Runs, selling: &Runs) -> BTreeMap<u32, HorizonFigures> {
    let mut out = BTreeMap::new();
    for &days in base.keys() {
        let Some((start, end)) = span(base, days, netuid) else { continue };
        let stake = end.staker_yield * 100.0;
        let drop = pct_change(start.price, end.price);
        let est_drop = span(selling, days, netuid).map(|(s0, s1)| pct_change(s0.price, s1.price)).unwrap_or(f64::NAN);
        out.insert(days, HorizonFigures {
            yield_pct: stake,
            price_drop: drop,
            net_yield: ((1.0 + stake / 100.0) * (1.0 - drop / 100.0) - 1.0) * 100.0,
            est_price_drop: est_drop,
            est_yield: ((1.0 + stake / 100.0) * (1.0 - est_drop / 100.0) - 1.0) * 100.0,
            locked: end.locked,
        });
    }
    out
}

/// A finite number, or null.
fn num(x: f64) -> Value {
    if x.is_finite() { json!(x) } else { Value::Null }
}

/// The current-state figures of a subnet, as the original defines them.
pub struct Metrics {
    pub price: f64,
    pub low_price: f64,
    pub eq_price: f64,
    pub alpha_held: f64,
    pub alpha_burned: f64,
    pub alpha_ratio: f64,
    pub tao_locked: f64,
    pub dereg_excess: f64,
    pub liq_price: f64,
}

/// TAO a sale of `dx` alpha pays out of a pool of `tao` and `alpha` with TAO weight `w2`.
pub fn tao_out_for(tao: f64, alpha: f64, w2: f64, dx: f64) -> f64 {
    if dx <= 0.0 || alpha <= 0.0 {
        return 0.0;
    }
    tao * (1.0 - (alpha / (alpha + dx)).powf((1.0 - w2) / w2))
}

pub fn metrics(s: &Subnet) -> Metrics {
    let (tao, ain, w2) = (s.tao_in, s.alpha_in, s.quote_weight);
    let w1 = 1.0 - w2;
    let held = s.alpha_staked + s.alpha_protocol; // protocol alpha counts as held, but is never sold
    let tao_locked = tao - tao_out_for(tao, ain, w2, s.alpha_staked);
    let low_alpha = ain + s.alpha_staked;
    let low_price = if low_alpha > 0.0 { w1 * tao_locked / (w2 * low_alpha) } else { 0.0 };
    let liq_alpha = if s.dereg_unfavorable { ain + held } else { held };
    let total = ain + held;
    let (eq_price, dereg_excess) = if total > 0.0 && ain > 0.0 {
        let alpha_eq = w1 * total;
        let tao_eq = tao * (ain / alpha_eq).powf(w1 / w2);
        let eq = tao_eq / (total - alpha_eq);
        (eq, if held > 0.0 && tao / held > s.trading_price { tao - held * eq } else { 0.0 })
    } else {
        (0.0, 0.0)
    };
    Metrics {
        price: if ain > 0.0 { tao / ain } else { 0.0 },
        low_price,
        eq_price,
        alpha_held: held,
        alpha_burned: s.alpha_out - held,
        alpha_ratio: if held > 0.0 { ain / held } else { 0.0 },
        tao_locked,
        dereg_excess,
        liq_price: if liq_alpha > 0.0 { tao / liq_alpha } else { 0.0 },
    }
}

fn legacy_horizon_fields(h: &BTreeMap<u32, HorizonFigures>, record: &mut Map<String, Value>) {
    let mut put = |k: &str, v: f64| {
        record.insert(k.into(), num(v));
    };
    if let Some(d) = h.get(&1) {
        put("yield_day_pct", d.yield_pct);
        put("price_drop_day_pct", d.price_drop);
    }
    if let Some(w) = h.get(&7) {
        put("yield_week_pct", w.yield_pct);
        put("price_drop_week_pct", w.price_drop);
    }
    if let Some(m) = h.get(&28) {
        put("yield_4week_pct", m.yield_pct);
        put("price_drop_4week_pct", m.price_drop);
        put("net_yield_4week_pct", m.net_yield);
        put("est_price_drop_4week_pct", m.est_price_drop);
        put("est_yield_4week_pct", m.est_yield);
    }
    if let Some((days, last)) = h.iter().next_back() {
        put("yield_year_pct", last.yield_pct / *days as f64 * 365.25);
    }
}

/// One subnet's JSON object: the original keys in order, then the added ones.
fn subnet_record(net: &Network, s: &Subnet, h: &BTreeMap<u32, HorizonFigures>, rank: Option<usize>) -> Value {
    let m = metrics(s);
    let mut r = Map::new();
    let price = s.trading_price;
    for (k, v) in [
        ("price", m.price),
        ("trading_price", price),
        ("low_price", m.low_price),
        ("tao_in", s.tao_in),
        ("alpha_in", s.alpha_in),
        ("alpha_out", s.alpha_out),
        ("alpha_held", m.alpha_held),
        ("alpha_burned", m.alpha_burned),
        ("alpha_ratio", m.alpha_ratio),
        ("tao_locked", m.tao_locked),
        ("tao_dereg_excess", m.dereg_excess),
        ("liq_price", m.liq_price),
        ("root_prop", s.root_prop),
    ] {
        r.insert(k.into(), num(v));
    }
    if let Some(m4) = h.get(&28) {
        r.insert("yield_4wpct".into(), num(m4.est_yield));
    }
    r.insert("burnpct".into(), num(s.miner_burned * s.weights[4]));
    // added
    r.insert("name".into(), json!(s.name));
    r.insert("moving_price".into(), num(s.moving_price));
    r.insert("eq_price".into(), num(m.eq_price));
    r.insert("alpha_staked".into(), num(s.alpha_staked));
    r.insert("alpha_protocol".into(), num(s.alpha_protocol));
    r.insert("registered_at".into(), json!(s.registered_at.max(DTAO_LAUNCH_BLOCK)));
    r.insert("immunity_left_blocks".into(), json!(s.immunity_left));
    r.insert("dereg_unfavorable".into(), json!(s.dereg_unfavorable));
    r.insert("dereg_rank".into(), rank.map_or(Value::Null, |r| json!(r)));
    r.insert("low_ratio_pct".into(), num(if price > 0.0 { 100.0 * m.low_price / price } else { 0.0 }));
    r.insert("alpha_burned_pct".into(), num(if s.alpha_out > 0.0 { 100.0 * m.alpha_burned / s.alpha_out } else { 0.0 }));
    r.insert("liq_ratio_pct".into(), num(if price > 0.0 { 100.0 * m.liq_price / price } else { 0.0 }));
    legacy_horizon_fields(h, &mut r);
    for (key, get) in [
        ("yield_pct", (|x: &HorizonFigures| x.yield_pct) as fn(&HorizonFigures) -> f64),
        ("price_drop_pct", |x| x.price_drop),
        ("net_yield_pct", |x| x.net_yield),
        ("est_price_drop_pct", |x| x.est_price_drop),
        ("est_yield_pct", |x| x.est_yield),
    ] {
        let per_day: Map<String, Value> = h.iter().map(|(d, v)| (d.to_string(), num(get(v)))).collect();
        r.insert(key.into(), Value::Object(per_day));
    }
    r.insert("miner_burn_pct".into(), num(100.0 * s.miner_burned));
    // what happens to the miner emission the owner withholds: recycled or burned
    r.insert("withheld_alpha".into(), json!(if s.recycle_withheld { "recycled" } else { "burned" }));
    r.insert("fee_pct".into(), num(100.0 * s.fee_rate));
    r.insert(
        "emission_split".into(),
        json!({"burn": s.weights[0], "recycle": s.weights[1], "owner": s.weights[2], "validator": s.weights[3], "miner": s.weights[4]}),
    );
    r.insert("root_share".into(), num(s.root_share));
    r.insert("takeover".into(), takeover::columns(s));
    let n = &s.next;
    for (k, v) in [
        ("emission_share", n.emission_share),
        ("tao_emission", n.tao_emission),
        ("tao_injected", n.tao_injected),
        ("alpha_injected", n.alpha_injected),
        ("chain_buy_tao", n.chain_buy_tao),
        ("alpha_emission", n.alpha_emission),
        ("root_alpha", n.root_alpha),
        ("staker_alpha", n.staker_alpha),
    ] {
        r.insert(k.into(), num(v));
    }
    let _ = net;
    Value::Object(r)
}

/// The settings and timings that describe how a file was made.
pub struct Meta {
    pub generator: String,
    pub root_selling: f64,
    pub horizons: Vec<u32>,
    pub read_seconds: f64,
    pub node: Value,
}

pub fn build(net: &Network, base: &Runs, selling: &Runs, meta: &Meta) -> Value {
    let mut doc = Map::new();
    doc.insert("time".into(), json!(net.time_ms as f64 / 1000.0));
    doc.insert("block".into(), json!(net.block));
    let ranks: BTreeMap<u16, usize> = net.dereg_order.iter().enumerate().map(|(i, n)| (*n, i + 1)).collect();
    let mut figures = BTreeMap::new();
    for s in &net.subnets {
        let h = horizon_figures(s.netuid, base, selling);
        doc.insert(format!("sn{}", s.netuid), subnet_record(net, s, &h, ranks.get(&s.netuid).copied()));
        figures.insert(s.netuid, h);
    }
    let per_block = |f: fn(&Subnet) -> f64| net.subnets.iter().map(f).sum::<f64>();
    let locked_now: f64 = net.subnets.iter().map(|s| metrics(s).tao_locked).sum();
    let locked_day: Option<f64> = net
        .subnets
        .iter()
        .map(|s| figures.get(&s.netuid).and_then(|h| h.get(&1)).map(|d| d.locked))
        .sum();
    let mut summary = Map::new();
    summary.insert("emission_per_block".into(), num(net.block_emission));
    summary.insert("injected_per_block".into(), num(per_block(|s| s.next.tao_injected)));
    summary.insert("chain_buys_per_block".into(), num(per_block(|s| s.next.chain_buy_tao)));
    let root_value = if net.root_paid { per_block(|s| s.next.root_alpha * s.trading_price) } else { 0.0 };
    summary.insert("root_selling_per_block".into(), num(root_value * meta.root_selling));
    summary.insert("burned_per_block".into(), num(per_block(|s| s.next.alpha_burned * s.trading_price)));
    if let (Some(day), Some(f)) = (locked_day, base.get(&1)) {
        // a day after the forecast's start, against the locked TAO of the same subnets at that start
        let start_locked: f64 = net.subnets.iter().filter_map(|s| f.start.get(&s.netuid)).map(|p| p.locked).sum();
        summary.insert("locked_increase_per_block".into(), num((day - start_locked) / 7200.0));
    } else {
        summary.insert("locked_increase_per_block".into(), Value::Null);
    }
    let _ = locked_now;
    summary.insert("subnets_with_emission".into(), json!(net.subnets.iter().filter(|s| s.next.emission_share > 1e-4).count()));
    summary.insert("emission_gate_bar".into(), num(net.emission_gate_bar));
    doc.insert("summary".into(), Value::Object(summary));
    doc.insert("network_immunity_period".into(), json!(net.immunity_period));
    let describe = |runs: &Runs| -> Value {
        runs.iter().map(|(days, f)| (days.to_string(), json!({"from_block": f.from_block, "seconds": (f.seconds * 10.0).round() / 10.0}))).collect::<Map<_, _>>().into()
    };
    let horizon_meta = json!({"base": describe(base), "miners_sell": describe(selling)});
    doc.insert(
        "meta".into(),
        json!({
            "block_hash": net.hash,
            "spec_version": net.spec_version,
            "generator": meta.generator,
            "simulation": {
                "days": meta.horizons,
                "trading": false,
                "root_selling": meta.root_selling,
                "engine": "the subtensor runtime's own block step, block by block",
                "runs": horizon_meta,
            },
            "seconds": {"chain": meta.read_seconds},
            "rpc": meta.node,
        }),
    );
    Value::Object(doc)
}

/// The original CSV's columns that map to a JSON field (`None` = the subnet number).
const CSV_COLUMNS: &[(&str, Option<&str>)] = &[
    ("sn", None),
    ("registered_at", Some("registered_at")),
    ("price", Some("price")),
    ("low_price", Some("low_price")),
    ("low_price/price%", Some("low_ratio_pct")),
    ("eq_price", Some("eq_price")),
    ("tao_in", Some("tao_in")),
    ("alpha_in", Some("alpha_in")),
    ("alpha_out", Some("alpha_out")),
    ("alpha_held", Some("alpha_held")),
    ("alpha_protocol", Some("alpha_protocol")),
    ("alpha_burned", Some("alpha_burned")),
    ("alpha_in/alpha_held", Some("alpha_ratio")),
    ("alpha_burned%", Some("alpha_burned_pct")),
    ("tao_locked", Some("tao_locked")),
    ("tao_dereg_excess", Some("tao_dereg_excess")),
    ("liq_price", Some("liq_price")),
    ("liq_price/price%", Some("liq_ratio_pct")),
    ("root_prop", Some("root_prop")),
    ("yield_per_day%", Some("yield_day_pct")),
    ("yield_per_week%", Some("yield_week_pct")),
    ("yield_per_4week%", Some("yield_4week_pct")),
    ("yield_per_year%", Some("yield_year_pct")),
    ("price_drop_one_day%", Some("price_drop_day_pct")),
    ("price_drop_one_week%", Some("price_drop_week_pct")),
    ("price_drop_four_weeks%", Some("price_drop_4week_pct")),
    ("net_yield_per_4week%", Some("net_yield_4week_pct")),
    ("miner_burn", Some("miner_burn_pct")),
    ("est_yield_per_4week%", Some("est_yield_4week_pct")),
];

/// Added columns after the original ones.
const CSV_EXTRA: &[&str] = &[
    "name",
    "trading_price",
    "moving_price",
    "alpha_staked",
    "dereg_unfavorable",
    "immunity_left_blocks",
    "dereg_rank",
    "emission_share",
    "tao_emission",
    "tao_injected",
    "chain_buy_tao",
    "alpha_emission",
    "root_share",
    "est_price_drop_4week_pct",
    "fee_pct",
    "withheld_alpha",
];

fn csv_cell(name: &str, value: Option<&Value>) -> String {
    let text = match value {
        None | Some(Value::Null) => String::new(),
        Some(Value::Bool(b)) => if *b { "True".into() } else { "False".into() },
        Some(Value::Number(n)) if name.ends_with('%') => n.as_f64().map(|x| format!("{x:.4}")).unwrap_or_default(),
        Some(Value::Number(n)) => n.to_string(),
        Some(Value::String(s)) => s.clone(),
        Some(other) => other.to_string(),
    };
    if text.contains([',', '"', '\n', '\r']) { format!("\"{}\"", text.replace('"', "\"\"")) } else { text }
}

pub fn to_csv(doc: &Value) -> String {
    let mut header: Vec<String> = CSV_COLUMNS.iter().map(|(n, _)| n.to_string()).collect();
    header.extend(takeover::COLUMNS.iter().map(|c| c.to_string()));
    header.extend(CSV_EXTRA.iter().map(|c| c.to_string()));
    let mut out = header.join(",") + "\n";
    let Some(map) = doc.as_object() else { return out };
    let mut rows: Vec<(&String, &Value)> = map.iter().filter(|(k, _)| k.starts_with("sn") && k[2..].parse::<u16>().is_ok()).collect();
    rows.sort_by(|a, b| {
        let p = |v: &Value| v["price"].as_f64().unwrap_or(0.0);
        p(a.1).total_cmp(&p(b.1)) // the original lists subnets by price, lowest first
    });
    for (key, record) in rows {
        let mut cells: Vec<String> = CSV_COLUMNS
            .iter()
            .map(|(name, field)| match field {
                None => key[2..].to_string(),
                Some(f) => csv_cell(name, record.get(*f)),
            })
            .collect();
        cells.extend(takeover::COLUMNS.iter().map(|c| csv_cell(c, record["takeover"].get(*c))));
        cells.extend(CSV_EXTRA.iter().map(|c| csv_cell(c, record.get(*c))));
        out.push_str(&cells.join(","));
        out.push('\n');
    }
    out
}

/// Replace `path` atomically: readers never see half a file.
fn write_atomic(path: &Path, text: &str) -> std::io::Result<()> {
    let dir = path.parent().unwrap_or(Path::new("."));
    fs::create_dir_all(dir)?;
    let tmp = dir.join(format!(".{}.tmp", path.file_name().and_then(|n| n.to_str()).unwrap_or("out")));
    let mut file = fs::File::create(&tmp)?;
    file.write_all(text.as_bytes())?;
    file.sync_all()?;
    fs::rename(&tmp, path)
}

/// Write dtaostats.json and dtaostats.csv; with `keep`, also blocks/<block>.json, the newest `keep`.
pub fn write(doc: &Value, dir: &Path, keep: usize) -> std::io::Result<Vec<PathBuf>> {
    let json_path = dir.join("dtaostats.json");
    let csv_path = dir.join("dtaostats.csv");
    let text = serde_json::to_string(doc).unwrap_or_default();
    write_atomic(&json_path, &text)?;
    write_atomic(&csv_path, &to_csv(doc))?;
    let mut paths = vec![json_path, csv_path];
    if keep > 0 {
        let blocks = dir.join("blocks");
        let block = doc["block"].as_u64().unwrap_or(0);
        let path = blocks.join(format!("{block}.json"));
        write_atomic(&path, &text)?;
        let mut saved: Vec<u64> = fs::read_dir(&blocks)?
            .filter_map(|e| e.ok()?.file_name().to_str()?.strip_suffix(".json")?.parse().ok())
            .collect();
        saved.sort_unstable();
        for old in &saved[..saved.len().saturating_sub(keep)] {
            let _ = fs::remove_file(blocks.join(format!("{old}.json")));
        }
        paths.push(path);
    }
    Ok(paths)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn csv_quotes_only_when_needed() {
        assert_eq!(csv_cell("name", Some(&json!("a, b"))), "\"a, b\"");
        assert_eq!(csv_cell("name", Some(&json!("say \"hi\""))), "\"say \"\"hi\"\"\"");
        assert_eq!(csv_cell("yield_per_day%", Some(&json!(0.123456))), "0.1235");
        assert_eq!(csv_cell("dereg_unfavorable", Some(&json!(true))), "True");
        assert_eq!(csv_cell("x", None), "");
    }

    #[test]
    fn sale_payout_follows_the_balancer_curve() {
        // a 50/50 pool is constant product: selling dx returns y * dx / (x + dx)
        let out = tao_out_for(100.0, 1000.0, 0.5, 1000.0);
        assert!((out - 50.0).abs() < 1e-12);
        assert_eq!(tao_out_for(100.0, 1000.0, 0.5, 0.0), 0.0);
    }
}
