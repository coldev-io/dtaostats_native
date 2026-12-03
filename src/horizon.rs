//! Price-drop horizons: the chain's own emission code stepped forward 1, 7 and 28 days.
//!
//! Each job (one horizon, one selling variant) runs on its own thread, over its own copy of
//! the latest block's state, and starts again from the newest block as soon as it finishes.
//!
//! One step is the block hook with the parts that move pool prices, in the chain's order
//! (`block_step` in coinbase/block_step.rs, subtensor v498):
//!   1. block emission, the subnets emitted to, their shares (gate included) and the root
//!      sell flag, then `emit_to_subnets`: injection, chain buys, α out;
//!   2. `drain_pending`: the epoch schedule, as on chain (who is due, the per-block cap);
//!   3. for each subnet whose epoch fell in this block, its price effects (see `epoch`);
//!   4. `flush_pending_basket_deposits_block`: the chain's own basket drain (block_step.rs 22);
//!   5. `update_moving_prices` and `update_root_prop`.
//!
//! Then the block's transactions, which the chain does not make and this model assumes
//! (`after_hooks`): root's basket deposits claimed at once (shares burned, α sold), and the TAO/USD feed
//! held at its last on-chain value so gamma keeps minting.
//!
//! How validators act is `WEIGHTS` (`EpochModel`): by default they re-set their last weights
//! before each epoch and the chain's whole epoch runs (`full_epoch`); with `held`, the epoch's
//! outcome is held at the last one the chain ran and Yuma is not run (`epoch`). `--verify`
//! checks both against the full hooks every time it runs, so an upstream change is caught.

use crate::metrics::BLOCKS_PER_DAY;
use crate::node::{Node, Rpc};
use crate::state::{Ext, Remote};
use frame_support::pallet_prelude::Zero;
use frame_support::traits::Imbalance;
use node_subtensor_runtime::{Runtime, RuntimeEvent};
use sp_runtime::AccountId32;
use pallet_subtensor as st;
use std::collections::BTreeMap;
use std::panic::AssertUnwindSafe;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use substrate_fixed::types::U96F32;
use subtensor_runtime_common::{AlphaBalance, NetUid};

type P = st::Pallet<Runtime>;
type System = frame_system::Pallet<Runtime>;

/// One horizon run: how far, and whether the miners sell their α too.
#[derive(Clone, Debug, PartialEq)]
pub struct Job {
    pub days: u32,
    pub miners_sell: bool,
    pub epoch: EpochModel,
}

impl Job {
    pub fn name(&self) -> String {
        if self.miners_sell { format!("{}d_miners_sell", self.days) } else { format!("{}d", self.days) }
    }
}

/// What a run sells.
#[derive(Clone, Copy, Debug)]
pub struct Sells {
    /// Root's dividend α, when the chain's basket drain credits it (ROOT_SELLING=chain).
    pub root: bool,
    /// The miners' α, less what the chain withholds (MinerBurned).
    pub miners: bool,
    /// How a subnet's epoch is run (README, "Simulating the actors").
    pub epoch: EpochModel,
}

/// The validators' part in an epoch.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EpochModel {
    /// `WEIGHTS=held`, and Part 2's model. Each epoch repeats the outcome of the last one the
    /// chain ran (who gets root's dividend, the share of miner α withheld). Yuma is not run.
    Held,
    /// For measuring only: the chain's whole epoch (`distribute_emissions_to_subnets`, Yuma
    /// included), with no weights ever set again. Validators pass the activity cutoff
    /// (`get_activity_cutoff_blocks`, utils/misc.rs 647) and Yuma falls back to stake.
    Void,
    /// `WEIGHTS=refresh`, the default. The chain's whole epoch, and before each one every
    /// validator that was active at the subnet's first epoch in the run sets its last weights
    /// again, so its `LastUpdate` is the current block, as `set_weights` leaves it.
    Refresh,
}

impl EpochModel {
    pub fn parse(text: &str) -> Option<Self> {
        match text {
            "held" => Some(Self::Held),
            "void" => Some(Self::Void),
            "refresh" => Some(Self::Refresh),
            _ => None,
        }
    }
}

