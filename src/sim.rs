//! Forward simulation: the runtime executes empty blocks on top of the live state.
//!
//! Every simulated block goes through `Executive::initialize_block` (all `on_initialize`
//! hooks: coinbase, epochs, moving prices, ...), the timestamp inherent, and
//! `Executive::finalize_block` (`on_idle`, `on_finalize`). No signed extrinsics are
//! applied, which is exactly the "nobody trades" scenario. The optional "miners sell"
//! scenario unstakes every miner's fresh incentive right after its epoch, through the
//! same pallet function `remove_stake` uses.

use std::{collections::BTreeMap, time::Instant};

use codec::Encode;
use node_subtensor_runtime::{
    Executive, Header, Runtime, RuntimeCall, SubtensorModule, UncheckedExtrinsic,
};
use pallet_subtensor as st;
use sp_consensus_aura::{AURA_ENGINE_ID, Slot};
use sp_runtime::{Digest, DigestItem, traits::Header as _};
use subtensor_runtime_common::{AccountId, NetUid, TaoBalance};
use subtensor_swap_interface::SwapHandler;

use crate::chain::Ext;

/// Milliseconds per block (Aura slot duration).
const SLOT_MS: u64 = 12_000;
pub const BLOCKS_PER_DAY: u32 = 7_200;
/// Days at which the trajectory is sampled.
pub const CHECKPOINT_DAYS: [u32; 3] = [1, 7, 28];
/// Blocks executed per `execute_with` call before the overlay is committed.
const CHUNK: u32 = 360;

type Swap = pallet_subtensor_swap::Pallet<Runtime>;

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
    fn after_block(&mut self, n: u64) {
        let min_price = <Swap as SwapHandler>::min_price::<TaoBalance>();
        for (netuid, stakes) in std::mem::take(&mut self.before) {
            if st::LastEpochBlock::<Runtime>::get(netuid) != n {
                continue;
            }
            for (hotkey, before) in self.miners[&netuid].iter().zip(stakes) {
                let now = u64::from(st::TotalHotkeyAlpha::<Runtime>::get(hotkey, netuid));
                if now <= before {
                    continue;
                }
                let coldkey = st::Owner::<Runtime>::get(hotkey);
                if let Ok(tao) = SubtensorModule::unstake_from_subnet(
                    hotkey,
                    &coldkey,
                    &coldkey,
                    netuid,
                    (now - before).into(),
                    min_price,
                    false,
                    false,
                ) {
                    self.sold_tao += u64::from(tao) as f64 / 1e9;
                }
            }
        }
    }
}

/// Spot prices and staker yields along one simulated trajectory.
#[derive(Clone, Debug, Default)]
pub struct Trajectory {
    /// day -> netuid -> (spot price, yield since start)
    pub samples: BTreeMap<u32, BTreeMap<u16, (f64, f64)>>,
    pub blocks: u32,
    pub seconds: f64,
}

