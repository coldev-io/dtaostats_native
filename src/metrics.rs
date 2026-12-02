//! Per-subnet measurements taken with the runtime's own storage and pallet code.
//!
//! Everything here runs inside externalities (`execute_with`): values are read through
//! the runtime's typed storage items and getters, prices come from the swap pallet, and
//! "what if everybody sold / bought" questions are answered by executing the swap in a
//! storage transaction that is rolled back afterwards. No AMM math is re-implemented.
//! Metric definitions follow the Python backend (dtaostats_python, DESIGN.md "Metrics").

use std::collections::BTreeMap;

use frame_support::storage::{TransactionOutcome, with_transaction};
use node_subtensor_runtime::{Runtime, SubtensorModule};
use pallet_subtensor as st;
use sp_core::crypto::Ss58Codec;
use sp_runtime::DispatchError;
use subtensor_runtime_common::{AlphaBalance, NetUid, TaoBalance};
use subtensor_swap_interface::SwapHandler;

type Swap = pallet_subtensor_swap::Pallet<Runtime>;
type GetTaoForAlpha = pallet_subtensor::GetTaoForAlpha<Runtime>;

/// One TAO / alpha in rao.
pub const UNIT: f64 = 1e9;
pub const BLOCKS_PER_DAY: f64 = 7200.0;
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
    /// TAO weight of the balancer pool.
    pub weight_tao: f64,
    pub tao_in: f64,
    pub alpha_in: f64,
    pub alpha_out: f64,
    /// Alpha staked at hotkeys (`TotalAlphaStaked`).
    pub alpha_staked: f64,
    /// Alpha owned by the protocol (bought with excess TAO). Never sold.
    pub alpha_protocol: f64,
    /// Alpha emitted but not yet credited: pending epoch emissions, queued basket
    /// deposits and unconverted gamma.
    pub alpha_pending: f64,
    /// `AlphaAssets.AlphaBurned`.
    pub alpha_burned_counter: f64,
    /// TAO left in the pool and spot price after every holder sold (no fees).
    pub tao_locked: f64,
    pub low_price: f64,
    /// Dissolution: the pool's TAO is paid pro rata over this alpha.
    pub dereg_base: f64,
    /// Subnets registered after `TaoInRefundDeploymentBlock` also count alpha in.
    pub dereg_unfavorable: bool,
    pub tao_dereg_excess: f64,
    /// Spot price at which the pool trades at its liquidation price.
    pub eq_price: f64,
    pub root_prop: f64,
    /// `[burn, recycle, owner, validator, miner]` fractions of the alpha emission.
    pub split: [f64; 5],
    /// Gamma shares: (target netuid, fraction of the alpha emission).
    pub gamma: Vec<(u16, f64)>,
    /// Fraction of the alpha emission paid to root.
    pub root_share: f64,
    pub miner_burned: f64,
    pub emitting: bool,
    /// This block's emission (`SubnetTaoInEmission`, `SubnetExcessTao`, ...).
    pub tao_in_emission: f64,
    pub chain_buy_tao: f64,
    pub alpha_in_emission: f64,
    pub root_sell_tao: f64,
    /// Alpha emitted per block (0 when not emitting).
    pub alpha_emission: f64,
    /// Alpha staked on hotkeys that earned dividends at the last epoch, and their
    /// dividend-weighted take.
    pub dividend_stake: f64,
    pub validator_take: f64,
    /// Blocks until the deregistration immunity ends (<= 0: not immune).
    pub immunity_left: i64,
    /// Position in the chain's deregistration order (1 = next), `None` while immune.
    pub dereg_rank: Option<u32>,
    /// Registered before `NetworkRegistrationStartBlock`: the lock is refunded.
    pub owner_lock_refund: bool,
    pub takeover_alpha: f64,
    pub takeover_tao: f64,
    pub owner: String,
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
    /// Nominator alpha dividend per block, as a fraction of the dividend-earning stake.
    pub fn yield_per_block(&self) -> f64 {
        let validators = self.alpha_emission * (self.split[3] - self.root_share);
        if self.dividend_stake > 0.0 {
            validators * (1.0 - self.validator_take) / self.dividend_stake
        } else {
            f64::NAN
        }
    }
}

