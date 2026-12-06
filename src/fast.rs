//! Fast projections, every block: the coinbase's arithmetic as a step model
//! in whole τ / α, on inputs read through the runtime at the snapshot.
//!
//! Running the runtime's own `block_step` (see `project.rs`) is exact but
//! takes minutes per simulated day; this model takes well under a second for
//! four weeks, so every block gets fresh projections. It follows `block_step`
//! of the release in `subtensor.version` (the same model as the Python
//! backend, docs/model.md there), step by step:
//!
//! 1. TAO block emission from total issuance (log2 halving).
//! 2. Emission shares: moving prices of the emitting subnets scaled by
//!    (1 - MinerBurned), through the Hill emission gate (bar recomputed every
//!    360 blocks); emission-disabled subnets' share redistributed.
//! 3. Alpha emission; TAO and alpha injection with alpha capped at
//!    root_prop × alpha emission; the remaining TAO buys protocol alpha.
//! 4. Injection keeps the price and moves the balancer weights, parking what
//!    would leave [0.01, 0.99] in reservoirs.
//! 5. Alpha out split by the emission weights; root's cut recycled when the
//!    moving prices sum to 1 or less; withheld miner incentive burned or
//!    recycled.
//! 6. Gamma: at each source subnet's epoch, allotted gamma alpha is sold and
//!    buys (and burns) target alpha, within the runtime's 2% sale floor and
//!    purchase ceiling around the fast moving prices, on routes the runtime
//!    can credit; the rest waits.
//! 7. Moving price EMA (clamped at 1, on the I96F32 grid) and the fast EMA.
//!
//! The first block is not projected here: the runtime runs it exactly
//! (`sim::Run`), and `--verify` checks that against the chain.

use std::collections::BTreeMap;

use node_subtensor_runtime::Runtime;
use pallet_subtensor::{
    EMAPriceHalvingBlocks, EmissionBarQuantile, EmissionBarRank, EmissionGateBar, EmissionGateExponent, EmissionIndex,
    FirstEmissionBlockNumber, GammaDeposits, GammaEnabled, LastEpochBlock, MinerBurned, Owner, PendingGammaEmission,
    RecycleOrBurn, RecycleOrBurnEnum, SubnetAlphaIn, SubnetAlphaOut, SubnetEmissionEnabled, SubnetFastMovingPrice,
    SubnetGammaEmission, SubnetGammaEnabled, SubnetMechanism, SubnetMovingAlpha, SubnetMovingPrice, SubnetOwner,
    SubnetOwnerHotkey, SubnetProtocolAlpha, SubnetTAO, SubtokenEnabled, Tempo, TotalIssuance, UnconvertedGammaEmission,
};
use subtensor_runtime_common::{NetUid, Token};

use crate::ext::{Gaps, Source};
use crate::project::{Change, Horizon, Projections};
use crate::sim::{self, Scenario};
use crate::state::Snapshot;

type Subtensor = pallet_subtensor::Pallet<Runtime>;

const RAO: f64 = 1e9;
const TOTAL_SUPPLY: f64 = 21_000_000.0;
const ALPHA_HALVING_SUPPLY: f64 = 21_000_000.0;
/// InitialSubnetOwnerCut; root's cut is V0 · root_prop with V0 = (1 - cut) / 2.
const DEFAULT_VALIDATOR_SHARE: f64 = (1.0 - 11_796.0 / 65_535.0) / 2.0;
const EMISSION_BAR_UPDATE_INTERVAL: u64 = 360;
const MIN_QUOTE_WEIGHT: f64 = 0.01;
const MAX_QUOTE_WEIGHT: f64 = 0.99;
/// SubnetMovingPrice is I96F32: 32 fractional bits.
const GRID: f64 = 4_294_967_296.0;
/// The fast moving price halves its distance to spot every this many blocks.
const FAST_EMA_HALF_LIFE: f64 = pallet_subtensor::BASKET_FAST_EMA_HALF_LIFE_BLOCKS as f64;
/// Gamma conversions: sale floor and purchase ceiling, in basis points.
const GAMMA_SLIPPAGE: f64 = pallet_subtensor::GAMMA_EMISSION_MAX_SLIPPAGE_BPS as f64 / 10_000.0;

