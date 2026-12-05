//! dtaostats.io's statistics from a block's chain state, next-block flows and forecasts.
//!
//! The chain values come from the runtime (`state.rs`), the next-block flows and price paths
//! from running the runtime's hooks (`forecast.rs`). The formulas below are dtaostats.io's own
//! presentation formulas (low price, locked TAO, liquidation price, ...); they were checked
//! against the live site's files (see README "Comparison with dtaostats.io").

use crate::forecast::{ForecastResult, NextBlock};
use crate::pyfmt::{f4, repr};
use crate::state::{ChainRaw, SubnetRaw};
use std::fmt::Write as _;

/// Block of the dTAO launch; dtaostats.io reports earlier registrations as this block.
pub const DTAO_START_BLOCK: u64 = 4_920_350;
/// Blocks per day (12 s blocks).
pub const BLOCKS_PER_DAY: f64 = 7200.0;
/// The default validator share of a subnet's alpha emission, which dtaostats.io uses for every
/// subnet in its yield and root-selling formulas.
pub const SITE_VALIDATOR_SHARE: f64 = 0.41;

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum AlphaOutMode {
    /// SubnetAlphaOut plus dtaostats.io's fixed per-netuid patch (17,473 alpha on netuids
    /// 1..=64, 4,950 on 65, 2,003 on 66): the live site's numbers.
    Site,
    /// SubnetAlphaOut as stored.
    Chain,
}

pub fn site_alpha_out_patch(netuid: u16) -> f64 {
    match netuid {
        1..=64 => 17_473.0,
        65 => 4_950.0,
        66 => 2_003.0,
        _ => 0.0,
    }
}

#[derive(Clone, Debug)]
pub struct Settings {
    pub alpha_out: AlphaOutMode,
    /// Forecast horizons in days (the first three fill the legacy 1-day / 1-week / 4-week columns
    /// when they are 1, 7 and 28).
    pub horizon_days: Vec<u32>,
}

#[derive(Clone, Debug, Default)]
pub struct Row {
    pub netuid: u16,
    pub registered_at: u64,
    pub price: f64,
    pub trading_price: f64,
    pub moving_price: f64,
    pub low_price: f64,
    pub eq_price: f64,
    pub tao_in: f64,
    pub alpha_in: f64,
    pub alpha_out: f64,
    pub alpha_held: f64,
    pub alpha_protocol: f64,
    pub alpha_burned: f64,
    pub alpha_ratio: f64,
    pub tao_locked: f64,
    pub tao_dereg_excess: f64,
    pub liq_price: f64,
    pub root_prop: f64,
    pub yield_block: f64,
    /// Price drop (percent) per scenario (config order), per configured horizon.
    pub drops: Vec<Vec<Option<f64>>>,
    /// The forecast's validator-alpha yield (percent) per horizon (first scenario).
    pub fc_yield: Vec<Option<f64>>,
    pub net_yield_4w: Option<f64>,
    pub est_yield_4w: Option<f64>,
    pub miner_burned: f64,
    pub burnpct: f64,
    pub dereg: String,
    pub raw: SubnetRaw,
}

pub struct Totals {
    pub emission: f64,
    pub root_selling: f64,
    pub burned: f64,
    pub locked_increase: Option<f64>,
    pub tao_in_total: f64,
    pub tao_locked_total: f64,
}

fn div(a: f64, b: f64) -> f64 {
    if b == 0.0 {
        0.0
    } else {
        a / b
    }
}

