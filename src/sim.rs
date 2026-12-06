//! Runs the subtensor runtime's own block step natively on a snapshot.
//!
//! Every block calls `pallet_subtensor::Pallet::block_step()` - the code the
//! chain runs in `on_initialize` - so emission shares, the emission gate,
//! injection, chain buys, epochs, gamma conversions and moving prices follow
//! the runtime exactly. In the projections, root dividends are claimed and
//! sold every block through the runtime's own swap, and `MinersSell` also
//! sells the miners' liquid incentive; `Chain` (the next-block report and
//! `--verify`) adds nothing.

use std::collections::BTreeMap;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::time::Instant;

use frame_support::storage::{StoragePrefixedMap, TransactionOutcome, with_transaction};
use node_subtensor_runtime::Runtime;
use pallet_subtensor::{
    AlphaDividendsPerSubnet, AlphaV2, EmissionGateBar, EmissionIndex, LastEpochBlock, LastUpdate, MaxEpochsPerBlock,
    MinerBurned, PendingBasketDeposits, PendingGammaEmission, PendingOwnerCut, PendingRootAlphaDivs,
    PendingServerEmission, PendingValidatorEmission, SubnetAlphaInEmission, SubnetAlphaOut, SubnetAlphaOutEmission,
    SubnetExcessTao, SubnetMovingPrice, SubnetProtocolAlpha, SubnetTAO, SubnetTaoInEmission, TaoUsdPrice,
    TaoUsdPriceOracle, UnconvertedGammaEmission,
};
use sp_runtime::{AccountId32, DispatchError};
use subtensor_runtime_common::{AlphaBalance, MechId, NetUid, NetUidStorageIndex, TaoBalance, Token};
use subtensor_swap_interface::SwapHandler;

use crate::ext::{Gaps, MemExt, SkippedWalk, Source, Unpublished};
use crate::state::Snapshot;

type Subtensor = pallet_subtensor::Pallet<Runtime>;
type System = frame_system::Pallet<Runtime>;
type Swap = <Runtime as pallet_subtensor::Config>::SwapInterface;

const RAO: f64 = 1e9;
pub const BLOCKS_PER_DAY: u64 = 7200;

/// Map walks in `block_step` that maintain indexes for extrinsics and touch
/// nothing reported here. They are answered as empty instead of loading the
/// maps:
/// - `AlphaV2` (~350k entries): `populate_root_coldkey_staking_maps_v2`
///   pages through it every block to keep the root claimant index.
fn skipped_walks() -> Vec<SkippedWalk> {
    let zero = AccountId32::new([0; 32]);
    let full_key = AlphaV2::<Runtime>::hashed_key_for((&zero, &zero, NetUid::ROOT));
    vec![SkippedWalk { prefix: AlphaV2::<Runtime>::final_prefix().to_vec(), full_key_len: full_key.len() }]
}

/// For the next block's report only: the walk of the root-dividend basket
/// queue, which the flush does once per block after coinbase (one queued
/// hotkey's basket each time, a different one every block).
fn basket_queue_walk() -> SkippedWalk {
    let zero = AccountId32::new([0; 32]);
    let full_key = PendingBasketDeposits::<Runtime>::hashed_key_for(&zero, NetUid::ROOT);
    SkippedWalk { prefix: PendingBasketDeposits::<Runtime>::final_prefix().to_vec(), full_key_len: full_key.len() }
}

/// What a next-block run leaves out: the epochs (the runtime's own per-block
/// epoch cap, set to 0) and the basket flush. Both run after coinbase in
/// `block_step`, so the reported emissions and chain buys do not depend on
/// them, while their state (every UID of every subnet, a different basket
/// every block) would multiply the per-block load. `--verify` and the
/// projections run them.
fn next_block_only(ext: &mut MemExt) {
    ext.execute_with(|| MaxEpochsPerBlock::<Runtime>::put(0));
    ext.skip_walk(basket_queue_walk());
}

