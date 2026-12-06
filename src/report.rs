//! Per-subnet statistics in the dtaostats "schema 2" format, the same
//! document the Python backend writes (see dtaostats_python docs/model.md for
//! the definitions). Pool math goes through the runtime: prices are the swap
//! pallet's, sales are executed by the runtime's swap and rolled back.

use std::collections::BTreeMap;

use node_subtensor_runtime::Runtime;
use pallet_subtensor::{
    MinerBurned, NetworkImmunityPeriod, NetworkRegisteredAt, RootProp, SubnetAlphaIn, SubnetAlphaOut,
    SubnetGammaEmission, SubnetIdentitiesV3, SubnetMovingPrice, SubnetProtocolAlpha, SubnetTAO,
    TaoInRefundDeploymentBlock,
};
use serde_json::{Value as Json, json};
use subtensor_runtime_common::{NetUid, Token};
use subtensor_swap_interface::SwapHandler;

use crate::ext::{Gaps, Source};
use crate::project::Projections;
use crate::sim::{self, BLOCKS_PER_DAY, FirstBlock, netuids, pool_after_sale};
use crate::state::Snapshot;

type Subtensor = pallet_subtensor::Pallet<Runtime>;
type Swap = <Runtime as pallet_subtensor::Config>::SwapInterface;

const RAO: f64 = 1e9;
const DAY: u64 = BLOCKS_PER_DAY;
/// Blocks per year as the runtime counts them (dissolution rules).
pub const ONE_YEAR: u64 = BLOCKS_PER_DAY * 365 + 1800;

fn amount<T: Token>(v: T) -> f64 {
    v.to_u64() as f64 / RAO
}

fn pct(v: Option<f64>) -> Json {
    match v {
        Some(x) if x.is_finite() => json!(if x.abs() < 1e-12 { 0.0 } else { x * 100.0 }),
        _ => Json::Null,
    }
}

struct Now {
    netuid: u16,
    name: Option<String>,
    registered_at: u64,
    price: f64,
    moving_price: f64,
    tao_in: f64,
    alpha_in: f64,
    alpha_out: f64,
    alpha_protocol: f64,
    alpha_burned: f64,
    /// Alpha inside alpha_out that nobody owns yet: epoch pots, gamma backlog.
    pending: f64,
    root_prop: f64,
    miner_burned: f64,
    tao_locked: f64,
    low_price: f64,
    /// Balancer weight of the TAO side (0.5 = constant product).
    quote_weight: f64,
    /// Share of the α emission given to other subnets as gamma (0-1).
    gamma_share: f64,
}

impl Now {
    fn held(&self) -> f64 {
        self.alpha_out - self.alpha_burned - self.pending
    }
}

fn subnet_name(n: NetUid) -> Option<String> {
    let id = SubnetIdentitiesV3::<Runtime>::get(n)?;
    String::from_utf8(id.subnet_name).ok().filter(|s| !s.is_empty())
}

fn read_now(n: NetUid) -> Now {
    let pending = sim::pending_alpha(n);
    let gamma: u64 = SubnetGammaEmission::<Runtime>::get(n).iter().map(|(_, share)| *share).sum();
    let mut now = Now {
        netuid: u16::from(n),
        name: subnet_name(n),
        registered_at: NetworkRegisteredAt::<Runtime>::get(n),
        price: Swap::current_alpha_price(n).to_num::<f64>(),
        moving_price: SubnetMovingPrice::<Runtime>::get(n).to_num::<f64>(),
        tao_in: amount(SubnetTAO::<Runtime>::get(n)),
        alpha_in: amount(SubnetAlphaIn::<Runtime>::get(n)),
        alpha_out: amount(SubnetAlphaOut::<Runtime>::get(n)),
        alpha_protocol: amount(SubnetProtocolAlpha::<Runtime>::get(n)),
        alpha_burned: amount(pallet_alpha_assets::AlphaBurned::<Runtime>::get(n)),
        pending: pending as f64 / RAO,
        root_prop: RootProp::<Runtime>::get(n).to_num::<f64>(),
        miner_burned: MinerBurned::<Runtime>::get(n).to_num::<f64>(),
        tao_locked: 0.0,
        low_price: 0.0,
        quote_weight: pallet_subtensor_swap::SwapBalancer::<Runtime>::get(n).get_quote_weight().deconstruct() as f64
            / 1e18,
        gamma_share: gamma as f64 / u64::MAX as f64,
    };
    let free = (now.held() - now.alpha_protocol).max(0.0);
    let (locked, low) = pool_after_sale(n, free);
    now.tao_locked = locked;
    now.low_price = low;
    now
}