pub fn rows(
    c: &ChainRaw,
    s: &Settings,
    scenarios: &[(String, Option<&ForecastResult>)],
    dereg: &[(u16, String)],
) -> Vec<Row> {
    let r_tao = c.root_tao as f64 / 1e9;
    let w = c.tao_weight as f64 / 18_446_744_073_709_551_616.0;
    let rw = r_tao * w;
    let horizons: Vec<u32> = s.horizon_days.iter().map(|d| (*d as f64 * BLOCKS_PER_DAY) as u32).collect();
    let i28 = s.horizon_days.iter().position(|d| *d == 28);
    let mut out = Vec::new();
    // Subnets that have not started (no alpha outstanding yet) have no row, as on the site.
    for sn in c.subnets.iter().filter(|x| x.netuid != 0 && x.alpha_in > 0 && x.alpha_out > 0) {
        let ti = sn.tao_in as f64 / 1e9;
        let ai = sn.alpha_in as f64 / 1e9;
        let mut ao = sn.alpha_out as f64 / 1e9;
        if s.alpha_out == AlphaOutMode::Site {
            ao += site_alpha_out_patch(sn.netuid);
        }
        let pa = sn.protocol_alpha as f64 / 1e9;
        let staked = sn.total_alpha_staked as f64 / 1e9;
        let held = staked + pa;
        let price = div(ti, ai);
        let root_prop = div(rw, rw + ai + ao);
        let tao_locked = div(ti * ai, ai + held - pa);
        let aoe = sn.alpha_out_emission as f64 / 1e9;
        let yield_block = div(SITE_VALIDATOR_SHARE * (1.0 - root_prop) * aoe, staked);
        let liq_price = if sn.registered_at <= c.tao_in_refund_deployment_block {
            div(ti, held)
        } else {
            div(ti, ai + held)
        };
        let drops = |f: Option<&ForecastResult>| -> Vec<Option<f64>> {
            horizons.iter().map(|h| f.and_then(|f| f.drop_pct(sn.netuid, *h))).collect()
        };
        let all: Vec<Vec<Option<f64>>> = scenarios.iter().map(|(_, f)| drops(*f)).collect();
        let by_label = |l: &str| scenarios.iter().position(|(x, _)| x == l).map(|i| all[i].clone());
        let drop_root = by_label("root").unwrap_or_else(|| vec![None; horizons.len()]);
        let drop_root_miners = by_label("root+miners").unwrap_or_else(|| vec![None; horizons.len()]);
        let fc_yield: Vec<Option<f64>> = horizons
            .iter()
            .map(|h| scenarios.first().and_then(|(_, f)| *f).and_then(|f| f.yield_pct(sn.netuid, *h)))
            .collect();
        let y4 = yield_block * BLOCKS_PER_DAY * 28.0;
        let combine = |d: Option<f64>| d.map(|d| ((1.0 + y4) * (1.0 - d / 100.0) - 1.0) * 100.0);
        let net = i28.and_then(|i| drop_root[i]).and_then(|d| combine(Some(d)));
        let est = i28.and_then(|i| drop_root_miners[i]).and_then(|d| combine(Some(d)));
        out.push(Row {
            netuid: sn.netuid,
            registered_at: sn.registered_at.max(DTAO_START_BLOCK),
            price,
            trading_price: sn.trading_price,
            moving_price: sn.moving_price,
            low_price: div(ti * ai, (ai + held - pa).powi(2)),
            eq_price: div(4.0 * ti * ai, (ai + held).powi(2)),
            tao_in: ti,
            alpha_in: ai,
            alpha_out: ao,
            alpha_held: held,
            alpha_protocol: pa,
            alpha_burned: ao - held,
            alpha_ratio: div(ai, held),
            tao_locked,
            tao_dereg_excess: if ai > held { ti * (ai - held).powi(2) / (ai + held).powi(2) } else { 0.0 },
            liq_price,
            root_prop,
            yield_block,
            drops: all,
            fc_yield,
            net_yield_4w: net,
            est_yield_4w: est,
            miner_burned: sn.miner_burned,
            burnpct: SITE_VALIDATOR_SHARE * sn.miner_burned,
            dereg: dereg.iter().find(|(n, _)| *n == sn.netuid).map(|x| x.1.clone()).unwrap_or_default(),
            raw: sn.clone(),
        });
    }
    out.sort_by(|a, b| a.price.partial_cmp(&b.price).unwrap_or(std::cmp::Ordering::Equal).then(a.netuid.cmp(&b.netuid)));
    out
}

pub fn totals(c: &ChainRaw, rows: &[Row], next: Option<&NextBlock>) -> Totals {
    let mut t = Totals {
        emission: c.block_emission as f64 / 1e9,
        root_selling: 0.0,
        burned: 0.0,
        locked_increase: next.map(|n| n.tao_locked_total_after - n.tao_locked_total_before),
        tao_in_total: 0.0,
        tao_locked_total: 0.0,
    };
    for r in rows {
        let aoe = r.raw.alpha_out_emission as f64 / 1e9;
        t.root_selling += SITE_VALIDATOR_SHARE * r.root_prop * aoe * r.price;
        t.burned += r.burnpct * aoe * r.price;
        t.tao_in_total += r.tao_in;
        t.tao_locked_total += r.tao_locked;
    }
    t
}

