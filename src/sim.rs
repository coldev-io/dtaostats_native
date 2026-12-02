//! Forward simulation: the runtime executes empty blocks on top of the live state.
//!
//! Every simulated block goes through `Executive::initialize_block` (all `on_initialize`
//! hooks: coinbase, epochs, basket flush, moving prices, ...), the timestamp inherent,
//! and `Executive::finalize_block` (`on_idle`, `on_finalize`). No signed extrinsics are
//! applied. On top of that, a scenario may sell alpha after each block through the
//! pallet's swap (`swap_alpha_for_tao`, which `remove_stake` uses):
//!
//! * `Hold`: nobody trades; root dividends stay in the validators' beta baskets.
//! * `RootSell`: every root dividend is claimed and sold as soon as it is credited to a
//!   basket (the assumption of the original page's price-drop columns).
//! * `RootAndMinersSell`: in addition, miners sell their incentive after each epoch.
//!
//! In every scenario the neurons keep their weights and their weight-setting cadence:
//! empty blocks carry no `set_weights`, and without [`WeightSetters`] every validator
//! would drop out of consensus after `ActivityCutoff` blocks, changing who earns what.

use std::{collections::BTreeMap, time::Instant};

use codec::Encode;
use node_subtensor_runtime::{
    Executive, Header, Runtime, RuntimeCall, SubtensorModule, UncheckedExtrinsic,
};
use pallet_subtensor as st;
use sp_consensus_aura::{AURA_ENGINE_ID, Slot};
use sp_runtime::{Digest, DigestItem, traits::Header as _};
use subtensor_runtime_common::{AccountId, NetUid, NetUidStorageIndex};

use crate::{flat::State, metrics};

/// Milliseconds per block (Aura slot duration).
const SLOT_MS: u64 = 12_000;
pub const BLOCKS_PER_DAY: u32 = 7_200;
/// Days at which the trajectory is sampled.
pub const CHECKPOINT_DAYS: [u32; 3] = [1, 7, 28];

type Swap = pallet_subtensor_swap::Pallet<Runtime>;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Scenario {
    Hold,
    RootSell,
    RootAndMinersSell,
}

impl Scenario {
    pub const ALL: [Scenario; 3] = [Scenario::RootSell, Scenario::RootAndMinersSell, Scenario::Hold];
    fn name(self) -> &'static str {
        match self {
            Scenario::Hold => "hold",
            Scenario::RootSell => "root sells",
            Scenario::RootAndMinersSell => "root+miners sell",
        }
    }
}

/// Execute one block containing only the timestamp inherent. Returns its header.
pub fn next_block(parent: &Header) -> Header {
    let slot = u64::from(pallet_aura::CurrentSlot::<Runtime>::get()) + 1;
    let digest = Digest {
        logs: vec![DigestItem::PreRuntime(AURA_ENGINE_ID, Slot::from(slot).encode())],
    };
    let header = Header::new(
        parent.number + 1,
        Default::default(),
        Default::default(),
        parent.hash(),
        digest,
    );
    Executive::initialize_block(&header);

    let timestamp = UncheckedExtrinsic::new_bare(RuntimeCall::Timestamp(
        pallet_timestamp::Call::set { now: slot * SLOT_MS },
    ));
    match Executive::apply_extrinsic(timestamp) {
        Ok(Ok(())) => {}
        other => panic!("timestamp inherent rejected at block {}: {other:?}", header.number),
    }
    Executive::finalize_block()
}

/// Neurons that were active at the start keep setting (the same) weights: their
/// `LastUpdate` is moved forward so that its age stays what it was at the start, the
/// state `set_weights` / weight reveals would leave. Inactive neurons stay inactive.
pub(crate) struct WeightSetters {
    /// storage index (subnet, mechanism) -> per uid: age of the last update, if active
    ages: Vec<(NetUidStorageIndex, Vec<Option<u64>>)>,
}

impl WeightSetters {
    pub(crate) fn new() -> Self {
        let now = u64::from(frame_system::Pallet::<Runtime>::block_number());
        let ages = st::LastUpdate::<Runtime>::iter()
            .map(|(index, updates)| {
                let cutoff = u64::from(st::ActivityCutoff::<Runtime>::get(SubtensorModule::get_netuid(index)));
                let ages = updates
                    .iter()
                    .map(|&u| (u.saturating_add(cutoff) >= now).then(|| now.saturating_sub(u)))
                    .collect();
                (index, ages)
            })
            .collect();
        Self { ages }
    }

