//! The JSON document written for each block. This is the only place that defines
//! field names and units; everything else in the crate works with runtime types.
//!
//! The layout is "schema 2" of this project, shared with its Python backend so that
//! the frontend reads either: `time`, `block`, `meta` and one `sn<netuid>` object per
//! subnet. A subnet starts with the fifteen fields of the previous dtaostats.json in
//! their old order; projections are under `proj.<horizon>.<scenario>`. Amounts are in
//! TAO or alpha, prices in TAO per alpha, shares are fractions of 1 and names ending
//! in `pct` are percentages.

use std::collections::{BTreeMap, BTreeSet};

use frame_support::storage::{TransactionOutcome, storage_prefix, unhashed, with_transaction};
use node_subtensor_runtime::Runtime;
use pallet_alpha_assets::{AlphaBurned, AlphaRecycled};
use pallet_subtensor::{
    GammaEnabled, MinerBurned, NetworkRegisteredAt, RecycleOrBurn, RecycleOrBurnEnum, RootProp, SubnetAlphaIn,
    SubnetAlphaInEmission, SubnetAlphaOut, SubnetAlphaOutEmission, SubnetExcessTao, SubnetMovingPrice,
    SubnetProtocolAlpha, SubnetTAO, SubnetTaoInEmission, TaoInRefundDeploymentBlock, TotalAlphaStaked,
};
use pallet_subtensor_swap::SwapBalancer;
use serde::{Serialize, Serializer};
use sp_runtime::DispatchError;
use subtensor_runtime_common::{NetUid, Token};
use subtensor_swap_interface::SwapHandler;

use crate::metrics::{Pool, percent, ratio};
use crate::rpc::Head;
use crate::settings::Horizon;
use crate::sim::{self, Flows};

type Subtensor = pallet_subtensor::Pallet<Runtime>;
type Swap = pallet_subtensor_swap::Pallet<Runtime>;

pub const SCHEMA: u32 = 2;
/// The projection runs the chain by itself: nobody sells what they are paid.
pub const SCENARIO: &str = "hold";
/// The horizon behind the legacy field `yield_4wpct`.
const FOUR_WEEKS: u32 = 201_600;
/// On-chain amounts are integers in rao: 1e-9 TAO or alpha.
const RAO_PER_UNIT: f64 = 1e9;

fn units(rao: u64) -> f64 {
    rao as f64 / RAO_PER_UNIT
}

/// An emission weight, stored in `u64::MAX` parts, as the fraction the coinbase uses.
fn fraction(parts: u64) -> f64 {
    Subtensor::emission_weight_to_fixed(parts).to_num::<f64>()
}

// ---------------------------------------------------------------------------------
// The state of the chain at one block, real or simulated.

#[derive(Clone)]
pub struct Snapshot {
    pub block: u64,
    /// The block's timestamp in seconds since 1970.
    pub time: f64,
    pub tao_issuance: f64,
    /// TAO minted per block at this issuance.
    pub block_emission: f64,
    /// TAO staked on root.
    pub root_tao: f64,
    /// Weight of root TAO against alpha, 0 to 1.
    pub tao_weight: f64,
    /// Whether the chain keeps root's share of dividends; it recycles it otherwise.
    pub root_sell: bool,
    /// Whether gamma can be minted: it is enabled and the TAO/USD feed is fresh.
    pub gamma_minting: bool,
    pub subnets: BTreeMap<NetUid, SubnetState>,
}

#[derive(Clone)]
pub struct SubnetState {
    pub pool: Pool,
    /// The chain's count of alpha outside the pool.
    pub alpha_out: f64,
    /// Price the chain's swap would start trading at.
    pub trading_price: f64,
    /// The chain's moving average of the price, which decides emission and the prune order.
    pub moving_price: f64,
    /// Root's proportion of the subnet's dividends.
    pub root_prop: f64,
    pub registered_at: u64,
    /// Coming blocks in which a registration cannot remove the subnet.
    pub immune_blocks: u64,
    /// Place in the order of deregistration, 1 being next. `None` while immune.
    pub prune_rank: Option<u32>,
    /// Whether the coinbase emits to the subnet.
    pub emits: bool,
    /// TAO the block's coinbase gave the subnet, and the part of it spent buying alpha.
    pub tao_emission: f64,
    pub chain_buy: f64,
    /// Alpha the block's coinbase put into the pool, and minted outside it.
    pub alpha_in_emission: f64,
    pub alpha_out_emission: f64,
    /// Share of the alpha emission the subnet has set to be burned or recycled.
    pub burn_weight: f64,
    /// Share of the alpha emission that goes to miners.
    pub miner_weight: f64,
    /// Part of miner emission withheld at the last epoch.
    pub miner_burned: f64,
    /// Whether withheld miner emission is recycled, not burned.
    pub recycles: bool,
    /// Emitted liquidity the pool's balancer holds back until it can enter the pool.
    pub tao_reservoir: f64,
    pub alpha_reservoir: f64,
    /// The chain's running totals of alpha burned and recycled.
    pub burned_total: f64,
    pub recycled_total: f64,
}