/// One subnet at the snapshot, in whole units.
#[derive(Clone, Debug)]
pub struct SubnetIn {
    pub netuid: u16,
    emitting: bool,
    enabled: bool,
    dynamic: bool,
    first_emission: Option<u64>,
    tao_in: f64,
    alpha_in: f64,
    alpha_out: f64,
    protocol: f64,
    burned: f64,
    /// Inside α out, owned by nobody yet (epoch pots, gamma backlog).
    pending: f64,
    quote_weight: f64,
    tao_reservoir: f64,
    alpha_reservoir: f64,
    moving_price: f64,
    fast_price: f64,
    ema_halving: f64,
    miner_burned: f64,
    /// burn, recycle, owner, validator, miner
    weights: [f64; 5],
    recycle_owner: bool,
    next_epoch: u64,
    tempo: u64,
    gamma_pending: f64,
}

/// A gamma route the runtime would convert at the source's epochs.
#[derive(Clone, Debug)]
struct Route {
    src: usize,
    tgt: usize,
    share: f64,
    unconverted: f64,
}

/// Everything the model needs, read through the runtime at one block.
#[derive(Clone, Debug)]
pub struct Inputs {
    pub block: u64,
    issuance: f64,
    root_stake: f64,
    tao_weight: f64,
    moving_alpha: f64,
    gate_bar: f64,
    gate_rank: usize,
    gate_quantile: f64,
    gate_exponent: f64,
    pub subnets: Vec<SubnetIn>,
    routes: Vec<Route>,
}

fn amount<T: Token>(v: T) -> f64 {
    v.to_u64() as f64 / RAO
}

impl Inputs {
    /// Read at `snap`, filling gaps in from `source` if given; also returns
    /// the gaps (for discovery and the plan).
    pub fn read(snap: &Snapshot, source: Option<Box<dyn Source>>) -> (Self, Gaps) {
        let mut ext = sim::externalities(snap);
        if let Some(source) = source {
            ext.set_source(source);
        }
        let inputs = ext.execute_with(|| Self::read_here(snap.block));
        (inputs, std::mem::take(&mut ext.gaps))
    }

