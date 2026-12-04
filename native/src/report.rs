//! dtaostats figures read from the (simulated) chain state with the runtime's own
//! functions. Field names follow the Python backend and today's dtaostats.json, so the
//! frontend reads the output unchanged.

use crate::sim::Sim;
use frame_support::storage::{with_transaction, TransactionOutcome};
use node_subtensor_runtime::Runtime;
use pallet_subtensor::{
    MinerBurned, NetworkRegisteredAt, NetworksAdded, RootProp, SubnetAlphaIn, SubnetAlphaOut, SubnetMechanism,
    SubnetMovingPrice, SubnetProtocolAlpha, SubnetTAO, TotalAlphaStaked,
};
use serde_json::{json, Map, Value};
use sp_runtime::{traits::Zero, DispatchError};
use std::collections::BTreeMap;
use subtensor_runtime_common::{AlphaBalance, NetUid, TaoBalance, Token};
use subtensor_swap_interface::SwapHandler;

type Subtensor = pallet_subtensor::Pallet<Runtime>;
type Swap = <Runtime as pallet_subtensor::Config>::SwapInterface;
const RAO: f64 = 1e9;

/// State of one subnet at one moment.
#[derive(Clone, Debug, Default)]
pub struct Subnet {
    pub price: f64,
    pub moving_price: f64,
    pub tao_in: f64,
    pub alpha_in: f64,
    pub alpha_out: f64,
    pub alpha_staked: f64,
    pub alpha_protocol: f64,
    pub root_prop: f64,
    pub miner_burned: f64,
    pub registered_at: u64,
    pub quote_weight: f64,
    /// Pool after every staker sold all their alpha (runtime swap, rolled back).
    pub dumped: Option<(f64, f64)>, // (price, tao left)
}

/// Read every dynamic subnet. Call inside `RemoteExt::run`.
pub fn read_subnets(with_dump: bool) -> BTreeMap<u16, Subnet> {
    let mut out = BTreeMap::new();
    for (netuid, added) in NetworksAdded::<Runtime>::iter() {
        if !added || netuid.is_root() || SubnetMechanism::<Runtime>::get(netuid) != 1 {
            continue;
        }
        let staked = TotalAlphaStaked::<Runtime>::get(netuid);
        let mut s = Subnet {
            price: Swap::current_alpha_price(netuid).to_num::<f64>(),
            moving_price: SubnetMovingPrice::<Runtime>::get(netuid).to_num::<f64>(),
            tao_in: SubnetTAO::<Runtime>::get(netuid).to_u64() as f64 / RAO,
            alpha_in: SubnetAlphaIn::<Runtime>::get(netuid).to_u64() as f64 / RAO,
            alpha_out: SubnetAlphaOut::<Runtime>::get(netuid).to_u64() as f64 / RAO,
            alpha_staked: staked.to_u64() as f64 / RAO,
            alpha_protocol: SubnetProtocolAlpha::<Runtime>::get(netuid).to_u64() as f64 / RAO,
            root_prop: RootProp::<Runtime>::get(netuid).to_num::<f64>(),
            miner_burned: MinerBurned::<Runtime>::get(netuid).to_num::<f64>(),
            registered_at: NetworkRegisteredAt::<Runtime>::get(netuid),
            quote_weight: pallet_subtensor_swap::SwapBalancer::<Runtime>::get(netuid)
                .get_quote_weight()
                .deconstruct() as f64
                / 1e18,
            dumped: None,
        };
        if with_dump {
            // Nothing to sell: the pool stays as it is.
            s.dumped = if staked.is_zero() { Some((s.price, s.tao_in)) } else { dump(netuid, staked) };
        }
        out.insert(u16::from(netuid), s);
    }
    out
}

/// Sell all staked alpha through the runtime's swap (fees included) and roll back.
fn dump(netuid: NetUid, staked: AlphaBalance) -> Option<(f64, f64)> {
    with_transaction(|| {
        let r: Result<(f64, f64), DispatchError> =
            Subtensor::swap_alpha_for_tao(netuid, staked, Swap::min_price::<TaoBalance>(), false).map(|_| {
                (
                    Swap::current_alpha_price(netuid).to_num::<f64>(),
                    SubnetTAO::<Runtime>::get(netuid).to_u64() as f64 / RAO,
                )
            });
        TransactionOutcome::Rollback(r)
    })
    .ok()
}

#[derive(Clone)]
pub struct Horizon {
    pub label: String,
    pub blocks: u64,
}

/// A simulated horizon: where it started and the state it reached.
#[derive(Clone)]
pub struct Projection {
    pub from_block: u64,
    pub start_price: BTreeMap<u16, f64>,
    pub subnets: BTreeMap<u16, Subnet>,
    pub growth: BTreeMap<u16, f64>,
    pub seconds: f64,
}

/// Run the simulation to every horizon (sorted by length) and keep the state there.
pub fn project(
    sim: &mut Sim,
    horizons: &[Horizon],
    mut progress: impl FnMut(&Sim),
) -> Result<Vec<Projection>, String> {
    let t = std::time::Instant::now();
    let start = sim.block;
    let start_price: BTreeMap<u16, f64> =
        sim.ext.run(|| read_subnets(false))?.into_iter().map(|(n, s)| (n, s.price)).collect();
    let mut out = vec![];
    for h in horizons {
        while sim.block < start + h.blocks {
            sim.step()?;
            progress(sim);
        }
        let subnets = sim.ext.run(|| read_subnets(false))?;
        out.push(Projection {
            from_block: start,
            start_price: start_price.clone(),
            subnets,
            growth: sim.stake_growth.clone(),
            seconds: t.elapsed().as_secs_f64(),
        });
    }
    Ok(out)
}