/// Externalities over a snapshot, as every runtime call here uses them.
/// Drand pulses newer than the snapshot do not exist yet: commits waiting
/// for them stay unrevealed, as other pallets' hooks do not run here.
pub fn externalities(snap: &Snapshot) -> MemExt {
    let mut ext = MemExt::new(&snap.state, &snap.coverage).skipping(skipped_walks());
    let last = ext.execute_with(pallet_drand::LastStoredRound::<Runtime>::get);
    let prefix = pallet_drand::Pulses::<Runtime>::final_prefix().to_vec();
    ext.set_unpublished(vec![Unpublished { prefix, last }]);
    ext
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Scenario {
    /// The chain as it is: nothing is sold (next-block report, `--verify`).
    Chain,
    /// No user trades; root dividends are claimed and sold as they accrue
    /// (`root_sell_share` of them) and miners keep their incentive.
    MinersHold { root_sell_share: f64 },
    /// As `MinersHold`, and miners sell their liquid incentive.
    MinersSell { root_sell_share: f64 },
}

impl Scenario {
    pub fn name(&self) -> &'static str {
        match self {
            Self::Chain => "chain",
            Self::MinersHold { .. } => "miners_hold",
            Self::MinersSell { .. } => "miners_sell",
        }
    }

    /// What is sold each block: (miners sell, share of root dividends sold).
    pub fn sales(&self) -> Option<(bool, f64)> {
        match *self {
            Self::Chain => None,
            Self::MinersHold { root_sell_share } => Some((false, root_sell_share)),
            Self::MinersSell { root_sell_share } => Some((true, root_sell_share)),
        }
    }
}

/// One subnet at one sample point.
#[derive(Clone, Debug, Default)]
pub struct SubnetSample {
    /// Pool price in τ per α.
    pub price: f64,
    /// Σ ln(1 + nominator dividends / nominator stake) over the epochs so far.
    pub staker_growth: f64,
}

const PROGRESS_EVERY: u64 = BLOCKS_PER_DAY;

/// Where `block_step` time goes, between progress lines.
#[derive(Default)]
struct StepCost {
    epoch_blocks: u64,
    epochs: u64,
    epoch_seconds: f64,
    other_blocks: u64,
    other_seconds: f64,
}

impl StepCost {
    fn add(&mut self, seconds: f64, epochs: u64) {
        if epochs > 0 {
            self.epoch_blocks += 1;
            self.epochs += epochs;
            self.epoch_seconds += seconds;
        } else {
            self.other_blocks += 1;
            self.other_seconds += seconds;
        }
    }

    /// Summary since the last call.
    fn take(&mut self) -> String {
        let c = std::mem::take(self);
        let ms = |s: f64, n: u64| if n == 0 { 0.0 } else { s * 1000.0 / n as f64 };
        format!(
            "{} epochs: {:.1} ms per epoch, {:.0} s; other blocks {:.2} ms each, {:.0} s",
            c.epochs,
            ms(c.epoch_seconds, c.epochs),
            c.epoch_seconds,
            ms(c.other_seconds, c.other_blocks),
            c.other_seconds
        )
    }
}

/// What the runtime recorded for the first simulated block: the next block's
/// emissions (reported, and compared by `verify`).
#[derive(Clone, Debug, Default)]
pub struct FirstBlock {
    pub tao_in_emission: BTreeMap<u16, u64>,
    pub alpha_in_emission: BTreeMap<u16, u64>,
    pub alpha_out_emission: BTreeMap<u16, u64>,
    pub excess_tao: BTreeMap<u16, u64>,
    pub moving_price_bits: BTreeMap<u16, i128>,
    pub gate_bar_bits: u128,
}

pub fn netuids() -> Vec<NetUid> {
    Subtensor::get_all_subnet_netuids().into_iter().filter(|n| !n.is_root()).collect()
}

fn sample(growth: &BTreeMap<u16, f64>) -> BTreeMap<u16, SubnetSample> {
    netuids()
        .into_iter()
        .map(|n| {
            let id = u16::from(n);
            let s = SubnetSample {
                price: Swap::current_alpha_price(n).to_num::<f64>(),
                staker_growth: growth.get(&id).copied().unwrap_or(0.0),
            };
            (id, s)
        })
        .collect()
}

/// α inside α out that nobody holds yet: epoch pots and the gamma backlog.
pub fn pending_alpha(netuid: NetUid) -> u64 {
    PendingServerEmission::<Runtime>::get(netuid).to_u64()
        + PendingValidatorEmission::<Runtime>::get(netuid).to_u64()
        + PendingRootAlphaDivs::<Runtime>::get(netuid).to_u64()
        + PendingOwnerCut::<Runtime>::get(netuid).to_u64()
        + PendingGammaEmission::<Runtime>::get(netuid).to_u64()
        + UnconvertedGammaEmission::<Runtime>::iter_prefix_values(netuid).map(|a| a.to_u64()).sum::<u64>()
}