/// The swap pallet's weighted pool, for what-if trades: price is
/// (1 - w_q) / w_q · τ / α and trades keep τ^w_q · α^(1 - w_q) (no fees).
struct Pool {
    tao: f64,
    alpha: f64,
    quote_weight: f64,
}

impl Pool {
    fn exponent(&self) -> f64 {
        (1.0 - self.quote_weight) / self.quote_weight
    }

    /// TAO to buy `alpha` out of the pool; infinite if it cannot be done.
    fn buy_cost(&self, alpha: f64) -> f64 {
        if alpha <= 0.0 {
            0.0
        } else if alpha >= self.alpha {
            f64::INFINITY
        } else {
            self.tao * ((self.alpha / (self.alpha - alpha)).powf(self.exponent()) - 1.0)
        }
    }

    fn sell_out(&self, alpha: f64) -> f64 {
        if alpha <= 0.0 { 0.0 } else { self.tao * (1.0 - (self.alpha / (self.alpha + alpha)).powf(self.exponent())) }
    }

    /// The trade after which the pool price equals τ in / α held (what
    /// holders would be paid per α at dissolution): with r = w_q / w_b,
    /// H - d = r·(x + d). Positive `d` means holders sell into the pool.
    fn equilibrium(&self, held: f64) -> Option<Json> {
        if self.alpha <= 0.0 || self.tao <= 0.0 {
            return None;
        }
        let r = self.quote_weight / (1.0 - self.quote_weight);
        let d = (held - r * self.alpha) / (1.0 + r);
        if d < 0.0 && -d >= self.alpha {
            return None;
        }
        let tao = if d >= 0.0 { self.tao - self.sell_out(d) } else { self.tao + self.buy_cost(-d) };
        let price = self.exponent() * tao / (self.alpha + d);
        Some(
            json!({"action": if d > 0.0 { "sell" } else { "buy" }, "alpha": d.abs(), "tao": (self.tao - tao).abs(), "price": price}),
        )
    }

    /// Best profit (τ) from buying α now and being paid out at dissolution:
    /// the pool then holds τ + cost and pays a / (H + a) of it, or
    /// a / (x + H) under the newer rule. Golden-section search; 0 if no
    /// purchase pays.
    fn dereg_excess(&self, held: f64, unfavorable: bool) -> f64 {
        if self.alpha <= 0.0 || self.tao <= 0.0 || held <= 0.0 {
            return 0.0;
        }
        let profit = |a: f64| {
            let cost = self.buy_cost(a);
            if !cost.is_finite() {
                return f64::NEG_INFINITY;
            }
            let denom = if unfavorable { self.alpha + held } else { held + a };
            (self.tao + cost) * a / denom - cost
        };
        let phi = (5f64.sqrt() - 1.0) / 2.0;
        let (mut lo, mut hi) = (0.0, 0.999 * self.alpha);
        let (mut c, mut d) = (hi - phi * (hi - lo), lo + phi * (hi - lo));
        let (mut fc, mut fd) = (profit(c), profit(d));
        for _ in 0..80 {
            if fc > fd {
                (hi, d, fd) = (d, c, fc);
                c = hi - phi * (hi - lo);
                fc = profit(c);
            } else {
                (lo, c, fc) = (c, d, fd);
                d = lo + phi * (hi - lo);
                fd = profit(d);
            }
        }
        profit((lo + hi) / 2.0).max(0.0)
    }
}

