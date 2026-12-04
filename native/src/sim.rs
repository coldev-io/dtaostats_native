//! Run the subtensor runtime forward, natively, from a block's state.
//!
//! A simulated block goes through a real block's life cycle:
//! 1. `frame_system::initialize`, with an Aura slot digest;
//! 2. every pallet's `on_initialize` (subtensor's `block_step`: coinbase, chain buys,
//!    epochs, moving prices, ...);
//! 3. the timestamp inherent;
//! 4. the emulated actors' calls, if any, as transactions;
//! 5. every pallet's `on_finalize`.
//!
//! `on_idle` (leftover-weight housekeeping) is not run.
//!
//! No transactions are applied (no trading), except those of the actors the chain
//! relies on, which are emulated by dispatching their own calls with their own origins:
//! - the TAO/USD price oracle keeps feeding its last price, every 100 blocks (gamma
//!   needs a feed at most `TAO_USD_PRICE_MAX_AGE` blocks old);
//! - validators that were setting weights keep doing so: their `LastUpdate` follows
//!   every block with the same weights, so Yuma never drops them for inactivity.

use crate::remote::RemoteExt;
use codec::Encode;
use frame_support::traits::{OnFinalize, OnInitialize};
use frame_system::pallet_prelude::BlockNumberFor;
use node_subtensor_runtime::{AllPalletsWithSystem, Runtime, RuntimeOrigin};
use pallet_subtensor::{
    AlphaDividendsPerSubnet, LastEpochBlock, LastUpdate, NetworksAdded, TaoUsdPrice, TaoUsdPriceOracle,
    TotalAlphaStaked,
};
use sp_core::H256;
use sp_runtime::{Digest, DigestItem};
use std::collections::BTreeMap;
use std::time::Duration;
use subtensor_runtime_common::{NetUid, NetUidStorageIndex};

type Subtensor = pallet_subtensor::Pallet<Runtime>;
type AccountId = <Runtime as frame_system::Config>::AccountId;

/// How often (blocks) the oracle feeds.
pub const ORACLE_INTERVAL: u64 = 100;

pub struct Sim {
    pub ext: RemoteExt,
    pub block: u64,
    now_ms: u64,
    slot_ms: u64,
    /// Emulated actors (off for `verify`).
    oracle: Option<(AccountId, u64)>,
    /// netuid -> UIDs that were setting weights at the snapshot.
    active: BTreeMap<u16, Vec<usize>>,
    /// netuid -> growth of one alpha staked with an average validator: validator
    /// dividends over all alpha staked, compounded per epoch (as the Python backend).
    pub stake_growth: BTreeMap<u16, f64>,
    pub epochs: u64,
    /// Execution time of blocks without / with an epoch, and their counts.
    pub split: [(Duration, u64); 2],
}

fn number(n: u64) -> BlockNumberFor<Runtime> {
    (n as u32).into()
}

impl Sim {
    /// A simulation at `block`. With `actors`, the oracle and validators keep acting.
    pub fn new(mut ext: RemoteExt, block: u64, actors: bool) -> Result<Self, String> {
        let (now_ms, slot_ms, oracle, active, netuids) = ext.run(|| {
            let now_ms: u64 = pallet_timestamp::Now::<Runtime>::get();
            let slot_ms: u64 = pallet_aura::Pallet::<Runtime>::slot_duration();
            let oracle = TaoUsdPriceOracle::<Runtime>::get()
                .zip(TaoUsdPrice::<Runtime>::get())
                .map(|(who, state)| (who, state.feed));
            let mut active = BTreeMap::new();
            let mut netuids = vec![];
            for (netuid, added) in NetworksAdded::<Runtime>::iter() {
                if !added || netuid.is_root() {
                    continue;
                }
                netuids.push(u16::from(netuid));
                let cutoff = Subtensor::get_activity_cutoff_blocks(netuid);
                let uids: Vec<usize> = LastUpdate::<Runtime>::get(NetUidStorageIndex::from(netuid))
                    .iter()
                    .enumerate()
                    .filter(|(_, &last)| last > 0 && block.saturating_sub(last) <= cutoff)
                    .map(|(uid, _)| uid)
                    .collect();
                active.insert(u16::from(netuid), uids);
            }
            (now_ms, slot_ms, oracle, active, netuids)
        })?;
        Ok(Sim {
            ext,
            block,
            now_ms,
            slot_ms: slot_ms.max(1),
            oracle: if actors { oracle } else { None },
            active: if actors { active } else { BTreeMap::new() },
            stake_growth: netuids.into_iter().map(|n| (n, 1.0)).collect(),
            epochs: 0,
            split: Default::default(),
        })
    }