/// α held by someone: α out minus burned α and what is still pending.
pub fn held_alpha(netuid: NetUid) -> u64 {
    SubnetAlphaOut::<Runtime>::get(netuid)
        .to_u64()
        .saturating_sub(pallet_alpha_assets::AlphaBurned::<Runtime>::get(netuid).to_u64())
        .saturating_sub(pending_alpha(netuid))
}

/// Growth of one staked α in the epoch that just ran on `netuid`: the alpha
/// dividends it paid (before validator take) shared over all held α except
/// the protocol's - the definition the Python backend and the old site use.
/// The runtime records each validator's dividends after its take
/// (`AlphaDividendsPerSubnet` holds the nominators' part), so the take, read
/// as the epoch used it, is added back.
fn epoch_growth(netuid: NetUid) -> f64 {
    let dividends: f64 = AlphaDividendsPerSubnet::<Runtime>::iter_prefix(netuid)
        .map(|(hotkey, nominators)| {
            let take = Subtensor::get_hotkey_take_float(&hotkey).to_num::<f64>();
            let nominators = nominators.to_u64() as f64;
            if take < 1.0 { nominators / (1.0 - take) } else { nominators }
        })
        .sum();
    let staked = held_alpha(netuid).saturating_sub(SubnetProtocolAlpha::<Runtime>::get(netuid).to_u64());
    if staked == 0 { 0.0 } else { (dividends / staked as f64).ln_1p() }
}

/// Root stakers sell this block's root dividends (if root is paid), and with
/// `miners_sell` miners sell their incentive (the part the owner does not
/// withhold); claimed TAO is restaked on root.
fn apply_sales(nets: &[NetUid], miners_sell: bool, root_sell_share: f64) {
    let root_paid = Subtensor::get_network_root_sell_flag(nets);
    for &n in nets {
        let alpha_out = SubnetAlphaOutEmission::<Runtime>::get(n).to_u64() as f64;
        if alpha_out <= 0.0 {
            continue;
        }
        let w = Subtensor::get_subnet_emission_weights(n);
        let miner_share = Subtensor::emission_weight_to_fixed(w[EmissionIndex::Miner.position()]).to_num::<f64>();
        let withheld = MinerBurned::<Runtime>::get(n).to_num::<f64>().min(1.0);
        let miners = if miners_sell { alpha_out * miner_share * (1.0 - withheld) } else { 0.0 };
        let root = if root_paid {
            alpha_out * Subtensor::get_root_emission_share(n).to_num::<f64>() * root_sell_share
        } else {
            0.0
        };
        let alpha = (miners + root) as u64;
        if alpha == 0 {
            continue;
        }
        if let Ok(result) = Subtensor::swap_alpha_for_tao(n, AlphaBalance::from(alpha), TaoBalance::ZERO, true) {
            let tao_root = result.amount_paid_out.to_u64() as f64 * root / (miners + root);
            SubnetTAO::<Runtime>::mutate(NetUid::ROOT, |v| *v = v.saturating_add(TaoBalance::from(tao_root as u64)));
        }
    }
}

fn record_first(first: &mut FirstBlock) {
    for n in netuids() {
        let id = u16::from(n);
        first.tao_in_emission.insert(id, SubnetTaoInEmission::<Runtime>::get(n).to_u64());
        first.alpha_in_emission.insert(id, SubnetAlphaInEmission::<Runtime>::get(n).to_u64());
        first.alpha_out_emission.insert(id, SubnetAlphaOutEmission::<Runtime>::get(n).to_u64());
        first.excess_tao.insert(id, SubnetExcessTao::<Runtime>::get(n).to_u64());
        first.moving_price_bits.insert(id, SubnetMovingPrice::<Runtime>::get(n).to_bits());
    }
    first.gate_bar_bits = EmissionGateBar::<Runtime>::get().to_bits();
}

/// Blocks between the simulated oracle's feeds (a gamma mint needs a feed at
/// most `TAO_USD_PRICE_MAX_AGE` = 300 blocks old).
const ORACLE_FEED_EVERY: u64 = 100;