/// What the report shows of the current state, read through the runtime
/// once per snapshot.
pub struct State {
    rows: Vec<Now>,
    prune: Option<u16>,
    immunity: u64,
    refund_block: u64,
}

/// Read the reported state at `snap`, filling gaps in from `source` if one
/// is given; also returns the gaps, for the plan.
pub fn read(snap: &Snapshot, source: Option<Box<dyn Source>>) -> (State, Gaps) {
    let mut ext = sim::externalities(snap);
    if let Some(source) = source {
        ext.set_source(source);
    }
    let state = ext.execute_with(|| State {
        rows: netuids().into_iter().map(read_now).collect(),
        prune: Subtensor::get_network_to_prune().map(u16::from),
        immunity: NetworkImmunityPeriod::<Runtime>::get(),
        refund_block: TaoInRefundDeploymentBlock::<Runtime>::get(),
    });
    (state, std::mem::take(&mut ext.gaps))
}

/// For discovery: the state reading the report needs.
pub fn probe(snap: &Snapshot) -> Gaps {
    read(snap, None).1
}

/// The projected columns of one subnet: yields and price drops per horizon
/// (`miners_hold`), and the four-week combinations with the `miners_sell` run.
fn projected(p: &Projections, horizons: &[(String, u64)], id: u16, free: f64) -> serde_json::Map<String, Json> {
    let change = |scenario: &str, horizon: &str| p.get(scenario, horizon)?.changes.get(&id).copied();
    let mut yields = serde_json::Map::new();
    let mut drops = serde_json::Map::new();
    for (name, _) in horizons {
        let c = change("miners_hold", name);
        yields.insert(name.clone(), pct(c.filter(|_| free > 0.0).map(|c| c.growth)));
        drops.insert(name.clone(), pct(c.map(|c| 1.0 - c.price_ratio)));
    }
    let fpy = change("miners_hold", "four_weeks").filter(|_| free > 0.0).map(|c| c.growth);
    yields.insert("year".into(), pct(fpy.map(|y| y * 365.25 / 28.0)));
    let d28 = change("miners_hold", "four_weeks").map(|c| 1.0 - c.price_ratio);
    let d28_pressure = change("miners_sell", "four_weeks").map(|c| 1.0 - c.price_ratio);
    let combine = |d: Option<f64>| fpy.zip(d).map(|(y, d)| (1.0 + y) * (1.0 - d) - 1.0);
    let mut out = serde_json::Map::new();
    out.insert("yield".into(), Json::Object(yields));
    out.insert("price_drop".into(), Json::Object(drops));
    out.insert("net_yield_4w".into(), pct(combine(d28)));
    out.insert("est_yield_4w".into(), pct(combine(d28_pressure)));
    out.insert("price_drop_sell_pressure_4w".into(), pct(d28_pressure));
    out
}

/// Which block each scenario's horizons were projected from.
fn origins(p: &Projections) -> Json {
    let scenarios: serde_json::Map<String, Json> = p
        .by_scenario
        .iter()
        .map(|(scenario, horizons)| {
            let blocks: serde_json::Map<String, Json> =
                horizons.iter().map(|(name, h)| (name.clone(), json!({"from_block": h.from_block}))).collect();
            (scenario.to_string(), Json::Object(blocks))
        })
        .collect();
    Json::Object(scenarios)
}