impl SubnetState {
    /// Share of the alpha emission that is burned, recycled or withheld from miners.
    fn burn_share(&self) -> f64 {
        self.burn_weight + self.miner_weight * self.miner_burned
    }
}

impl Snapshot {
    /// TAO that would stay in the pools if every staker sold.
    fn tao_locked(&self) -> f64 {
        self.subnets.values().map(|subnet| subnet.pool.tao_locked()).sum()
    }
}

/// Reads the current state. Must run inside `RemoteState::execute`.
pub fn snapshot() -> Snapshot {
    let block: u64 = frame_system::Pallet::<Runtime>::block_number().into();
    let netuids = sim::subnets();
    let emitting = Subtensor::get_subnets_to_emit_to(&netuids);
    let root_sell = Subtensor::get_network_root_sell_flag(&emitting);
    let emitting: BTreeSet<NetUid> = emitting.into_iter().collect();
    let prune_rank: BTreeMap<NetUid, u32> = prune_order().into_iter().zip(1..).collect();
    let refund_block = TaoInRefundDeploymentBlock::<Runtime>::get();
    let immunity = Subtensor::get_network_immunity_period();

    let subnets = netuids
        .into_iter()
        .map(|netuid| {
            let registered_at = NetworkRegisteredAt::<Runtime>::get(netuid);
            let pool = Pool {
                tao_in: units(SubnetTAO::<Runtime>::get(netuid).to_u64()),
                alpha_in: units(SubnetAlphaIn::<Runtime>::get(netuid).to_u64()),
                staked: units(TotalAlphaStaked::<Runtime>::get(netuid).to_u64()),
                protocol: units(SubnetProtocolAlpha::<Runtime>::get(netuid).to_u64()),
                quote_weight: SwapBalancer::<Runtime>::get(netuid).get_quote_weight().deconstruct() as f64 / 1e18,
                pool_shares_refund: registered_at > refund_block,
            };
            let chain_buy = units(SubnetExcessTao::<Runtime>::get(netuid).to_u64());
            let state = SubnetState {
                pool,
                alpha_out: units(SubnetAlphaOut::<Runtime>::get(netuid).to_u64()),
                trading_price: Swap::current_alpha_price(netuid).to_num::<f64>(),
                moving_price: SubnetMovingPrice::<Runtime>::get(netuid).to_num::<f64>(),
                root_prop: RootProp::<Runtime>::get(netuid).to_num::<f64>(),
                registered_at,
                // The comparison `get_network_to_prune` makes, as a number of coming blocks:
                // a registration can remove a subnet in the next block at the earliest.
                immune_blocks: registered_at.saturating_add(immunity).saturating_sub(block.saturating_add(1)),
                prune_rank: prune_rank.get(&netuid).copied(),
                emits: emitting.contains(&netuid),
                tao_emission: units(SubnetTaoInEmission::<Runtime>::get(netuid).to_u64()) + chain_buy,
                chain_buy,
                alpha_in_emission: units(SubnetAlphaInEmission::<Runtime>::get(netuid).to_u64()),
                alpha_out_emission: units(SubnetAlphaOutEmission::<Runtime>::get(netuid).to_u64()),
                burn_weight: fraction(Subtensor::get_subnet_burn_emission(netuid))
                    + fraction(Subtensor::get_subnet_recycle_emission(netuid)),
                miner_weight: fraction(Subtensor::get_subnet_miner_emission_cut(netuid)),
                miner_burned: MinerBurned::<Runtime>::get(netuid).to_num::<f64>().min(1.0),
                recycles: matches!(RecycleOrBurn::<Runtime>::try_get(netuid), Ok(RecycleOrBurnEnum::Recycle)),
                tao_reservoir: units(Swap::protocol_tao_reservoir(netuid).to_u64()),
                alpha_reservoir: units(Swap::protocol_alpha_reservoir(netuid).to_u64()),
                burned_total: units(AlphaBurned::<Runtime>::get(netuid).to_u64()),
                recycled_total: units(AlphaRecycled::<Runtime>::get(netuid).to_u64()),
            };
            (netuid, state)
        })
        .collect();

    // `Timestamp::Now`, in milliseconds. Read by name: the pallet is not a dependency.
    let now_ms: u64 = unhashed::get(&storage_prefix(b"Timestamp", b"Now")).unwrap_or(0);
    Snapshot {
        block,
        time: now_ms as f64 / 1000.0,
        tao_issuance: units(Subtensor::get_total_issuance().to_u64()),
        block_emission: units(Subtensor::calculate_block_emission().map(|tao| tao.to_u64()).unwrap_or(0)),
        root_tao: units(SubnetTAO::<Runtime>::get(NetUid::ROOT).to_u64()),
        tao_weight: Subtensor::get_tao_weight().to_num::<f64>(),
        root_sell,
        gamma_minting: GammaEnabled::<Runtime>::get() && sim::oracle_is_live(),
        subnets,
    }
}