    /// Inside the snapshot's externalities.
    fn read_here(block: u64) -> Self {
        let nets = sim::netuids();
        let emitting = Subtensor::get_subnets_to_emit_to(&nets);
        let index: BTreeMap<NetUid, usize> = nets.iter().enumerate().map(|(i, n)| (*n, i)).collect();
        let subnets: Vec<SubnetIn> = nets
            .iter()
            .map(|&n| {
                let w = Subtensor::get_subnet_emission_weights(n);
                let slot = |i: EmissionIndex| Subtensor::emission_weight_to_fixed(w[i.position()]).to_num::<f64>();
                let tempo = u64::from(Tempo::<Runtime>::get(n));
                let price = |q: f64, tao: f64, alpha: f64| if alpha > 0.0 { (1.0 - q) / q * tao / alpha } else { 0.0 };
                let quote_weight =
                    pallet_subtensor_swap::SwapBalancer::<Runtime>::get(n).get_quote_weight().deconstruct() as f64
                        / 1e18;
                let (tao_in, alpha_in) =
                    (amount(SubnetTAO::<Runtime>::get(n)), amount(SubnetAlphaIn::<Runtime>::get(n)));
                SubnetIn {
                    netuid: u16::from(n),
                    emitting: emitting.contains(&n),
                    enabled: SubnetEmissionEnabled::<Runtime>::get(n),
                    dynamic: SubnetMechanism::<Runtime>::get(n) == 1,
                    first_emission: FirstEmissionBlockNumber::<Runtime>::get(n),
                    tao_in,
                    alpha_in,
                    alpha_out: amount(SubnetAlphaOut::<Runtime>::get(n)),
                    protocol: amount(SubnetProtocolAlpha::<Runtime>::get(n)),
                    burned: amount(pallet_alpha_assets::AlphaBurned::<Runtime>::get(n)),
                    pending: sim::pending_alpha(n) as f64 / RAO,
                    quote_weight,
                    tao_reservoir: amount(pallet_subtensor_swap::BalancerTaoReservoir::<Runtime>::get(n)),
                    alpha_reservoir: amount(pallet_subtensor_swap::BalancerAlphaReservoir::<Runtime>::get(n)),
                    moving_price: SubnetMovingPrice::<Runtime>::get(n).to_num::<f64>(),
                    fast_price: SubnetFastMovingPrice::<Runtime>::get(n)
                        .map_or_else(|| price(quote_weight, tao_in, alpha_in), |p| p.to_num::<f64>()),
                    ema_halving: EMAPriceHalvingBlocks::<Runtime>::get(n) as f64,
                    miner_burned: MinerBurned::<Runtime>::get(n).to_num::<f64>().min(1.0),
                    weights: [
                        slot(EmissionIndex::Burn),
                        slot(EmissionIndex::Recycle),
                        slot(EmissionIndex::Owner),
                        slot(EmissionIndex::Validator),
                        slot(EmissionIndex::Miner),
                    ],
                    recycle_owner: matches!(RecycleOrBurn::<Runtime>::try_get(n), Ok(RecycleOrBurnEnum::Recycle)),
                    next_epoch: (LastEpochBlock::<Runtime>::get(n) + tempo).max(block + 1),
                    tempo,
                    gamma_pending: amount(PendingGammaEmission::<Runtime>::get(n)),
                }
            })
            .collect();
        let mut routes = Vec::new();
        for (&n, &src) in &index {
            for (target, share) in SubnetGammaEmission::<Runtime>::get(n) {
                let Some(&tgt) = index.get(&target) else { continue };
                if gamma_route_credits(n, target) {
                    routes.push(Route {
                        src,
                        tgt,
                        share: share as f64 / u64::MAX as f64,
                        unconverted: amount(UnconvertedGammaEmission::<Runtime>::get(n, target)),
                    });
                }
            }
        }
        Inputs {
            block,
            issuance: amount(TotalIssuance::<Runtime>::get()),
            root_stake: amount(SubnetTAO::<Runtime>::get(NetUid::ROOT)),
            tao_weight: Subtensor::get_tao_weight().to_num::<f64>(),
            moving_alpha: SubnetMovingAlpha::<Runtime>::get().to_num::<f64>(),
            gate_bar: EmissionGateBar::<Runtime>::get().to_num::<f64>(),
            gate_rank: usize::from(EmissionBarRank::<Runtime>::get()),
            gate_quantile: EmissionBarQuantile::<Runtime>::get().to_num::<f64>(),
            gate_exponent: EmissionGateExponent::<Runtime>::get().to_num::<f64>(),
            subnets,
            routes,
        }
    }
}

/// Whether the runtime can convert gamma from `source` to `target` (as
/// `mint_gamma_emission_share` checks): both subtokens on, gamma enabled on
/// the target, and the owner's gamma can be credited at the owner hotkey.
fn gamma_route_credits(source: NetUid, target: NetUid) -> bool {
    let coldkey = SubnetOwner::<Runtime>::get(source);
    let hotkey = SubnetOwnerHotkey::<Runtime>::get(source);
    let deposit_ok = GammaDeposits::<Runtime>::get(target, &hotkey).is_none_or(|d| d.coldkey == coldkey);
    SubtokenEnabled::<Runtime>::get(source)
        && SubtokenEnabled::<Runtime>::get(target)
        && GammaEnabled::<Runtime>::get()
        && SubnetGammaEnabled::<Runtime>::get(target)
        && Owner::<Runtime>::get(&hotkey) == coldkey
        && deposit_ok
}

/// Block emission for an issuance: base / 2^floor(log2(1 / (1 - I / supply))).
fn halving(issuance: f64, supply: f64) -> f64 {
    let frac = (issuance / supply).clamp(0.0, 1.0);
    if frac >= 1.0 {
        return 0.0;
    }
    let k = (1.0 / (1.0 - frac).max(1e-300)).log2().floor();
    1.0 / 2f64.powf(k)
}

/// A weighted pool: price (1 - w) / w · τ / α, trades keep τ^w · α^(1 - w).
struct Pool<'a> {
    tao: &'a mut f64,
    alpha: &'a mut f64,
    w: f64,
}

