//! Forecasts: the runtime's own block step, run forward block by block from a real
//! block's state, with nobody trading.
//!
//! The chain's economics run unchanged: coinbase, injection and chain buys, the emission
//! gate, epochs (Yuma), root's dividend queue and basket drain, gamma conversions, moving
//! prices. What the chain leaves to people is set by the scenario:
//!
//! - **validators keep setting weights.** Without new weights, a validator falls out of
//!   Yuma after the activity cutoff and epochs pay differently within a day. The
//!   validators that were active at the start keep their `LastUpdate` fresh.
//! - **the TAO/USD oracle keeps feeding** its last price, which gamma conversions need.
//! - **root sells** the given share of its dividends when the chain pays them, at the
//!   subnet's epoch (`root_selling`, 1 = all, as dtaostats.io assumes); the rest takes
//!   the chain's path into the validators' baskets.
//! - **miners sell** the incentive they are paid at each epoch, in the second scenario
//!   (the "est" columns).

use std::collections::{BTreeMap, HashMap};
use std::time::Instant;

use codec::{Decode, Encode};
use frame_support::traits::OnInitialize;
use node_subtensor_runtime::{Header, RuntimeOrigin};
use pallet_subtensor as st;
use serde_json::{Value, json};
use sp_runtime::generic::{Digest, DigestItem};
use substrate_fixed::types::U96F32;
use subtensor_runtime_common::{AlphaBalance, NetUid, NetUidStorageIndex, TaoBalance, Token};
use subtensor_swap_interface::SwapHandler;

use crate::chain::{R, Subtensor};
use crate::output::tao_out_for;
use crate::report::RAO;

pub const BLOCKS_PER_DAY: u32 = 7200;
const AURA: [u8; 4] = *b"aura";
/// How often the active validators' `LastUpdate` is refreshed, in blocks.
const WEIGHT_REFRESH: u32 = 100;

type Swap = <R as st::Config>::SwapInterface;

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Scenario {
    /// Share of root's dividends sold as they are paid: 0 to 1.
    pub root_selling: f64,
    /// Miners sell all the incentive they earn.
    pub miners_sell: bool,
}

/// One subnet at a point of the run.
#[derive(Clone, Copy, Debug, Default)]
pub struct Point {
    pub price: f64,
    /// Alpha paid to alpha stakers since the start, per alpha staked at the start.
    pub staker_yield: f64,
    /// TAO that stays in the pool if every staker sells.
    pub locked: f64,
}

#[derive(Clone, Debug)]
pub struct Forecast {
    pub scenario: Scenario,
    pub from_block: u64,
    pub start: HashMap<u16, Point>,
    /// Days -> subnet -> point, for the horizons reached so far.
    pub horizons: BTreeMap<u32, HashMap<u16, Point>>,
    /// Seconds the run has taken so far.
    pub seconds: f64,
}

impl Forecast {
    pub fn describe(&self) -> Value {
        json!({
            "from_block": self.from_block,
            "days": self.horizons.keys().collect::<Vec<_>>(),
            "seconds": (self.seconds * 10.0).round() / 10.0,
            "root_selling": self.scenario.root_selling,
            "miners_sell": self.scenario.miners_sell,
        })
    }
}

fn f(x: U96F32) -> f64 {
    x.to_num::<f64>()
}

/// The subnets a forecast follows: dynamic ones whose emission has started.
fn followed() -> Vec<NetUid> {
    crate::chain::subnets()
        .into_iter()
        .filter(|&n| st::SubnetMechanism::<R>::get(n) == 1 && st::FirstEmissionBlockNumber::<R>::get(n).is_some())
        .collect()
}

fn point(netuid: NetUid, staker_yield: f64) -> Point {
    let tao = st::SubnetTAO::<R>::get(netuid).to_u64() as f64 / RAO;
    let alpha = st::SubnetAlphaIn::<R>::get(netuid).to_u64() as f64 / RAO;
    let staked = st::TotalAlphaStaked::<R>::get(netuid).to_u64() as f64 / RAO;
    let w2 = pallet_subtensor_swap::SwapBalancer::<R>::get(netuid).get_quote_weight().deconstruct() as f64 / 1e18;
    Point {
        price: Swap::current_alpha_price(netuid).to_num::<f64>(),
        staker_yield,
        locked: tao - tao_out_for(tao, alpha, w2, staked),
    }
}

/// The validators that set weights at the start: (storage index, uids) per subnet mechanism.
fn active_validators(start: u64) -> Vec<(NetUidStorageIndex, Vec<usize>)> {
    st::LastUpdate::<R>::iter()
        .filter_map(|(index, updates)| {
            let netuid = Subtensor::get_netuid(index);
            let cutoff = Subtensor::get_activity_cutoff_blocks(netuid);
            let active: Vec<usize> =
                updates.iter().enumerate().filter(|(_, u)| **u > 0 && **u + cutoff >= start).map(|(i, _)| i).collect();
            (!active.is_empty()).then_some((index, active))
        })
        .collect()
}

fn refresh_weights(active: &[(NetUidStorageIndex, Vec<usize>)], now: u64) {
    for (index, uids) in active {
        st::LastUpdate::<R>::mutate(*index, |updates| {
            for &uid in uids {
                if let Some(u) = updates.get_mut(uid) {
                    *u = now;
                }
            }
        });
    }
}

/// The oracle feeds its last price again, as its transaction would in this block.
fn feed_oracle() {
    if let (Some(oracle), Some(state)) = (st::TaoUsdPriceOracle::<R>::get(), st::TaoUsdPrice::<R>::get()) {
        let _ = Subtensor::do_feed_tao_usd_price(RuntimeOrigin::signed(oracle), state.feed);
    }
}