    /// Before block `n`.
    pub(crate) fn before_block(&self, n: u64) {
        for (index, ages) in &self.ages {
            st::LastUpdate::<Runtime>::mutate(index, |updates| {
                for (u, age) in updates.iter_mut().zip(ages) {
                    if let Some(age) = age {
                        *u = n.saturating_sub(*age);
                    }
                }
            });
        }
    }
}

/// What a nominator of a dividend-earning validator owns: per hotkey, the stake weight
/// at the start and the alpha value of one share.
#[derive(Default)]
struct StakeProbe {
    hotkeys: BTreeMap<NetUid, Vec<(AccountId, f64, f64)>>,
}

fn share_value(hotkey: &AccountId, netuid: NetUid) -> f64 {
    let alpha = u64::from(st::TotalHotkeyAlpha::<Runtime>::get(hotkey, netuid)) as f64;
    let shares = f64::from(st::TotalHotkeySharesV2::<Runtime>::get(hotkey, netuid));
    if shares > 0.0 { alpha / shares } else { 0.0 }
}

impl StakeProbe {
    fn new(netuids: &[NetUid]) -> Self {
        let mut hotkeys: BTreeMap<NetUid, Vec<_>> = BTreeMap::new();
        for &netuid in netuids {
            for (hotkey, divs) in st::AlphaDividendsPerSubnet::<Runtime>::iter_prefix(netuid) {
                let stake = u64::from(st::TotalHotkeyAlpha::<Runtime>::get(&hotkey, netuid));
                let value = share_value(&hotkey, netuid);
                if u64::from(divs) > 0 && stake > 0 && value > 0.0 {
                    hotkeys.entry(netuid).or_default().push((hotkey, stake as f64, value));
                }
            }
        }
        Self { hotkeys }
    }

    /// Stake-weighted growth of the share value since the start (0.0 = none).
    fn yield_since_start(&self, netuid: NetUid) -> f64 {
        let Some(keys) = self.hotkeys.get(&netuid) else { return f64::NAN };
        let (num, den) = keys.iter().fold((0.0, 0.0), |(n, d), (hk, w, v0)| {
            (n + w * share_value(hk, netuid) / v0, d + w)
        });
        num / den - 1.0
    }
}

/// Miners whose fresh incentive is sold after each epoch.
struct MinerSellers {
    miners: BTreeMap<NetUid, Vec<AccountId>>,
    before: BTreeMap<NetUid, Vec<u64>>,
    sold_tao: f64,
}

impl MinerSellers {
    fn new(netuids: &[NetUid]) -> Self {
        let mut miners = BTreeMap::new();
        for &netuid in netuids {
            let owner = st::SubnetOwnerHotkey::<Runtime>::get(netuid);
            let keys: Vec<AccountId> = st::Keys::<Runtime>::iter_prefix_values(netuid)
                .filter(|hk| *hk != owner)
                .filter(|hk| st::AlphaDividendsPerSubnet::<Runtime>::get(netuid, hk) == 0.into())
                .collect();
            miners.insert(netuid, keys);
        }
        Self { miners, before: BTreeMap::new(), sold_tao: 0.0 }
    }

    /// Before block `n`: remember the stake of miners on subnets whose epoch may fire.
    fn before_block(&mut self, n: u64) {
        self.before.clear();
        for (&netuid, keys) in &self.miners {
            let due = SubtensorModule::should_run_epoch(netuid, n)
                || st::PendingEpochAt::<Runtime>::get(netuid) != 0;
            if due {
                let stakes = keys
                    .iter()
                    .map(|hk| u64::from(st::TotalHotkeyAlpha::<Runtime>::get(hk, netuid)))
                    .collect();
                self.before.insert(netuid, stakes);
            }
        }
    }

    /// After block `n`: every miner on a subnet whose epoch ran sells what it gained.
    /// The gains are taken out of the miners' stakes (as `remove_stake` would) and sold
    /// in one swap per subnet: the same alpha into the same pool in the same block, so
    /// the price path differs only by the fee rounding of one swap versus several,
    /// while dozens of swaps per epoch were the most expensive part of this scenario.
    fn after_block(&mut self, n: u64) {
        for (netuid, stakes) in std::mem::take(&mut self.before) {
            if st::LastEpochBlock::<Runtime>::get(netuid) != n {
                continue;
            }
            let mut taken = 0u64;
            for (hotkey, before) in self.miners[&netuid].iter().zip(stakes) {
                let now = u64::from(st::TotalHotkeyAlpha::<Runtime>::get(hotkey, netuid));
                if now <= before {
                    continue;
                }
                let coldkey = st::Owner::<Runtime>::get(hotkey);
                taken += u64::from(SubtensorModule::decrease_stake_for_hotkey_and_coldkey_on_subnet(
                    hotkey,
                    &coldkey,
                    netuid,
                    (now - before).into(),
                ));
            }
            if taken > 0 {
                self.sold_tao += metrics::sell_alpha(netuid, taken, false);
            }
        }
    }
}