thread_local! {
    /// For `EpochModel::Refresh`: per mechanism storage index, which `LastUpdate` entries were
    /// active at the subnet's first epoch in this run. Cleared when a run starts.
    static ACTIVE: std::cell::RefCell<BTreeMap<u16, Vec<bool>>> = Default::default();
}

#[derive(Default, Debug, Clone, Copy)]
pub struct StepStats {
    pub epochs: u64,
    pub swaps: u64,
    pub swap_errors: u64,
    /// Basket credits too small to sell (worth under 1 rao), left in the basket.
    pub unsold: u64,
    /// The last step (1 = first block) that needed the node.
    pub last_read_step: u32,
    /// Basket drain turns that found a hotkey, and the credits they put in a basket.
    pub flushes: u64,
    pub credits: u64,
    /// Queue rows a turn left in place (dust, or refused by the price checks).
    pub rows_left: u64,
    /// Root dividend α sold, in rao.
    pub root_sold: u128,
    /// Gamma shares due at an epoch (one per target with α to convert), and those minted.
    pub gamma_due: u64,
    pub gamma_minted: u64,
    /// α an epoch put straight into baskets (a deferred validator's fund share, and in the
    /// full epoch models also the dividends the baskets' holdings earn), in rao.
    pub epoch_credit_alpha: u128,
    /// Fund shares the assumed claims burned (`after_hooks`).
    pub shares_burned: u128,
}

/// α credited to a basket: (hotkey, origin subnet, α).
pub type Credits = Vec<(AccountId32, NetUid, AlphaBalance)>;

/// What the block's basket drain did for its one hotkey: the credits it deposited, and the
/// fund shares that deposit minted for the hotkey's root stakers.
#[derive(Default)]
pub struct Drained {
    pub credits: Credits,
    pub minted: Option<Minted>,
}

/// A deposit that minted shares: for whom, how many, and the stakers' part of the value it
/// added (`stakers` of `value`, in rao).
pub struct Minted {
    pub hotkey: AccountId32,
    pub shares: u64,
    pub stakers: u64,
    pub value: u64,
}

/// One block of the price-moving hook. Must run inside externalities. Returns what the
/// basket drain deposited, for `after_hooks`.
pub fn step(n: u32, sells: Sells, stats: &mut StepStats) -> Drained {
    System::reset_events();
    System::set_block_number(n);
    // The whole epoch reads the weights, so reveal the committed weights whose drand pulse has
    // already arrived, before the coinbase, as block_step does (coinbase/block_step.rs 18). No
    // new pulse arrives in a horizon, so this only empties what was pending at the start.
    if sells.epoch != EpochModel::Held {
        P::reveal_crv3_commits();
    }

    // run_coinbase, up to and including the epoch schedule.
    let credit = P::get_block_emission();
    let amount = U96F32::saturating_from_num(credit.peek());
    let subnets: Vec<NetUid> = P::get_all_subnet_netuids().into_iter().filter(|n| !n.is_root()).collect();
    let to_emit = P::get_subnets_to_emit_to(&subnets);
    let emissions = P::get_subnet_block_emissions(&to_emit, amount);
    let root_sell_flag = P::get_network_root_sell_flag(&to_emit);
    P::emit_to_subnets(&to_emit, &emissions, credit, root_sell_flag);
    let drained = P::drain_pending(&subnets, u64::from(n));
    for (netuid, (server, validator, root, owner_cut)) in drained {
        stats.epochs += 1;
        let mut made = Credits::new();
        match sells.epoch {
            EpochModel::Held => epoch(netuid, server, root, sells, stats, &mut made),
            _ => full_epoch(netuid, (server, validator, root, owner_cut), sells, stats, &mut made, u64::from(n)),
        }
        stats.epoch_credit_alpha += made.iter().map(|(_, _, a)| u128::from(u64::from(*a))).sum::<u128>();
    }
    // block_step: the basket drain, then prices after emission.
    let drained = flush_baskets(stats);
    P::update_moving_prices();
    P::update_root_prop();
    stats.gamma_minted += System::events()
        .iter()
        .filter(|e| matches!(e.event, RuntimeEvent::SubtensorModule(st::Event::GammaEmissionMinted { .. })))
        .count() as u64;
    drained
}