/// Sell `share` of a pending pot, fee-free as a claim sells, and leave the rest in it.
fn sell_from_pot(netuid: NetUid, pot: u64, share: f64, put: impl FnOnce(u64)) {
    let sold = (pot as f64 * share) as u64;
    if sold > 0 && Subtensor::swap_alpha_for_tao(netuid, AlphaBalance::from(sold), Swap::min_price::<TaoBalance>(), true).is_ok() {
        put(pot - sold);
    }
}

/// At a subnet's epoch the chain pays out what accrued since the last one: the stakers'
/// alpha (`PendingValidatorEmission`), the miners' incentive (`PendingServerEmission`, less
/// what `MinerBurned` withholds) and root's dividends (`PendingRootAlphaDivs`, into the
/// validators' baskets). Just before that, count the stakers' pot towards their yield,
/// and let root and miners sell their share of theirs.
fn before_epoch(netuid: NetUid, scenario: Scenario) -> f64 {
    let stakers = st::PendingValidatorEmission::<R>::get(netuid).to_u64() as f64 / RAO;
    if scenario.root_selling > 0.0 {
        let pot = st::PendingRootAlphaDivs::<R>::get(netuid).to_u64();
        sell_from_pot(netuid, pot, scenario.root_selling, |rest| st::PendingRootAlphaDivs::<R>::insert(netuid, AlphaBalance::from(rest)));
    }
    if scenario.miners_sell {
        let pot = st::PendingServerEmission::<R>::get(netuid).to_u64();
        let paid = 1.0 - f(st::MinerBurned::<R>::get(netuid)).clamp(0.0, 1.0);
        sell_from_pot(netuid, pot, paid, |rest| st::PendingServerEmission::<R>::insert(netuid, AlphaBalance::from(rest)));
    }
    stakers
}

/// Alpha accrued for the subnet's stakers and not paid out yet.
fn stakers_pot(netuid: NetUid) -> f64 {
    st::PendingValidatorEmission::<R>::get(netuid).to_u64() as f64 / RAO
}

/// The Aura slot of a header, so the simulated blocks keep the author rotation.
fn aura_slot(header: &Header) -> u64 {
    header
        .digest
        .logs
        .iter()
        .find_map(|item| match item {
            DigestItem::PreRuntime(engine, data) if *engine == AURA => u64::decode(&mut &data[..]).ok(),
            _ => None,
        })
        .unwrap_or(0)
}

/// Run the forecast from the state the externalities hold (the block `start`), for the
/// longest of `days`. `progress` gets the forecast each time a horizon is reached.
/// Must run inside `Ext::execute`.
pub fn run(start: &Header, days: &[u32], scenario: Scenario, mut progress: impl FnMut(&Forecast)) -> Forecast {
    let started = Instant::now();
    let first = start.number as u64;
    let netuids = followed();
    let staked: HashMap<u16, f64> =
        netuids.iter().map(|&n| (u16::from(n), st::TotalAlphaStaked::<R>::get(n).to_u64() as f64 / RAO)).collect();
    let mut forecast = Forecast {
        scenario,
        from_block: first,
        start: netuids.iter().map(|&n| (u16::from(n), point(n, 0.0))).collect(),
        horizons: BTreeMap::new(),
        seconds: 0.0,
    };
    let active = active_validators(first);
    let slot = aura_slot(start);
    let parent = start.hash();
    // alpha paid to stakers since the start; the pots at the start accrued before it
    let mut paid: HashMap<u16, f64> = netuids.iter().map(|&n| (u16::from(n), -stakers_pot(n))).collect();
    let checkpoints: BTreeMap<u32, u32> = days.iter().map(|&d| (d * BLOCKS_PER_DAY, d)).collect();
    let last = checkpoints.keys().next_back().copied().unwrap_or(0);
    for step in 1..=last {
        let number = start.number + step;
        if step % WEIGHT_REFRESH == 1 {
            refresh_weights(&active, number as u64 - 1);
        }
        let digest = Digest { logs: vec![DigestItem::PreRuntime(AURA, (slot + step as u64).encode())] };
        frame_system::Pallet::<R>::reset_events();
        frame_system::Pallet::<R>::initialize(&number, &parent, &digest);
        for &n in &netuids {
            if Subtensor::should_run_epoch(n, number as u64) {
                *paid.entry(u16::from(n)).or_default() += before_epoch(n, scenario);
            }
        }
        <st::Pallet<R> as OnInitialize<u32>>::on_initialize(number);
        feed_oracle();
        if step % 1000 == 0 {
            log::debug!(target: "dtaostats", "forecast from block {first}: {step} blocks in {:.1}s", started.elapsed().as_secs_f64());
        }
        if let Some(&d) = checkpoints.get(&step) {
            let points = netuids
                .iter()
                .map(|&n| {
                    let key = u16::from(n);
                    let earned = paid.get(&key).copied().unwrap_or(0.0) + stakers_pot(n);
                    let staked = staked.get(&key).copied().unwrap_or(0.0);
                    (key, point(n, if staked > 0.0 { earned / staked } else { 0.0 }))
                })
                .collect();
            forecast.horizons.insert(d, points);
            forecast.seconds = started.elapsed().as_secs_f64();
            log::info!(target: "dtaostats", "forecast from block {first} ({}): {d} days reached in {:.0}s", scenario_name(scenario), forecast.seconds);
            progress(&forecast);
        }
    }
    forecast.seconds = started.elapsed().as_secs_f64();
    forecast
}

pub fn scenario_name(s: Scenario) -> String {
    format!("root sells {:.0}%{}", s.root_selling * 100.0, if s.miners_sell { ", miners sell" } else { "" })
}