/// Root dividends sold as they reach the beta baskets. The basket flush credits one
/// hotkey's queued dividends per block (`flush_pending_basket_deposits_block`) to the
/// basket escrow account's stake; whatever that stake gained is taken out of it, as an
/// unstake would, and sold on its subnet every [`ROOT_SELL_EVERY`] blocks in one swap
/// per subnet (one swap per credited hotkey and subnet would cost ~100 swaps a block).
#[derive(Default)]
struct RootSellers {
    escrow: Option<AccountId>,
    watched: Vec<(AccountId, NetUid, u64)>,
    owed: BTreeMap<NetUid, u64>,
    sold_tao: f64,
    /// Last block: alpha taken out of the baskets, and (alpha, TAO) sold, per subnet.
    last_taken: BTreeMap<NetUid, u64>,
    last_sold: BTreeMap<NetUid, (u64, f64)>,
}

/// Blocks between the root dividend sales of the `RootSell` scenarios.
const ROOT_SELL_EVERY: u64 = 10;

impl RootSellers {
    fn escrow_stake(&self, hotkey: &AccountId, netuid: NetUid) -> u64 {
        let escrow = self.escrow.as_ref().expect("set before use");
        u64::from(SubtensorModule::get_stake_for_hotkey_and_coldkey_on_subnet(hotkey, escrow, netuid))
    }

    /// Remember the escrow stake of the hotkey the flush will process in this block
    /// (same cursor walk as the pallet).
    fn before_block(&mut self) {
        self.escrow.get_or_insert_with(SubtensorModule::get_beta_escrow_account_id);
        let mut keys = match st::PendingBasketFlushCursor::<Runtime>::get() {
            Some(raw) => st::PendingBasketDeposits::<Runtime>::iter_keys_from(raw),
            None => st::PendingBasketDeposits::<Runtime>::iter_keys(),
        };
        let Some((hotkey, _)) = keys.next() else { return };
        drop(keys);
        self.watched = st::PendingBasketDeposits::<Runtime>::iter_key_prefix(&hotkey)
            .map(|netuid| (hotkey.clone(), netuid, 0))
            .collect();
        for i in 0..self.watched.len() {
            let (hk, n, _) = &self.watched[i];
            self.watched[i].2 = self.escrow_stake(hk, *n);
        }
    }

    fn after_block(&mut self, n: u64) {
        self.last_taken.clear();
        self.last_sold.clear();
        for (hotkey, netuid, before) in std::mem::take(&mut self.watched) {
            let now = self.escrow_stake(&hotkey, netuid);
            if now > before {
                let escrow = self.escrow.as_ref().expect("set before use");
                let taken = SubtensorModule::decrease_stake_for_hotkey_and_coldkey_on_subnet(
                    &hotkey,
                    escrow,
                    netuid,
                    (now - before).into(),
                );
                *self.owed.entry(netuid).or_default() += u64::from(taken);
                *self.last_taken.entry(netuid).or_default() += u64::from(taken);
            }
        }
        if n % ROOT_SELL_EVERY == 0 {
            for (netuid, alpha) in std::mem::take(&mut self.owed) {
                let tao = metrics::sell_alpha(netuid, alpha, false);
                self.sold_tao += tao;
                self.last_sold.insert(netuid, (alpha, tao));
            }
        }
    }
}