impl Pool<'_> {
    fn price(&self) -> f64 {
        spot(*self.tao, *self.alpha, self.w)
    }

    /// Fee-free TAO → α; returns α out.
    fn buy(&mut self, tao: f64) -> f64 {
        if tao <= 0.0 || *self.tao <= 0.0 {
            return 0.0;
        }
        let out = *self.alpha * (1.0 - (*self.tao / (*self.tao + tao)).powf(self.w / (1.0 - self.w)));
        *self.tao += tao;
        *self.alpha -= out;
        out
    }

    /// Fee-free α → TAO; returns TAO out.
    fn sell(&mut self, alpha: f64) -> f64 {
        if alpha <= 0.0 || *self.alpha <= 0.0 {
            return 0.0;
        }
        let out = *self.tao * (1.0 - (*self.alpha / (*self.alpha + alpha)).powf((1.0 - self.w) / self.w));
        *self.tao -= out;
        *self.alpha += alpha;
        out
    }

    /// α that can be sold before the price falls to `floor`.
    fn alpha_to(&self, floor: f64) -> f64 {
        let (p, e) = (self.price(), (1.0 - self.w) / self.w);
        if floor <= 0.0 || p <= floor { 0.0 } else { *self.alpha * ((p / floor).powf(1.0 / (e + 1.0)) - 1.0) }
    }

    /// TAO that can buy before the price rises to `ceiling`.
    fn tao_to(&self, ceiling: f64) -> f64 {
        let p = self.price();
        if p <= 0.0 || p >= ceiling { 0.0 } else { *self.tao * ((ceiling / p).powf(1.0 - self.w) - 1.0) }
    }
}

fn spot(tao: f64, alpha: f64, w: f64) -> f64 {
    if alpha > 0.0 { (1.0 - w) / w * tao / alpha } else { 0.0 }
}

/// Hill gate s / (1 + (θ/s)^h), renormalised.
fn gate(shares: &mut [f64], theta: f64, h: f64) {
    if theta <= 0.0 {
        return;
    }
    let gated: Vec<f64> = shares.iter().map(|&s| if s > 0.0 { s / (1.0 + (theta / s).powf(h)) } else { 0.0 }).collect();
    let total: f64 = gated.iter().sum();
    if total > 0.0 {
        for (s, g) in shares.iter_mut().zip(gated) {
            *s = g / total;
        }
    }
}

/// Emission bar: the rank-th largest positive share, or the quantile mass crossing.
fn gate_bar(mut shares: Vec<f64>, rank: usize, quantile: f64) -> f64 {
    shares.sort_by(|a, b| b.total_cmp(a));
    if rank > 0 {
        let positive: Vec<f64> = shares.into_iter().filter(|s| *s > 0.0).collect();
        return positive.get(rank - 1).or(positive.last()).copied().unwrap_or(0.0);
    }
    let mut cumulative = 0.0;
    for s in &shares {
        cumulative += s;
        if cumulative >= quantile {
            return *s;
        }
    }
    shares.last().copied().unwrap_or(0.0)
}

/// Injection that keeps the price; what would push the balancer weight out
/// of bounds waits in the reservoirs (balancer.rs). Returns the active part.
fn inject(s: &mut SubnetIn, tao: f64, alpha: f64) -> (f64, f64) {
    let (y, x, w) = (s.tao_in, s.alpha_in, s.quote_weight);
    let weight_after = |dt: f64, da: f64| {
        let q1 = (1.0 - w) * y * (x + da);
        let q2 = w * x * (y + dt);
        let w2 = if q1 + q2 > 0.0 { q2 / (q1 + q2) } else { 0.5 };
        (w2, (MIN_QUOTE_WEIGHT..=MAX_QUOTE_WEIGHT).contains(&w2))
    };
    let (w_both, ok_both) = weight_after(tao, alpha);
    let (w_alpha, ok_alpha) = weight_after(0.0, alpha);
    let (w_tao, ok_tao) = weight_after(tao, 0.0);
    let (active_t, active_a, w_new) = if ok_both {
        (tao, alpha, w_both)
    } else if ok_alpha {
        (0.0, alpha, w_alpha)
    } else if ok_tao {
        (tao, 0.0, w_tao)
    } else {
        (0.0, 0.0, w)
    };
    s.quote_weight = w_new;
    (active_t, active_a)
}

/// Per subnet at a sample point: price and Σ ln(1 + staker yield).
#[derive(Clone, Copy, Debug, Default)]
struct Sample {
    price: f64,
    growth: f64,
}