/// All started subnets at one block, plus the chain-wide numbers.
#[derive(Clone, Debug, Default)]
pub struct Snapshot {
    pub block: u64,
    /// Unix time of the block, seconds.
    pub time: f64,
    pub subnets: Vec<Subnet>,
    /// TAO emitted per block.
    pub emission: f64,
    pub tao_issuance: f64,
    pub root_tao: f64,
    pub tao_weight: f64,
    pub emission_gate_bar: f64,
    /// Netuid `get_network_to_prune` picks now (may be a subnet that has not started).
    pub dereg_next: Option<u16>,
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

/// Pending alpha of one subnet: the five `Pending*` items plus `queued`.
fn pending_alpha(netuid: NetUid, queued: u64) -> u64 {
    u64::from(st::PendingServerEmission::<Runtime>::get(netuid))
        + u64::from(st::PendingValidatorEmission::<Runtime>::get(netuid))
        + u64::from(st::PendingRootAlphaDivs::<Runtime>::get(netuid))
        + u64::from(st::PendingOwnerCut::<Runtime>::get(netuid))
        + u64::from(st::PendingGammaEmission::<Runtime>::get(netuid))
        + queued
}

/// Run `f` against the state and throw its writes away.
pub fn dry_run<R>(f: impl FnOnce() -> R) -> R {
    let mut out = None;
    let _ = with_transaction(|| -> TransactionOutcome<Result<(), DispatchError>> {
        out = Some(f());
        TransactionOutcome::Rollback(Ok(()))
    });
    out.expect("closure ran")
}

/// Sell `amount` alpha into the pool through the chain's own swap path, in chunks the
/// swap engine accepts. Returns the TAO received. Measurements drop the fees: they
/// measure the pool, not a trader.
pub fn sell_alpha(netuid: NetUid, mut amount: u64, drop_fees: bool) -> f64 {
    let min_price = <Swap as SwapHandler>::min_price::<TaoBalance>();
    let mut received = 0;
    while amount > 0 {
        let cap = u64::from(<Swap as SwapHandler>::max_swap_input::<GetTaoForAlpha>(netuid));
        let chunk = amount.min(cap.max(1));
        match SubtensorModule::swap_alpha_for_tao(netuid, chunk.into(), min_price, drop_fees) {
            Ok(r) => received += u64::from(r.amount_paid_out),
            Err(_) => break,
        }
        amount -= chunk;
    }
    received as f64 / UNIT
}

fn buy_alpha(netuid: NetUid, tao_amount: u64) -> u64 {
    let max_price = <Swap as SwapHandler>::max_price::<TaoBalance>();
    SubtensorModule::swap_tao_for_alpha(netuid, tao_amount.into(), max_price, true)
        .map(|r| u64::from(r.amount_paid_out))
        .unwrap_or_default()
}

pub fn spot(netuid: NetUid) -> f64 {
    Swap::current_price(netuid).to_num::<f64>()
}

/// TAO left in the pool, and the spot price, after all alpha but the protocol's was sold.
fn dump(netuid: NetUid, sellable: u64) -> (f64, f64) {
    dry_run(|| {
        sell_alpha(netuid, sellable, true);
        (tao(st::SubnetTAO::<Runtime>::get(netuid)), spot(netuid))
    })
}

/// Sum of `tao_locked` over all started subnets (used along the simulated trajectory).
pub fn total_tao_locked() -> f64 {
    let queued = queued_alpha();
    started_subnets()
        .into_iter()
        .map(|n| {
            let held = u64::from(st::TotalAlphaStaked::<Runtime>::get(n))
                + pending_alpha(n, queued.get(&n).copied().unwrap_or_default());
            dump(n, held).0
        })
        .sum()
}

/// Smallest `x` in `[lo, hi]` with `pred(x)` true, for a monotone `pred` (u64 bisection).
fn bisect(mut lo: u64, mut hi: u64, pred: impl Fn(u64) -> bool) -> u64 {
    while hi - lo > 1 && (hi - lo) as f64 > 1e-12 * hi as f64 {
        let mid = lo + (hi - lo) / 2;
        if pred(mid) { hi = mid } else { lo = mid }
    }
    hi
}

/// Equilibrium with the liquidation price: holders (`base` alpha) trade
/// with the pool until spot = pool TAO / alpha held. Buying when the pool trades below
/// it, selling when above. Returns (spot at the equilibrium, profit of buying up to it
/// and having the subnet dissolved). Found by bisection over real, rolled-back swaps.
fn equilibrium(netuid: NetUid, base: u64) -> (f64, f64) {
    let liq = |extra_held: i128| {
        let t = tao(st::SubnetTAO::<Runtime>::get(netuid));
        t / ((base as i128 + extra_held).max(1) as f64 / UNIT)
    };
    let gap_buy = |spend: u64| {
        dry_run(|| {
            let bought = buy_alpha(netuid, spend);
            let l = liq(bought as i128);
            (spot(netuid) - l, bought as f64 / UNIT * l - spend as f64 / UNIT, spot(netuid))
        })
    };
    let now = gap_buy(0);
    if now.0 < 0.0 {
        let tao_in = u64::from(st::SubnetTAO::<Runtime>::get(netuid)).max(1);
        let mut hi = tao_in;
        while gap_buy(hi).0 < 0.0 && hi < u64::MAX / 4 {
            hi *= 2;
        }
        let spend = bisect(0, hi, |s| gap_buy(s).0 >= 0.0);
        let (_, gain, eq) = gap_buy(spend);
        (eq, gain.max(0.0))
    } else {
        // Holders sell until the price falls to the (rising) liquidation price.
        let gap_sell = |amount: u64| {
            dry_run(|| {
                sell_alpha(netuid, amount, true);
                (spot(netuid) - liq(-(amount as i128)), spot(netuid))
            })
        };
        if base == 0 || gap_sell(base.saturating_sub(1)).0 > 0.0 {
            return (f64::NAN, 0.0);
        }
        let amount = bisect(0, base.saturating_sub(1), |a| gap_sell(a).0 <= 0.0);
        (gap_sell(amount).1, 0.0)
    }
}

/// TAO it takes to buy `amount` alpha out of the pool now (None if it holds less).
fn tao_to_buy(netuid: NetUid, amount: u64) -> Option<f64> {
    let alpha_in = u64::from(st::SubnetAlphaIn::<Runtime>::get(netuid));
    if amount >= alpha_in {
        return None;
    }
    let bought = |spend: u64| dry_run(|| buy_alpha(netuid, spend));
    let mut hi = u64::from(st::SubnetTAO::<Runtime>::get(netuid)).max(1);
    while bought(hi) < amount {
        if hi > u64::MAX / 4 {
            return None;
        }
        hi *= 2;
    }
    Some(bisect(0, hi, |s| bought(s) >= amount) as f64 / UNIT)
}

/// Dividend-earning stake and dividend-weighted take per subnet, from the last epoch's
/// `AlphaDividendsPerSubnet` (as `run_coinbase.rs::distribute_dividends_and_incentives`
/// paid them).
fn dividend_stakes() -> BTreeMap<NetUid, (f64, f64)> {
    let mut acc: BTreeMap<NetUid, (u64, f64, f64)> = BTreeMap::new();
    for (netuid, hotkey, divs) in st::AlphaDividendsPerSubnet::<Runtime>::iter() {
        let divs = u64::from(divs) as f64;
        if divs <= 0.0 {
            continue;
        }
        let take = SubtensorModule::get_hotkey_take(&hotkey) as f64 / u16::MAX as f64;
        let e = acc.entry(netuid).or_default();
        e.0 += u64::from(st::TotalHotkeyAlpha::<Runtime>::get(&hotkey, netuid));
        e.1 += divs;
        e.2 += divs / (1.0 - take).max(1e-9);
    }
    acc.into_iter()
        .map(|(n, (stake, net, gross))| (n, (stake as f64 / UNIT, 1.0 - net / gross)))
        .collect()
}

/// The chain's deregistration order (`coinbase/root.rs::get_network_to_prune`, extended
/// to a full ranking): added non-root subnets past their immunity at the next block,
/// lowest moving alpha price first, ties to the earliest registration.
fn dereg_order(block: u64) -> Vec<NetUid> {
    let period = SubtensorModule::get_network_immunity_period();
    let mut cands: Vec<_> = st::NetworksAdded::<Runtime>::iter()
        .filter(|(n, added)| *added && !n.is_root())
        .map(|(n, _)| (n, st::NetworkRegisteredAt::<Runtime>::get(n)))
        .filter(|(_, reg)| block + 1 >= reg.saturating_add(period))
        .map(|(n, reg)| (SubtensorModule::get_moving_alpha_price(n), reg, n))
        .collect();
    cands.sort_by(|a, b| a.0.cmp(&b.0).then(a.1.cmp(&b.1)));
    cands.into_iter().map(|(_, _, n)| n).collect()
}

fn started_subnets() -> Vec<NetUid> {
    SubtensorModule::get_all_subnet_netuids()
        .into_iter()
        .filter(|n| !n.is_root() && st::FirstEmissionBlockNumber::<Runtime>::get(n).is_some())
        .collect()
}

struct Context {
    block: u64,
    refund_block: u64,
    registration_start: u64,
    immunity: u64,
    queued: BTreeMap<NetUid, u64>,
    dividends: BTreeMap<NetUid, (f64, f64)>,
    rank: BTreeMap<NetUid, u32>,
    emitting: Vec<NetUid>,
}

fn subnet(netuid: NetUid, cx: &Context) -> Subnet {
    let tao_in = tao(st::SubnetTAO::<Runtime>::get(netuid));
    let alpha_in_rao = u64::from(st::SubnetAlphaIn::<Runtime>::get(netuid));
    let alpha_in = alpha_in_rao as f64 / UNIT;
    let staked = u64::from(st::TotalAlphaStaked::<Runtime>::get(netuid));
    let protocol = u64::from(st::SubnetProtocolAlpha::<Runtime>::get(netuid));
    let pending = pending_alpha(netuid, cx.queued.get(&netuid).copied().unwrap_or_default());
    let held = staked + protocol + pending;

    // Protocol alpha is never sold.
    let (tao_locked, low_price) = dump(netuid, held - protocol);

    let registered_at = st::NetworkRegisteredAt::<Runtime>::get(netuid);
    let unfavorable = registered_at > cx.refund_block;
    let dereg_base = staked + protocol + if unfavorable { alpha_in_rao } else { 0 };
    // As in the Python backend: the equilibrium price counts all alpha held, the
    // dissolution profit only what a dissolution pays out on.
    let (eq_price, _) = equilibrium(netuid, held);
    let excess = if unfavorable { 0.0 } else { equilibrium(netuid, staked + protocol).1 };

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
    let emitting = cx.emitting.contains(&netuid);
    let alpha_emission = if emitting {
        SubtensorModule::get_block_emission_for_issuance(
            SubtensorModule::get_alpha_issuance(netuid).into(),
        )
        .unwrap_or_default() as f64
            / UNIT
    } else {
        0.0
    };
    let burned_counter = u64::from(pallet_alpha_assets::AlphaBurned::<Runtime>::get(netuid));
    let alpha_out_rao = u64::from(st::SubnetAlphaOut::<Runtime>::get(netuid));
    let takeover = alpha_out_rao.saturating_sub(protocol).saturating_sub(burned_counter) as f64
        * TAKEOVER_SHARE;
    let (dividend_stake, validator_take) = cx
        .dividends
        .get(&netuid)
        .copied()
        .unwrap_or((staked as f64 / UNIT, DEFAULT_TAKE));

    Subnet {
        netuid: u16::from(netuid),
        registered_at,
        price: if alpha_in > 0.0 { tao_in / alpha_in } else { 0.0 },
        spot: spot(netuid),
        moving_price: st::SubnetMovingPrice::<Runtime>::get(netuid).to_num::<f64>(),
        weight_tao: pallet_subtensor_swap::SwapBalancer::<Runtime>::get(netuid)
            .get_quote_weight()
            .deconstruct() as f64
            / 1e18,
        tao_in,
        alpha_in,
        alpha_out: alpha_out_rao as f64 / UNIT,
        alpha_staked: staked as f64 / UNIT,
        alpha_protocol: protocol as f64 / UNIT,
        alpha_pending: pending as f64 / UNIT,
        alpha_burned_counter: burned_counter as f64 / UNIT,
        tao_locked,
        low_price,
        dereg_base: dereg_base as f64 / UNIT,
        dereg_unfavorable: unfavorable,
        // Buying only dilutes the payout when alpha_in shares in the dissolution.
        tao_dereg_excess: excess,
        eq_price,
        root_prop: root_prop.to_num::<f64>(),
        split,
        gamma: st::SubnetGammaEmission::<Runtime>::get(netuid)
            .into_iter()
            .map(|(t, parts)| (u16::from(t), parts as f64 / WEIGHT_ONE))
            .collect(),
        root_share: SubtensorModule::get_root_emission_share(netuid).to_num::<f64>(),
        miner_burned: st::MinerBurned::<Runtime>::get(netuid).to_num::<f64>().min(1.0),
        emitting,
        tao_in_emission: tao(st::SubnetTaoInEmission::<Runtime>::get(netuid)),
        chain_buy_tao: tao(st::SubnetExcessTao::<Runtime>::get(netuid)),
        alpha_in_emission: alpha(st::SubnetAlphaInEmission::<Runtime>::get(netuid)),
        root_sell_tao: tao(st::SubnetRootSellTao::<Runtime>::get(netuid)),
        alpha_emission,
        dividend_stake,
        validator_take,
        immunity_left: (registered_at + cx.immunity) as i64 - cx.block as i64,
        dereg_rank: cx.rank.get(&netuid).copied(),
        owner_lock_refund: registered_at < cx.registration_start,
        takeover_alpha: takeover / UNIT,
        takeover_tao: tao_to_buy(netuid, takeover as u64).unwrap_or(f64::INFINITY),
        owner: st::SubnetOwner::<Runtime>::get(netuid).to_ss58check(),
    }
}

/// Conviction share of eligible alpha a challenger needs (`staking/lock.rs`).
const TAKEOVER_SHARE: f64 = 0.18;
/// `Delegates` default take, 11796 / 65535.
const DEFAULT_TAKE: f64 = 11_796.0 / 65_535.0;

/// Measure every started subnet at the current block.
pub fn collect() -> Snapshot {
    let block = SubtensorModule::get_current_block_as_u64();
    let all = SubtensorModule::get_all_subnet_netuids();
    let order = dereg_order(block);
    let cx = Context {
        block,
        refund_block: st::TaoInRefundDeploymentBlock::<Runtime>::get(),
        registration_start: st::NetworkRegistrationStartBlock::<Runtime>::get(),
        immunity: SubtensorModule::get_network_immunity_period(),
        queued: queued_alpha(),
        dividends: dividend_stakes(),
        rank: order.iter().enumerate().map(|(i, n)| (*n, i as u32 + 1)).collect(),
        emitting: SubtensorModule::get_subnets_to_emit_to(&all),
    };
    Snapshot {
        block,
        time: pallet_timestamp::Now::<Runtime>::get() as f64 / 1000.0,
        subnets: started_subnets().into_iter().map(|n| subnet(n, &cx)).collect(),
        emission: SubtensorModule::calculate_block_emission().map(tao).unwrap_or_default(),
        tao_issuance: tao(SubtensorModule::get_total_issuance()),
        root_tao: tao(SubtensorModule::get_subnet_tao(NetUid::ROOT)),
        tao_weight: st::TaoWeight::<Runtime>::get() as f64 / WEIGHT_ONE,
        emission_gate_bar: st::EmissionGateBar::<Runtime>::get().to_num::<f64>(),
        dereg_next: order.first().map(|n| u16::from(*n)),
    }
}