fn opt(x: Option<f64>) -> String {
    x.map(repr).unwrap_or_else(|| "null".into())
}

fn opt4(x: Option<f64>) -> String {
    x.map(f4).unwrap_or_default()
}

/// Python writes the integer 0 where dtaostats.io's code has an int; floats otherwise.
fn zero_int(x: f64) -> String {
    if x == 0.0 {
        "0".into()
    } else {
        repr(x)
    }
}

fn jstr(s: &str) -> String {
    serde_json::to_string(s).unwrap_or_else(|_| "\"\"".into())
}

pub struct Meta<'a> {
    pub time: f64,
    pub block: u32,
    pub hash: &'a str,
    pub spec_version: u32,
    pub forecast_from: Option<u32>,
    pub extra: serde_json::Value,
}

/// dtaostats.json: the live site's layout (`time`, `block`, `sn<netuid>` objects in ascending
/// price with the 15 original keys first), Python's number formatting, extra keys after.
pub fn json(rows: &[Row], t: &Totals, next: Option<&NextBlock>, s: &Settings, labels: &[String], m: &Meta) -> String {
    let mut o = String::with_capacity(256 * 1024);
    let _ = write!(o, "{{\"time\": {}, \"block\": {}", repr(m.time), m.block);
    for r in rows {
        let _ = write!(
            o,
            ", \"sn{}\": {{\"price\": {}, \"trading_price\": {}, \"low_price\": {}, \"tao_in\": {}, \"alpha_in\": {}, \"alpha_out\": {}, \"alpha_held\": {}, \"alpha_burned\": {}, \"alpha_ratio\": {}, \"tao_locked\": {}, \"tao_dereg_excess\": {}, \"liq_price\": {}, \"root_prop\": {}, \"yield_4wpct\": {}, \"burnpct\": {}",
            r.netuid,
            repr(r.price),
            repr(r.trading_price),
            repr(r.low_price),
            repr(r.tao_in),
            repr(r.alpha_in),
            repr(r.alpha_out),
            repr(r.alpha_held),
            repr(r.alpha_burned),
            repr(r.alpha_ratio),
            repr(r.tao_locked),
            zero_int(r.tao_dereg_excess),
            repr(r.liq_price),
            repr(r.root_prop),
            opt(r.est_yield_4w),
            repr(r.burnpct),
        );
        // Optional keys the Part 1 frontend reads.
        let _ = write!(
            o,
            ", \"moving_price\": {}, \"dereg\": {}, \"registered_at\": {}",
            repr(r.moving_price),
            jstr(&r.dereg),
            r.registered_at
        );
        // Our additions.
        let _ = write!(
            o,
            ", \"eq_price\": {}, \"alpha_protocol\": {}, \"yield_per_day\": {}, \"miner_burned\": {}, \"net_yield_4wpct\": {}",
            repr(r.eq_price),
            repr(r.alpha_protocol),
            repr(r.yield_block * BLOCKS_PER_DAY * 100.0),
            repr(r.miner_burned),
            opt(r.net_yield_4w),
        );
        let _ = write!(o, ", \"price_drop\": {{");
        for (i, d) in s.horizon_days.iter().enumerate() {
            let _ = write!(o, "{}\"{}d\": {{", if i > 0 { ", " } else { "" }, d);
            for (j, l) in labels.iter().enumerate() {
                let v = r.drops.get(j).and_then(|x| x.get(i)).copied().flatten();
                let _ = write!(o, "{}{}: {}", if j > 0 { ", " } else { "" }, jstr(l), opt(v));
            }
            o.push('}');
        }
        o.push('}');
        let _ = write!(o, ", \"forecast_yield\": {{");
        for (i, d) in s.horizon_days.iter().enumerate() {
            let _ = write!(o, "{}\"{}d\": {}", if i > 0 { ", " } else { "" }, d, opt(r.fc_yield.get(i).copied().flatten()));
        }
        o.push('}');
        if let Some(f) = next.and_then(|n| n.subnets.get(&r.netuid)) {
            let _ = write!(
                o,
                ", \"next\": {{\"tao_in_emission\": {}, \"alpha_in_emission\": {}, \"alpha_out_emission\": {}, \"excess_tao\": {}, \"to_validators\": {}, \"to_miners\": {}, \"to_root\": {}, \"to_owner\": {}, \"epoch\": {}, \"price\": {}, \"root_prop\": {}, \"moving_price\": {}, \"native_yield_per_day\": {}}}",
                repr(f.tao_in_emission as f64 / 1e9),
                repr(f.alpha_in_emission as f64 / 1e9),
                repr(f.alpha_out_emission as f64 / 1e9),
                repr(f.excess_tao as f64 / 1e9),
                repr(f.to_validators as f64 / 1e9),
                repr(f.to_miners as f64 / 1e9),
                repr(f.to_root as f64 / 1e9),
                repr(f.to_owner as f64 / 1e9),
                f.epoch,
                repr(f.price),
                repr(f.root_prop),
                repr(f.moving_price),
                repr(native_yield_day(r, f)),
            );
        }
        o.push('}');
    }
    // Top-level keys the Part 1 frontend reads, then ours.
    let _ = write!(
        o,
        ", \"emission\": {}, \"locked_increase\": {}, \"root_selling\": {}, \"burned\": {}, \"tao_in_total\": {}, \"tao_locked_total\": {}, \"spec_version\": {}, \"block_hash\": {}, \"forecast_block\": {}, \"horizon_days\": {:?}, \"meta\": {}}}",
        repr(t.emission),
        opt(t.locked_increase),
        repr(t.root_selling),
        repr(t.burned),
        repr(t.tao_in_total),
        repr(t.tao_locked_total),
        m.spec_version,
        jstr(m.hash),
        m.forecast_from.map(|b| b.to_string()).unwrap_or_else(|| "null".into()),
        s.horizon_days,
        m.extra
    );
    o
}

