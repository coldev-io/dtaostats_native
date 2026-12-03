//! The projection: run the chain forward block by block with no extrinsics.
//!
//! Every number comes from the real pallet code linked into this binary. For each
//! simulated block `step_block` calls the same public functions, in the same order,
//! that `pallet_subtensor`'s `block_step` runs on chain.
//!
//! # Deliberate deviations from `block_step`
//!
//! The projection answers "what does the chain do over the next N blocks if nobody
//! trades alpha and everything else stays as it is today". Three things on chain are
//! driven by extrinsics that are not trades, so they are held at today's behaviour:
//!
//! 1. **Payouts are made in aggregate, not per neuron.** On chain an epoch runs Yuma
//!    consensus over every neuron's weights and pays each hotkey. That needs the large
//!    per-account maps, and with no weight-setting extrinsics every validator would
//!    fall past the activity cutoff within days, so a literal run would project a
//!    chain nobody validates. `Tracker::settle_epoch` keeps today's behaviour instead:
//!    the share of miner emission the last real epoch withheld from miners
//!    (`MinerBurned`) keeps being burned or recycled per `RecycleOrBurn`; the rest
//!    counts as paid to miners, to validators and their stakers, and to root. A subnet
//!    whose last real epoch paid no miner incentive keeps giving the miner share to
//!    validators, as the chain does.
//!
//!    Paying alpha out does not move the pool, so this decides who holds alpha and how
//!    much of it is burned or recycled, not the pool state. What the aggregate cannot
//!    know is recycling that depends on single validators: the chain recycles root's
//!    share when no validator of the subnet is registered on root, and recycles single
//!    root dividends that its deposit queue (`flush_pending_basket_deposits_block`, one
//!    validator per block) cannot deposit. The projection counts all of root's share
//!    as paid and does not run that queue. A child-key burn (`CKBurn`, zero today)
//!    would be missed the same way.
//!
//!    The rest of the epoch boundary runs for real through
//!    `distribute_emissions_to_subnets` on a subnet presented as having no neurons
//!    (`stubbed_items`): the owner cut is staked, gamma emission is sold, bought and
//!    burned, and the step counters advance, all by the chain's own code.
//!
//!    One neuron can appear all the same. `drain_pending` gives a subnet to the leader of
//!    its stake locks when the chain's rule says so (`change_subnet_owner_if_needed`) and
//!    registers that hotkey. The epoch then runs over this one neuron with nothing to pay
//!    it, and the withheld share of miner emission stays what it was under the old owner.
//! 2. **The TAO/USD oracle keeps reporting its last price.** Gamma emission converts
//!    only while the feed is younger than `TAO_USD_PRICE_MAX_AGE`. If the feed is fresh
//!    at the start block, `Tracker::refeed_tao_usd_price` repeats it through the real
//!    `do_feed_tao_usd_price`; if it is already stale it is left stale.
//! 3. **Steps of `block_step` that cannot affect pools or emission are not run:**
//!    registration burn price adjustment, commit-reveal weight reveals, child-key
//!    scheduling and the root staking-map upkeep. Neither is anything outside
//!    `block_step`: the pallet's `on_idle` housekeeping and the hooks of other pallets.
//!
//! Events are not stored (`discarded_items`): nothing in the runtime reads them back.
//!
//! `verify` checks the per-block path against the real chain; see `verify.rs`.

use std::collections::BTreeMap;

use frame_support::storage::StoragePrefixedMap;
use frame_support::traits::Imbalance;
use node_subtensor_runtime::{Runtime, RuntimeOrigin};
use pallet_subtensor::{
    AlphaDividendsPerSubnet, Bonds, Incentive, Keys, LastUpdate, MinerBurned, RecycleOrBurn, RecycleOrBurnEnum,
    RootAlphaDividendsPerSubnet, SubnetExcessTao, SubnetRootSellTao, SubnetTaoInEmission, SubnetworkN,
    TAO_USD_PRICE_MAX_AGE, TaoUsdPrice, TaoUsdPriceOracle, TimelockedWeightCommits, TotalAlphaStaked, Uids,
    ValidatorPermit, WeightCommits, Weights,
};
use substrate_fixed::types::U96F32;
use subtensor_runtime_common::{AlphaBalance, MechId, NetUid, Token};

type Subtensor = pallet_subtensor::Pallet<Runtime>;
type System = frame_system::Pallet<Runtime>;