/// Per-block trace of the root dividends of one subnet (`None`: summed over all
/// subnets) in the root-sells scenario, as CSV: when the chain accrues them
/// (`PendingRootAlphaDivs`, every block), moves them at the subnet's epoch into the basket
/// queue (`PendingBasketDeposits`), credits them to the baskets (the flush walks one
/// validator hotkey per block), and when this scenario sells them. `*_alpha` columns are
/// alpha (mixed subnets in the totals), `*_tao` columns their spot value in TAO;
/// `sold_tao` is what the sales returned.
pub fn trace_root_dividends(
    mut ext: impl State,
    header: &Header,
    netuid: Option<NetUid>,
    blocks: u32,
) -> String {
    let rao = |a: u64| a as f64 / 1e9;
    let ours = move |n: NetUid| netuid.is_none_or(|m| m == n);
    let pending = || -> BTreeMap<NetUid, u64> {
        st::PendingRootAlphaDivs::<Runtime>::iter()
            .filter(|(n, _)| ours(*n))
            .map(|(n, a)| (n, u64::from(a)))
            .collect()
    };
    let spot = |n: NetUid| Swap::current_price(n).to_num::<f64>();
    let weights = ext.execute_with(WeightSetters::new);
    let mut root = RootSellers::default();
    let mut out = String::from(
        "block,pending_alpha,accrued_alpha,to_queue_alpha,queued_alpha,credited_alpha,sold_alpha,\
         accrued_tao,credited_tao,sold_tao\n",
    );
    let mut parent = header.clone();
    let mut before = ext.execute_with(pending);
    for _ in 0..blocks {
        let row = ext.execute_with(|| {
            let n = u64::from(parent.number) + 1;
            weights.before_block(n);
            root.before_block();
            parent = next_block(&parent);
            root.after_block(n);
            let now = pending();
            // Per subnet: an epoch drains the pending amount into the queue.
            let (mut accrued, mut accrued_tao, mut to_queue) = (0, 0.0, 0);
            for (&m, &p) in &now {
                let p0 = before.get(&m).copied().unwrap_or(0);
                let (acc, drained) = if p >= p0 { (p - p0, 0) } else { (p, p0) };
                accrued += acc;
                to_queue += drained;
                accrued_tao += rao(acc) * spot(m);
            }
            before = now;
            let pending_sum: u64 = before.values().sum();
            let queued: u64 = st::PendingBasketDeposits::<Runtime>::iter()
                .filter(|(_, m, _)| ours(*m))
                .map(|(_, _, a)| u64::from(a))
                .sum();
            let (mut credited, mut credited_tao) = (0, 0.0);
            for (&m, &a) in root.last_taken.iter().filter(|(m, _)| ours(**m)) {
                credited += a;
                credited_tao += rao(a) * spot(m);
            }
            let (sold, sold_tao) = root
                .last_sold
                .iter()
                .filter(|(m, _)| ours(**m))
                .fold((0, 0.0), |(a, t), (_, (sa, st))| (a + sa, t + st));
            format!(
                "{n},{:.9},{:.9},{:.9},{:.9},{:.9},{:.9},{accrued_tao:.9},{credited_tao:.9},{sold_tao:.9}\n",
                rao(pending_sum),
                rao(accrued),
                rao(to_queue),
                rao(queued),
                rao(credited),
                rao(sold),
            )
        });
        ext.commit();
        out += &row;
    }
    out
}

/// Spot prices and staker yields along one simulated trajectory.
#[derive(Clone, Debug, Default)]
pub struct Trajectory {
    pub scenario: Option<Scenario>,
    /// day -> netuid -> (spot price, yield since start)
    pub samples: BTreeMap<u32, BTreeMap<u16, (f64, f64)>>,
    /// day -> total TAO locked (sum over subnets)
    pub tao_locked: BTreeMap<u32, f64>,
    pub blocks: u32,
    pub seconds: f64,
}

/// Called with the trajectory so far after each checkpoint (1, 7, 28 days).
pub type OnCheckpoint<'a> = &'a (dyn Fn(&Trajectory) + Sync);