/// Validator alpha that block N+1 actually accrues, per day, over staked alpha (percent).
pub fn native_yield_day(r: &Row, f: &crate::forecast::NextFlows) -> f64 {
    let staked = r.raw.total_alpha_staked as f64 / 1e9;
    div(f.to_validators as f64 / 1e9 * BLOCKS_PER_DAY, staked) * 100.0
}

pub const CSV_HEADER: &str = "sn,registered_at,price,low_price,low_price/price%,eq_price,tao_in,alpha_in,alpha_out,alpha_held,alpha_protocol,alpha_burned,alpha_in/alpha_held,alpha_burned%,tao_locked,tao_dereg_excess,liq_price,liq_price/price%,root_prop,yield_per_day%,yield_per_week%,yield_per_4week%,yield_per_year%,price_drop_one_day%,price_drop_one_week%,price_drop_four_weeks%,net_yield_per_4week%,miner_burn,est_yield_per_4week%";

/// dtaostats.csv: the site's 29 columns in order, then ours.
pub fn csv(rows: &[Row], next: Option<&NextBlock>, s: &Settings, labels: &[String]) -> String {
    let mut o = String::with_capacity(128 * 1024);
    o.push_str(CSV_HEADER);
    o.push_str(",trading_price,moving_price,dereg");
    for d in &s.horizon_days {
        for l in labels {
            let _ = write!(o, ",price_drop_{d}d_{l}%");
        }
        let _ = write!(o, ",forecast_yield_{d}d%");
    }
    o.push_str(",next_tao_in_emission,next_alpha_in_emission,next_alpha_out_emission,next_excess_tao,next_to_validators,next_to_miners,next_to_root,next_to_owner,next_epoch,native_yield_per_day%\n");
    let idx = |d: u32| s.horizon_days.iter().position(|x| *x == d);
    for r in rows {
        let y = r.yield_block * BLOCKS_PER_DAY * 100.0;
        let root_i = labels.iter().position(|l| l == "root");
        let legacy = |d: u32| idx(d).and_then(|i| root_i.and_then(|j| r.drops[j][i]));
        let _ = write!(
            o,
            "{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{}",
            r.netuid,
            r.registered_at,
            repr(r.price),
            repr(r.low_price),
            f4(div(r.low_price, r.price) * 100.0),
            repr(r.eq_price),
            repr(r.tao_in),
            repr(r.alpha_in),
            repr(r.alpha_out),
            repr(r.alpha_held),
            zero_int(r.alpha_protocol),
            repr(r.alpha_burned),
            repr(r.alpha_ratio),
            f4(div(r.alpha_burned, r.alpha_out) * 100.0),
            repr(r.tao_locked),
            zero_int(r.tao_dereg_excess),
            repr(r.liq_price),
            f4(div(r.liq_price, r.price) * 100.0),
            repr(r.root_prop),
            f4(y),
            f4(y * 7.0),
            f4(y * 28.0),
            f4(y * 365.25),
            opt4(legacy(1)),
            opt4(legacy(7)),
            opt4(legacy(28)),
            opt4(r.net_yield_4w),
            f4(r.miner_burned * 100.0),
            opt4(r.est_yield_4w),
        );
        let _ = write!(o, ",{},{},{}", repr(r.trading_price), repr(r.moving_price), r.dereg);
        for i in 0..s.horizon_days.len() {
            for j in 0..labels.len() {
                let _ = write!(o, ",{}", opt4(r.drops.get(j).and_then(|x| x.get(i)).copied().flatten()));
            }
            let _ = write!(o, ",{}", opt4(r.fc_yield.get(i).copied().flatten()));
        }
        match next.and_then(|n| n.subnets.get(&r.netuid)) {
            Some(f) => {
                let _ = write!(
                    o,
                    ",{},{},{},{},{},{},{},{},{},{}",
                    repr(f.tao_in_emission as f64 / 1e9),
                    repr(f.alpha_in_emission as f64 / 1e9),
                    repr(f.alpha_out_emission as f64 / 1e9),
                    repr(f.excess_tao as f64 / 1e9),
                    repr(f.to_validators as f64 / 1e9),
                    repr(f.to_miners as f64 / 1e9),
                    repr(f.to_root as f64 / 1e9),
                    repr(f.to_owner as f64 / 1e9),
                    f.epoch as u8,
                    f4(native_yield_day(r, f)),
                );
            }
            None => o.push_str(",,,,,,,,,,"),
        }
        o.push('\n');
    }
    o
}