/// The order in which registrations in the next block would deregister subnets. The
/// runtime only says which one is next (`get_network_to_prune`), so it is asked again
/// and again, each time with its previous answer made immune; all of it is rolled back.
fn prune_order() -> Vec<NetUid> {
    let subnets = Subtensor::get_all_subnet_netuids().len();
    with_transaction(|| {
        let next = frame_system::Pallet::<Runtime>::block_number().saturating_add(1);
        frame_system::Pallet::<Runtime>::set_block_number(next);
        let mut order = Vec::new();
        while order.len() < subnets
            && let Some(netuid) = Subtensor::get_network_to_prune()
            && !order.contains(&netuid)
        {
            NetworkRegisteredAt::<Runtime>::insert(netuid, u64::from(next));
            order.push(netuid);
        }
        TransactionOutcome::Rollback(Ok::<_, DispatchError>(order))
    })
    .unwrap_or_default()
}

// ---------------------------------------------------------------------------------
// One finished projection.

#[derive(Clone)]
pub struct Projection {
    pub horizon: Horizon,
    /// Block the simulation started from.
    pub from: Head,
    /// Seconds the simulation took, from loading the state.
    pub seconds: f64,
    /// The simulation's first block compared with the real chain, when that was possible.
    pub check: Option<Check>,
    /// Average growth per block of the TAO that would stay in the pools if every staker sold.
    pub locked_increase: f64,
    pub subnets: BTreeMap<NetUid, Projected>,
}

/// `proj.<horizon>.<scenario>`: one subnet at the end of a projection, with what
/// changed since its start block.
#[derive(Clone, Serialize)]
pub struct Projected {
    /// Trading price at the horizon, and its change.
    pub price: f64,
    pub price_chg_pct: f64,
    /// Growth of one staked alpha from validator dividends.
    pub yield_pct: f64,
    /// The same valued in TAO: yield and price change together.
    pub net_yield_pct: f64,
    /// TAO in the pool.
    pub tao_in: f64,
    /// TAO the chain put into the pool over the horizon.
    pub tao_emission: f64,
    /// Of that, TAO spent buying alpha.
    pub chain_buy: f64,
    /// Share of the TAO emission in the horizon's last block.
    pub emission_share: f64,
    // The rest is specific to this backend.
    pub alpha_in: f64,
    pub alpha_out: f64,
    pub alpha_staked: f64,
    /// Alpha paid over the horizon to validators and their stakers, to root stakers,
    /// to miners and to the subnet owner.
    pub to_stakers: f64,
    pub to_root: f64,
    pub to_miners: f64,
    pub to_owner: f64,
    /// Alpha burned and recycled over the horizon, from every cause.
    pub burned: f64,
    pub recycled: f64,
    /// Epochs the subnet ran.
    pub epochs: u32,
}

impl Projection {
    /// What the simulation says at `horizon`, given the state it started from, the state
    /// it reached and what was paid in between.
    pub fn new(
        horizon: &Horizon,
        from: &Head,
        start: &Snapshot,
        end: &Snapshot,
        flows: &BTreeMap<NetUid, Flows>,
        seconds: f64,
    ) -> Self {
        let emitted: f64 = end.subnets.values().map(|subnet| subnet.tao_emission).sum();
        let mut locked = 0.0;
        let subnets = end
            .subnets
            .iter()
            // A subnet registered during the projection has no start to compare with.
            .filter_map(|(netuid, state)| Some((netuid, state, start.subnets.get(netuid)?)))
            .map(|(netuid, state, before)| {
                let paid = flows.get(netuid).copied().unwrap_or_default();
                // Payouts are tracked, not staked to accounts (`sim.rs`, deviation 1).
                let staked = state.pool.staked + units(paid.paid_unstaked());
                locked += Pool { staked, ..state.pool }.tao_locked();
                let relative =
                    if before.trading_price > 0.0 { state.trading_price / before.trading_price } else { 1.0 };
                let projected = Projected {
                    price: state.trading_price,
                    price_chg_pct: percent(relative),
                    yield_pct: percent(paid.stake_index),
                    net_yield_pct: percent(paid.stake_index * relative),
                    tao_in: state.pool.tao_in,
                    tao_emission: units(paid.tao_injected) + units(paid.tao_chain_buys),
                    chain_buy: units(paid.tao_chain_buys),
                    emission_share: ratio(state.tao_emission, emitted),
                    alpha_in: state.pool.alpha_in,
                    alpha_out: state.alpha_out,
                    alpha_staked: staked,
                    to_stakers: units(paid.alpha_to_stakers),
                    to_root: units(paid.alpha_to_root),
                    to_miners: units(paid.alpha_to_miners),
                    to_owner: units(paid.alpha_to_owner),
                    burned: state.burned_total - before.burned_total,
                    recycled: state.recycled_total - before.recycled_total,
                    epochs: paid.epochs,
                };
                (*netuid, projected)
            })
            .collect();
        Self {
            horizon: horizon.clone(),
            from: from.clone(),
            seconds,
            check: None,
            locked_increase: (locked - start.tao_locked()) / f64::from(horizon.blocks.max(1)),
            subnets,
        }
    }
}