/// Storage items presented to the runtime as empty: the neuron set of every subnet and
/// the per-neuron inputs and records of its epoch (deviation 1). Named through their
/// types so that an upstream rename fails the build instead of silently loading a
/// large map.
pub fn stubbed_items() -> Vec<Vec<u8>> {
    vec![
        // Who is registered.
        Keys::<Runtime>::final_prefix().to_vec(),
        Uids::<Runtime>::final_prefix().to_vec(),
        SubnetworkN::<Runtime>::final_prefix().to_vec(),
        // What the neurons submitted.
        Weights::<Runtime>::final_prefix().to_vec(),
        Bonds::<Runtime>::final_prefix().to_vec(),
        WeightCommits::<Runtime>::final_prefix().to_vec(),
        TimelockedWeightCommits::<Runtime>::final_prefix().to_vec(),
        LastUpdate::<Runtime>::final_prefix().to_vec(),
        ValidatorPermit::<Runtime>::final_prefix().to_vec(),
        // What the last epoch paid each of them.
        AlphaDividendsPerSubnet::<Runtime>::final_prefix().to_vec(),
        RootAlphaDividendsPerSubnet::<Runtime>::final_prefix().to_vec(),
    ]
}

/// Storage whose writes are dropped: events. `frame_system` keeps these items private,
/// so they are named by string.
pub fn discarded_items() -> Vec<Vec<u8>> {
    ["Events", "EventCount", "EventTopics"]
        .iter()
        .map(|item| frame_support::storage::storage_prefix(b"System", item.as_bytes()).to_vec())
        .collect()
}

/// Alpha and TAO paid out on one subnet since the start of the run, in rao.
#[derive(Clone, Copy, Debug)]
pub struct Flows {
    /// Validator emission after root's share: validators and their alpha stakers.
    /// Includes the miner share on subnets where no miner earns incentive.
    pub alpha_to_stakers: u64,
    /// Root's share of validator emission, held for root stakers.
    pub alpha_to_root: u64,
    /// Miner emission actually paid to miners.
    pub alpha_to_miners: u64,
    /// Owner cut.
    pub alpha_to_owner: u64,
    /// TAO added to the pool as liquidity.
    pub tao_injected: u64,
    /// TAO the chain spent buying alpha from the pool.
    pub tao_chain_buys: u64,
    /// Epochs settled.
    pub epochs: u32,
    /// What one alpha staked at the start has grown to from validator dividends alone,
    /// compounded at every epoch.
    pub stake_index: f64,
}

impl Default for Flows {
    fn default() -> Self {
        Self {
            alpha_to_stakers: 0,
            alpha_to_root: 0,
            alpha_to_miners: 0,
            alpha_to_owner: 0,
            tao_injected: 0,
            tao_chain_buys: 0,
            epochs: 0,
            stake_index: 1.0,
        }
    }
}

impl Flows {
    /// Alpha this run paid out without staking it to an account, as the chain would
    /// have: all of it but the owner cut, which the chain's own code stakes.
    pub fn paid_unstaked(&self) -> u64 {
        self.alpha_to_stakers.saturating_add(self.alpha_to_root).saturating_add(self.alpha_to_miners)
    }
}

/// Running totals per subnet, plus what is held constant for the run.
pub struct Tracker {
    pub flows: BTreeMap<NetUid, Flows>,
    /// Whether the last real epoch of a subnet paid any miner incentive, noted the first
    /// time the subnet's epoch comes up (the stand-in epoch overwrites the record).
    miners_earn: BTreeMap<NetUid, bool>,
    /// Whether the TAO/USD feed was fresh at the start block (deviation 2).
    oracle_live: bool,
}

/// Whether the TAO/USD feed is young enough at the current block for gamma emission
/// to be converted.
pub fn oracle_is_live() -> bool {
    let now = u64::from(System::block_number());
    TaoUsdPrice::<Runtime>::get().is_some_and(|price| now.saturating_sub(price.fed_at) <= TAO_USD_PRICE_MAX_AGE)
}

/// Non-root subnets, as `run_coinbase` lists them.
pub fn subnets() -> Vec<NetUid> {
    Subtensor::get_all_subnet_netuids().into_iter().filter(|netuid| !netuid.is_root()).collect()
}

impl Tracker {
    /// Starts a run at the current block. Must be called inside `RemoteState::execute`.
    pub fn start() -> Self {
        Self { flows: BTreeMap::new(), miners_earn: BTreeMap::new(), oracle_live: oracle_is_live() }
    }

