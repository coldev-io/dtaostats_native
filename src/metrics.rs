//! Every output column for every subnet, from one snapshot plus the latest horizon runs.
//!
//! A line-by-line port of Part 2's `dtaostats/metrics.py`, so the columns keep their meaning.
//! The chain's own numbers (pool price, root share, emission, root sell flag, dereg) come
//! from the runtime instead of Part 2's float ports of them.
//!
//! Notation: T = τ in the pool, A = α in the pool, H = α held (staked plus protocol),
//! P = protocol α.

use crate::snapshot::{Snapshot, Subnet};
use std::collections::{BTreeMap, HashMap};

pub const BLOCKS_PER_DAY: u32 = 7200;
/// dTAO launch; older subnets show this as their registration block.
const DTAO_START: u64 = 4_920_350;
/// τ scenario size behind the TH .. abought columns (kept from the old script).
const TH: i64 = 3000;
/// Days behind the net and est 4-week yields, whatever the horizons.
pub const FOUR_WEEKS: u32 = 28;
/// `burnpct` keeps the old scale, 0.41 x miner_burn / 100 (see Part 2's README).
const MINER_SHARE: f64 = 0.41;

/// One output cell. Ints and floats are kept apart because the old files print them apart.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Cell {
    Int(i64),
    Float(f64),
    Bool(bool),
    /// Column kept, value not produced (a horizon not run yet, or F and gain*).
    Empty,
}

impl Cell {
    pub fn num(&self) -> Option<f64> {
        match *self {
            Cell::Int(i) => Some(i as f64),
            Cell::Float(f) => Some(f),
            _ => None,
        }
    }
}

/// Price drops in percent from the horizon runs, by subnet. A horizon not yet run is absent.
#[derive(Default, Clone)]
pub struct Drops {
    /// days -> netuid -> drop, with root selling as set by ROOT_SELLING.
    pub root: BTreeMap<u32, BTreeMap<u16, f64>>,
    /// 28 days, with the miners selling too (for `est_yield_per_4week%`).
    pub root_and_miners: Option<BTreeMap<u16, f64>>,
}

pub struct Row {
    pub sn: u16,
    pub values: HashMap<String, Cell>,
    pub trading_price: f64,
    pub moving_price: f64,
    pub dereg: bool,
}

impl Row {
    pub fn get(&self, column: &str) -> Cell {
        self.values.get(column).copied().unwrap_or(Cell::Empty)
    }
}

pub struct Totals {
    /// τ per block emitted to subnets.
    pub emission: f64,
    /// τ per block of root dividend α, valued at the spot price, if sold.
    pub root_selling: f64,
    /// τ per block of α burned or recycled, gamma buys included.
    pub burned_as_alpha: f64,
    pub root_sells: bool,
}

/// CSV column for the price drop after `days` days: price_drop_one_week% for 7, price_drop_14d% for 14.
pub fn drop_column(days: u32) -> String {
    match days {
        1 => "price_drop_one_day%".into(),
        7 => "price_drop_one_week%".into(),
        28 => "price_drop_four_weeks%".into(),
        d => format!("price_drop_{d}d%"),
    }
}

/// Python's `x ** 2`: the platform's `pow`, which is not always `x * x` (macOS differs in the
/// last bit). The exponent is hidden from the optimiser, which would otherwise make it `x * x`.
fn sq(x: f64) -> f64 {
    x.powf(std::hint::black_box(2.0))
}

fn div(a: f64, b: f64) -> f64 {
    if b != 0.0 { a / b } else { 0.0 }
}

/// Subnets shown: every added subnet that has started emitting and has a pool.
pub fn listed(snap: &Snapshot) -> Vec<u16> {
    snap.subnets.values().filter(|s| s.first_emission.is_some() && s.alpha_in > 0.0).map(|s| s.netuid).collect()
}

