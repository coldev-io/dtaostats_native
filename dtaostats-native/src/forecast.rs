//! Forward simulation: the runtime's own block hook (`SubtensorModule::on_initialize`,
//! i.e. coinbase, emission gate, chain buys, epochs, gamma, basket flushes, moving
//! prices) run block by block on a fork of the state, with no extrinsics.

use std::{collections::BTreeMap, time::Instant};

use frame_support::traits::Hooks;
use node_subtensor_runtime::{Runtime, SubtensorModule, System};
use pallet_subtensor as st;
use subtensor_runtime_common::{AlphaBalance, NetUid, TaoBalance, Token};

use crate::{flat::FlatState, measure};

const RAO: f64 = 1e9;
pub const BLOCKS_PER_DAY: u32 = 7_200;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Scenario {
    /// Nobody trades: only the chain acts.
    Hold,
    /// At every epoch, miners sell what they earned and root dividends are claimed and sold.
    Sell,
}

impl Scenario {
    pub fn name(self) -> &'static str {
        match self {
            Scenario::Hold => "hold",
            Scenario::Sell => "sell",
        }
    }
}

/// The simulated chain at one horizon.
pub struct Outcome {
    pub blocks: u32,
    pub subnets: Vec<measure::Subnet>,
    /// α paid to validators and nominators since the start, per netuid.
    pub validator_alpha: BTreeMap<u16, f64>,
    /// τ received from the scenario's sales since the start, all subnets.
    pub sold_tao: f64,
}

/// One empty block: what a node runs for subtensor before any extrinsic.
pub fn step(n: u32) {
    System::set_block_number(n);
    System::reset_events();
    SubtensorModule::on_initialize(n);
}

/// Simulate `horizons` blocks ahead of `start` (sorted, ascending) in `scenario`,
/// on `state` (a fork: it is consumed).
pub fn run(mut state: FlatState, start: u32, horizons: &[u32], scenario: Scenario) -> Vec<Outcome> {
    let last = horizons.iter().copied().max().unwrap_or(0);
    let started = Instant::now();
    state.execute_with(|| {
        let netuids: Vec<NetUid> = SubtensorModule::get_all_subnet_netuids().into_iter().filter(|n| !n.is_root()).collect();
        let mut validator_alpha: BTreeMap<u16, f64> = BTreeMap::new();
        let mut sold_tao = 0.0;
        let mut outcomes = Vec::new();
        for i in 1..=last {
            let n = start.saturating_add(i);
            let pending = if scenario == Scenario::Sell { epoch_payouts(&netuids) } else { Vec::new() };
            step(n);
            for &netuid in &netuids {
                *validator_alpha.entry(netuid.into()).or_default() += validator_emission(netuid);
            }
            if scenario == Scenario::Sell {
                sold_tao += sell_epoch_payouts(&pending, u64::from(n));
            }
            if horizons.contains(&i) {
                outcomes.push(Outcome { blocks: i, subnets: measure::measure().1, validator_alpha: validator_alpha.clone(), sold_tao });
            }
            if i % BLOCKS_PER_DAY == 0 {
                log::info!(
                    "{} scenario: day {}/{} ({:.1}s/day)",
                    scenario.name(),
                    i / BLOCKS_PER_DAY,
                    last.div_ceil(BLOCKS_PER_DAY),
                    started.elapsed().as_secs_f64() / f64::from(i / BLOCKS_PER_DAY)
                );
            }
        }
        outcomes
    })
}

/// α this block's coinbase put in the validator slot after root's cut, as
/// `emit_to_subnets` computes it.
fn validator_emission(netuid: NetUid) -> f64 {
    let alpha_out = st::SubnetAlphaOutEmission::<Runtime>::get(netuid).to_u64() as f64 / RAO;
    if alpha_out == 0.0 {
        return 0.0;
    }
    let validator = SubtensorModule::get_float_subnet_validator_emission_cut(netuid).to_num::<f64>();
    let root = SubtensorModule::get_root_emission_share(netuid).to_num::<f64>().min(validator);
    alpha_out * (validator - root)
}

/// Miner and root α waiting for each subnet's next epoch (read before the block).
fn epoch_payouts(netuids: &[NetUid]) -> Vec<(NetUid, u64, u64)> {
    netuids
        .iter()
        .map(|&netuid| {
            (
                netuid,
                st::PendingServerEmission::<Runtime>::get(netuid).to_u64(),
                st::PendingRootAlphaDivs::<Runtime>::get(netuid).to_u64(),
            )
        })
        .collect()
}

/// Sell, through the pool, what an epoch that ran in block `n` paid to miners (net of
/// the withheld share) and to root. Returns the τ received.
fn sell_epoch_payouts(pending: &[(NetUid, u64, u64)], n: u64) -> f64 {
    let mut received = 0.0;
    for &(netuid, server, root) in pending {
        if st::LastEpochBlock::<Runtime>::get(netuid) != n {
            continue;
        }
        let withheld = st::MinerBurned::<Runtime>::get(netuid).to_num::<f64>().clamp(0.0, 1.0);
        let alpha = (server as f64 * (1.0 - withheld)) as u64 + root;
        if alpha == 0 {
            continue;
        }
        match SubtensorModule::swap_alpha_for_tao(netuid, AlphaBalance::from(alpha), TaoBalance::ZERO, false) {
            Ok(result) => received += result.amount_paid_out.to_u64() as f64 / RAO,
            Err(e) => log::debug!("sn{netuid}: selling {alpha} rao α failed: {e:?}"),
        }
    }
    received
}