    /// Advances the chain by one block with no extrinsics.
    pub fn step_block(&mut self) {
        let block = System::block_number().saturating_add(1);
        System::set_block_number(block);

        // block_step 2: mint this block's TAO emission.
        let credit = Subtensor::get_block_emission();
        let block_emission = U96F32::saturating_from_num(credit.peek());

        // block_step 4: run_coinbase, step by step.
        let _ = SubnetRootSellTao::<Runtime>::clear(u32::MAX, None);
        let subnets = subnets();
        let subnets_to_emit_to = Subtensor::get_subnets_to_emit_to(&subnets);
        let subnet_emissions = Subtensor::get_subnet_block_emissions(&subnets_to_emit_to, block_emission);
        let root_sell_flag = Subtensor::get_network_root_sell_flag(&subnets_to_emit_to);
        Subtensor::emit_to_subnets(&subnets_to_emit_to, &subnet_emissions, credit, root_sell_flag);
        for netuid in &subnets_to_emit_to {
            let flows = self.flows.entry(*netuid).or_default();
            flows.tao_injected =
                flows.tao_injected.saturating_add(SubnetTaoInEmission::<Runtime>::get(netuid).to_u64());
            flows.tao_chain_buys =
                flows.tao_chain_buys.saturating_add(SubnetExcessTao::<Runtime>::get(netuid).to_u64());
        }
        let drained = Subtensor::drain_pending(&subnets, u64::from(block));
        for (netuid, (server, validator, root, owner)) in drained {
            self.settle_epoch(netuid, server, validator, root, owner);
        }

        // block_step 5 and 6.
        Subtensor::update_moving_prices();
        Subtensor::update_root_prop();

        // What on chain arrives as an extrinsic comes after the block's own logic.
        self.refeed_tao_usd_price(u64::from(block));
    }

    /// Aggregate stand-in for `distribute_emission` (deviation 1).
    fn settle_epoch(
        &mut self,
        netuid: NetUid,
        server: AlphaBalance,
        validator: AlphaBalance,
        root: AlphaBalance,
        owner: AlphaBalance,
    ) {
        let miners_earn = *self.miners_earn.entry(netuid).or_insert_with(|| paid_miner_incentive(netuid));
        let flows = self.flows.entry(netuid).or_default();

        // Miner emission directed at owner hotkeys is withheld; the chain records the
        // proportion in `MinerBurned` at every epoch. Keep applying the latest one.
        let withheld_proportion = MinerBurned::<Runtime>::get(netuid);
        let withheld = U96F32::saturating_from_num(server.to_u64())
            .saturating_mul(withheld_proportion)
            .saturating_to_num::<u64>()
            .min(server.to_u64());
        if withheld > 0 {
            match RecycleOrBurn::<Runtime>::try_get(netuid) {
                Ok(RecycleOrBurnEnum::Recycle) => Subtensor::recycle_subnet_alpha(netuid, withheld.into()),
                Ok(RecycleOrBurnEnum::Burn) | Err(_) => Subtensor::burn_subnet_alpha(netuid, withheld.into()),
            }
        }
        // No miner earned incentive: validators receive the miner share as well.
        let to_miners = if miners_earn { server.to_u64().saturating_sub(withheld) } else { 0 };
        let dividends =
            validator.to_u64().saturating_add(server.to_u64().saturating_sub(withheld).saturating_sub(to_miners));

        // Dividends are shared by all alpha staked on the subnet before this payout.
        let staked = TotalAlphaStaked::<Runtime>::get(netuid).to_u64().saturating_add(flows.paid_unstaked());
        if staked > 0 {
            flows.stake_index *= 1.0 + dividends as f64 / staked as f64;
        }
        flows.alpha_to_miners = flows.alpha_to_miners.saturating_add(to_miners);
        flows.alpha_to_stakers = flows.alpha_to_stakers.saturating_add(dividends);
        flows.alpha_to_root = flows.alpha_to_root.saturating_add(root.to_u64());
        flows.alpha_to_owner = flows.alpha_to_owner.saturating_add(owner.to_u64());
        flows.epochs = flows.epochs.saturating_add(1);

        // The rest of the epoch boundary runs as on chain, with no neurons and nothing to
        // pay them: the owner cut is staked, gamma emission converted, counters advanced.
        let payout = (AlphaBalance::ZERO, AlphaBalance::ZERO, AlphaBalance::ZERO, owner);
        Subtensor::distribute_emissions_to_subnets(&BTreeMap::from([(netuid, payout)]));
        // With no miners that call records "nothing withheld"; restore the real proportion.
        MinerBurned::<Runtime>::insert(netuid, withheld_proportion);
    }