/// The block's transactions, after the hooks (inside externalities). The chain makes neither;
/// both are this model's assumptions (README, "Root selling" and "Gamma"):
/// - with root selling, the root stakers claim at once what the block's drain deposited for
///   them: the shares it minted are burned, as a claim burns the shares it redeems
///   (`root_claim_for_hotkey_into`, staking/claim_root.rs 981-987), and the deposited α is
///   taken out of the basket and sold into its origin pool, fee-free, as a claim sells a
///   holding (`sell_basket_alpha_for_root_tao`, claim_root.rs 2179). A deposit that minted
///   nothing (no root stakers) has no claimant, and what an epoch puts straight into a basket
///   (the fund's own share and its holdings' dividends) mints nothing either: both stay;
/// - the TAO/USD oracle feeds its last on-chain value again (`do_feed_tao_usd_price`,
///   subnets/tao_usd_price.rs), so the gamma mint's price never goes stale.
pub fn after_hooks(drained: &Drained, sells: Sells, stats: &mut StepStats) {
    if let (true, Some(minted)) = (sells.root, &drained.minted) {
        let escrow = P::get_beta_escrow_account_id();
        let mut sold = false;
        for (hotkey, netuid, alpha) in &drained.credits {
            // Only the stakers' part is theirs to claim. The escrow slot's part of the value
            // (the fund's own yield, staking/claim_root.rs 208-216) stays in the fund.
            let alpha = AlphaBalance::from(mul_div(u64::from(*alpha), minted.stakers, minted.value));
            if alpha.is_zero() {
                continue;
            }
            let taken = P::decrease_stake_for_hotkey_and_coldkey_on_subnet(hotkey, &escrow, *netuid, alpha);
            match P::swap_alpha_for_tao(*netuid, taken, 0u64.into(), true) {
                Ok(_) => {
                    sold = true;
                    stats.swaps += 1;
                    stats.root_sold += u128::from(u64::from(taken));
                }
                // A credit worth less than 1 rao cannot be sold (ReservesTooLow, swap_step.rs
                // 139): it stays in the basket.
                Err(_) => {
                    P::increase_stake_for_hotkey_and_coldkey_on_subnet(hotkey, &escrow, *netuid, taken);
                    stats.unsold += 1;
                }
            }
        }
        // The shares go when anything was sold. A credit left unsold is worth under 1 rao, so
        // its part of the shares is under 1 rao of value too.
        if sold {
            st::BasketShares::<Runtime>::mutate(&minted.hotkey, |p| *p = p.saturating_sub(minted.shares));
            stats.shares_burned += u128::from(minted.shares);
        }
    }
    feed_tao_usd_price();
}

/// a x b / denom rounded down, 0 when denom is 0: the chain's `mul_div_u64`
/// (staking/claim_root.rs 143-149), which is crate-private.
fn mul_div(a: u64, b: u64, denom: u64) -> u64 {
    (u128::from(a) * u128::from(b)).checked_div(u128::from(denom)).unwrap_or(0).min(u128::from(u64::MAX)) as u64
}

/// The oracle's last feed, fed again by the oracle itself through the chain's own call.
fn feed_tao_usd_price() {
    if let (Some(oracle), Some(state)) = (st::TaoUsdPriceOracle::<Runtime>::get(), st::TaoUsdPrice::<Runtime>::get()) {
        let _ = P::do_feed_tao_usd_price(frame_system::RawOrigin::Signed(oracle).into(), state.feed);
    }
}

/// α that `escrow`'s holding of `hotkey` on `netuid` gained while `f` ran.
fn escrow_gain(hotkey: &AccountId32, netuid: NetUid, f: impl FnOnce()) -> u64 {
    let escrow = P::get_beta_escrow_account_id();
    let held = || u64::from(P::get_stake_for_hotkey_and_coldkey_on_subnet(hotkey, &escrow, netuid));
    let before = held();
    f();
    held().saturating_sub(before)
}