/// Validator slot minus root's cut, per staked α, per day, in percent.
fn yield_per_day(s: &Subnet) -> f64 {
    if s.staked == 0.0 {
        return 0.0;
    }
    let to_stakers = s.alpha_out_emission * (s.weights[3] - s.root_share);
    100.0 * BLOCKS_PER_DAY as f64 * to_stakers / s.staked
}

/// The old script's TH scenario columns that have a known closed form (F and gain* do not).
fn scenario(s: &Subnet, v: &mut HashMap<String, Cell>) {
    let th0f = div(TH as f64, s.tao);
    let phi = if th0f < 0.05 { th0f } else { 0.05 };
    let stakef = if th0f > phi { Cell::Float(th0f - phi) } else { Cell::Int(0) };
    let q = sq(1.0 - phi);
    let x1 = 1.0 / (1.0 + stakef.num().unwrap_or(0.0) / q);
    let x2 = 1.0 + x1 * (1.0 / q - 1.0);
    let (adebt, abought) = (phi * s.alpha_in, s.alpha_in * x1 * (1.0 - 1.0 / x2));
    for (k, c) in [
        ("TH", Cell::Int(TH)),
        ("TH0f", Cell::Float(th0f)),
        ("w2", Cell::Float(s.quote_weight)),
        ("X1", Cell::Float(x1)),
        ("X2", Cell::Float(x2)),
        ("stakef", stakef),
        ("phi", Cell::Float(phi)),
        ("adebt", Cell::Float(adebt)),
        ("abought", Cell::Float(abought)),
        ("underwater", Cell::Bool(abought < adebt)),
    ] {
        v.insert(k.to_string(), c);
    }
}

/// τ per block each subnet receives from gamma buys (its α bought and burned), at current prices.
fn gamma_tao(snap: &Snapshot) -> Vec<(u16, f64)> {
    let mut out: Vec<(u16, f64)> = Vec::new();
    for s in snap.subnets.values() {
        for (target, share) in &s.gamma {
            let tao = s.alpha_out_emission * share * s.pool_price;
            match out.iter_mut().find(|(t, _)| t == target) {
                Some(e) => e.1 += tao,
                None => out.push((*target, tao)),
            }
        }
    }
    out
}