fn pct(v: f64) -> Value {
    if v.is_finite() {
        json!((v * 1e6).round() / 1e4)
    } else {
        Value::Null
    }
}

fn num(v: f64) -> Value {
    if v.is_finite() {
        json!(v)
    } else {
        Value::Null
    }
}

/// Today's names for the price-drop columns of the default horizons.
fn drop_name(label: &str) -> String {
    match label {
        "day" => "one_day".into(),
        "week" => "one_week".into(),
        "4week" => "four_weeks".into(),
        other => other.into(),
    }
}

/// The dtaostats.json document: {"block", "time", ..., "sn<N>": {...}}. The current
/// figures are for `block`; each horizon's figures come from its latest projection
/// (None: not finished yet), measured from that projection's own starting block.
pub fn document(
    block: u64,
    time: f64,
    spec: u32,
    now: &BTreeMap<u16, Subnet>,
    horizons: &[Horizon],
    projections: &[Option<Projection>],
    mut extra: Map<String, Value>,
) -> Value {
    let mut doc = Map::new();
    doc.insert("block".into(), json!(block));
    doc.insert("time".into(), json!(time));
    doc.insert("spec_version".into(), json!(spec));
    let origin: Map<String, Value> = horizons
        .iter()
        .zip(projections)
        .map(|(h, p)| {
            let v = p.as_ref().map_or(
                Value::Null,
                |p| json!({"from_block": p.from_block, "blocks": h.blocks, "seconds": p.seconds.round()}),
            );
            (h.label.clone(), v)
        })
        .collect();
    extra.insert("projections".into(), Value::Object(origin));
    doc.extend(extra);
    let longest = horizons.last().map(|h| (h.label.clone(), h.blocks as f64 / 7200.0));
    let mut order: Vec<_> = now.iter().collect();
    order.sort_by(|a, b| a.1.price.partial_cmp(&b.1.price).unwrap_or(std::cmp::Ordering::Equal));
    for (&netuid, s) in order {
        let held = s.alpha_staked + s.alpha_protocol;
        let r = (1.0 - s.quote_weight) / s.quote_weight;
        let mut rec = Map::new();
        rec.insert("registered_at".into(), json!(s.registered_at));
        rec.insert("price".into(), num(s.price));
        rec.insert("moving_price".into(), num(s.moving_price));
        rec.insert("tao_in".into(), num(s.tao_in));
        rec.insert("alpha_in".into(), num(s.alpha_in));
        rec.insert("alpha_out".into(), num(s.alpha_out));
        rec.insert("alpha_held".into(), num(held));
        rec.insert("alpha_protocol".into(), num(s.alpha_protocol));
        rec.insert("alpha_burned".into(), num(s.alpha_out - held));
        rec.insert("root_prop".into(), num(s.root_prop));
        rec.insert("miner_burn".into(), num(s.miner_burned * 100.0));
        rec.insert("balancer_weight".into(), num(s.quote_weight));
        if s.price > 0.0 && s.alpha_in > 0.0 {
            if let Some((low, locked)) = s.dumped {
                rec.insert("low_price".into(), num(low));
                rec.insert("low_price/price%".into(), num(low / s.price * 100.0));
                rec.insert("tao_locked".into(), num(locked));
            }
            if held > 0.0 {
                let liq = s.tao_in / held;
                // Trade until the pool price equals the liquidation price.
                let x_eq = s.alpha_in + (r * held - s.alpha_in) / (r + 1.0);
                let y_eq = s.tao_in * (s.alpha_in / x_eq).powf(r);
                rec.insert("liq_price".into(), num(liq));
                rec.insert("liq_price/price%".into(), num(liq / s.price * 100.0));
                rec.insert("eq_price".into(), num(r * y_eq / x_eq));
                rec.insert("alpha_in/alpha_held".into(), num(s.alpha_in / held));
                rec.insert("alpha_ratio".into(), num(s.alpha_in / held));
                if s.alpha_out > 0.0 {
                    rec.insert("alpha_burned%".into(), num((s.alpha_out - held) / s.alpha_out * 100.0));
                }
            }
        }
        for (h, p) in horizons.iter().zip(projections) {
            let Some(p) = p else { continue };
            let growth = p.growth.get(&netuid).copied().unwrap_or(1.0);
            rec.insert(format!("yield_per_{}%", h.label), pct(growth - 1.0));
            if let (Some(later), Some(&start)) = (p.subnets.get(&netuid), p.start_price.get(&netuid)) {
                rec.insert(format!("price_{}", h.label), num(later.price));
                if start > 0.0 {
                    rec.insert(
                        format!("price_drop_{}%", drop_name(&h.label)),
                        pct(1.0 - later.price / start),
                    );
                }
            }
        }
        if let (Some((label, days)), Some(Some(p))) = (&longest, projections.last()) {
            let growth = p.growth.get(&netuid).copied().unwrap_or(1.0);
            rec.insert("yield_per_year%".into(), pct((growth - 1.0) * 365.0 / days));
            if let (Some(later), Some(&start)) = (p.subnets.get(&netuid), p.start_price.get(&netuid)) {
                if start > 0.0 {
                    rec.insert(
                        format!("net_yield_per_{label}%"),
                        pct(growth * later.price / start - 1.0),
                    );
                }
            }
        }
        doc.insert(format!("sn{netuid}"), Value::Object(rec));
    }
    Value::Object(doc)
}