/// The chain's per-block basket drain (`flush_pending_basket_deposits_block`,
/// staking/basket_flush.rs 370), what it put into the hotkey's basket (the rise in the
/// escrow's holding on each origin subnet) and the shares it minted (the rise in
/// `BasketShares`).
fn flush_baskets(stats: &mut StepStats) -> Drained {
    // The hotkey the drain visits: the first queue key after the cursor, as the drain picks it.
    let next = match st::PendingBasketFlushCursor::<Runtime>::get() {
        Some(raw) => st::PendingBasketDeposits::<Runtime>::iter_keys_from(raw).next(),
        None => st::PendingBasketDeposits::<Runtime>::iter_keys().next(),
    };
    let escrow = P::get_beta_escrow_account_id();
    let held = |h: &AccountId32, n: NetUid| u64::from(P::get_stake_for_hotkey_and_coldkey_on_subnet(h, &escrow, n));
    let before: Vec<(NetUid, u64)> = match &next {
        Some((hotkey, _)) => st::PendingBasketDeposits::<Runtime>::iter_prefix(hotkey).map(|(n, _)| (n, held(hotkey, n))).collect(),
        None => Vec::new(),
    };
    let shares_before = next.as_ref().map(|(h, _)| st::BasketShares::<Runtime>::get(h)).unwrap_or(0);
    let deposited_before = next.as_ref().map(|(h, _)| u64::from(st::BasketDepositedTao::<Runtime>::get(h))).unwrap_or(0);
    // The split try_accumulate_root_alpha_batch hands the mint (basket_flush.rs 501-504): the
    // escrow's root stake and everyone else's. A deferred fund mints for stakers only
    // (basket_flush.rs 737-770), so all its value is theirs.
    let split = next.as_ref().map(|(h, _)| {
        let escrow_root = u64::from(P::get_stake_for_hotkey_and_coldkey_on_subnet(h, &escrow, NetUid::ROOT));
        let total_root = u64::from(P::get_stake_for_hotkey_on_subnet(h, NetUid::ROOT)).saturating_sub(escrow_root);
        let deferred = st::DeferredBasketRates::<Runtime>::iter_prefix(h).next().is_some();
        (total_root, escrow_root, deferred)
    });
    P::flush_pending_basket_deposits_block();
    let Some((hotkey, _)) = next else { return Drained::default() };
    stats.flushes += 1;
    stats.rows_left += st::PendingBasketDeposits::<Runtime>::iter_prefix(&hotkey).count() as u64;
    let mut credits = Vec::new();
    for (netuid, was) in before {
        let added = held(&hotkey, netuid).saturating_sub(was);
        if added > 0 {
            stats.credits += 1;
            credits.push((hotkey.clone(), netuid, AlphaBalance::from(added)));
        }
    }
    let shares = st::BasketShares::<Runtime>::get(&hotkey).saturating_sub(shares_before);
    let value = u64::from(st::BasketDepositedTao::<Runtime>::get(&hotkey)).saturating_sub(deposited_before);
    let (total_root, escrow_root, deferred) = split.unwrap_or_default();
    // mint_basket_dividend_shares (staking/claim_root.rs 208-212).
    let stakers = if deferred { value } else { mul_div(value, total_root, total_root.saturating_add(escrow_root)) };
    let minted = (shares > 0 && value > 0).then(|| Minted { hotkey, shares, stakers, value });
    Drained { credits, minted }
}

