//! Per-subnet measurements taken with the runtime's own storage and pallet code.
//!
//! Everything here runs inside `TestExternalities::execute_with`: values are read through
//! the runtime's typed storage items, prices come from the swap pallet, and "what if
//! everybody sold" questions are answered by executing the swap in a storage transaction
//! that is rolled back afterwards. No AMM math is re-implemented here.

use std::collections::BTreeMap;

use frame_support::storage::{TransactionOutcome, with_transaction};
use node_subtensor_runtime::{Runtime, SubtensorModule};
use pallet_subtensor as st;
use sp_runtime::DispatchError;
use subtensor_runtime_common::{AlphaBalance, NetUid, TaoBalance};
use subtensor_swap_interface::SwapHandler;

type Swap = pallet_subtensor_swap::Pallet<Runtime>;
type GetTaoForAlpha = pallet_subtensor::GetTaoForAlpha<Runtime>;

/// One TAO / alpha in rao.
pub const UNIT: f64 = 1e9;
/// Emission weight vector slots are fractions of this.
const WEIGHT_ONE: f64 = u64::MAX as f64;

/// Chain values for one subnet at one block (TAO / alpha units, not rao).
#[derive(Clone, Debug, Default)]
pub struct Subnet {
    pub netuid: u16,
    pub registered_at: u64,
    /// `price` of the original site: TAO in / alpha in.
    pub price: f64,
    /// Spot price of the balancer pool, what a swap starts at.
    pub spot: f64,
    pub moving_price: f64,
    pub tao_in: f64,
    pub alpha_in: f64,
    pub alpha_out: f64,
    /// Alpha staked at hotkeys (`TotalAlphaStaked`).
    pub alpha_staked: f64,
    /// Alpha owned by the protocol (bought with excess TAO).
    pub alpha_protocol: f64,
    /// Alpha emitted but not yet credited: pending epoch emissions, queued basket
    /// deposits and unconverted gamma.
    pub alpha_pending: f64,
    /// TAO left in the pool and spot price after every holder sold (no fees).
    pub tao_locked: f64,
    pub low_price: f64,
    /// Dissolution: the pool's TAO is paid pro rata over this alpha.
    pub dereg_base: f64,
    /// Subnets registered after `TaoInRefundDeploymentBlock` also count alpha in.
    pub dereg_unfavorable: bool,
    pub tao_dereg_excess: f64,
    pub root_prop: f64,
    /// `[burn, recycle, owner, validator, miner]` fractions of the alpha emission.
    pub split: [f64; 5],
    pub miner_burned: f64,
    pub emitting: bool,
}

impl Subnet {
    pub fn alpha_held(&self) -> f64 {
        self.alpha_staked + self.alpha_protocol + self.alpha_pending
    }
    /// Share of the alpha emission that never reaches a holder.
    pub fn burn_fraction(&self) -> f64 {
        let [burn, recycle, _, _, miner] = self.split;
        burn + recycle + miner * self.miner_burned
    }
}

/// All subnets at one block.
#[derive(Clone, Debug, Default)]
pub struct Snapshot {
    pub block: u64,
    /// Unix time of the block, seconds.
    pub time: f64,
    pub subnets: Vec<Subnet>,
}

fn tao(v: TaoBalance) -> f64 {
    u64::from(v) as f64 / UNIT
}
fn alpha(v: AlphaBalance) -> f64 {
    u64::from(v) as f64 / UNIT
}

/// Alpha that left the pool but sits in queues: basket deposits and gamma conversions.
fn queued_alpha() -> BTreeMap<NetUid, u64> {
    let mut sums: BTreeMap<NetUid, u64> = BTreeMap::new();
    for (_hotkey, netuid, a) in st::PendingBasketDeposits::<Runtime>::iter() {
        *sums.entry(netuid).or_default() += u64::from(a);
    }
    for (netuid, _target, a) in st::UnconvertedGammaEmission::<Runtime>::iter() {
        *sums.entry(netuid).or_default() += u64::from(a);
    }
    sums
}

/// Run `f` against the state and throw its writes away.
fn dry_run<R>(f: impl FnOnce() -> R) -> R {
    let mut out = None;
    let _ = with_transaction(|| -> TransactionOutcome<Result<(), DispatchError>> {
        out = Some(f());
        TransactionOutcome::Rollback(Ok(()))
    });
    out.expect("closure ran")
}

/// Sell `amount` alpha into the pool through the chain's own swap path, in chunks the
/// swap engine accepts. Fees are dropped: this measures the pool, not a trader.
fn sell_alpha(netuid: NetUid, mut amount: u64) {
    let min_price = <Swap as SwapHandler>::min_price::<TaoBalance>();
    while amount > 0 {
        let cap = u64::from(<Swap as SwapHandler>::max_swap_input::<GetTaoForAlpha>(netuid));
        let chunk = amount.min(cap.max(1));
        if SubtensorModule::swap_alpha_for_tao(netuid, chunk.into(), min_price, true).is_err() {
            break;
        }
        amount -= chunk;
    }
}

fn buy_alpha(netuid: NetUid, tao_amount: u64) -> u64 {
    let max_price = <Swap as SwapHandler>::max_price::<TaoBalance>();
    SubtensorModule::swap_tao_for_alpha(netuid, tao_amount.into(), max_price, true)
        .map(|r| u64::from(r.amount_paid_out))
        .unwrap_or_default()
}