/// What the chain's actors keep doing in a projection although nobody
/// trades (the chain must not run "in a void"):
///
/// - the TAO/USD oracle keeps feeding its last price through the runtime's
///   own `do_feed_tao_usd_price`, so gamma conversions go on (without feeds
///   they stop after 300 blocks). Trade-off: TAO/USD is held constant;
/// - neurons that were active at the snapshot keep setting the same weights
///   at their usual cadence: before each epoch of their subnet their
///   `LastUpdate` moves on by the blocks elapsed. Without this, validators
///   pass the activity cutoff within about a day and epochs pay out
///   differently - including the owner's `MinerBurned`, which scales the
///   emission shares. Trade-off: weights are held constant (no new
///   commit-reveal reveals), which is what "nobody changes anything" means.
struct Actors {
    oracle: Option<AccountId32>,
    last_feed: u64,
    /// Per subnet, per mechanism: the snapshot's `LastUpdate` and the neurons
    /// within the activity cutoff then.
    neurons: BTreeMap<NetUid, Vec<(NetUidStorageIndex, Vec<u64>, Vec<usize>)>>,
}

impl Actors {
    /// Inside the externalities, at the snapshot.
    fn read(block0: u64, nets: &[NetUid]) -> Self {
        let mut neurons = BTreeMap::new();
        for &net in nets {
            let cutoff = Subtensor::get_activity_cutoff_blocks(net);
            let mechanisms = u8::from(Subtensor::get_current_mechanism_count(net)).max(1);
            let per_mechanism = (0..mechanisms)
                .map(|m| {
                    let index = Subtensor::get_mechanism_storage_index(net, MechId::from(m));
                    let last = LastUpdate::<Runtime>::get(index);
                    let active = last
                        .iter()
                        .enumerate()
                        .filter(|(_, b)| **b > 0 && **b + cutoff >= block0)
                        .map(|(u, _)| u)
                        .collect();
                    (index, last, active)
                })
                .collect();
            neurons.insert(net, per_mechanism);
        }
        Self {
            oracle: TaoUsdPriceOracle::<Runtime>::get(),
            last_feed: TaoUsdPrice::<Runtime>::get().map_or(0, |state| state.fed_at),
            neurons,
        }
    }

    /// Before block `n`'s `block_step`.
    fn act(&mut self, block0: u64, n: u64) {
        if let Some(oracle) = &self.oracle {
            if n >= self.last_feed + ORACLE_FEED_EVERY {
                if let Some(state) = TaoUsdPrice::<Runtime>::get() {
                    let origin = node_subtensor_runtime::RuntimeOrigin::signed(oracle.clone());
                    if Subtensor::do_feed_tao_usd_price(origin, state.feed).is_ok() {
                        self.last_feed = n;
                    }
                }
            }
        }
        for (&net, mechanisms) in &self.neurons {
            if !Subtensor::should_run_epoch(net, n) {
                continue;
            }
            for (index, at_snapshot, active) in mechanisms {
                let mut last = LastUpdate::<Runtime>::get(*index);
                for &uid in active {
                    if let (Some(slot), Some(then)) = (last.get_mut(uid), at_snapshot.get(uid)) {
                        *slot = then + (n - block0);
                    }
                }
                LastUpdate::<Runtime>::insert(*index, last);
            }
        }
    }
}

/// One scenario in progress: the runtime state `offset` blocks after the
/// snapshot. `advance_to` runs `block_step` block by block.
pub struct Run {
    ext: MemExt,
    progress: Progress,
    start: BTreeMap<u16, SubnetSample>,
}

/// Where a run is, apart from the chain state.
struct Progress {
    scenario: Scenario,
    block0: u64,
    offset: u64,
    nets: Vec<NetUid>,
    /// Per subnet: Σ ln(1 + epoch nominator yield) so far.
    growth: BTreeMap<u16, f64>,
    first: FirstBlock,
    cost: StepCost,
    started: Instant,
    actors: Option<Actors>,
}

impl Run {
    pub fn new(snap: &Snapshot, scenario: Scenario) -> Self {
        let mut ext = externalities(snap);
        let (nets, start) = ext.execute_with(|| (netuids(), sample(&BTreeMap::new())));
        let progress = Progress {
            scenario,
            block0: snap.block,
            offset: 0,
            nets,
            growth: BTreeMap::new(),
            first: FirstBlock::default(),
            cost: StepCost::default(),
            started: Instant::now(),
            actors: None,
        };
        Self { ext, progress, start }
    }