    /// Simulate the next block.
    pub fn step(&mut self) -> Result<(), String> {
        let n = self.block + 1;
        let now_ms = self.now_ms + self.slot_ms;
        let digest = Digest {
            logs: vec![DigestItem::PreRuntime(*b"aura", (now_ms / self.slot_ms).encode())],
        };
        let (oracle, active) = (&self.oracle, &self.active);
        let netuids: Vec<u16> = self.stake_growth.keys().copied().collect();
        let before = self.ext.compute;
        // (netuid, alpha dividends, alpha staked before) for every epoch that ran.
        let (epochs, timestamp): (Vec<(u16, u64, u64)>, _) = self.ext.run(|| {
            frame_system::Pallet::<Runtime>::reset_events();
            frame_system::Pallet::<Runtime>::initialize(&number(n), &H256::zero(), &digest);
            let staked_before: Vec<u64> =
                netuids.iter().map(|&k| u64::from(TotalAlphaStaked::<Runtime>::get(NetUid::from(k)))).collect();
            if profile() {
                profile_on_initialize(number(n));
            } else {
                <AllPalletsWithSystem as OnInitialize<BlockNumberFor<Runtime>>>::on_initialize(number(n));
            }
            let epochs = netuids
                .iter()
                .zip(staked_before)
                .filter(|(&k, _)| LastEpochBlock::<Runtime>::get(NetUid::from(k)) == n)
                .map(|(&k, staked)| {
                    let divs = AlphaDividendsPerSubnet::<Runtime>::iter_prefix(NetUid::from(k))
                        .map(|(_, a)| u64::from(a))
                        .sum();
                    (k, divs, staked)
                })
                .collect();

            // The timestamp inherent, then the actors' transactions.
            let timestamp = pallet_timestamp::Pallet::<Runtime>::set(RuntimeOrigin::none(), now_ms);
            if n % ORACLE_INTERVAL == 0 {
                if let Some((who, price)) = oracle {
                    let _ = Subtensor::feed_tao_usd_price(RuntimeOrigin::signed(who.clone()), *price);
                }
            }
            for (&netuid, uids) in active {
                LastUpdate::<Runtime>::mutate(NetUidStorageIndex::from(NetUid::from(netuid)), |last| {
                    for &uid in uids {
                        if let Some(l) = last.get_mut(uid) {
                            *l = n;
                        }
                    }
                });
            }
            <AllPalletsWithSystem as OnFinalize<BlockNumberFor<Runtime>>>::on_finalize(number(n));
            (epochs, timestamp)
        })?;
        timestamp.map_err(|e| format!("block {n}: timestamp inherent failed: {e:?}"))?;
        let slot = &mut self.split[usize::from(!epochs.is_empty())];
        slot.0 += self.ext.compute - before;
        slot.1 += 1;
        for (k, divs, staked) in epochs {
            self.epochs += 1;
            if staked > 0 {
                *self.stake_growth.get_mut(&k).expect("known subnet") *= 1.0 + divs as f64 / staked as f64;
            }
        }
        self.now_ms = now_ms;
        self.block = n;
        Ok(())
    }
}

/// DTAOSTATS_PROFILE=1: run the pallets' hooks one by one (in runtime order) and time them.
fn profile() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("DTAOSTATS_PROFILE").is_ok())
}

thread_local! {
    static HOOK_TIME: std::cell::RefCell<BTreeMap<&'static str, Duration>> = Default::default();
}

fn profile_on_initialize(n: BlockNumberFor<Runtime>) {
    use node_subtensor_runtime as rt;
    macro_rules! timed {
        ($($p:ident),*) => {$(
            let t = std::time::Instant::now();
            <rt::$p as OnInitialize<BlockNumberFor<Runtime>>>::on_initialize(n);
            let d = t.elapsed();
            HOOK_TIME.with(|h| *h.borrow_mut().entry(stringify!($p)).or_default() += d);
        )*};
    }
    timed!(System, RandomnessCollectiveFlip, Timestamp, Aura, Grandpa, Balances, TransactionPayment, SubtensorModule,
        Utility, Sudo, Multisig, Preimage, Scheduler, Proxy, Commitments, AdminUtils, SafeMode, Ethereum, EVM,
        EVMChainId, BaseFee, Drand, Crowdloan, Swap, Contracts, MevShield, AlphaAssets, LimitOrders, HashedAccounts);
}

/// Hook times so far, largest first (profile mode).
pub fn hook_times() -> Vec<(&'static str, f64)> {
    let mut v: Vec<_> = HOOK_TIME.with(|h| h.borrow().iter().map(|(k, d)| (*k, d.as_secs_f64())).collect());
    v.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));
    v
}