/// Outcome of comparing one simulated block with the chain's real next block.
#[derive(Clone, Debug, Serialize)]
pub struct Check {
    /// The real block compared against.
    pub block: u64,
    /// Whether every difference from the chain has an explanation.
    pub ok: bool,
    /// Subnets compared.
    pub subnets: usize,
    /// Largest unexplained difference, in the integer units the chain stores (rao, or
    /// the last bits of a fixed-point number).
    pub max_diff: f64,
    /// Names of the values that differ without an explanation.
    pub failed: Vec<&'static str>,
    /// Values compared across all subnets (pool, prices, pending emission, counters).
    pub values: usize,
    /// Values identical to the chain's, to the last bit.
    pub exact: usize,
    /// Differences on subnets that extrinsics touched in that block. Expected: the
    /// projection assumes no trades.
    pub traded: usize,
    /// Differences in how much alpha a payout burned or recycled: an epoch that ran in
    /// that block, or queued root dividends the chain recycled. Expected: payouts are
    /// simulated in aggregate.
    pub payouts: usize,
    /// Differences with neither explanation.
    pub unexplained: usize,
}

// ---------------------------------------------------------------------------------
// What is written.

pub struct Report {
    /// The block's timestamp in seconds since 1970.
    pub time: f64,
    pub block: u64,
    pub meta: Meta,
    /// One object per subnet, written as `sn<netuid>`.
    pub subnets: Vec<(u16, Subnet)>,
}

#[derive(Serialize)]
pub struct Meta {
    pub schema: u32,
    pub generator: String,
    pub block_hash: String,
    /// Runtime version of the chain at the block.
    pub spec_version: u32,
    /// Runtime version linked into this binary. Where the two differ, the projections
    /// ran other logic than the chain's and the binary needs rebuilding.
    pub checked_spec_version: u32,
    /// The latest first-block check among the projections in the document.
    pub check: Option<Check>,
    /// Label to number of blocks, as configured.
    pub horizons: Ordered<u32>,
    pub scenarios: Ordered<Scenario>,
    /// Block each projection in the document started from. A long projection takes
    /// many blocks to compute, so it starts from an earlier block than the document's.
    pub projected_from: Ordered<u64>,
    pub network: Network,
    /// Seconds spent on the document, projections included when it waited for them.
    pub seconds: f64,
}

/// Fraction of what they are paid that miners, the owner and root stakers sell.
#[derive(Serialize)]
pub struct Scenario {
    pub miners_sell: f64,
    pub owner_sell: f64,
    pub root_sell: f64,
}

/// Figures for the network as a whole. Rates are per block, in TAO.
#[derive(Serialize)]
pub struct Network {
    pub subnets: usize,
    pub tao_issuance: f64,
    pub block_emission: f64,
    pub root_tao: f64,
    pub tao_weight: f64,
    /// Sums of the subnets' fields of the same name.
    pub tao_in: f64,
    pub tao_locked: f64,
    /// What the block's coinbase gave to subnets, and the part of it spent buying alpha.
    pub tao_emission: f64,
    pub chain_buy: f64,
    /// Alpha burned, recycled or withheld from miners per block, valued at each subnet's price.
    pub burned_tao: f64,
    /// Average growth per block of `tao_locked` over the shortest projection.
    pub locked_increase: Option<f64>,
    /// While false, root's share of dividends is recycled.
    pub root_sell: bool,
    /// Whether gamma can be minted: it is enabled and the TAO/USD price feed is at most
    /// 300 blocks old. A projection keeps this as it is (`sim.rs`, deviation 2).
    pub gamma_minting: bool,
}

