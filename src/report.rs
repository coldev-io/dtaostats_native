//! A block's figures: every subnet's state at the block and the emission the chain will
//! make in the next one, both read and computed by the runtime itself.
//!
//! Must run inside `Ext::execute` on the block's state.

use std::collections::BTreeMap;

use frame_support::storage::{TransactionOutcome, with_transaction};
use frame_support::traits::Imbalance;
use pallet_subtensor as st;
use pallet_subtensor_swap as swap;
use sp_runtime::DispatchError;
use substrate_fixed::types::U96F32;
use subtensor_runtime_common::{NetUid, Token};
use subtensor_swap_interface::SwapHandler;

use crate::chain::{R, Subtensor};

pub const RAO: f64 = 1e9;

type Swap = <R as st::Config>::SwapInterface;

/// What the chain will emit to one subnet in the next block, in TAO and alpha.
#[derive(Clone, Debug, Default)]
pub struct Flows {
    /// Share of the block's TAO emission.
    pub emission_share: f64,
    pub tao_emission: f64,
    /// TAO put into the pool with price-neutral alpha.
    pub tao_injected: f64,
    pub alpha_injected: f64,
    /// TAO over the injection cap, which buys alpha for the protocol.
    pub chain_buy_tao: f64,
    /// Alpha minted for the subnet's participants.
    pub alpha_emission: f64,
    /// Root's share of it, off the top of the validator slot.
    pub root_alpha: f64,
    /// What alpha stakers get: the validator slot less root's share.
    pub staker_alpha: f64,
    /// Alpha destroyed: the burn slot, and withheld miner incentive when it is burned.
    pub alpha_burned: f64,
}

/// One subnet at the block.
#[derive(Clone, Debug, Default)]
pub struct Subnet {
    pub netuid: u16,
    pub name: String,
    pub tao_in: f64,
    pub alpha_in: f64,
    pub alpha_out: f64,
    pub alpha_staked: f64,
    pub alpha_protocol: f64,
    /// The pool's price for a trade, from the swap pallet (weights included).
    pub trading_price: f64,
    /// The pool's TAO weight (the CSV's `w2`).
    pub quote_weight: f64,
    pub fee_rate: f64,
    pub moving_price: f64,
    pub root_prop: f64,
    /// Root's share of the subnet's alpha emission this block.
    pub root_share: f64,
    pub registered_at: u64,
    pub immunity_left: i64,
    pub dereg_unfavorable: bool,
    /// Emission weights: burn, recycle, owner, validator, miner.
    pub weights: [f64; 5],
    pub miner_burned: f64,
    pub recycle_withheld: bool,
    pub next: Flows,
}

/// The network at the block.
#[derive(Clone, Debug, Default)]
pub struct Network {
    pub block: u64,
    pub hash: String,
    pub time_ms: u64,
    pub spec_version: u32,
    /// TAO emitted per block.
    pub block_emission: f64,
    pub immunity_period: u64,
    /// False while the sum of moving prices is at most 1: root's share is then recycled.
    pub root_paid: bool,
    pub emission_gate_bar: f64,
    pub subnets: Vec<Subnet>,
    /// Subnets out of immunity, next to be deregistered first.
    pub dereg_order: Vec<u16>,
}

fn f(x: U96F32) -> f64 {
    x.to_num::<f64>()
}

/// Dynamic subnets whose emission has started: the ones dtaostats lists.
fn listed_subnets() -> Vec<NetUid> {
    crate::chain::subnets()
        .into_iter()
        .filter(|&n| st::SubnetMechanism::<R>::get(n) == 1 && st::FirstEmissionBlockNumber::<R>::get(n).is_some())
        .collect()
}

fn subnet(netuid: NetUid, block: u64, immunity_period: u64, refund_block: u64) -> Subnet {
    let weights = Subtensor::get_subnet_emission_weights(netuid).map(|w| f(Subtensor::emission_weight_to_fixed(w)));
    let registered_at = st::NetworkRegisteredAt::<R>::get(netuid);
    Subnet {
        netuid: netuid.into(),
        name: st::SubnetIdentitiesV3::<R>::get(netuid)
            .map(|id| String::from_utf8_lossy(&id.subnet_name).into_owned())
            .unwrap_or_default(),
        tao_in: st::SubnetTAO::<R>::get(netuid).to_u64() as f64 / RAO,
        alpha_in: st::SubnetAlphaIn::<R>::get(netuid).to_u64() as f64 / RAO,
        alpha_out: st::SubnetAlphaOut::<R>::get(netuid).to_u64() as f64 / RAO,
        alpha_staked: st::TotalAlphaStaked::<R>::get(netuid).to_u64() as f64 / RAO,
        alpha_protocol: st::SubnetProtocolAlpha::<R>::get(netuid).to_u64() as f64 / RAO,
        trading_price: Swap::current_alpha_price(netuid).to_num::<f64>(),
        quote_weight: swap::SwapBalancer::<R>::get(netuid).get_quote_weight().deconstruct() as f64 / 1e18,
        fee_rate: swap::FeeRate::<R>::get(netuid) as f64 / u16::MAX as f64,
        moving_price: st::SubnetMovingPrice::<R>::get(netuid).to_num::<f64>(),
        root_prop: f(Subtensor::root_proportion(netuid)),
        root_share: f(Subtensor::get_root_emission_share(netuid)),
        registered_at,
        immunity_left: registered_at as i64 + immunity_period as i64 - block as i64,
        dereg_unfavorable: registered_at > refund_block,
        weights,
        miner_burned: f(st::MinerBurned::<R>::get(netuid)),
        recycle_withheld: matches!(st::RecycleOrBurn::<R>::get(netuid), st::RecycleOrBurnEnum::Recycle),
        next: Flows::default(),
    }
}

