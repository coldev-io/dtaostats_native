//! Output: dtaostats.json / dtaostats.csv in the shared schema (SCHEMA.md of the Python
//! backend: same keys, order and units) and diagnostics.

use std::{
    collections::BTreeMap,
    io::Write,
    path::{Path, PathBuf},
};

use frame_support::traits::StorageInfoTrait;
use node_subtensor_runtime::AllPalletsWithSystem;
use serde_json::{Map, Value, json};

use crate::{
    metrics::{BLOCKS_PER_DAY, Snapshot, Subnet},
    sim::{Forecast, Horizon},
};

const DAYS_PER_YEAR: f64 = 365.25;
/// `staking/lock.rs::ONE_YEAR`: age from which subnet ownership can change.
const ONE_YEAR: u64 = pallet_subtensor::staking::lock::ONE_YEAR;

/// Run details for the "meta" object.
#[derive(Clone)]
pub struct Meta {
    pub block_hash: String,
    pub spec_version: u32,
    /// The forecast runs in flight.
    pub forecast_runs: Vec<RunProgress>,
    /// Every per-subnet key in dtaostats.json, not only [`JSON_CORE`].
    pub json_extras: bool,
    /// The configured forecast horizons (they name the forecast keys).
    pub horizons: Vec<Horizon>,
}

/// A forecast run in flight: where it started and how far it is.
#[derive(Clone, Debug)]
pub struct RunProgress {
    pub from_block: u64,
    pub started: std::time::Instant,
    /// Blocks every scenario has simulated.
    pub simulated: u32,
    /// Its time steps (`Steps::label`).
    pub steps: String,
}

/// Seconds until `target` blocks are simulated, at the pace so far (`None` before the
/// first progress report).
pub fn eta_seconds(elapsed: f64, simulated: u32, target: u32) -> Option<f64> {
    if simulated >= target {
        return Some(0.0);
    }
    (simulated > 0).then(|| (elapsed / f64::from(simulated) * f64::from(target - simulated)).round())
}

/// The run in flight that is furthest on: the next to complete.
fn leading_run(meta: &Meta) -> Option<&RunProgress> {
    meta.forecast_runs.iter().max_by_key(|r| (r.simulated, std::cmp::Reverse(r.from_block)))
}

/// Per horizon of the document: `done` (its columns are filled, from `from_block`), or
/// `running` (the leading run in flight is simulating it; `eta_seconds` until its columns
/// can be shown, `null` until the run's first progress report), or `waiting` (no run).
fn forecast_status(forecast: Option<&Forecast>, meta: &Meta) -> Value {
    let newest = leading_run(meta);
    meta.horizons
        .iter()
        .enumerate()
        .map(|(i, h)| {
            let status = match (forecast.and_then(|f| *f.from_block.get(i)?), newest) {
                (Some(b), _) => json!({"status": "done", "from_block": b}),
                (None, Some(r)) => json!({
                    "status": "running",
                    "from_block": r.from_block,
                    "eta_seconds": eta_seconds(r.started.elapsed().as_secs_f64(), r.simulated, h.blocks),
                }),
                (None, None) => json!({"status": "waiting"}),
            };
            (h.label.clone(), status)
        })
        .collect::<Map<String, Value>>()
        .into()
}

/// The leading run in flight: the next complete forecast to be shown.
fn forecast_next(meta: &Meta) -> Value {
    let longest = meta.horizons.last().map_or(0, |h| h.blocks);
    match leading_run(meta) {
        Some(r) => json!({
            "from_block": r.from_block,
            "steps": r.steps,
            "simulated_days": (f64::from(r.simulated) / BLOCKS_PER_DAY * 100.0).round() / 100.0,
            "elapsed_seconds": r.started.elapsed().as_secs(),
            "eta_seconds": eta_seconds(r.started.elapsed().as_secs_f64(), r.simulated, longest),
        }),
        None => Value::Null,
    }
}