/// Run one scenario for the longest horizon in steps of `step` blocks,
/// sampling at every horizon (blocks after the snapshot).
fn run(inputs: &Inputs, scenario: Scenario, step: u64, horizons: &[u64]) -> BTreeMap<u64, Vec<Sample>> {
    let mut subnets = inputs.subnets.clone();
    let mut routes = inputs.routes.clone();
    let n = subnets.len();
    let mut issuance = inputs.issuance;
    let mut theta = inputs.gate_bar;
    let mut root_weighted = inputs.root_stake * inputs.tao_weight;
    let mut growth = vec![0.0; n];
    let any_disabled = subnets.iter().any(|s| s.emitting && !s.enabled);
    let end = horizons.iter().copied().max().unwrap_or(0);
    let mut samples = BTreeMap::new();
    let mut done = 0;
    let mut block = inputs.block;
    while done < end {
        let next_sample = horizons.iter().copied().filter(|h| *h > done).min().unwrap_or(end);
        let k = step.min(next_sample - done);
        let kf = k as f64;
        // 1. TAO emission
        let emission = halving(issuance, TOTAL_SUPPLY);
        issuance += emission * kf;
        // 2. shares through the gate
        let moving: Vec<f64> = subnets.iter().map(|s| if s.emitting { s.moving_price } else { 0.0 }).collect();
        let total_moving: f64 = moving.iter().sum();
        let shares: Vec<f64> = moving.iter().map(|m| if total_moving > 0.0 { m / total_moving } else { 0.0 }).collect();
        let mut scaled: Vec<f64> = shares.iter().zip(&subnets).map(|(s, sub)| s * (1.0 - sub.miner_burned)).collect();
        let z: f64 = scaled.iter().sum();
        if z > 0.0 {
            scaled.iter_mut().for_each(|s| *s /= z);
        } else {
            scaled.clone_from(&shares);
        }
        let crosses = (block + k) / EMISSION_BAR_UPDATE_INTERVAL > block / EMISSION_BAR_UPDATE_INTERVAL;
        if theta <= 0.0 || crosses {
            let emitting: Vec<f64> = scaled.iter().zip(&subnets).filter(|(_, s)| s.emitting).map(|(v, _)| *v).collect();
            let bar = gate_bar(emitting, inputs.gate_rank, inputs.gate_quantile);
            if bar > 0.0 {
                theta = bar;
            }
        }
        let mut g = scaled;
        gate(&mut g, theta, inputs.gate_exponent);
        if any_disabled {
            let enabled: f64 = g.iter().zip(&subnets).filter(|(_, s)| s.enabled).map(|(v, _)| *v).sum();
            for (v, s) in g.iter_mut().zip(&subnets) {
                *v = if s.enabled && enabled > 0.0 { *v / enabled } else { 0.0 };
            }
        }
        let root_paid = total_moving > 1.0;
        for (i, s) in subnets.iter_mut().enumerate() {
            let tao = emission * g[i];
            // 3. terms at block start
            let issuance_a = s.alpha_in + s.alpha_out + s.alpha_reservoir;
            let ae = if s.emitting { halving(issuance_a, ALPHA_HALVING_SUPPLY) } else { 0.0 };
            let p = spot(s.tao_in, s.alpha_in, s.quote_weight);
            let rp = |issuance_a: f64| {
                if root_weighted + issuance_a > 0.0 { root_weighted / (root_weighted + issuance_a) } else { 0.0 }
            };
            let cap = rp(issuance_a) * ae;
            let mut alpha_inj = if p > 0.0 { tao / p } else { 0.0 };
            let mut tao_inj = tao;
            if alpha_inj > cap {
                alpha_inj = cap;
                tao_inj = cap * p;
            }
            let excess = tao - tao_inj;
            // 3b. chain buy
            let w = s.quote_weight;
            let bought = Pool { tao: &mut s.tao_in, alpha: &mut s.alpha_in, w }.buy(excess * kf);
            s.alpha_out += bought;
            s.protocol += bought;
            // 4. injection
            let (pending_t, pending_a) = (s.tao_reservoir + tao_inj * kf, s.alpha_reservoir + alpha_inj * kf);
            let (active_t, active_a) = inject(s, pending_t, pending_a);
            s.tao_reservoir = pending_t - active_t;
            s.alpha_reservoir = pending_a - active_a;
            s.tao_in += active_t;
            s.alpha_in += active_a;
            // 5. alpha out split
            let [w_burn, w_recycle, _, w_val, w_miner] = s.weights;
            s.alpha_out += ae * kf;
            s.burned += ae * w_burn * kf;
            s.alpha_out -= ae * w_recycle * kf;
            let rp2 = rp(s.alpha_in + s.alpha_out + s.alpha_reservoir);
            let validators = ae * w_val;
            let root_alpha = (ae * (DEFAULT_VALIDATOR_SHARE * rp2).min(w_val)).min(validators);
            if !root_paid {
                s.alpha_out -= root_alpha * kf;
            }
            let staked = (s.alpha_out - s.burned - s.protocol - s.pending).max(1e-9);
            growth[i] += ((validators - root_alpha) * kf / staked).ln_1p();
            let withheld = ae * w_miner * s.miner_burned * kf;
            if s.recycle_owner {
                s.alpha_out -= withheld;
            } else {
                s.burned += withheld;
            }
            if let Some((miners_sell, root_sell_share)) = scenario.sales() {
                let root_sold = if root_paid { root_alpha * kf * root_sell_share } else { 0.0 };
                let miners = if miners_sell { ae * w_miner * (1.0 - s.miner_burned) * kf } else { 0.0 };
                let sold = miners + root_sold;
                let w = s.quote_weight;
                let out = Pool { tao: &mut s.tao_in, alpha: &mut s.alpha_in, w }.sell(sold);
                s.alpha_out -= sold;
                if sold > 0.0 {
                    root_weighted += out * root_sold / sold * inputs.tao_weight;
                }
            }
            // 6a. gamma accrues each block and waits for the epoch
            s.gamma_pending += ae * kf * routes.iter().filter(|r| r.src == i).map(|r| r.share).sum::<f64>();
        }
        // 6b. gamma conversions at the epochs falling in this step
        for i in 0..n {
            let s = &mut subnets[i];
            if s.tempo == 0 || s.next_epoch > block + k {
                continue;
            }
            while s.next_epoch <= block + k {
                s.next_epoch += s.tempo;
            }
            let shares: f64 = routes.iter().filter(|r| r.src == i).map(|r| r.share).sum();
            if shares > 0.0 {
                let pending = std::mem::take(&mut subnets[i].gamma_pending);
                for r in routes.iter_mut().filter(|r| r.src == i) {
                    r.unconverted += pending * r.share / shares;
                }
            }
            for j in 0..routes.len() {
                if routes[j].src == i {
                    convert_gamma(&mut subnets, &mut routes[j]);
                }
            }
        }
        // 7. moving prices
        for s in subnets.iter_mut() {
            let p_now = spot(s.tao_in, s.alpha_in, s.quote_weight);
            let a_fast = std::f64::consts::LN_2 / FAST_EMA_HALF_LIFE;
            s.fast_price = p_now + (s.fast_price - p_now) * (1.0 - a_fast).powf(kf);
            let Some(first) = s.first_emission.filter(|_| s.dynamic) else { continue };
            let since = (block as f64 + kf / 2.0) - (first as f64 - 1.0);
            let a = inputs.moving_alpha * since / (since + s.ema_halving);
            let target = p_now.min(1.0);
            let m = target + (s.moving_price - target) * (1.0 - a).powf(kf);
            s.moving_price = if m >= s.moving_price { (m * GRID).floor() / GRID } else { (m * GRID).ceil() / GRID };
        }
        done += k;
        block += k;
        if horizons.contains(&done) {
            let row = subnets
                .iter()
                .zip(&growth)
                .map(|(s, g)| Sample { price: spot(s.tao_in, s.alpha_in, s.quote_weight), growth: *g })
                .collect();
            samples.insert(done, row);
        }
    }
    samples
}