    /// Repeats the oracle's last feed before it goes stale (deviation 2).
    fn refeed_tao_usd_price(&self, block: u64) {
        if !self.oracle_live {
            return;
        }
        let (Some(oracle), Some(price)) = (TaoUsdPriceOracle::<Runtime>::get(), TaoUsdPrice::<Runtime>::get()) else {
            return;
        };
        if block.saturating_sub(price.fed_at) >= TAO_USD_PRICE_MAX_AGE / 2
            && let Err(error) = Subtensor::do_feed_tao_usd_price(RuntimeOrigin::signed(oracle), price.feed)
        {
            log::warn!("could not repeat the TAO/USD feed at block {block}: {error:?}");
        }
    }
}

/// Whether the last real epoch of `netuid` paid any miner incentive, in any mechanism.
fn paid_miner_incentive(netuid: NetUid) -> bool {
    let mechanisms = u8::from(Subtensor::get_current_mechanism_count(netuid));
    (0..mechanisms).any(|mechanism| {
        let index = Subtensor::get_mechanism_storage_index(netuid, MechId::from(mechanism));
        Incentive::<Runtime>::get(index).iter().any(|incentive| incentive.deconstruct() > 0)
    })
}

#[cfg(test)]
mod tests {
    use pallet_subtensor::{
        FirstEmissionBlockNumber, NetworksAdded, SubnetAlphaIn, SubnetMechanism, SubnetTAO, SubtokenEnabled, Tempo,
    };
    use subtensor_runtime_common::TaoBalance;

    use super::*;
    use crate::report;
    use crate::rpc::fake::FakeNode;
    use crate::state::RemoteState;

    const RAO: u64 = 1_000_000_000;

    /// Two subnets with nothing but a pool, on an otherwise empty chain, run for 50
    /// blocks by the runtime's own coinbase.
    #[test]
    fn a_small_chain_runs_forward() {
        let pools = [(NetUid::from(1), 1_000 * RAO, 20_000 * RAO), (NetUid::from(2), 5_000 * RAO, 10_000 * RAO)];
        let mut state = RemoteState::new("0x00".into(), stubbed_items(), discarded_items(), 1000);
        let (start, end, flows) = state
            .execute(&mut FakeNode::default(), || {
                System::set_block_number(1000);
                for (netuid, tao, alpha) in pools {
                    NetworksAdded::<Runtime>::insert(netuid, true);
                    SubnetMechanism::<Runtime>::insert(netuid, 1);
                    FirstEmissionBlockNumber::<Runtime>::insert(netuid, 1);
                    SubtokenEnabled::<Runtime>::insert(netuid, true);
                    Tempo::<Runtime>::insert(netuid, 10);
                    SubnetTAO::<Runtime>::insert(netuid, TaoBalance::from(tao));
                    SubnetAlphaIn::<Runtime>::insert(netuid, AlphaBalance::from(alpha));
                }
                let start = report::snapshot();
                let mut tracker = Tracker::start();
                for _ in 0..50 {
                    tracker.step_block();
                }
                (start, report::snapshot(), tracker.flows)
            })
            .unwrap();

        assert_eq!((start.block, end.block), (1000, 1050));
        let mut emitted_in_all = 0.0;
        for (netuid, ..) in pools {
            let (before, after, paid) = (&start.subnets[&netuid], &end.subnets[&netuid], flows[&netuid]);
            // All TAO the coinbase emitted to the subnet is in its pool, and nothing else is.
            let emitted = (paid.tao_injected + paid.tao_chain_buys) as f64 / RAO as f64;
            assert!((after.pool.tao_in - before.pool.tao_in - emitted).abs() < 1e-6, "{netuid:?}");
            emitted_in_all += emitted;
            // The chain bought alpha with it, which raises the price.
            assert!(paid.tao_chain_buys > 0 && after.trading_price > before.trading_price, "{netuid:?}");
            // Alpha was minted outside the pool, and an epoch every ten blocks paid it out:
            // with no miner earning incentive, to validators and the owner.
            assert!(after.alpha_out > before.alpha_out);
            assert_eq!(paid.epochs, 5, "{netuid:?}");
            assert!(paid.alpha_to_stakers > 0 && paid.alpha_to_owner > 0 && paid.alpha_to_miners == 0);
        }
        // About one block emission per block went to the two subnets together.
        let blocks = emitted_in_all / start.block_emission;
        assert!((45.0..=50.0).contains(&blocks), "emission of {blocks} blocks");
    }
}