/// Per-subnet keys of dtaostats.json by default, in this order (the shared output
/// schema, SCHEMA.md of the Python backend): the original JSON's keys, the metric columns
/// of the original CSV, and what a page needs for the dereg and takeover markers. The
/// CSV always has every key; `--json-extras` puts every key in the JSON too.
pub const JSON_CORE: &[&str] = &[
    // original dtaostats.json
    "price", "trading_price", "low_price", "tao_in", "alpha_in", "alpha_out", "alpha_held",
    "alpha_burned", "alpha_ratio", "tao_locked", "tao_dereg_excess", "liq_price", "root_prop",
    "yield_4wpct", "burnpct",
    // original dtaostats.csv
    "registered_at", "eq_price", "alpha_protocol", "yield_per_day", "yield_per_week",
    "yield_per_4week", "yield_per_year", "price_drop_one_day", "price_drop_one_week",
    "price_drop_four_weeks", "net_yield_per_4week", "miner_burn", "est_yield_per_4week",
    "underwater",
    // additions
    "moving_price", "dereg_rank", "immune", "dereg_unfavorable",
    "price_drop_four_weeks_no_root_sell", "net_yield_per_4week_no_root_sell",
    "takeover_possible",
];

/// Simulated values (of any horizon): core keys, written with 7 significant digits in
/// the JSON (model error is far larger), as the schema says.
pub fn is_forecast_key(key: &str) -> bool {
    key == "yield_4wpct"
        || (key != "yield_per_year"
            && ["yield_per_", "price_drop_", "net_yield_per_", "est_yield_per_"].iter().any(|p| key.starts_with(p)))
}

/// 7 significant digits, like Python's `float(f"{v:.7g}")`.
fn round7(v: f64) -> f64 {
    format!("{v:.6e}").parse().unwrap_or(v)
}

/// The JSON as written: per subnet only the core keys (unless `meta.json_extras`), and
/// simulated values rounded.
pub fn json_view(doc: &Value) -> Value {
    let extras = doc["meta"]["json_extras"].as_bool().unwrap_or(false);
    let mut out = Map::new();
    for (k, v) in doc.as_object().into_iter().flatten() {
        let Some(sn) = v.as_object().filter(|_| k.starts_with("sn")) else {
            out.insert(k.clone(), v.clone());
            continue;
        };
        // Core: JSON_CORE in its order, then the forecast keys of other horizons.
        let keys: Vec<&str> = if extras {
            sn.keys().map(String::as_str).collect()
        } else {
            let other = sn.keys().map(String::as_str).filter(|k| is_forecast_key(k) && !JSON_CORE.contains(k));
            JSON_CORE.iter().copied().chain(other).collect()
        };
        let mut m = Map::new();
        for key in keys {
            let Some(v) = sn.get(key) else { continue };
            let v = match v.as_f64() {
                Some(f) if is_forecast_key(key) && !v.is_i64() && !v.is_u64() => num(round7(f)),
                _ => v.clone(),
            };
            m.insert(key.to_string(), v);
        }
        out.insert(k.clone(), Value::Object(m));
    }
    Value::Object(out)
}

/// The scenario behind each group of forecast columns.
fn scenarios() -> Value {
    json!({
        "root_sells": {
            "columns": ["yield_per_<h>", "price_drop_<h>", "net_yield_per_<longest>", "locked_increase_per_block"],
            "sales": "root dividends are sold as they reach the beta baskets",
        },
        "hold": {
            "columns": ["price_drop_<longest>_no_root_sell", "net_yield_per_<longest>_no_root_sell"],
            "sales": "none",
        },
        "root_and_miners_sell": {
            "columns": ["est_yield_per_<longest>", "yield_4wpct"],
            "sales": "root dividends, and miners sell their incentive after each epoch",
        },
    })
}

/// Budget (TAO) of the takeover-simulation columns `TH` .. `underwater`.
const TAKEOVER_BUDGET: f64 = 3000.0;

/// The modelling choices the chain does not decide, under the Python backend's names
/// (all are its defaults; this tool has no switches for them).
fn choices() -> Value {
    json!({
        "root_sell": 1.0,
        "alpha_held": "with-pending",
        "alpha_burned": "conservation",
        "yield_base": "dividend-stake",
        "takeover_tao": TAKEOVER_BUDGET,
    })
}