/// One gamma conversion as `mint_gamma_emission_share` does it: sell the
/// route's unconverted alpha down to at most the source's sale floor and as
/// much as the target's pool takes below its purchase ceiling, buy and burn
/// target alpha with the TAO.
fn convert_gamma(subnets: &mut [SubnetIn], route: &mut Route) {
    let (src, tgt) = (route.src, route.tgt);
    if src == tgt || route.unconverted <= 0.0 {
        return;
    }
    let (s, t) = if src < tgt {
        let (a, b) = subnets.split_at_mut(tgt);
        (&mut a[src], &mut b[0])
    } else {
        let (a, b) = subnets.split_at_mut(src);
        (&mut b[0], &mut a[tgt])
    };
    let (ws, wt) = (s.quote_weight, t.quote_weight);
    let s_price = spot(s.tao_in, s.alpha_in, ws);
    let t_price = spot(t.tao_in, t.alpha_in, wt);
    if s_price <= 0.0 || t_price <= 0.0 {
        return;
    }
    let floor = s.fast_price.max(s_price) * (1.0 - GAMMA_SLIPPAGE);
    let ceiling = t.fast_price.min(t_price) * (1.0 + GAMMA_SLIPPAGE);
    let room = Pool { tao: &mut t.tao_in, alpha: &mut t.alpha_in, w: wt }.tao_to(ceiling) / s_price;
    let to_floor = Pool { tao: &mut s.tao_in, alpha: &mut s.alpha_in, w: ws }.alpha_to(floor);
    let alpha = route.unconverted.min(room).min(to_floor);
    if alpha <= 0.0 {
        return;
    }
    let tao = Pool { tao: &mut s.tao_in, alpha: &mut s.alpha_in, w: ws }.sell(alpha);
    s.alpha_out -= alpha;
    let got = Pool { tao: &mut t.tao_in, alpha: &mut t.alpha_in, w: wt }.buy(tao);
    t.alpha_out += got;
    t.burned += got;
    route.unconverted -= alpha;
}