#[derive(Serialize)]
pub struct Subnet {
    // The fifteen fields of the previous dtaostats.json, in its order.
    pub price: f64,
    pub trading_price: f64,
    pub low_price: f64,
    pub tao_in: f64,
    pub alpha_in: f64,
    pub alpha_out: f64,
    pub alpha_held: f64,
    pub alpha_burned: f64,
    pub alpha_ratio: f64,
    pub tao_locked: f64,
    pub tao_dereg_excess: f64,
    pub liq_price: f64,
    pub root_prop: f64,
    pub yield_4wpct: Option<f64>,
    pub burnpct: f64,
    // Added by schema 2.
    pub eq_price: f64,
    pub alpha_protocol: f64,
    pub moving_price: f64,
    pub quote_weight: f64,
    pub registered_at: u64,
    pub immune_blocks: u64,
    pub unfavorable_dereg: bool,
    pub prune_rank: Option<u32>,
    pub emits: bool,
    pub emission_share: f64,
    pub tao_emission: f64,
    pub chain_buy: f64,
    pub alpha_in_emission: f64,
    pub alpha_out_emission: f64,
    pub miner_burned: f64,
    pub recycles: bool,
    // Specific to this backend.
    pub tao_reservoir: f64,
    pub alpha_reservoir: f64,
    /// Horizon label, then scenario.
    pub proj: Ordered<Ordered<Projected>>,
}

/// A JSON object whose keys keep the order they were given in.
pub struct Ordered<T>(pub Vec<(String, T)>);

impl<T: Serialize> Serialize for Ordered<T> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_map(self.0.iter().map(|(key, value)| (key, value)))
    }
}

impl Report {
    /// Assembles the document for `head` from its state and whatever projections
    /// exist. `horizons` are the configured ones, with or without a projection yet.
    pub fn new(
        head: &Head,
        chain_spec_version: u32,
        now: &Snapshot,
        projections: &[Projection],
        horizons: &[Horizon],
        seconds: f64,
    ) -> Self {
        let mut projections: Vec<&Projection> = projections.iter().collect();
        projections.sort_by_key(|projection| projection.horizon.blocks);
        // `yield_4wpct` is the four-week net yield; without a four-week projection it
        // is scaled from the longest one there is.
        let legacy = projections
            .iter()
            .find(|projection| projection.horizon.blocks == FOUR_WEEKS)
            .or(projections.last())
            .map(|projection| (*projection, f64::from(FOUR_WEEKS) / f64::from(projection.horizon.blocks.max(1))));
        let emitted: f64 = now.subnets.values().map(|subnet| subnet.tao_emission).sum();

        let subnets: Vec<(u16, Subnet)> = now
            .subnets
            .iter()
            .map(|(netuid, state)| {
                let pool = &state.pool;
                let proj = projections
                    .iter()
                    .filter_map(|projection| {
                        let projected = projection.subnets.get(netuid)?.clone();
                        let scenarios = Ordered(vec![(SCENARIO.to_string(), projected)]);
                        Some((projection.horizon.label.clone(), scenarios))
                    })
                    .collect();
                let subnet = Subnet {
                    price: pool.price(),
                    trading_price: state.trading_price,
                    low_price: pool.low_price(),
                    tao_in: pool.tao_in,
                    alpha_in: pool.alpha_in,
                    alpha_out: state.alpha_out,
                    alpha_held: pool.held(),
                    alpha_burned: state.alpha_out - pool.held(),
                    alpha_ratio: ratio(pool.alpha_in, pool.held()),
                    tao_locked: pool.tao_locked(),
                    tao_dereg_excess: pool.dereg_excess(),
                    liq_price: pool.liq_price(),
                    root_prop: state.root_prop,
                    yield_4wpct: legacy.and_then(|(projection, scale)| {
                        projection.subnets.get(netuid).map(|projected| projected.net_yield_pct * scale)
                    }),
                    burnpct: state.burn_share(),
                    eq_price: pool.eq_price(),
                    alpha_protocol: pool.protocol,
                    moving_price: state.moving_price,
                    quote_weight: pool.quote_weight,
                    registered_at: state.registered_at,
                    immune_blocks: state.immune_blocks,
                    unfavorable_dereg: pool.pool_shares_refund,
                    prune_rank: state.prune_rank,
                    emits: state.emits,
                    emission_share: ratio(state.tao_emission, emitted),
                    tao_emission: state.tao_emission,
                    chain_buy: state.chain_buy,
                    alpha_in_emission: state.alpha_in_emission,
                    alpha_out_emission: state.alpha_out_emission,
                    miner_burned: state.miner_burned,
                    recycles: state.recycles,
                    tao_reservoir: state.tao_reservoir,
                    alpha_reservoir: state.alpha_reservoir,
                    proj: Ordered(proj),
                };
                (u16::from(*netuid), subnet)
            })
            .collect();

        let network = Network {
            subnets: subnets.len(),
            tao_issuance: now.tao_issuance,
            block_emission: now.block_emission,
            root_tao: now.root_tao,
            tao_weight: now.tao_weight,
            tao_in: now.subnets.values().map(|subnet| subnet.pool.tao_in).sum(),
            tao_locked: now.tao_locked(),
            tao_emission: emitted,
            chain_buy: now.subnets.values().map(|subnet| subnet.chain_buy).sum(),
            burned_tao: now
                .subnets
                .values()
                .filter(|subnet| subnet.emits)
                .map(|subnet| subnet.alpha_out_emission * subnet.burn_share() * subnet.trading_price)
                .sum(),
            locked_increase: projections.first().map(|projection| projection.locked_increase),
            root_sell: now.root_sell,
            gamma_minting: now.gamma_minting,
        };
        let meta = Meta {
            schema: SCHEMA,
            generator: format!("{} {}", env!("CARGO_PKG_NAME"), env!("CARGO_PKG_VERSION")),
            block_hash: head.hash.clone(),
            spec_version: chain_spec_version,
            checked_spec_version: node_subtensor_runtime::VERSION.spec_version,
            check: projections
                .iter()
                .filter_map(|projection| projection.check.as_ref())
                .max_by_key(|check| check.block)
                .cloned(),
            horizons: Ordered(horizons.iter().map(|horizon| (horizon.label.clone(), horizon.blocks)).collect()),
            scenarios: Ordered(vec![(
                SCENARIO.to_string(),
                Scenario { miners_sell: 0.0, owner_sell: 0.0, root_sell: 0.0 },
            )]),
            projected_from: Ordered(
                projections
                    .iter()
                    .map(|projection| (projection.horizon.label.clone(), projection.from.number))
                    .collect(),
            ),
            network,
            seconds,
        };
        Self { time: now.time, block: head.number, meta, subnets }
    }