/// Deregistration column: "now" for the subnet `get_network_to_prune` names; for immune subnets
/// whose moving price is below that candidate's and whose immunity ends within 72 hours, the
/// hours until it ends (they would be pruned before the candidate).
pub fn dereg_marks(c: &ChainRaw, candidate: Option<u16>, immunity: u64) -> Vec<(u16, String)> {
    let mut v = Vec::new();
    let Some(cand) = candidate else { return v };
    v.push((cand, "now".to_string()));
    let cp = c.subnets.iter().find(|s| s.netuid == cand).map(|s| s.moving_price).unwrap_or(0.0);
    let now = c.block as u64;
    for s in c.subnets.iter().filter(|s| s.netuid != 0 && s.netuid != cand) {
        let ends = s.registered_at.saturating_add(immunity);
        if now < ends && s.moving_price < cp && ends - now <= 72 * 300 {
            let h = (ends - now) as f64 / 300.0;
            v.push((s.netuid, if h >= 10.0 { format!("{:.0}H", h) } else { format!("{:.1}H", h) }));
        }
    }
    v
}

/// forecast.json: per scenario, the start block and one point per simulated day with each
/// subnet's pool price (tao_in/alpha_in) and the validator-alpha yield so far (percent).
pub fn forecast_paths(scenarios: &[(String, Option<&ForecastResult>)]) -> String {
    let mut out = serde_json::Map::new();
    for (label, f) in scenarios {
        let Some(f) = f else { continue };
        let mut pts = Vec::new();
        for p in &f.daily {
            let mut prices = serde_json::Map::new();
            let mut yields = serde_json::Map::new();
            for (n, (t, a, _)) in &p.pools {
                if *a > 0 {
                    prices.insert(format!("sn{n}"), serde_json::json!(*t as f64 / *a as f64));
                }
                if let (Some(v), Some(st)) = (p.validator_alpha.get(n), f.staked.get(n)) {
                    if *st > 0 {
                        yields.insert(format!("sn{n}"), serde_json::json!(*v as f64 / *st as f64 * 100.0));
                    }
                }
            }
            pts.push(serde_json::json!({"day": p.blocks / 7200, "block": p.block, "price": prices, "yield_pct": yields}));
        }
        let start: serde_json::Map<String, serde_json::Value> = f
            .start
            .iter()
            .filter(|(_, (_, a, _))| *a > 0)
            .map(|(n, (t, a, _))| (format!("sn{n}"), serde_json::json!(*t as f64 / *a as f64)))
            .collect();
        out.insert(
            label.clone(),
            serde_json::json!({"from_block": f.from_block, "run_s": f.run_s, "start_price": start, "days": pts}),
        );
    }
    serde_json::Value::Object(out).to_string()
}