/// The parts of a subnet's epoch that move its pool, with the chain's own functions, in the
/// order `distribute_emissions_to_subnets` runs them (coinbase/run_coinbase.rs 560-575):
/// - miner α withheld for owner hotkeys (MinerBurned of it) is burned or recycled, as
///   `distribute_dividends_and_incentives` does, so α issuance falls as on chain;
/// - root's dividend α is split between root validators, and each one's slice less its take is
///   queued for its basket (`queue_root_dividends`; the take moves no pool and is left out);
/// - the gamma shares are converted (`mint_gamma_emission`, the chain's code);
/// - in the miners run, the miners' α is sold through the pool's swap (fees included).
fn epoch(netuid: NetUid, server: AlphaBalance, root: AlphaBalance, sells: Sells, stats: &mut StepStats, credits: &mut Credits) {
    let burned = U96F32::saturating_from_num(u64::from(server)).saturating_mul(st::MinerBurned::<Runtime>::get(netuid));
    let withheld = AlphaBalance::from(burned.saturating_to_num::<u64>().min(u64::from(server)));
    if u64::from(withheld) > 0 {
        match st::RecycleOrBurn::<Runtime>::try_get(netuid) {
            Ok(st::RecycleOrBurnEnum::Recycle) => P::recycle_subnet_alpha(netuid, withheld),
            _ => P::burn_subnet_alpha(netuid, withheld),
        }
    }
    queue_root_dividends(netuid, root, credits);
    let pending_gamma = u64::from(st::PendingGammaEmission::<Runtime>::get(netuid));
    stats.gamma_due += st::SubnetGammaEmission::<Runtime>::get(netuid)
        .iter()
        .filter(|(target, _)| pending_gamma > 0 || !st::UnconvertedGammaEmission::<Runtime>::get(netuid, *target).is_zero())
        .count() as u64;
    P::mint_gamma_emission(netuid);
    if sells.miners {
        let alpha = AlphaBalance::from(u64::from(server) - u64::from(withheld));
        if u64::from(alpha) > 0 {
            sell_as_unstake(netuid, alpha, stats);
        }
    }
}

/// A miner's sale as an unstake makes it (`unstake_from_subnet_with_flush_work`,
/// staking/stake_utils.rs 1212-1266): the swap with fees, then the α fee to the block author, which
/// `settle_alpha_fee_to_author` (stake_utils.rs 1138-1162) sells into the same pool fee-free.
/// That function is crate-private, so its sale is made here with the same call.
fn sell_as_unstake(netuid: NetUid, alpha: AlphaBalance, stats: &mut StepStats) {
    match P::swap_alpha_for_tao(netuid, alpha, 0u64.into(), false) {
        Ok(sale) => {
            stats.swaps += 1;
            if !sale.fee_to_block_author.is_zero() {
                let _ = P::swap_alpha_for_tao(netuid, sale.fee_to_block_author, 0u64.into(), true);
            }
        }
        Err(_) => stats.swap_errors += 1,
    }
}