    /// The document as text, one line per top-level key.
    pub fn to_json(&self) -> Result<String, serde_json::Error> {
        let mut lines = vec![
            format!("\"time\": {}", serde_json::to_string(&self.time)?),
            format!("\"block\": {}", self.block),
            format!("\"meta\": {}", serde_json::to_string(&self.meta)?),
        ];
        for (netuid, subnet) in &self.subnets {
            lines.push(format!("\"sn{netuid}\": {}", serde_json::to_string(subnet)?));
        }
        Ok(format!("{{\n{}\n}}\n", lines.join(",\n")))
    }
}

#[cfg(test)]
mod tests {
    use pallet_subtensor::{NetworkImmunityPeriod, NetworksAdded, SubnetMechanism};
    use serde_json::Value;
    use subtensor_runtime_common::{AlphaBalance, TaoBalance};

    use super::*;
    use crate::rpc::fake::FakeNode;
    use crate::state::RemoteState;

    /// What `build` returns after running in an otherwise empty chain.
    fn in_an_empty_chain<R>(build: impl FnOnce() -> R) -> R {
        let mut state = RemoteState::new("0x00".into(), sim::stubbed_items(), sim::discarded_items(), 1000);
        state.execute(&mut FakeNode::default(), build).unwrap()
    }

    fn subnet(tao_in: f64, trading_price: f64) -> SubnetState {
        SubnetState {
            pool: Pool {
                tao_in,
                alpha_in: 1000.0,
                staked: 400.0,
                protocol: 100.0,
                quote_weight: 0.5,
                pool_shares_refund: true,
            },
            alpha_out: 520.0,
            trading_price,
            moving_price: 0.09,
            root_prop: 0.25,
            registered_at: 7,
            immune_blocks: 0,
            prune_rank: Some(1),
            emits: true,
            tao_emission: 0.3,
            chain_buy: 0.1,
            alpha_in_emission: 1.0,
            alpha_out_emission: 1.0,
            burn_weight: 0.0,
            miner_weight: 0.41,
            miner_burned: 0.5,
            recycles: false,
            tao_reservoir: 0.0,
            alpha_reservoir: 0.0,
            burned_total: 3.0,
            recycled_total: 1.0,
        }
    }

    fn state(block: u64, tao_in: f64, trading_price: f64) -> Snapshot {
        Snapshot {
            block,
            time: 1_796_287_464.0,
            tao_issuance: 11_789_348.0,
            block_emission: 0.5,
            root_tao: 6_000_000.0,
            tao_weight: 0.18,
            root_sell: true,
            gamma_minting: true,
            subnets: BTreeMap::from([
                (NetUid::from(2), subnet(tao_in, trading_price)),
                (NetUid::from(10), subnet(tao_in, trading_price)),
            ]),
        }
    }

    fn head(number: u64) -> Head {
        Head { number, hash: format!("0x{number:064x}"), parent: String::new() }
    }

    fn horizon(label: &str, blocks: u32) -> Horizon {
        Horizon { label: label.into(), blocks }
    }