/// The takeover-simulation columns of the original dtaostats.csv for a budget of `th`
/// TAO on a pool (`alpha_in`, `tao_in`, TAO weight `w`), as the Python backend
/// reconstructs them: t = TH / tao_in is split into phi = min(5 %, t) and
/// stakef = t - phi; a = (1 - phi)^(1/w); X1 = a / (a + stakef);
/// X2 = (1 + stakef) / (a + stakef); adebt = phi * alpha_in;
/// abought = alpha_in * (1 - (1 - phi)^(1/(1-w))) * (X1 / (1 + stakef))^(1/(2(1-w)));
/// underwater = abought < adebt. A stylised model of the original page, not chain logic.
fn takeover_columns(alpha_in: f64, tao_in: f64, w: f64, th: f64) -> [(&'static str, Value); 9] {
    let t = if tao_in > 0.0 { th / tao_in } else { f64::NAN };
    let phi = t.min(0.05);
    let stakef = t - phi;
    let a = (1.0 - phi).powf(1.0 / w);
    let x1 = a / (a + stakef);
    let abought = alpha_in
        * (1.0 - (1.0 - phi).powf(1.0 / (1.0 - w)))
        * (x1 / (1.0 + stakef)).powf(1.0 / (2.0 * (1.0 - w)));
    let adebt = phi * alpha_in;
    [
        ("TH", num(th)),
        ("TH0f", num(t)),
        ("X1", num(x1)),
        ("X2", num((1.0 + stakef) / (a + stakef))),
        ("stakef", num(stakef)),
        ("phi", num(phi)),
        ("adebt", num(adebt)),
        ("abought", num(abought)),
        ("underwater", json!(abought < adebt)),
    ]
}

/// JSON number, or null for NaN/inf (JSON has no representation for those).
fn num(v: f64) -> Value {
    if v.is_finite() { json!(v) } else { Value::Null }
}
fn opt(v: Option<f64>) -> Value {
    v.map_or(Value::Null, num)
}
/// Percent, with float noise of unchanged values dropped.
fn pct(v: Option<f64>) -> Value {
    opt(v.map(|v| if v.abs() < 1e-11 { 0.0 } else { 100.0 * v }))
}
fn ratio(a: f64, b: f64) -> f64 {
    if b > 0.0 { a / b } else { f64::NAN }
}

/// The per-subnet object. Keys and order follow the Python backend: the 15 keys of the
/// original site first (same names and units), then the additions.
fn subnet_json(
    n: &Subnet,
    f: Option<&crate::sim::SubnetForecast>,
    horizons: &[Horizon],
    block: u64,
) -> Map<String, Value> {
    let four_weeks = horizons.iter().any(|h| h.blocks == 28 * crate::sim::BLOCKS_PER_DAY);
    let held = n.alpha_held();
    let [burn, recycle, owner, validator, miner] = n.split;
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
    if four_weeks {
        put("yield_4wpct", pct(f.and_then(|f| f.est_yield_4w)));
    }
    put("burnpct", num(n.burn_fraction()));
    // --- additions ---
    put("registered_at", json!(n.registered_at));
    put("moving_price", num(n.moving_price));
    put("eq_price", num(n.eq_price));
    put("balancer_weight_tao", num(n.weight_tao));
    put("alpha_protocol", num(n.alpha_protocol));
    put("alpha_staked", num(n.alpha_staked));
    put("alpha_pending", num(n.alpha_pending));
    put("alpha_burned_counter", num(n.alpha_burned_counter));
    put("tao_emission", num(n.tao_in_emission + n.chain_buy_tao));
    put("tao_in_emission", num(n.tao_in_emission));
    put("alpha_in_emission", num(n.alpha_in_emission));
    put("chain_buy_tao", num(n.chain_buy_tao));
    put("alpha_emission", num(n.alpha_emission));
    put("burn_share", num(burn));
    put("recycle_share", num(recycle));
    put("owner_share", num(owner));
    put("validator_share", num(validator));
    put("miner_share", num(miner));
    // (+ 0.0: an empty f64 sum is -0.0)
    put("gamma_share", num(n.gamma.iter().map(|(_, g)| g).sum::<f64>() + 0.0));
    put(
        "gamma_targets",
        json!(n.gamma.iter().map(|(t, g)| format!("{t}:{g:.4}")).collect::<Vec<_>>().join(" ")),
    );
    put("root_share", num(n.root_share));
    put("miner_burn", num(100.0 * n.miner_burned));
    put("dividend_stake", num(n.dividend_stake));
    put("validator_take", num(n.validator_take));
    // Forecast keys, named after the horizons (SCHEMA.md of the Python backend).
    let yd = |i: usize| f.and_then(|f| *f.yield_h.get(i)?);
    let dd = |i: usize| f.and_then(|f| *f.price_drop_h.get(i)?);
    for (i, h) in horizons.iter().enumerate() {
        put(&format!("yield_per_{}", h.yield_name()), pct(yd(i)));
    }
    put("yield_per_year", num(100.0 * n.yield_per_block() * BLOCKS_PER_DAY * DAYS_PER_YEAR));
    for (i, h) in horizons.iter().enumerate() {
        put(&format!("price_drop_{}", h.drop_name()), pct(dd(i)));
    }
    if let Some(l) = horizons.last() {
        let (y, d) = (l.yield_name(), l.drop_name());
        put(&format!("net_yield_per_{y}"), pct(f.and_then(|f| f.net_yield)));
        put(&format!("est_yield_per_{y}"), pct(f.and_then(|f| f.est_yield)));
        put(&format!("price_drop_{d}_no_root_sell"), pct(f.and_then(|f| f.price_drop_hold)));
        put(&format!("net_yield_per_{y}_no_root_sell"), pct(f.and_then(|f| f.net_yield_hold)));
    }
    put("emitting", json!(n.emitting));
    put("immune", json!(n.dereg_rank.is_none()));
    put("immune_days_left", num(n.immunity_left.max(0) as f64 / BLOCKS_PER_DAY));
    put("dereg_rank", json!(n.dereg_rank));
    put("dereg_unfavorable", json!(n.dereg_unfavorable));
    put("owner_lock_refund", json!(n.owner_lock_refund));
    put("age_days", num(block.saturating_sub(n.registered_at) as f64 / BLOCKS_PER_DAY));
    put("takeover_possible", json!(block.saturating_sub(n.registered_at) >= ONE_YEAR));
    put("takeover_alpha", num(n.takeover_alpha));
    put("takeover_tao", num(n.takeover_tao));
    put("owner", json!(n.owner));
    // --- takeover-simulation columns of the original CSV ---
    for (k, v) in takeover_columns(n.alpha_in, n.tao_in, n.weight_tao, TAKEOVER_BUDGET) {
        put(k, v);
    }
    o
}

/// The document served as dtaostats.json: `time`, `block`, the summary scalars, one
/// `snNN` object per subnet, then `meta`.
pub fn dtaostats_json(s: &Snapshot, forecast: Option<&Forecast>, meta: &Meta) -> Value {
    let alpha_value = |per_subnet: &dyn Fn(&Subnet) -> f64| -> f64 {
        s.subnets.iter().map(|n| per_subnet(n) * n.spot).sum()
    };
    let mut doc = Map::new();
    doc.insert("time".into(), json!(s.time));
    doc.insert("block".into(), json!(s.block));
    doc.insert("emission_per_block".into(), num(s.emission));
    doc.insert("emission_per_day".into(), num(s.emission * BLOCKS_PER_DAY));
    doc.insert(
        "tao_injected_per_block".into(),
        num(s.subnets.iter().map(|n| n.tao_in_emission).sum()),
    );
    doc.insert("chain_buy_per_block".into(), num(s.subnets.iter().map(|n| n.chain_buy_tao).sum()));
    doc.insert(
        "root_selling_per_block".into(),
        num(alpha_value(&|n| n.alpha_emission * n.root_share)),
    );
    doc.insert(
        "root_claims_sold_last_block".into(),
        num(s.subnets.iter().map(|n| n.root_sell_tao).sum()),
    );
    doc.insert(
        "burned_per_block".into(),
        num(alpha_value(&|n| n.alpha_emission * n.burn_fraction())),
    );
    doc.insert(
        "alpha_burned_total".into(),
        num(s.subnets.iter().map(|n| (n.alpha_out - n.alpha_held()).max(0.0)).sum()),
    );
    doc.insert(
        "locked_increase_per_block".into(),
        opt(forecast.and_then(|f| f.locked_increase_per_block)),
    );
    doc.insert("dereg_next".into(), json!(s.dereg_next));
    for n in &s.subnets {
        let f = forecast.and_then(|f| f.subnets.get(&n.netuid));
        doc.insert(format!("sn{}", n.netuid), Value::Object(subnet_json(n, f, &meta.horizons, s.block)));
    }
    doc.insert(
        "meta".into(),
        json!({
            "generator": concat!("dtaostats-native ", env!("CARGO_PKG_VERSION")),
            "block_hash": meta.block_hash,
            "spec_version": meta.spec_version,
            // the forecast's time steps: chain blocks per simulated block, "1@1d,10@7d,30"
            // = every block for a day, 10-block steps to day 7, then 30 (DESIGN.md, Time steps)
            "forecast_steps": forecast.map(|f| f.steps.clone()),
            "simulation_step_blocks": forecast.and_then(|f| f.steps.parse::<u32>().ok()),
            "simulation_days": meta.horizons.last().map(|h| f64::from(h.blocks) / BLOCKS_PER_DAY),
            "simulation_from_block": forecast.and_then(|f| f.block()),
            "horizons": meta.horizons.iter().map(|h| h.label.as_str()).collect::<Vec<_>>(),
            // true: every horizon's columns are filled, all from one run started at
            // forecast_block. false: only the first run's finished horizons are
            // (forecast_status says which, and when the others come).
            "forecast_complete": forecast.is_some_and(|f| f.complete()),
            "forecast_status": forecast_status(forecast, meta),
            "forecast_next": forecast_next(meta),
            "forecast_block": forecast.and_then(|f| f.block()),
            "forecast_age_blocks": forecast.and_then(|f| f.block()).map(|b| s.block.saturating_sub(b)),
            "forecast_seconds": forecast.map(|f| (f.seconds * 10.0).round() / 10.0),
            "forecast_from_block": meta.horizons.iter().enumerate().map(|(i, h)| {
                (h.label.clone(), json!(forecast.and_then(|f| *f.from_block.get(i)?)))
            }).collect::<Map<String, Value>>(),
            "forecast_running_from_blocks": meta.forecast_runs.iter().map(|r| r.from_block).collect::<Vec<_>>(),
            // which sales each forecast column assumes (no other trading in any of them)
            "forecast_scenarios": scenarios(),
            // true once the chain runs a runtime this build does not embed (see mark_stale)
            "stale": false,
            "choices": choices(),
            "json_extras": meta.json_extras,
            "subnets": s.subnets.len(),
            "emission_gate_bar": num(s.emission_gate_bar),
            "root_tao": num(s.root_tao),
            "tao_weight": num(s.tao_weight),
            "tao_issuance": num(s.tao_issuance),
        }),
    );
    Value::Object(doc)
}

/// CSV columns of the Python backend: (header, JSON key, kind). "ratio" columns are
/// 100 * a / b of two keys; "pct" values are printed with 4 decimals.
const CSV_COLUMNS: &[(&str, &str, &str)] = &[
    ("sn", "", "netuid"),
    ("registered_at", "registered_at", "int"),
    ("price", "price", "num"),
    ("low_price", "low_price", "num"),
    ("low_price/price%", "low_price/price", "ratio"),
    ("eq_price", "eq_price", "num"),
    ("tao_in", "tao_in", "num"),
    ("alpha_in", "alpha_in", "num"),
    ("alpha_out", "alpha_out", "num"),
    ("alpha_held", "alpha_held", "num"),
    ("alpha_protocol", "alpha_protocol", "num"),
    ("alpha_burned", "alpha_burned", "num"),
    ("alpha_in/alpha_held", "alpha_ratio", "num"),
    ("alpha_burned%", "alpha_burned/alpha_out", "ratio"),
    ("tao_locked", "tao_locked", "num"),
    ("tao_dereg_excess", "tao_dereg_excess", "num"),
    ("liq_price", "liq_price", "num"),
    ("liq_price/price%", "liq_price/price", "ratio"),
    ("root_prop", "root_prop", "num"),
    ("yield_per_day%", "yield_per_day", "pct"),
    ("yield_per_week%", "yield_per_week", "pct"),
    ("yield_per_4week%", "yield_per_4week", "pct"),
    ("yield_per_year%", "yield_per_year", "pct"),
    ("price_drop_one_day%", "price_drop_one_day", "pct"),
    ("price_drop_one_week%", "price_drop_one_week", "pct"),
    ("price_drop_four_weeks%", "price_drop_four_weeks", "pct"),
    ("net_yield_per_4week%", "net_yield_per_4week", "pct"),
    ("miner_burn", "miner_burn", "pct"),
    ("est_yield_per_4week%", "est_yield_per_4week", "pct"),
    ("TH", "TH", "num"),
    ("TH0f", "TH0f", "num"),
    ("w2", "balancer_weight_tao", "num"),
    ("X1", "X1", "num"),
    ("X2", "X2", "num"),
    ("stakef", "stakef", "num"),
    ("phi", "phi", "num"),
    ("adebt", "adebt", "num"),
    ("abought", "abought", "num"),
    ("underwater", "underwater", "bool"),
    ("trading_price", "trading_price", "num"),
    ("moving_price", "moving_price", "num"),
    ("dereg_rank", "dereg_rank", "int"),
    ("immune", "immune", "bool"),
    ("immune_days_left", "immune_days_left", "pct"),
    ("dereg_unfavorable", "dereg_unfavorable", "bool"),
    ("alpha_staked", "alpha_staked", "num"),
    ("alpha_pending", "alpha_pending", "num"),
    ("alpha_burned_counter", "alpha_burned_counter", "num"),
    ("tao_emission", "tao_emission", "num"),
    ("tao_in_emission", "tao_in_emission", "num"),
    ("chain_buy_tao", "chain_buy_tao", "num"),
    ("alpha_emission", "alpha_emission", "num"),
    ("owner_share", "owner_share", "num"),
    ("validator_share", "validator_share", "num"),
    ("miner_share", "miner_share", "num"),
    ("burn_share", "burn_share", "num"),
    ("recycle_share", "recycle_share", "num"),
    ("root_share", "root_share", "num"),
    ("burnpct", "burnpct", "num"),
    ("price_drop_four_weeks_no_root_sell%", "price_drop_four_weeks_no_root_sell", "pct"),
    ("net_yield_per_4week_no_root_sell%", "net_yield_per_4week_no_root_sell", "pct"),
    ("takeover_possible", "takeover_possible", "bool"),
    ("takeover_alpha", "takeover_alpha", "num"),
    ("takeover_tao", "takeover_tao", "num"),
    ("yield_4wpct", "yield_4wpct", "num"),
    ("alpha_in_emission", "alpha_in_emission", "num"),
    ("gamma_share", "gamma_share", "num"),
    ("gamma_targets", "gamma_targets", "str"),
    ("dividend_stake", "dividend_stake", "num"),
    ("validator_take", "validator_take", "num"),
    ("emitting", "emitting", "bool"),
    ("owner_lock_refund", "owner_lock_refund", "bool"),
    ("age_days", "age_days", "pct"),
    ("owner", "owner", "str"),
];

/// Python-style float text (shortest round-trip, like `repr(float)`).
fn float_text(v: f64) -> String {
    let s = format!("{v:?}");
    if s.contains('e') || s.contains('.') || s.contains("inf") || s.contains("NaN") {
        s
    } else {
        format!("{s}.0")
    }
}

/// dtaostats.csv from the JSON document: one row per subnet, columns as above.
pub fn dtaostats_csv(doc: &Value) -> String {
    let mut rows: Vec<(u16, &Map<String, Value>)> = doc
        .as_object()
        .into_iter()
        .flatten()
        .filter_map(|(k, v)| Some((k.strip_prefix("sn")?.parse().ok()?, v.as_object()?)))
        .collect();
    rows.sort_by_key(|(n, _)| *n);
    // Forecast columns of horizons not configured are dropped, those of other horizons
    // appended as percentages (as the Python backend does).
    let first = rows.first().map(|(_, m)| *m);
    let present = |k: &str| first.is_none_or(|m| m.contains_key(k));
    let mut columns: Vec<(String, String, &str)> = CSV_COLUMNS
        .iter()
        .filter(|(_, key, _)| !is_forecast_key(key) || present(key))
        .map(|&(h, k, kind)| (h.to_string(), k.to_string(), kind))
        .collect();
    for key in first.into_iter().flat_map(|m| m.keys()) {
        if is_forecast_key(key) && !CSV_COLUMNS.iter().any(|c| c.1 == key) {
            columns.push((format!("{key}%"), key.clone(), "pct"));
        }
    }
    let mut out = columns.iter().map(|c| c.0.as_str()).collect::<Vec<_>>().join(",") + "\n";
    for (netuid, m) in rows {
        let f = |k: &str| m.get(k).and_then(Value::as_f64);
        let cells: Vec<String> = columns
            .iter()
            .map(|(_, key, kind)| (key.as_str(), *kind))
            .map(|(key, kind)| match kind {
                "netuid" => netuid.to_string(),
                "ratio" => {
                    let (a, b) = key.split_once('/').expect("a/b");
                    match (f(a), f(b)) {
                        (Some(a), Some(b)) if b != 0.0 => format!("{:.4}", 100.0 * a / b),
                        _ => String::new(),
                    }
                }
                "pct" => f(key).map(|v| format!("{v:.4}")).unwrap_or_default(),
                "bool" => match m.get(key).and_then(Value::as_bool) {
                    Some(true) => "True".into(),
                    Some(false) => "False".into(),
                    None => String::new(),
                },
                "int" => m.get(key).and_then(Value::as_i64).map(|v| v.to_string()).unwrap_or_default(),
                "str" => m.get(key).and_then(Value::as_str).map(str::to_string).unwrap_or_default(),
                _ => f(key).map(float_text).unwrap_or_default(),
            })
            .collect();
        out += &cells.join(",");
        out.push('\n');
    }
    out
}

/// Write atomically (temp file + rename) so a web server never serves half a file.
pub fn write_text(path: &Path, text: &str) -> Result<(), String> {
    if path == Path::new("-") {
        println!("{text}");
        return Ok(());
    }
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(".tmp");
    std::fs::File::create(&tmp)
        .and_then(|mut f| f.write_all(text.as_bytes()))
        .and_then(|_| std::fs::rename(&tmp, path))
        .map_err(|e| format!("writing {}: {e}", path.display()))
}

/// Write dtaostats.json and dtaostats.csv into `dir` (or the JSON to stdout for "-").
pub fn write(dir: &Path, doc: &Value) -> Result<(), String> {
    let json = serde_json::to_string(&json_view(doc)).map_err(|e| e.to_string())?;
    if dir == Path::new("-") {
        return write_text(dir, &json);
    }
    std::fs::create_dir_all(dir).map_err(|e| format!("creating {}: {e}", dir.display()))?;
    write_text(&dir.join("dtaostats.json"), &json)?;
    write_text(&dir.join("dtaostats.csv"), &dtaostats_csv(doc))?;
    log::info!("wrote {}/dtaostats.{{json,csv}} (block #{})", dir.display(), doc["block"]);
    Ok(())
}

/// Where `serve` writes: the current files, and optionally one JSON per block.
pub struct Output {
    pub dir: PathBuf,
    pub json_extras: bool,
    /// Also keep `<block>.json` here for every block written.
    pub archive: Option<PathBuf>,
    /// Blocks the archive keeps (older files are deleted); 0 = all.
    pub keep: u64,
}

impl Output {
    pub fn write(&self, doc: &Value) -> Result<(), String> {
        write(&self.dir, doc)?;
        let (Some(dir), Some(block)) = (&self.archive, doc["block"].as_u64()) else {
            return Ok(());
        };
        std::fs::create_dir_all(dir).map_err(|e| format!("creating {}: {e}", dir.display()))?;
        let json = serde_json::to_string(&json_view(doc)).map_err(|e| e.to_string())?;
        write_text(&dir.join(format!("{block}.json")), &json)?;
        if self.keep > 0 {
            prune_archive(dir, block.saturating_sub(self.keep));
        }
        Ok(())
    }
}

/// Delete archived `<block>.json` files of blocks up to `upto`.
fn prune_archive(dir: &Path, upto: u64) {
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let old = name
            .to_str()
            .and_then(|n| n.strip_suffix(".json"))
            .and_then(|n| n.parse::<u64>().ok())
            .is_some_and(|b| b <= upto);
        if old {
            if let Err(e) = std::fs::remove_file(entry.path()) {
                log::warn!("cannot remove {}: {e}", entry.path().display());
            }
        }
    }
}