/// The chain's whole epoch for one subnet (`distribute_emissions_to_subnets`,
/// coinbase/run_coinbase.rs 553: Yuma, the dividends and incentives, root's queue, and gamma),
/// for `EpochModel::Void` and `Refresh`. The basket credits it makes for deferred validators
/// are found as the rise in the escrow's holdings of every root validator.
fn full_epoch(
    netuid: NetUid,
    pending: (AlphaBalance, AlphaBalance, AlphaBalance, AlphaBalance),
    sells: Sells,
    stats: &mut StepStats,
    credits: &mut Credits,
    block: u64,
) {
    if sells.epoch == EpochModel::Refresh {
        let cutoff = P::get_activity_cutoff_blocks(netuid);
        for m in 0..u8::from(P::get_current_mechanism_count(netuid)) {
            let index = P::get_mechanism_storage_index(netuid, m.into());
            let mut last = st::LastUpdate::<Runtime>::get(index);
            let first = ACTIVE.with(|a| !a.borrow().contains_key(&u16::from(index)));
            let active = ACTIVE.with(|a| {
                a.borrow_mut()
                    .entry(u16::from(index))
                    .or_insert_with(|| last.iter().map(|u| u.saturating_add(cutoff) >= block).collect())
                    .clone()
            });
            for (uid, (u, keep)) in last.iter_mut().zip(active).enumerate() {
                if !keep {
                    continue;
                }
                // The epoch ignores a weight on a uid that registered after its setter last
                // set weights (run_epoch.rs 873-878: masked when last_update <= the uid's
                // BlockAtRegistration). Moving LastUpdate on would bring such a stale weight
                // back, which no set_weights call does: its weights are the setter's own, set
                // now. So those cells are dropped first. Uids register only by transaction, so
                // after the first refresh in a run there are none left.
                if first {
                    st::Weights::<Runtime>::mutate(index, uid as u16, |row| {
                        row.retain(|(j, _)| *u > st::BlockAtRegistration::<Runtime>::get(netuid, *j));
                    });
                }
                *u = block;
            }
            st::LastUpdate::<Runtime>::insert(index, last);
        }
    }
    let escrow = P::get_beta_escrow_account_id();
    let roots: Vec<AccountId32> = st::Keys::<Runtime>::iter_prefix(NetUid::ROOT).map(|(_, h)| h).collect();
    let held = |h: &AccountId32| u64::from(P::get_stake_for_hotkey_and_coldkey_on_subnet(h, &escrow, netuid));
    let before: Vec<u64> = roots.iter().map(held).collect();
    let pending_gamma = u64::from(st::PendingGammaEmission::<Runtime>::get(netuid));
    stats.gamma_due += st::SubnetGammaEmission::<Runtime>::get(netuid)
        .iter()
        .filter(|(target, _)| pending_gamma > 0 || !st::UnconvertedGammaEmission::<Runtime>::get(netuid, *target).is_zero())
        .count() as u64;
    P::distribute_emissions_to_subnets(&BTreeMap::from([(netuid, pending)]));
    for (h, was) in roots.iter().zip(before) {
        let gained = held(h).saturating_sub(was);
        if gained > 0 {
            credits.push((h.clone(), netuid, AlphaBalance::from(gained)));
        }
    }
    if sells.miners {
        let server = u64::from(pending.0);
        let withheld = U96F32::saturating_from_num(server).saturating_mul(st::MinerBurned::<Runtime>::get(netuid));
        let alpha = AlphaBalance::from(server - withheld.saturating_to_num::<u64>().min(server));
        if u64::from(alpha) > 0 {
            sell_as_unstake(netuid, alpha, stats);
        }
    }
}

/// Root's dividend α at an epoch, as `distribute_dividends_and_incentives` handles it
/// (run_coinbase.rs 940-975): each root validator's slice, less its take, is queued for its
/// basket with the chain's `enqueue_root_dividend`.
///
/// The take is not staked here. On chain it is staked to the validator's owner
/// (run_coinbase.rs 945-958), which moves no pool, and in this model nothing reads that stake
/// (Yuma is not run). Staking it costs node reads for every validator's stake on every
/// subnet: on 3 Dec 2026 a run that staked it did 8 s of work in its first 6.5 minutes,
/// waiting on the node. So it is left out. The full epoch models (`full_epoch`) run the chain's own code, which stakes it.
///
/// The slices come from the Yuma epoch, which the stepper does not run. They are taken from the
/// last epoch the chain ran: `RootAlphaDividendsPerSubnet` holds each validator's queued α (net
/// of take), so its gross slice is that over (1 - take). Each validator's share of the total
/// and its α are then worked out as `calculate_dividend_distribution` does (run_coinbase.rs
/// 712-724): the share is divided first, in U96F32 (32 fraction bits, rounded down), and the
/// pending root α multiplied by it. With no validator to pay, the chain recycles the whole
/// amount (run_coinbase.rs 1079-1085), and so does this.
///
/// For a validator with deferred basket rates, `enqueue_root_dividend` credits the basket's own
/// root slot's share straight to the basket (staking/deferred_dividends.rs 106-123) and queues
/// the rest. That share is the fund's own and mints no shares; it is counted in `credits`
/// (the run's `epoch_credit_alpha`) and stays in the basket.
fn queue_root_dividends(netuid: NetUid, root: AlphaBalance, credits: &mut Credits) {
    if root.is_zero() {
        return;
    }
    let one = U96F32::saturating_from_num(1);
    let slices: Vec<(AccountId32, U96F32, U96F32)> = st::RootAlphaDividendsPerSubnet::<Runtime>::iter_prefix(netuid)
        .filter(|(_, net)| !net.is_zero())
        .filter_map(|(hotkey, net)| {
            let take = P::get_hotkey_take_float(&hotkey);
            let gross = U96F32::saturating_from_num(u64::from(net)).checked_div(one.saturating_sub(take))?;
            Some((hotkey, take, gross))
        })
        .collect();
    let total = slices.iter().fold(U96F32::saturating_from_num(0), |t, (_, _, g)| t.saturating_add(*g));
    if total == U96F32::saturating_from_num(0) {
        P::recycle_subnet_alpha(netuid, root);
        return;
    }
    for (hotkey, take, gross) in slices {
        let alpha = U96F32::saturating_from_num(u64::from(root)).saturating_mul(gross.checked_div(total).unwrap_or_default());
        let claimable = AlphaBalance::from(alpha.saturating_sub(take.saturating_mul(alpha)).saturating_to_num::<u64>());
        if !claimable.is_zero() {
            let gained = escrow_gain(&hotkey, netuid, || P::enqueue_root_dividend(&hotkey, netuid, claimable));
            if gained > 0 {
                credits.push((hotkey, netuid, AlphaBalance::from(gained)));
            }
        }
    }
}