    /// One projection of sn2 and sn10: the pool doubles its TAO and the price rises by
    /// a quarter while a staked alpha grows by a tenth.
    fn projection(horizon: &Horizon) -> Projection {
        let paid = Flows {
            alpha_to_stakers: 40_000_000_000,
            alpha_to_miners: 30_000_000_000,
            alpha_to_root: 10_000_000_000,
            tao_injected: 60_000_000_000,
            tao_chain_buys: 40_000_000_000,
            epochs: 20,
            stake_index: 1.1,
            ..Flows::default()
        };
        let flows = BTreeMap::from([(NetUid::from(2), paid), (NetUid::from(10), paid)]);
        Projection::new(horizon, &head(90), &state(90, 100.0, 0.1), &state(7290, 200.0, 0.125), &flows, 1.5)
    }

    /// sn86 as the previous site published it for block 9,640,282, read back through the
    /// runtime from the same amounts placed in an otherwise empty chain.
    #[test]
    fn a_snapshot_of_runtime_state_gives_the_previous_sites_figures() {
        use codec::Encode;

        let netuid = NetUid::from(86);
        let now = in_an_empty_chain(|| {
            frame_system::Pallet::<Runtime>::set_block_number(9_640_282);
            NetworksAdded::<Runtime>::insert(netuid, true);
            SubnetMechanism::<Runtime>::insert(netuid, 1);
            NetworkRegisteredAt::<Runtime>::insert(netuid, 9_289_319);
            NetworkImmunityPeriod::<Runtime>::put(432_000);
            TaoInRefundDeploymentBlock::<Runtime>::put(8_334_450);
            SubnetTAO::<Runtime>::insert(netuid, TaoBalance::from(209_995_695_370u64));
            SubnetAlphaIn::<Runtime>::insert(netuid, AlphaBalance::from(273_568_597_107_102u64));
            SubnetAlphaOut::<Runtime>::insert(netuid, AlphaBalance::from(191_380_751_979_094u64));
            TotalAlphaStaked::<Runtime>::insert(netuid, AlphaBalance::from(191_186_033_471_558u64));
            // The pool's weight, in parts of 1e18. Its type is private to the swap pallet.
            let weight = 499_999_843_486_307_500u64;
            unhashed::put_raw(&SwapBalancer::<Runtime>::hashed_key_for(netuid), &weight.encode());
            snapshot()
        });
        let report = Report::new(&head(9_640_282), 498, &now, &[], &[], 0.0);
        let (number, sn86) = &report.subnets[0];
        assert_eq!((*number, report.subnets.len()), (86, 1));
        for (ours, theirs) in [
            (sn86.price, 0.0007676162307758839),
            (sn86.trading_price, 0.0007676167113458371),
            (sn86.low_price, 0.00026596787570767975),
            (sn86.tao_in, 209.99569537),
            (sn86.alpha_in, 273568.597107102),
            (sn86.alpha_out, 191380.751979094),
            (sn86.alpha_held, 191186.033471558),
            (sn86.alpha_ratio, 1.4309026247348748),
            (sn86.tao_locked, 123.60980182031366),
            (sn86.liq_price, 0.0004518420722533459),
            (sn86.eq_price, 0.001063871502830719),
        ] {
            assert!((ours - theirs).abs() <= 1e-12 * theirs, "{ours} is not {theirs}");
        }
        // These two amplify the last digits of what they are computed from: a difference of
        // large amounts, and the pool weight, which the previous site gave to 16 digits.
        assert!((sn86.alpha_burned - 194.71850753598846).abs() < 1e-9);
        assert!((sn86.tao_dereg_excess - 6.598303447083367).abs() < 1e-9);
        // Registered after the refund block and still immune, so not in the prune order.
        assert!(sn86.unfavorable_dereg);
        assert_eq!((sn86.immune_blocks, sn86.prune_rank), (9_289_319 + 432_000 - 9_640_283, None));
        assert!(!sn86.emits && sn86.yield_4wpct.is_none());
    }

    /// The chain spares a subnet in every block before `registered_at + immunity`, and
    /// the next block is the first in which a registration can remove one.
    #[test]
    fn immunity_ends_with_the_block_before_a_registration_can_remove_the_subnet() {
        let (now, block_after) = in_an_empty_chain(|| {
            frame_system::Pallet::<Runtime>::set_block_number(1000);
            NetworkImmunityPeriod::<Runtime>::put(100);
            for (netuid, registered_at) in [(1, 902), (2, 901), (3, 500)] {
                NetworksAdded::<Runtime>::insert(NetUid::from(netuid), true);
                NetworkRegisteredAt::<Runtime>::insert(NetUid::from(netuid), registered_at);
            }
            (snapshot(), frame_system::Pallet::<Runtime>::block_number())
        });
        let found = |netuid: u16| {
            let subnet = &now.subnets[&NetUid::from(netuid)];
            (subnet.immune_blocks, subnet.prune_rank)
        };
        // Spared in block 1001 still; removable in it; and at equal prices the oldest goes first.
        assert_eq!((found(1), found(2), found(3)), ((1, None), (0, Some(2)), (0, Some(1))));
        // Looking a block ahead left the state where it was.
        assert_eq!((now.block, block_after, now.subnets[&NetUid::from(1)].registered_at), (1000, 1000, 902));
    }