/// The next block's emission: the coinbase of the next block runs as `run_coinbase` starts
/// it, through `emit_to_subnets` (injection, chain buys, alpha out, the validator, root and
/// miner pots), and is rolled back. The flows are what the chain records in that block.
fn next_block_flows(block: u64, subnets: &mut [Subnet]) -> (f64, bool) {
    let outcome = with_transaction(|| -> TransactionOutcome<Result<(f64, bool, Vec<(u16, Flows)>), DispatchError>> {
        frame_system::Pallet::<R>::set_block_number((block + 1) as u32);
        let credit = Subtensor::get_block_emission();
        let emission = U96F32::saturating_from_num(credit.peek());
        let _ = st::SubnetRootSellTao::<R>::clear(u32::MAX, None);
        let to_emit = Subtensor::get_subnets_to_emit_to(&crate::chain::subnets());
        let shares = Subtensor::get_subnet_block_emissions(&to_emit, emission);
        let root_paid = Subtensor::get_network_root_sell_flag(&to_emit);
        let (tao_in, alpha_in, alpha_out, excess) = Subtensor::get_subnet_terms(&shares);
        // the pots the coinbase adds to, before and after it runs
        let pots = |n: NetUid| (st::PendingRootAlphaDivs::<R>::get(n).to_u64(), st::PendingValidatorEmission::<R>::get(n).to_u64());
        let before: BTreeMap<NetUid, (u64, u64)> = to_emit.iter().map(|&n| (n, pots(n))).collect();
        Subtensor::emit_to_subnets(&to_emit, &shares, credit, root_paid);
        let total = f(emission);
        let flows = to_emit
            .iter()
            .map(|n| {
                let get = |m: &BTreeMap<NetUid, U96F32>| m.get(n).map(|v| f(*v) / RAO).unwrap_or(0.0);
                let alpha = get(&alpha_out);
                let w = Subtensor::get_subnet_emission_weights(*n).map(|w| f(Subtensor::emission_weight_to_fixed(w)));
                let (root_before, stakers_before) = before.get(n).copied().unwrap_or_default();
                let (root_after, stakers_after) = pots(*n);
                let stakers = stakers_after.saturating_sub(stakers_before) as f64 / RAO;
                // without root selling the chain recycles root's part instead of queueing it
                let root = if root_paid {
                    root_after.saturating_sub(root_before) as f64 / RAO
                } else {
                    (alpha * w[3] - stakers).max(0.0)
                };
                let withheld = alpha * w[4] * f(st::MinerBurned::<R>::get(*n));
                let burn_withheld = !matches!(st::RecycleOrBurn::<R>::get(*n), st::RecycleOrBurnEnum::Recycle);
                let flows = Flows {
                    emission_share: if total > 0.0 { get(&shares) * RAO / total } else { 0.0 },
                    tao_emission: get(&shares),
                    tao_injected: get(&tao_in),
                    alpha_injected: get(&alpha_in),
                    chain_buy_tao: get(&excess),
                    alpha_emission: alpha,
                    root_alpha: root,
                    staker_alpha: stakers,
                    alpha_burned: alpha * w[0] + if burn_withheld { withheld } else { 0.0 },
                };
                (u16::from(*n), flows)
            })
            .collect();
        TransactionOutcome::Rollback(Ok((total / RAO, root_paid, flows)))
    });
    let (emission, root_paid, flows) = outcome.unwrap_or_default();
    for (netuid, next) in flows {
        if let Some(s) = subnets.iter_mut().find(|s| s.netuid == netuid) {
            s.next = next;
        }
    }
    (emission, root_paid)
}

/// Every listed subnet at `block`, and the next block's emission.
pub fn read(block: u64, hash: &str, spec_version: u32) -> Network {
    let immunity_period = st::NetworkImmunityPeriod::<R>::get();
    let refund_block = st::TaoInRefundDeploymentBlock::<R>::get();
    let mut subnets: Vec<Subnet> =
        listed_subnets().into_iter().map(|n| subnet(n, block, immunity_period, refund_block)).collect();
    let (block_emission, root_paid) = next_block_flows(block, &mut subnets);
    let mut queue: Vec<&Subnet> = subnets.iter().filter(|s| s.immunity_left <= 0).collect();
    queue.sort_by(|a, b| a.moving_price.total_cmp(&b.moving_price).then(a.registered_at.cmp(&b.registered_at)));
    let dereg_order = queue.iter().map(|s| s.netuid).collect();
    Network {
        block,
        hash: hash.to_string(),
        time_ms: pallet_timestamp::Now::<R>::get(),
        spec_version,
        block_emission,
        immunity_period,
        root_paid,
        emission_gate_bar: st::EmissionGateBar::<R>::get().to_num::<f64>(),
        subnets,
        dereg_order,
    }
}