/// Projections of both scenarios for every horizon (in blocks; `names` are
/// the report keys), stepping `step` blocks at a time.
pub fn project(inputs: &Inputs, scenarios: &[Scenario], step: u64, horizons: &[(String, u64)]) -> Projections {
    let blocks: Vec<u64> = horizons.iter().map(|(_, b)| *b).collect();
    let blocks = &blocks;
    let start: Vec<f64> = inputs.subnets.iter().map(|s| spot(s.tao_in, s.alpha_in, s.quote_weight)).collect();
    let mut projections = Projections::default();
    let results: Vec<(Scenario, BTreeMap<u64, Vec<Sample>>)> = std::thread::scope(|scope| {
        let handles: Vec<_> =
            scenarios.iter().map(|&sc| scope.spawn(move || (sc, run(inputs, sc, step.max(1), blocks)))).collect();
        handles.into_iter().map(|h| h.join().expect("fast projection thread")).collect()
    });
    for (scenario, samples) in results {
        let by_horizon = projections.by_scenario.entry(scenario.name()).or_default();
        for (name, b) in horizons {
            let Some(row) = samples.get(b) else { continue };
            let changes = inputs
                .subnets
                .iter()
                .zip(row)
                .zip(&start)
                .map(|((s, sample), p0)| {
                    let price_ratio = if *p0 > 0.0 { sample.price / p0 } else { f64::NAN };
                    (s.netuid, Change { price_ratio, growth: sample.growth.exp_m1() })
                })
                .collect();
            by_horizon.insert(name.clone(), Horizon { from_block: inputs.block, changes });
        }
    }
    projections
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn halving_steps_at_powers_of_two() {
        assert_eq!(halving(0.0, 100.0), 1.0);
        assert_eq!(halving(49.0, 100.0), 1.0);
        assert_eq!(halving(50.0, 100.0), 0.5);
        assert_eq!(halving(75.0, 100.0), 0.25);
        assert_eq!(halving(100.0, 100.0), 0.0);
    }

    #[test]
    fn pool_limits_stop_at_floor_and_ceiling() {
        let (mut tao, mut alpha) = (100.0, 1000.0);
        let mut pool = Pool { tao: &mut tao, alpha: &mut alpha, w: 0.3 };
        let floor = pool.price() * 0.98;
        let a = pool.alpha_to(floor);
        pool.sell(a);
        assert!((pool.price() - floor).abs() < 1e-12);
        let ceiling = pool.price() * 1.02;
        let t = pool.tao_to(ceiling);
        pool.buy(t);
        assert!((pool.price() - ceiling).abs() < 1e-12);
    }

    #[test]
    fn gate_keeps_the_total_and_favours_large_shares() {
        let mut shares = vec![0.5, 0.3, 0.2];
        gate(&mut shares, 0.3, 3.0);
        assert!((shares.iter().sum::<f64>() - 1.0).abs() < 1e-12);
        assert!(shares[0] > 0.5 && shares[2] < 0.2);
        assert_eq!(gate_bar(vec![0.5, 0.3, 0.2], 2, 0.0), 0.3);
    }
}