    #[test]
    fn a_projection_gives_yield_price_change_and_both_together() {
        let projection = projection(&horizon("1d", 7200));
        let sn2 = &projection.subnets[&NetUid::from(2)];
        let close = |a: f64, b: f64| (a - b).abs() < 1e-9;
        assert!(close(sn2.price, 0.125) && close(sn2.price_chg_pct, 25.0));
        assert!(close(sn2.yield_pct, 10.0) && close(sn2.net_yield_pct, 37.5));
        assert!(close(sn2.tao_emission, 100.0) && close(sn2.chain_buy, 40.0));
        assert!(close(sn2.emission_share, 0.5));
        // Everything paid but the owner cut is added to what the chain counts as staked.
        assert!(close(sn2.alpha_staked, 480.0));
        // Locked TAO: 2 x 100 x 1000 / 1400 at the start, 2 x 200 x 1000 / 1480 at the end.
        let expected = (2.0 * 200_000.0 / 1480.0 - 2.0 * 100_000.0 / 1400.0) / 7200.0;
        assert!(close(projection.locked_increase, expected));
    }

    #[test]
    fn the_document_has_the_shared_layout() {
        let horizons = [horizon("1d", 7200), horizon("4w", 201_600)];
        let now = state(100, 100.0, 0.1);
        let report = Report::new(&head(100), 498, &now, &[projection(&horizons[0])], &horizons, 0.25);
        let text = report.to_json().unwrap();

        // One line per top-level key, subnets in numeric order.
        let keys: Vec<&str> = text.lines().filter_map(|line| line.strip_prefix('"')?.split('"').next()).collect();
        assert_eq!(keys, ["time", "block", "meta", "sn2", "sn10"]);
        // A subnet starts with the fields of the previous dtaostats.json, in its order.
        // No value of a subnet is text, so every quoted word of its line is a field name.
        let sn2 = text.lines().find(|line| line.starts_with("\"sn2\"")).unwrap();
        let names: Vec<&str> = sn2.split('"').skip(1).step_by(2).collect();
        let first = "sn2 price trading_price low_price tao_in alpha_in alpha_out alpha_held alpha_burned alpha_ratio \
                     tao_locked tao_dereg_excess liq_price root_prop yield_4wpct burnpct eq_price";
        assert_eq!(names[..17], first.split(' ').collect::<Vec<_>>());
        assert_eq!(names[names.len() - 21..names.len() - 18], ["proj", "1d", "hold"]);

        let document: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(document["time"], 1_796_287_464.0);
        assert_eq!(document["block"], 100);
        let meta = &document["meta"];
        assert_eq!((meta["schema"].as_u64(), meta["spec_version"].as_u64()), (Some(2), Some(498)));
        assert_eq!(meta["horizons"], serde_json::json!({"1d": 7200, "4w": 201_600}));
        assert_eq!(meta["scenarios"]["hold"]["miners_sell"], 0.0);
        assert_eq!(meta["projected_from"], serde_json::json!({"1d": 90}));
        assert_eq!(meta["check"], Value::Null);
        assert_eq!(meta["network"]["subnets"], 2);
        assert_eq!(meta["network"]["tao_in"], 200.0);
        // 41% of the emission goes to miners and half of that was withheld.
        let burn_share = 0.41 * 0.5;
        assert!((document["sn2"]["burnpct"].as_f64().unwrap() - burn_share).abs() < 1e-12);
        assert!((meta["network"]["burned_tao"].as_f64().unwrap() - 2.0 * burn_share * 0.1).abs() < 1e-12);

        // Only the projection that exists is there; the four-week yield is scaled from it.
        let proj = &document["sn10"]["proj"];
        assert_eq!(proj.as_object().unwrap().len(), 1);
        assert_eq!(proj["1d"]["hold"]["epochs"], 20);
        let net_yield = proj["1d"]["hold"]["net_yield_pct"].as_f64().unwrap();
        assert!((document["sn10"]["yield_4wpct"].as_f64().unwrap() - net_yield * 28.0).abs() < 1e-9);

        // Without projections the yield is null and the rest is unchanged.
        let bare = Report::new(&head(100), 498, &now, &[], &[], 0.0).to_json().unwrap();
        let bare: Value = serde_json::from_str(&bare).unwrap();
        assert_eq!(bare["sn2"]["yield_4wpct"], Value::Null);
        assert_eq!(bare["sn2"]["tao_locked"], document["sn2"]["tao_locked"]);
        assert_eq!(bare["meta"]["network"]["locked_increase"], Value::Null);
    }
}