    /// Keep the oracle and the active neurons going (see `Actors`); for
    /// projections, not for checking a real block.
    pub fn keep_actors_alive(&mut self) {
        let Self { ext, progress, .. } = self;
        progress.actors = Some(ext.execute_with(|| Actors::read(progress.block0, &progress.nets)));
    }

    /// Leave out what the next block's report does not depend on (see
    /// `next_block_only`).
    pub fn next_block_only(&mut self) {
        next_block_only(&mut self.ext);
    }

    /// Read what the loaded state lacks from `source` from now on.
    pub fn fetch_from(&mut self, source: Box<dyn Source>) {
        self.ext.set_source(source);
    }

    /// Subnets at the snapshot.
    pub fn start(&self) -> &BTreeMap<u16, SubnetSample> {
        &self.start
    }

    /// What the runtime recorded in the first simulated block.
    pub fn first(&self) -> &FirstBlock {
        &self.progress.first
    }

    /// Reads the loaded state lacked so far (filled in from the source if
    /// one is attached; for the plan either way).
    pub fn gaps(&self) -> &Gaps {
        &self.ext.gaps
    }

    pub fn take_gaps(&mut self) -> Gaps {
        std::mem::take(&mut self.ext.gaps)
    }

    /// Node calls made while running.
    pub fn fetches(&self) -> u64 {
        self.ext.fetches
    }

    /// Reads the node could not answer (it no longer has the snapshot's block).
    pub fn fetch_failures(&self) -> u64 {
        self.ext.fetch_failures
    }

    pub fn seconds(&self) -> f64 {
        self.progress.started.elapsed().as_secs_f64()
    }

    /// Run blocks until `target` blocks after the snapshot; the subnets there.
    /// If the runtime panics (on state that should have been loaded), the
    /// run cannot go on; its gaps stay readable.
    pub fn advance_to(&mut self, target: u64) -> Result<BTreeMap<u16, SubnetSample>, String> {
        let Self { ext, progress, .. } = self;
        ext.execute_with(|| catch_unwind(AssertUnwindSafe(|| progress.run_to(target)))).map_err(panic_message)
    }
}

impl Progress {
    /// Inside the externalities: `block_step` for every block up to `target`.
    fn run_to(&mut self, target: u64) -> BTreeMap<u16, SubnetSample> {
        while self.offset < target {
            self.offset += 1;
            let n = self.block0 + self.offset;
            System::set_block_number(n as u32);
            System::reset_events();
            if let Some(actors) = self.actors.as_mut() {
                actors.act(self.block0, n);
            }
            let step = Instant::now();
            if let Err(e) = Subtensor::block_step() {
                log::warn!("block_step at {n}: {e}");
            }
            let step = step.elapsed().as_secs_f64();
            if let Some((miners_sell, root_sell_share)) = self.scenario.sales() {
                apply_sales(&self.nets, miners_sell, root_sell_share);
            }
            let mut epochs = 0;
            for &net in &self.nets {
                if LastEpochBlock::<Runtime>::get(net) == n {
                    epochs += 1;
                    *self.growth.entry(u16::from(net)).or_default() += epoch_growth(net);
                }
            }
            self.cost.add(step, epochs);
            if self.offset == 1 {
                record_first(&mut self.first);
            }
            if self.offset % PROGRESS_EVERY == 0 {
                log::debug!(
                    "{}: day {} after {:.0} s; {}",
                    self.scenario.name(),
                    self.offset / BLOCKS_PER_DAY,
                    self.started.elapsed().as_secs_f64(),
                    self.cost.take()
                );
            }
        }
        sample(&self.growth)
    }
}

fn panic_message(payload: Box<dyn std::any::Any + Send>) -> String {
    payload
        .downcast_ref::<&str>()
        .map(|s| s.to_string())
        .or_else(|| payload.downcast_ref::<String>().cloned())
        .unwrap_or_else(|| "panic".into())
}

/// Run probe code: a panic (runtime code on state not loaded yet, such as a
/// division by an unloaded count) only ends the probe early; what it
/// recorded until then is what matters.
fn probe_with(ext: &mut MemExt, f: impl FnOnce()) -> Gaps {
    if let Err(e) = ext.execute_with(|| catch_unwind(AssertUnwindSafe(f))) {
        log::debug!("probe stopped early: {}", panic_message(e));
    }
    std::mem::take(&mut ext.gaps)
}