pub fn compute(snap: &Snapshot, drops: &Drops, horizon_days: &[u32], root_selling_chain: bool) -> (Vec<Row>, Totals) {
    let root_sells = root_selling_chain && snap.root_sell_flag;
    let mut rows = Vec::new();
    for n in listed(snap) {
        let s = &snap.subnets[&n];
        let (t, a, h, p) = (s.tao, s.alpha_in, s.held(), s.protocol);
        let price = s.spot_price();
        let locked = div(t * a, a + h - p);
        let low = div(locked, a + h - p);
        let legacy = s.registered_at <= snap.refund_block;
        let liq = if legacy { div(t, h) } else { div(t, a + h) };
        let y_day = yield_per_day(s);
        let y_4w = 28.0 * y_day;
        let drop = |days: u32| drops.root.get(&days).and_then(|m| m.get(&n)).copied();
        let d28 = drop(FOUR_WEEKS);
        let est_d28 = drops.root_and_miners.as_ref().and_then(|m| m.get(&n)).copied();
        let after = |d: Option<f64>| d.map_or(Cell::Empty, |d| Cell::Float(100.0 * ((1.0 + y_4w / 100.0) * (1.0 - d / 100.0) - 1.0)));
        let ratio = div(a - h, a + h);
        let mut v: HashMap<String, Cell> = HashMap::new();
        for (k, c) in [
            ("sn", Cell::Int(n as i64)),
            ("registered_at", Cell::Int(s.registered_at.max(DTAO_START) as i64)),
            ("price", Cell::Float(price)),
            ("low_price", Cell::Float(low)),
            ("low_price/price%", Cell::Float(div(100.0 * low, price))),
            ("eq_price", Cell::Float(div(t * a, sq((a + h) / 2.0)))),
            ("tao_in", Cell::Float(t)),
            ("alpha_in", Cell::Float(a)),
            ("alpha_out", Cell::Float(s.alpha_out)),
            ("alpha_held", Cell::Float(h)),
            ("alpha_protocol", Cell::Float(p)),
            ("alpha_burned", Cell::Float(s.alpha_burned)),
            ("alpha_in/alpha_held", Cell::Float(div(a, h))),
            ("alpha_burned%", Cell::Float(div(100.0 * s.alpha_burned, s.alpha_out))),
            ("tao_locked", Cell::Float(locked)),
            ("tao_dereg_excess", if a > h { Cell::Float(t * sq(ratio)) } else { Cell::Int(0) }),
            ("liq_price", Cell::Float(liq)),
            ("liq_price/price%", Cell::Float(div(100.0 * liq, price))),
            ("root_prop", Cell::Float(s.root_prop)),
            ("yield_per_day%", Cell::Float(y_day)),
            ("yield_per_week%", Cell::Float(7.0 * y_day)),
            ("yield_per_4week%", Cell::Float(y_4w)),
            ("yield_per_year%", Cell::Float(365.25 * y_day)),
            ("net_yield_per_4week%", after(d28)),
            ("miner_burn", Cell::Float(100.0 * s.miner_burned.min(1.0))),
            ("est_yield_per_4week%", after(est_d28)),
        ] {
            v.insert(k.to_string(), c);
        }
        for &d in horizon_days {
            v.insert(drop_column(d), drop(d).map_or(Cell::Empty, Cell::Float));
        }
        scenario(s, &mut v);
        rows.push(Row { sn: n, values: v, trading_price: s.pool_price, moving_price: s.moving_price, dereg: snap.dereg == Some(n) });
    }
    // Stable sort by price, as Part 2 does.
    rows.sort_by(|x, y| x.get("price").num().partial_cmp(&y.get("price").num()).unwrap_or(std::cmp::Ordering::Equal));

    let alpha_value = |s: &Subnet, share: f64| s.alpha_out_emission * share * s.spot_price();
    let mut root_selling = 0.0;
    let mut burned = 0.0;
    for r in &rows {
        let s = &snap.subnets[&r.sn];
        if root_sells {
            root_selling += alpha_value(s, s.root_share);
        }
        burned += alpha_value(s, s.weights[0] + s.weights[1] + s.weights[4] * s.miner_burned.min(1.0));
    }
    let mut gamma = 0.0;
    for (_, tao) in gamma_tao(snap) {
        gamma += tao;
    }
    let totals = Totals { emission: snap.block_emission, root_selling, burned_as_alpha: burned + gamma, root_sells };
    (rows, totals)
}

/// The JSON object for one row, keys in Part 2's order.
pub fn json_fields(r: &Row) -> Vec<(&'static str, Cell)> {
    let miner_burn = r.get("miner_burn").num().unwrap_or(0.0);
    vec![
        ("price", r.get("price")),
        ("trading_price", Cell::Float(r.trading_price)),
        ("low_price", r.get("low_price")),
        ("tao_in", r.get("tao_in")),
        ("alpha_in", r.get("alpha_in")),
        ("alpha_out", r.get("alpha_out")),
        ("alpha_held", r.get("alpha_held")),
        ("alpha_burned", r.get("alpha_burned")),
        ("alpha_ratio", r.get("alpha_in/alpha_held")),
        ("tao_locked", r.get("tao_locked")),
        ("tao_dereg_excess", r.get("tao_dereg_excess")),
        ("liq_price", r.get("liq_price")),
        ("root_prop", r.get("root_prop")),
        ("yield_4wpct", r.get("est_yield_per_4week%")),
        ("burnpct", Cell::Float(MINER_SHARE * miner_burn / 100.0)),
        ("moving_price", Cell::Float(r.moving_price)),
    ]
}