/// Simulate `days` days on `ext`, starting after block `header`.
pub fn simulate(
    mut ext: impl State,
    header: &Header,
    days: u32,
    scenario: Scenario,
    on_checkpoint: OnCheckpoint,
) -> Trajectory {
    let started = Instant::now();
    let netuids: Vec<NetUid> = ext.execute_with(|| {
        SubtensorModule::get_all_subnet_netuids().into_iter().filter(|n| !n.is_root()).collect()
    });
    let miners_sell = scenario == Scenario::RootAndMinersSell;
    let root_sells = scenario != Scenario::Hold;
    let (probe, weights, mut sellers, mut root) = ext.execute_with(|| {
        (StakeProbe::new(&netuids), WeightSetters::new(), MinerSellers::new(&netuids), RootSellers::default())
    });
    let sample = |probe: &StakeProbe| {
        netuids
            .iter()
            .map(|&n| (u16::from(n), (Swap::current_price(n).to_num::<f64>(), probe.yield_since_start(n))))
            .collect::<BTreeMap<_, _>>()
    };

    let mut traj = Trajectory { scenario: Some(scenario), ..Default::default() };
    traj.samples.insert(0, ext.execute_with(|| sample(&probe)));
    traj.tao_locked.insert(0, ext.execute_with(metrics::total_tao_locked));
    let total = days * BLOCKS_PER_DAY;
    let mut parent = header.clone();
    let mut done = 0;
    while done < total {
        parent = ext.execute_with(|| {
            let n = u64::from(parent.number) + 1;
            weights.before_block(n);
            if miners_sell {
                sellers.before_block(n);
            }
            if root_sells {
                root.before_block();
            }
            let header = next_block(&parent);
            if miners_sell {
                sellers.after_block(n);
            }
            if root_sells {
                root.after_block(n);
            }
            header
        });
        // One block per commit: the overlay stays small, which keeps reads fast.
        ext.commit();
        done += 1;
        if done % BLOCKS_PER_DAY == 0 {
            let day = done / BLOCKS_PER_DAY;
            if CHECKPOINT_DAYS.contains(&day) || day == days {
                traj.samples.insert(day, ext.execute_with(|| sample(&probe)));
                traj.tao_locked.insert(day, ext.execute_with(metrics::total_tao_locked));
                traj.blocks = done;
                traj.seconds = started.elapsed().as_secs_f64();
                on_checkpoint(&traj);
            }
            log::info!(
                "sim [{}]: day {day}/{days} (block #{}), {:.0?} elapsed",
                scenario.name(),
                parent.number,
                started.elapsed()
            );
        }
    }
    log::info!(
        "sim [{}]: done; sold for {:.1} TAO by root, {:.1} TAO by miners",
        scenario.name(),
        root.sold_tao,
        sellers.sold_tao
    );
    traj.blocks = total;
    traj.seconds = started.elapsed().as_secs_f64();
    traj
}

/// Per-subnet forecast columns (fractions, not percent), `None` past the simulated days.
#[derive(Clone, Debug, Default, serde::Serialize, serde::Deserialize)]
pub struct SubnetForecast {
    /// Alpha yield of a dividend-earning stake after 1/7/28 days (root sells).
    pub yield_d: [Option<f64>; 3],
    /// Spot price drop after 1/7/28 days (root sells).
    pub price_drop_d: [Option<f64>; 3],
    /// (1 + 4w yield)(1 - 4w drop) - 1, root sells.
    pub net_yield_4w: Option<f64>,
    /// Same with miners selling too (`yield_4wpct` of the original page).
    pub est_yield_4w: Option<f64>,
    /// Price drop and net yield when nobody sells.
    pub price_drop_4w_hold: Option<f64>,
    pub net_yield_4w_hold: Option<f64>,
}

/// Forecast columns, possibly from different runs: each checkpoint (1, 7, 28 days) is
/// taken from the newest run that reached it.
#[derive(Clone, Debug, Default, serde::Serialize, serde::Deserialize)]
pub struct Forecast {
    /// Per checkpoint: the block its run started from (`None`: not available yet).
    pub from_block: [Option<u64>; 3],
    pub days: u32,
    pub subnets: BTreeMap<u16, SubnetForecast>,
    /// Change of the total TAO locked over the first day, per block (root sells).
    pub locked_increase_per_block: Option<f64>,
}

impl Forecast {
    /// Take over the checkpoints `newer` has; keep the others.
    pub fn update(&mut self, newer: &Forecast) {
        self.days = newer.days;
        // (Overlapping runs: never replace a horizon by one simulated from an older state.)
        let fresh: Vec<usize> =
            (0..3).filter(|&i| newer.from_block[i].is_some() && newer.from_block[i] >= self.from_block[i]).collect();
        if fresh.is_empty() {
            return;
        }
        // Subnets come and go: the newer run has the current set.
        self.subnets.retain(|n, _| newer.subnets.contains_key(n));
        for (&netuid, new) in &newer.subnets {
            let old = self.subnets.entry(netuid).or_default();
            for &i in &fresh {
                old.yield_d[i] = new.yield_d[i];
                old.price_drop_d[i] = new.price_drop_d[i];
            }
            if fresh.contains(&2) {
                old.net_yield_4w = new.net_yield_4w;
                old.est_yield_4w = new.est_yield_4w;
                old.price_drop_4w_hold = new.price_drop_4w_hold;
                old.net_yield_4w_hold = new.net_yield_4w_hold;
            }
        }
        for &i in &fresh {
            self.from_block[i] = newer.from_block[i];
        }
        if fresh.contains(&0) {
            self.locked_increase_per_block = newer.locked_increase_per_block;
        }
    }
}