/// Spot price τ/α of every subnet with a pool (inside externalities).
pub fn spot_prices() -> BTreeMap<u16, f64> {
    P::get_all_subnet_netuids()
        .into_iter()
        .filter(|n| !n.is_root())
        .filter_map(|n| {
            let t = u64::from(st::SubnetTAO::<Runtime>::get(n)) as f64;
            let a = u64::from(st::SubnetAlphaIn::<Runtime>::get(n)) as f64;
            (a > 0.0 && t > 0.0).then(|| (u16::from(n), t / a))
        })
        .collect()
}

/// The newest block's state, shared with the jobs.
pub struct Base {
    pub block: u32,
    pub remote: Remote,
}

pub struct Done {
    pub from_block: u32,
    pub run_s: f64,
    /// Price drop in percent, by subnet.
    pub drops: BTreeMap<u16, f64>,
    /// With `daily`: the drops at the end of day 1, 2, and so on.
    pub by_day: Vec<BTreeMap<u16, f64>>,
}

#[derive(Default)]
pub struct Shared {
    pub latest: Mutex<Option<Arc<Base>>>,
    pub done: Mutex<BTreeMap<String, Arc<Done>>>,
}

/// One subnet's pool and emission now (inside externalities), for `--horizon --trace`.
fn trace_line(n: NetUid, block: u32) -> String {
    let rao = |v: u64| v as f64 / 1e9;
    let tao = rao(st::SubnetTAO::<Runtime>::get(n).into());
    let alpha = rao(st::SubnetAlphaIn::<Runtime>::get(n).into());
    format!(
        "trace sn{} block={block} price={:.6} tao_in_emission={:.6} excess_tao={:.6} moving_price={:.6} gate_bar={:.6}",
        u16::from(n),
        tao / alpha,
        rao(st::SubnetTaoInEmission::<Runtime>::get(n).into()),
        rao(st::SubnetExcessTao::<Runtime>::get(n).into()),
        st::SubnetMovingPrice::<Runtime>::get(n).to_num::<f64>(),
        st::EmissionGateBar::<Runtime>::get().to_num::<f64>(),
    )
}