/// For discovery of the per-block state: the next block, a block that
/// updates the emission gate, the scenarios' swaps and the sampling reads.
/// Its results are discarded. Unless `whole_block`, epochs and the basket
/// flush are left out (see `next_block_only`); what they need is learned
/// for projections (`horizon_probe`) and for `--verify`.
pub fn probe(snap: &Snapshot, whole_block: bool) -> Gaps {
    let mut ext = externalities(snap);
    if !whole_block {
        next_block_only(&mut ext);
    }
    let gate_block = (snap.block / 360 + 1) * 360;
    probe_with(&mut ext, || {
        let nets = netuids();
        let growth = BTreeMap::new();
        let _ = sample(&growth);
        for n in [snap.block + 1, gate_block] {
            System::set_block_number(n as u32);
            System::reset_events();
            let _ = Subtensor::block_step();
            let _ = with_transaction(|| -> TransactionOutcome<Result<(), DispatchError>> {
                apply_sales(&nets, true, 1.0);
                TransactionOutcome::Rollback(Ok(()))
            });
            for &net in &nets {
                let _ = epoch_growth(net);
            }
            let _ = sample(&growth);
        }
    })
}

/// Discovery for long runs, on a throwaway copy: what blocks spread over a
/// day touch, all at once. Every subnet's epoch and emission distribution
/// (normally one tempo apart, and at most one Null epoch per block), then the
/// root-dividend basket flush for every queued hotkey (one per block
/// normally).
pub fn horizon_probe(snap: &Snapshot) -> Gaps {
    let mut ext = externalities(snap);
    probe_with(&mut ext, || {
        System::set_block_number((snap.block + 1) as u32);
        let mut actors = Actors::read(snap.block, &netuids());
        actors.last_feed = 0;
        actors.act(snap.block, snap.block + 1);
        let pots: BTreeMap<NetUid, _> = netuids()
            .into_iter()
            .map(|n| {
                let pending = (
                    PendingServerEmission::<Runtime>::get(n),
                    PendingValidatorEmission::<Runtime>::get(n),
                    PendingRootAlphaDivs::<Runtime>::get(n),
                    PendingOwnerCut::<Runtime>::get(n),
                );
                (n, pending)
            })
            .collect();
        Subtensor::distribute_emissions_to_subnets(&pots);
        for &n in pots.keys() {
            let _ = epoch_growth(n);
        }
        let mut queued: Vec<AccountId32> = PendingBasketDeposits::<Runtime>::iter_keys().map(|(h, _)| h).collect();
        queued.dedup();
        for _ in 0..=queued.len() {
            Subtensor::flush_pending_basket_deposits_block();
        }
    })
}

/// Pool after selling `alpha` (whole α), through the runtime's swap, undone
/// afterwards: (TAO left in the pool, price after). Run inside `execute_with`.
pub fn pool_after_sale(netuid: NetUid, alpha: f64) -> (f64, f64) {
    let mut out = (SubnetTAO::<Runtime>::get(netuid).to_u64() as f64 / RAO, 0.0);
    let _ = with_transaction(|| -> TransactionOutcome<Result<(), DispatchError>> {
        if alpha >= 1e-9 {
            let _ =
                Subtensor::swap_alpha_for_tao(netuid, AlphaBalance::from((alpha * RAO) as u64), TaoBalance::ZERO, true);
        }
        out = (
            SubnetTAO::<Runtime>::get(netuid).to_u64() as f64 / RAO,
            Swap::current_alpha_price(netuid).to_num::<f64>(),
        );
        TransactionOutcome::Rollback(Ok(()))
    });
    out
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::ext::Coverage;

    #[test]
    fn a_panicking_probe_still_reports_what_it_read() {
        let mut ext = MemExt::new(&BTreeMap::new(), &Arc::new(Coverage::default()));
        let gaps = probe_with(&mut ext, || {
            let authorities = frame_support::storage::unhashed::get_raw(b"authorities");
            let count = authorities.map_or(0, |a| a.len());
            let _ = 7 % count; // what runtime code does with a count it could not read
        });
        assert!(gaps.missing.contains(b"authorities".as_slice()));
    }
}