/// Combine the trajectories of the three scenarios. A checkpoint counts as available
/// once every scenario has reached it.
pub fn forecast(from_block: u64, days: u32, runs: &[Trajectory]) -> Forecast {
    let run = |s: Scenario| runs.iter().find(|t| t.scenario == Some(s));
    let (base, miners, hold) =
        (run(Scenario::RootSell), run(Scenario::RootAndMinersSell), run(Scenario::Hold));
    let mut out = Forecast { days, ..Default::default() };
    for (i, day) in CHECKPOINT_DAYS.iter().enumerate() {
        let reached = |t: Option<&Trajectory>| t.is_some_and(|t| t.samples.contains_key(day));
        if reached(base) && reached(miners) && reached(hold) {
            out.from_block[i] = Some(from_block);
        }
    }
    let Some(start) = base.and_then(|t| t.samples.get(&0)) else { return out };
    let at = |t: Option<&Trajectory>, day: u32, netuid: u16| {
        t.and_then(|t| t.samples.get(&day)).and_then(|s| s.get(&netuid)).copied()
    };
    for (&netuid, &(p0, _)) in start {
        let drop = |t, day| at(t, day, netuid).map(|(p, _)| 1.0 - p / p0);
        let yld = |t, day| at(t, day, netuid).map(|(_, y)| y);
        let net = |t, day| Some((1.0 + yld(t, day)?) * (1.0 - drop(t, day)?) - 1.0);
        let days = CHECKPOINT_DAYS;
        out.subnets.insert(
            netuid,
            SubnetForecast {
                yield_d: days.map(|d| yld(base, d)),
                price_drop_d: days.map(|d| drop(base, d)),
                net_yield_4w: net(base, 28),
                est_yield_4w: net(miners, 28),
                price_drop_4w_hold: drop(hold, 28),
                net_yield_4w_hold: net(hold, 28),
            },
        );
    }
    out.locked_increase_per_block = base.and_then(|t| {
        Some((t.tao_locked.get(&1)? - t.tao_locked.get(&0)?) / BLOCKS_PER_DAY as f64)
    });
    out
}

/// Time the phases of `blocks` simulated blocks, committing every `chunk` blocks.
pub fn bench(mut ext: impl State, header: &Header, blocks: u32, chunk: u32) {
    use std::time::Duration;
    let (mut init, mut apply, mut fin, mut commit) =
        (Duration::ZERO, Duration::ZERO, Duration::ZERO, Duration::ZERO);
    let mut parent = header.clone();
    let mut done = 0;
    let mut slowest = (Duration::ZERO, 0u32);
    while done < blocks {
        let steps = chunk.min(blocks - done);
        parent = ext.execute_with(|| {
            let mut header = parent.clone();
            for _ in 0..steps {
                let t0 = Instant::now();
                let slot = u64::from(pallet_aura::CurrentSlot::<Runtime>::get()) + 1;
                let digest = Digest {
                    logs: vec![DigestItem::PreRuntime(AURA_ENGINE_ID, Slot::from(slot).encode())],
                };
                let h = Header::new(
                    header.number + 1,
                    Default::default(),
                    Default::default(),
                    header.hash(),
                    digest,
                );
                Executive::initialize_block(&h);
                let t1 = Instant::now();
                let xt = UncheckedExtrinsic::new_bare(RuntimeCall::Timestamp(
                    pallet_timestamp::Call::set { now: slot * SLOT_MS },
                ));
                let _ = Executive::apply_extrinsic(xt);
                let t2 = Instant::now();
                header = Executive::finalize_block();
                let t3 = Instant::now();
                init += t1 - t0;
                apply += t2 - t1;
                fin += t3 - t2;
                if t3 - t0 > slowest.0 {
                    slowest = (t3 - t0, header.number);
                }
            }
            header
        });
        let t = Instant::now();
        ext.commit();
        commit += t.elapsed();
        done += steps;
    }
    let per = |d: Duration| d.as_secs_f64() * 1e3 / blocks as f64;
    log::info!(
        "{blocks} blocks, chunk {chunk}: per block init {:.2} ms, timestamp {:.2} ms, finalize {:.2} ms, commit {:.2} ms; slowest block #{} {:.0} ms",
        per(init), per(apply), per(fin), per(commit), slowest.1, slowest.0.as_secs_f64() * 1e3
    );
}