/// Run one job once from `base`; the drops in percent. `trace`: log one subnet ten times a run.
/// `daily`: also keep every subnet's drop at the end of each whole day.
pub fn run(rpc: &dyn Node, base: &Base, job: &Job, root_sells: bool, trace: Option<u16>, daily: bool) -> (Done, StepStats, u64) {
    let t = Instant::now();
    let mut ext = Ext::new(rpc, base.remote.clone(), false);
    let sells = Sells { root: root_sells, miners: job.miners_sell, epoch: job.epoch };
    ACTIVE.with(|a| a.borrow_mut().clear());
    let mut stats = StepStats::default();
    let start = sp_externalities::set_and_run_with_externalities(&mut ext, spot_prices);
    let blocks = job.days * BLOCKS_PER_DAY;
    let drops_from = |end: &BTreeMap<u16, f64>| -> BTreeMap<u16, f64> {
        start.iter().filter_map(|(n, p0)| end.get(n).map(|p1| (*n, 100.0 * (1.0 - p1 / p0)))).collect()
    };
    let mut by_day = Vec::new();
    // The last step that read from the node. A lite node prunes the base block's state after
    // about 256 blocks (51 minutes), so a run must not need the node late in a long run.
    let mut last_read_step = 0;
    for i in 1..=blocks {
        let before = ext.stats.misses + ext.stats.pages;
        let day_end = sp_externalities::set_and_run_with_externalities(&mut ext, || {
            let drained = step(base.block + i, sells, &mut stats);
            after_hooks(&drained, sells, &mut stats);
            if let Some(n) = trace.filter(|_| i % (blocks / 10).max(1) == 0) {
                log::info!(target: "dtaostats", "{}", trace_line(NetUid::from(n), base.block + i));
            }
            (daily && i % BLOCKS_PER_DAY == 0).then(spot_prices)
        });
        if let Some(end) = day_end {
            by_day.push(drops_from(&end));
        }
        if ext.stats.misses + ext.stats.pages != before {
            last_read_step = i;
        }
    }
    stats.last_read_step = last_read_step;
    let end = sp_externalities::set_and_run_with_externalities(&mut ext, spot_prices);
    let done = Done { from_block: base.block, run_s: t.elapsed().as_secs_f64(), drops: drops_from(&end), by_day };
    (done, stats, ext.stats.misses + ext.stats.pages)
}

/// The run's counters, for its log line.
pub fn stats_text(stats: &StepStats) -> String {
    format!(
        "epochs={} swaps={} swap_errors={} unsold={} flushes={} basket_credits={} rows_left={} epoch_credit_alpha={:.3} root_sold_alpha={:.3} shares_burned={} gamma_due={} gamma_minted={}",
        stats.epochs, stats.swaps, stats.swap_errors, stats.unsold, stats.flushes, stats.credits, stats.rows_left,
        stats.epoch_credit_alpha as f64 / 1e9, stats.root_sold as f64 / 1e9, stats.shares_burned, stats.gamma_due, stats.gamma_minted
    )
}

/// Start one thread per job. Each waits for a base, runs, publishes, and starts again.
pub fn spawn(jobs: Vec<Job>, shared: Arc<Shared>, node_url: String, root_sells: bool) {
    for job in jobs {
        let shared = shared.clone();
        let url = node_url.clone();
        std::thread::Builder::new()
            .name(format!("horizon-{}", job.name()))
            .spawn(move || {
                let rpc = Rpc::new(&url);
                loop {
                    let Some(base) = shared.latest.lock().expect("lock").clone() else {
                        std::thread::sleep(Duration::from_millis(500));
                        continue;
                    };
                    match std::panic::catch_unwind(AssertUnwindSafe(|| run(&rpc, &base, &job, root_sells, None, false))) {
                        Ok((done, stats, node_reads)) => {
                            let blocks = job.days * BLOCKS_PER_DAY;
                            log::info!(
                                target: "dtaostats",
                                "horizon {} from={} blocks={} run_s={:.1} blocks_per_s={:.0} {} node_reads={} last_read_step={}",
                                job.name(), done.from_block, blocks, done.run_s, blocks as f64 / done.run_s,
                                stats_text(&stats), node_reads, stats.last_read_step
                            );
                            shared.done.lock().expect("lock").insert(job.name(), Arc::new(done));
                        }
                        Err(_) => {
                            // The panic hook has logged why (usually the node no longer has
                            // the base block's state). Start again from the newest block.
                            log::warn!(target: "dtaostats", "horizon {} from={} abandoned, starting again", job.name(), base.block);
                            std::thread::sleep(Duration::from_secs(12));
                        }
                    }
                }
            })
            .expect("spawn horizon thread");
    }
}