/// Simulate `days` days on `ext` (consumed: the state is advanced in place).
pub fn simulate(mut ext: Ext, days: u32, miners_sell: bool) -> Trajectory {
    let started = Instant::now();
    let netuids: Vec<NetUid> = ext.execute_with(|| {
        SubtensorModule::get_all_subnet_netuids().into_iter().filter(|n| !n.is_root()).collect()
    });
    let (probe, mut sellers) =
        ext.execute_with(|| (StakeProbe::new(&netuids), MinerSellers::new(&netuids)));
    let sample = |probe: &StakeProbe| {
        netuids
            .iter()
            .map(|&n| (u16::from(n), (Swap::current_price(n).to_num::<f64>(), probe.yield_since_start(n))))
            .collect::<BTreeMap<_, _>>()
    };

    let mut traj = Trajectory::default();
    traj.samples.insert(0, ext.execute_with(|| sample(&probe)));
    let total = days * BLOCKS_PER_DAY;
    let mut parent = ext.header.clone();
    let mut done = 0;
    while done < total {
        let steps = CHUNK.min(total - done);
        parent = ext.execute_with(|| {
            let mut header = parent.clone();
            for _ in 0..steps {
                let n = u64::from(header.number) + 1;
                if miners_sell {
                    sellers.before_block(n);
                }
                header = next_block(&header);
                if miners_sell {
                    sellers.after_block(n);
                }
            }
            header
        });
        ext.commit_all().expect("in-memory commit cannot fail");
        done += steps;
        if done % BLOCKS_PER_DAY == 0 {
            let day = done / BLOCKS_PER_DAY;
            if CHECKPOINT_DAYS.contains(&day) || day == days {
                traj.samples.insert(day, ext.execute_with(|| sample(&probe)));
            }
            log::info!(
                "sim{}: day {day}/{days} (block #{}), {:.1?} elapsed",
                if miners_sell { " [miners sell]" } else { "" },
                parent.number,
                started.elapsed()
            );
        }
    }
    if miners_sell {
        log::info!("sim [miners sell]: miners sold alpha for {:.1} TAO", sellers.sold_tao);
    }
    traj.blocks = total;
    traj.seconds = started.elapsed().as_secs_f64();
    traj
}

/// Per-subnet forecast columns derived from the two scenarios.
#[derive(Clone, Debug, Default)]
pub struct SubnetForecast {
    /// (day, % alpha yield of a dividend-earning stake), nobody trades.
    pub yield_pct: Vec<(u32, f64)>,
    /// (day, % spot price drop), nobody trades.
    pub price_drop_pct: Vec<(u32, f64)>,
    /// 4-week yield combined with the price drop, nobody trades.
    pub net_yield_4w: f64,
    /// Same, with miners selling all their incentive (`yield_4wpct` of the site).
    pub est_yield_4w: f64,
}

#[derive(Clone, Debug, Default)]
pub struct Forecast {
    pub subnets: BTreeMap<u16, SubnetForecast>,
}

pub fn forecast(base: &Trajectory, miners: &Trajectory) -> Forecast {
    let last = |t: &Trajectory| *t.samples.keys().last().unwrap_or(&0);
    let (db, dm) = (last(base), last(miners));
    let mut out = Forecast::default();
    for (&netuid, &(p0, _)) in &base.samples[&0] {
        let drop = |t: &Trajectory, day: u32| 1.0 - t.samples[&day][&netuid].0 / p0;
        let combined = |t: &Trajectory, day: u32| {
            (1.0 + t.samples[&day][&netuid].1) * (1.0 - drop(t, day)) - 1.0
        };
        let days: Vec<u32> = base.samples.keys().copied().filter(|d| *d > 0).collect();
        out.subnets.insert(
            netuid,
            SubnetForecast {
                yield_pct: days.iter().map(|&d| (d, 100.0 * base.samples[&d][&netuid].1)).collect(),
                price_drop_pct: days.iter().map(|&d| (d, 100.0 * drop(base, d))).collect(),
                net_yield_4w: combined(base, db),
                est_yield_4w: combined(miners, dm),
            },
        );
    }
    out
}

/// Time the phases of `blocks` simulated blocks, committing every `chunk` blocks.
pub fn bench(mut ext: Ext, blocks: u32, chunk: u32) {
    use std::time::Duration;
    let (mut init, mut apply, mut fin, mut commit) =
        (Duration::ZERO, Duration::ZERO, Duration::ZERO, Duration::ZERO);
    let mut parent = ext.header.clone();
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
        ext.commit_all().expect("in-memory commit cannot fail");
        commit += t.elapsed();
        done += steps;
    }
    let per = |d: Duration| d.as_secs_f64() * 1e3 / blocks as f64;
    log::info!(
        "{blocks} blocks, chunk {chunk}: per block init {:.2} ms, timestamp {:.2} ms, finalize {:.2} ms, commit {:.2} ms; slowest block #{} {:.0} ms",
        per(init), per(apply), per(fin), per(commit), slowest.1, slowest.0.as_secs_f64() * 1e3
    );
}