/// The block of the output in `dir`, if there is one.
pub fn published_block(dir: &Path) -> Option<u32> {
    let doc = read_json(dir).ok()?;
    doc["block"].as_u64().map(|b| b as u32)
}

fn read_json(dir: &Path) -> Result<Value, String> {
    let path = dir.join("dtaostats.json");
    let text = std::fs::read_to_string(&path).map_err(|e| format!("reading {}: {e}", path.display()))?;
    serde_json::from_str(&text).map_err(|e| format!("parsing {}: {e}", path.display()))
}

/// Keep the last output but mark it stale (`meta.stale`, `stale_reason`,
/// `stale_command`, `stale_since`): the chain moved to a runtime this build cannot
/// execute, so no newer numbers will come until the tool is rebuilt. Only the JSON is
/// touched. Returns the block of the frozen output.
pub fn mark_stale(dir: &Path, reason: &str, command: &str) -> Result<Option<u32>, String> {
    let mut doc = match read_json(dir) {
        Ok(doc) => doc,
        Err(_) if !dir.join("dtaostats.json").exists() => return Ok(None),
        Err(e) => return Err(e),
    };
    let block = doc["block"].as_u64().map(|b| b as u32);
    let meta = doc["meta"].as_object_mut().ok_or("output has no meta object")?;
    if meta.get("stale") != Some(&Value::Bool(true)) {
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default();
        meta.insert("stale_since".into(), json!(now.as_secs()));
    }
    meta.insert("stale".into(), json!(true));
    meta.insert("stale_reason".into(), json!(reason));
    meta.insert("stale_command".into(), json!(command));
    let json = serde_json::to_string(&doc).map_err(|e| e.to_string())?;
    write_text(&dir.join("dtaostats.json"), &json)?;
    Ok(block)
}

/// `health`: Ok while the output exists, is not marked stale and its block is at most
/// `max_behind` blocks (12 s each) old by wall clock.
pub fn health(dir: &Path, max_behind: u64, now: u64) -> Result<String, String> {
    let doc = read_json(dir)?;
    let block = doc["block"].as_u64().unwrap_or_default();
    if doc["meta"]["stale"] == Value::Bool(true) {
        return Err(format!(
            "output frozen at #{block}: {}",
            doc["meta"]["stale_reason"].as_str().unwrap_or("stale")
        ));
    }
    let time = doc["time"].as_f64().ok_or("output has no block time")? as u64;
    let behind = now.saturating_sub(time) / BLOCK_SECONDS;
    if behind > max_behind {
        return Err(format!("output at #{block} is ~{behind} blocks old (limit {max_behind})"));
    }
    Ok(format!("output at #{block}, ~{behind} blocks old"))
}

/// Target block time of the chain.
const BLOCK_SECONDS: u64 = 12;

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