fn spot(netuid: NetUid) -> f64 {
    Swap::current_price(netuid).to_num::<f64>()
}

/// Profit of buying alpha until the spot price meets the liquidation price and then
/// having the subnet dissolved. Found by bisection over real (rolled back) swaps.
fn dereg_excess(netuid: NetUid, dereg_base: u64) -> f64 {
    let tao_in = u64::from(st::SubnetTAO::<Runtime>::get(netuid));
    let gap = |spend: u64| {
        dry_run(|| {
            let bought = buy_alpha(netuid, spend);
            let tao_after = u64::from(st::SubnetTAO::<Runtime>::get(netuid));
            let liq = tao_after as f64 / (dereg_base + bought) as f64;
            let gain = bought as f64 * liq - spend as f64;
            (spot(netuid) - liq, gain)
        })
    };
    if gap(0).0 >= 0.0 {
        return 0.0; // already trades at or above the liquidation price
    }
    let (mut lo, mut hi) = (0u64, tao_in.max(1));
    while gap(hi).0 < 0.0 && hi < u64::MAX / 4 {
        hi *= 2;
    }
    for _ in 0..64 {
        if hi - lo <= 1 {
            break;
        }
        let mid = lo + (hi - lo) / 2;
        if gap(mid).0 < 0.0 { lo = mid } else { hi = mid }
    }
    (gap(lo).1 / UNIT).max(0.0)
}

fn subnet(netuid: NetUid, queued: u64, refund_block: u64) -> Subnet {
    let get_tao = |v| tao(v);
    let tao_in = get_tao(st::SubnetTAO::<Runtime>::get(netuid));
    let alpha_in = alpha(st::SubnetAlphaIn::<Runtime>::get(netuid));
    let staked = st::TotalAlphaStaked::<Runtime>::get(netuid);
    let protocol = st::SubnetProtocolAlpha::<Runtime>::get(netuid);
    let pending = u64::from(st::PendingServerEmission::<Runtime>::get(netuid))
        + u64::from(st::PendingValidatorEmission::<Runtime>::get(netuid))
        + u64::from(st::PendingRootAlphaDivs::<Runtime>::get(netuid))
        + u64::from(st::PendingOwnerCut::<Runtime>::get(netuid))
        + u64::from(st::PendingGammaEmission::<Runtime>::get(netuid))
        + queued;
    let held = u64::from(staked) + u64::from(protocol) + pending;

    let (tao_locked, low_price) = dry_run(|| {
        sell_alpha(netuid, held);
        (tao(st::SubnetTAO::<Runtime>::get(netuid)), spot(netuid))
    });

    let registered_at = st::NetworkRegisteredAt::<Runtime>::get(netuid);
    let unfavorable = registered_at > refund_block;
    let dereg_base = u64::from(staked)
        + u64::from(protocol)
        + if unfavorable { u64::from(st::SubnetAlphaIn::<Runtime>::get(netuid)) } else { 0 };

    let mut split = [0.0; 5];
    for (s, w) in split.iter_mut().zip(SubtensorModule::get_subnet_emission_weights(netuid)) {
        *s = w as f64 / WEIGHT_ONE;
    }
    let stored_root_prop = st::RootProp::<Runtime>::get(netuid);
    let root_prop = if stored_root_prop > 0 {
        stored_root_prop
    } else {
        SubtensorModule::root_proportion(netuid)
    };

    Subnet {
        netuid: u16::from(netuid),
        registered_at,
        price: if alpha_in > 0.0 { tao_in / alpha_in } else { 0.0 },
        spot: spot(netuid),
        moving_price: st::SubnetMovingPrice::<Runtime>::get(netuid).to_num::<f64>(),
        tao_in,
        alpha_in,
        alpha_out: alpha(st::SubnetAlphaOut::<Runtime>::get(netuid)),
        alpha_staked: alpha(staked),
        alpha_protocol: alpha(protocol),
        alpha_pending: pending as f64 / UNIT,
        tao_locked,
        low_price,
        dereg_base: dereg_base as f64 / UNIT,
        dereg_unfavorable: unfavorable,
        tao_dereg_excess: if unfavorable { 0.0 } else { dereg_excess(netuid, dereg_base) },
        root_prop: root_prop.to_num::<f64>(),
        split,
        miner_burned: st::MinerBurned::<Runtime>::get(netuid).to_num::<f64>().min(1.0),
        emitting: false,
    }
}

/// Measure every started subnet at the current block.
pub fn collect() -> Snapshot {
    let queued = queued_alpha();
    let refund_block = st::TaoInRefundDeploymentBlock::<Runtime>::get();
    let all = SubtensorModule::get_all_subnet_netuids();
    let emitting = SubtensorModule::get_subnets_to_emit_to(&all);
    let subnets = all
        .into_iter()
        .filter(|n| !n.is_root() && st::FirstEmissionBlockNumber::<Runtime>::get(n).is_some())
        .map(|n| Subnet {
            emitting: emitting.contains(&n),
            ..subnet(n, queued.get(&n).copied().unwrap_or_default(), refund_block)
        })
        .collect();
    Snapshot {
        block: SubtensorModule::get_current_block_as_u64(),
        time: pallet_timestamp::Now::<Runtime>::get() as f64 / 1000.0,
        subnets,
    }
}