/// Build the schema 2 document: the state at `snap`, the next block's
/// emissions (`first`) and the projections for `horizons` - the fast ones of
/// this block in the usual columns, the exact runtime runs (if any) under
/// `exact` per subnet. `simulation` describes the settings; which block each
/// horizon was projected from is added.
#[allow(clippy::too_many_arguments)]
pub fn build(
    snap: &Snapshot,
    state: &State,
    timestamp: &str,
    first: &FirstBlock,
    horizons: &[(String, u64)],
    fast: &Projections,
    exact: Option<&Projections>,
    simulation: Json,
) -> Json {
    let State { rows, prune, immunity, refund_block } = state;
    let (prune, immunity, refund_block) = (*prune, *immunity, *refund_block);

    let mut subnets = Vec::new();
    let (mut tao_total, mut locked_total) = (0.0, 0.0);
    for r in rows {
        let id = r.netuid;
        let held = r.held();
        let free = held - r.alpha_protocol;
        let unfavorable = r.registered_at > refund_block;
        let liq = if unfavorable { r.tao_in / (r.alpha_in + held) } else { r.tao_in / held };
        let pool = Pool { tao: r.tao_in, alpha: r.alpha_in, quote_weight: r.quote_weight };
        let equilibrium = pool.equilibrium(held);
        let age = snap.block.saturating_sub(r.registered_at);
        let immune_left = (r.registered_at + immunity).saturating_sub(snap.block);
        let status = if unfavorable {
            json!("unfavorable")
        } else if age < ONE_YEAR {
            json!("young")
        } else {
            Json::Null
        };
        tao_total += r.tao_in;
        locked_total += r.tao_locked;
        let mut row = json!({
            "netuid": id,
            "name": r.name,
            "registered_at": r.registered_at,
            "price": r.price,
            "moving_price": r.moving_price,
            "dereg": {
                "next": prune == Some(id),
                "status": status,
                "age_days": age as f64 / DAY as f64,
                "immune_days_left": immune_left as f64 / DAY as f64,
            },
            "low_price": r.low_price,
            "low_pct": pct(Some(r.low_price / r.price)),
            "tao_in": r.tao_in,
            "alpha_in": r.alpha_in,
            "alpha_out": r.alpha_out,
            "alpha_held": held,
            "alpha_protocol": r.alpha_protocol,
            "alpha_burned": r.alpha_burned,
            "alpha_pending": r.pending,
            "burn_pct": pct(Some(r.alpha_burned / r.alpha_out)),
            "alpha_ratio": r.alpha_in / held,
            "mcap": r.price * (r.alpha_in + held),
            "tao_locked": r.tao_locked,
            "tao_dereg_excess": pool.dereg_excess(held, unfavorable),
            "eq_price": equilibrium.as_ref().map(|e| e["price"].clone()),
            "equilibrium": equilibrium,
            "liq_price": liq,
            "liq_pct": pct(Some(liq / r.price)),
            "root_prop": r.root_prop,
            "tao_emission": (first.tao_in_emission.get(&id).copied().unwrap_or(0)
                + first.excess_tao.get(&id).copied().unwrap_or(0)) as f64 / RAO,
            "chain_buy": first.excess_tao.get(&id).copied().unwrap_or(0) as f64 / RAO,
            "alpha_emission": first.alpha_out_emission.get(&id).copied().unwrap_or(0) as f64 / RAO,
            "gamma_share": r.gamma_share,
            "miner_burn": r.miner_burned * 100.0,
        });
        let fields = row.as_object_mut().expect("a JSON object");
        fields.extend(projected(fast, horizons, id, free));
        if let Some(exact) =
            exact.filter(|e| e.by_scenario.values().any(|h| h.values().any(|x| x.changes.contains_key(&id))))
        {
            fields.insert("exact".into(), Json::Object(projected(exact, horizons, id, free)));
        }
        subnets.push(row);
    }

    let chain_buys: f64 = first.excess_tao.values().map(|v| *v as f64 / RAO).sum();
    let mut by_block: BTreeMap<&str, Json> = BTreeMap::new();
    by_block.insert("tao_in", json!(tao_total));
    by_block.insert("tao_locked", json!(locked_total));
    by_block.insert("chain_buys_per_block", json!(chain_buys));
    let mut simulation = simulation;
    simulation["projections"] = origins(fast);
    if let Some(exact) = exact {
        simulation["exact"] = origins(exact);
    }
    json!({
        "schema_version": 2,
        "block": snap.block,
        "block_hash": snap.hash,
        "generated_at": timestamp,
        "generator": concat!("dtaostats_native ", env!("CARGO_PKG_VERSION")),
        "simulation": simulation,
        "chain": {
            "network_immunity_period": immunity,
            "tao_in_refund_block": refund_block,
        },
        "totals": by_block,
        "subnets": subnets,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn constant_product_pool_math() {
        let pool = Pool { tao: 100.0, alpha: 1000.0, quote_weight: 0.5 };
        assert!((pool.buy_cost(500.0) - 100.0).abs() < 1e-9, "x·y = k: half the alpha costs the whole TAO side");
        assert!((pool.sell_out(1000.0) - 50.0).abs() < 1e-9);
        assert!(pool.buy_cost(1000.0).is_infinite());
        // Holders own 3000 α: they sell until price = τ / held.
        let eq = pool.equilibrium(3000.0).unwrap();
        assert_eq!(eq["action"], "sell");
        let (d, price) = (eq["alpha"].as_f64().unwrap(), eq["price"].as_f64().unwrap());
        let tao_after = 100.0 - pool.sell_out(d);
        assert!((price - tao_after / (3000.0 - d)).abs() < 1e-12);
    }

    #[test]
    fn dereg_excess_is_zero_when_buying_does_not_pay() {
        // Holders own far more than the pool: a payout per α is below the price.
        let pool = Pool { tao: 100.0, alpha: 1000.0, quote_weight: 0.5 };
        assert_eq!(pool.dereg_excess(1e9, false), 0.0);
        // Few holders and a rich pool: buying and dissolving pays.
        assert!(pool.dereg_excess(10.0, false) > 0.0);
    }
}

/// `dtaostats.json`'s subnets as CSV: one row per subnet, nested fields
/// flattened with dots (`price_drop.week`), the block in the first column,
/// then `netuid` and `name`, then every other field in name order. Missing
/// values are empty.
pub fn csv(doc: &Json) -> String {
    fn flatten(prefix: &str, value: &Json, out: &mut BTreeMap<String, Json>) {
        match value {
            Json::Object(map) => {
                for (k, v) in map {
                    let key = if prefix.is_empty() { k.clone() } else { format!("{prefix}.{k}") };
                    flatten(&key, v, out);
                }
            }
            other => {
                out.insert(prefix.to_string(), other.clone());
            }
        }
    }
    fn cell(value: Option<&Json>) -> String {
        match value {
            None | Some(Json::Null) => String::new(),
            Some(Json::String(s)) if s.contains([',', '"', '\n', '\r']) => format!("\"{}\"", s.replace('"', "\"\"")),
            Some(Json::String(s)) => s.clone(),
            Some(other) => other.to_string(),
        }
    }
    let rows: Vec<BTreeMap<String, Json>> = doc["subnets"]
        .as_array()
        .map(|subnets| {
            subnets
                .iter()
                .map(|s| {
                    let mut row = BTreeMap::new();
                    flatten("", s, &mut row);
                    row
                })
                .collect()
        })
        .unwrap_or_default();
    let mut columns: Vec<String> = vec!["netuid".into(), "name".into()];
    let rest: std::collections::BTreeSet<&String> =
        rows.iter().flat_map(|r| r.keys()).filter(|k| *k != "netuid" && *k != "name").collect();
    columns.extend(rest.into_iter().cloned());
    let block = cell(doc.get("block"));
    let mut out = String::from("block,");
    out.push_str(&columns.join(","));
    out.push('\n');
    for row in &rows {
        out.push_str(&block);
        for c in &columns {
            out.push(',');
            out.push_str(&cell(row.get(c)));
        }
        out.push('\n');
    }
    out
}

#[cfg(test)]
mod csv_tests {
    use super::*;

    #[test]
    fn csv_flattens_quotes_and_leaves_missing_cells_empty() {
        let doc = json!({
            "block": 7,
            "subnets": [
                {"netuid": 1, "name": "a,b", "price": 0.5, "price_drop": {"day": 1.25, "week": null}},
                {"netuid": 2, "name": "say \"hi\"", "price": 2, "exact": {"price_drop": {"day": 3}}},
            ]
        });
        assert_eq!(
            csv(&doc),
            "block,netuid,name,exact.price_drop.day,price,price_drop.day,price_drop.week\n\
             7,1,\"a,b\",,0.5,1.25,\n\
             7,2,\"say \"\"hi\"\"\",3,2,,\n"
        );
    }
}
