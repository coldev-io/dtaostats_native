//! Next-block flows and multi-day forecasts, by running the runtime's own block hooks forward.
//!
//! * `next_block`: from the state of block N, run block N+1's `on_initialize` hooks
//!   (`Executive::initialize_block`: coinbase, epochs, moving prices, root proportion, ...) and
//!   read what the chain's code did: emissions, injections, pending payouts, epoch drains.
//! * `forecast`: from the state of block N, make up empty blocks N+1, N+2, ... (Aura slot + 1,
//!   timestamp inherent, all hooks incl. `on_idle`/`on_finalize`) and step them through
//!   `Executive`, folding each block's changes into the state. On top of the chain's own
//!   dynamics a scenario says who sells what (via the runtime's own swap,
//!   `swap_alpha_for_tao`). At each horizon the pool prices are recorded.

use crate::backend::Store;
use crate::sim::{self, Chain};
use node_subtensor_runtime::Runtime;
use pallet_subtensor as st;
use serde::Serialize;
use sp_core::H256;
use std::collections::BTreeMap;
use subtensor_runtime_common::{AlphaBalance, NetUid, TaoBalance};

type Sub = st::Pallet<Runtime>;

/// What block N+1's hooks do to one subnet (amounts in rao).
#[derive(Clone, Debug, Default, Serialize)]
pub struct NextFlows {
    pub tao_in_emission: u64,
    pub alpha_in_emission: u64,
    pub alpha_out_emission: u64,
    pub excess_tao: u64,
    /// Change of SubnetTAO / SubnetAlphaIn / SubnetAlphaOut over the hooks.
    pub d_tao_in: i128,
    pub d_alpha_in: i128,
    pub d_alpha_out: i128,
    /// Accrual of the pending buckets this block (alpha, rao).
    pub to_validators: u64,
    pub to_miners: u64,
    pub to_root: u64,
    pub to_owner: u64,
    /// The subnet's epoch runs in N+1 (pending buckets are paid out).
    pub epoch: bool,
    /// Pool price after the hooks.
    pub price: f64,
    pub root_prop: f64,
    pub moving_price: f64,
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct NextBlock {
    pub block: u32,
    pub root_sell_flag: bool,
    pub tao_locked_total_before: f64,
    pub tao_locked_total_after: f64,
    pub subnets: BTreeMap<u16, NextFlows>,
    pub exec_ms: f64,
}

#[derive(Clone, Copy)]
struct Snap {
    tao: u64,
    ain: u64,
    aout: u64,
    pv: u64,
    ps: u64,
    pr: u64,
    po: u64,
}

fn snap(n: NetUid) -> Snap {
    Snap {
        tao: st::SubnetTAO::<Runtime>::get(n).into(),
        ain: st::SubnetAlphaIn::<Runtime>::get(n).into(),
        aout: st::SubnetAlphaOut::<Runtime>::get(n).into(),
        pv: st::PendingValidatorEmission::<Runtime>::get(n).into(),
        ps: st::PendingServerEmission::<Runtime>::get(n).into(),
        pr: st::PendingRootAlphaDivs::<Runtime>::get(n).into(),
        po: st::PendingOwnerCut::<Runtime>::get(n).into(),
    }
}

fn netuids() -> Vec<NetUid> {
    let mut v: Vec<NetUid> = Sub::get_all_subnet_netuids().into_iter().filter(|n| !n.is_root()).collect();
    v.sort();
    v
}

/// tao_locked as dtaostats defines it, from raw values (for the locked-increase total).
fn tao_locked_total() -> f64 {
    netuids()
        .into_iter()
        .map(|n| {
            let ti = u64::from(st::SubnetTAO::<Runtime>::get(n)) as f64 / 1e9;
            let ai = u64::from(st::SubnetAlphaIn::<Runtime>::get(n)) as f64 / 1e9;
            let held = u64::from(st::TotalAlphaStaked::<Runtime>::get(n)) as f64 / 1e9;
            if ai + held > 0.0 { ti * ai / (ai + held) } else { 0.0 }
        })
        .sum()
}

/// Accrual of a pending bucket over one block: the increase, or (when the epoch paid the bucket
/// out in this block, which happens after the accrual) what is in it now plus what was paid.
fn accrual(before: u64, after: u64, epoch: bool, last: u64) -> u64 {
    if !epoch {
        after.saturating_sub(before)
    } else if after > 0 {
        after
    } else {
        last
    }
}

/// Run block N+1's hooks on the state of N (the chain's `parent_hash` is N's hash).
pub fn next_block(chain: &mut Chain, n: u32, hash_n: H256) -> Result<NextBlock, String> {
    let t = std::time::Instant::now();
    let out = chain.run_batched(crate::sim::SPEC_ROUNDS, || {
        let slot = sim::current_slot() + 1;
        let subnets = netuids();
        let before: Vec<(NetUid, Snap)> = subnets.iter().map(|n| (*n, snap(*n))).collect();
        let locked_before = tao_locked_total();
        let header = sim::exec_header(n + 1, hash_n, sim::aura_digest(slot));
        node_subtensor_runtime::Executive::initialize_block(&header);
        let blk = (n + 1) as u64;
        let mut res = NextBlock {
            block: n + 1,
            root_sell_flag: Sub::get_network_root_sell_flag(&Sub::get_subnets_to_emit_to(&subnets)),
            tao_locked_total_before: locked_before,
            tao_locked_total_after: tao_locked_total(),
            ..Default::default()
        };
        for (net, b) in before {
            let a = snap(net);
            let epoch = st::LastEpochBlock::<Runtime>::get(net) == blk;
            let f = NextFlows {
                tao_in_emission: st::SubnetTaoInEmission::<Runtime>::get(net).into(),
                alpha_in_emission: st::SubnetAlphaInEmission::<Runtime>::get(net).into(),
                alpha_out_emission: st::SubnetAlphaOutEmission::<Runtime>::get(net).into(),
                excess_tao: st::SubnetExcessTao::<Runtime>::get(net).into(),
                d_tao_in: a.tao as i128 - b.tao as i128,
                d_alpha_in: a.ain as i128 - b.ain as i128,
                d_alpha_out: a.aout as i128 - b.aout as i128,
                to_validators: accrual(b.pv, a.pv, epoch, 0),
                to_miners: accrual(b.ps, a.ps, epoch, 0),
                to_root: accrual(b.pr, a.pr, epoch, 0),
                to_owner: accrual(b.po, a.po, epoch, 0),
                epoch,
                price: if a.ain > 0 { a.tao as f64 / a.ain as f64 } else { 0.0 },
                root_prop: st::RootProp::<Runtime>::get(net).to_num::<f64>(),
                moving_price: st::SubnetMovingPrice::<Runtime>::get(net).to_num::<f64>(),
            };
            res.subnets.insert(u16::from(net), f);
        }
        res
    })?;
    let mut out = out;
    out.exec_ms = t.elapsed().as_secs_f64() * 1e3;
    Ok(out)
}

/// Scenario sales accrue every block and are sold together every this many blocks (the site's
/// model steps 20 blocks): one pool swap per subnet per 10 blocks instead of per block
/// (`SELL_EVERY` setting).
pub fn sell_every() -> u32 {
    std::env::var("SELL_EVERY").ok().and_then(|v| v.parse().ok()).filter(|v: &u32| *v > 0).unwrap_or(10)
}

/// Forecasts drop the queue of root-dividend basket deposits (`PendingBasketDeposits`). The
/// per-block flush of that queue is pure accounting — it credits root dividends to validators'
/// basket holdings "with no sell and no redeploy" — so it moves no pool, but it is half of a
/// block's run time (simulated valuations). `BASKETS=run` keeps it.
pub fn skip_basket_accounting() -> bool {
    std::env::var("BASKETS").map(|v| v != "run").unwrap_or(true)
}

fn drop_basket_queue() {
    let _ = st::PendingBasketDeposits::<Runtime>::clear(u32::MAX, None);
    st::PendingBasketFlushCursor::<Runtime>::kill();
}

/// Who sells in a forecast, as fractions (0..1) of what each group accrues, sold through the
/// runtime's own pool swap (`swap_alpha_for_tao`, with the pool fee).
#[derive(Clone, Debug, Serialize, PartialEq)]
pub struct Scenario {
    pub label: String,
    /// Root stakers: the alpha dividends root accrues (`PendingRootAlphaDivs`).
    pub root: f64,
    /// Miners: their incentive (`PendingServerEmission`) less what the chain withholds
    /// (`MinerBurned`).
    pub miners: f64,
    /// Alpha validators/stakers: their dividends (`PendingValidatorEmission`).
    pub validators: f64,
    /// The subnet owner: the owner cut (`PendingOwnerCut`).
    pub owner: f64,
    /// Neurons active at the start keep setting (the same) weights.
    pub keep_active: bool,
}

impl Scenario {
    pub fn label(&self) -> String {
        self.label.clone()
    }

    fn sells(&self) -> bool {
        self.root > 0.0 || self.miners > 0.0 || self.validators > 0.0 || self.owner > 0.0
    }
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct HorizonPoint {
    pub blocks: u32,
    pub block: u32,
    /// netuid -> validator alpha accrued since the start (rao): the alpha stakers' yield.
    pub validator_alpha: BTreeMap<u16, u64>,
    /// netuid -> (tao_in rao, alpha_in rao, trading price)
    pub pools: BTreeMap<u16, (u64, u64, f64)>,
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct ForecastResult {
    pub scenario: String,
    pub from_block: u32,
    pub start: BTreeMap<u16, (u64, u64, f64)>,
    pub points: Vec<HorizonPoint>,
    /// One point per simulated day (price paths).
    pub daily: Vec<HorizonPoint>,
    /// Staked alpha at the start (rao), the yield base.
    pub staked: BTreeMap<u16, u64>,
    pub sold_alpha: BTreeMap<u16, u64>,
    pub swap_errors: u64,
    pub run_s: f64,
    pub blocks_per_s: f64,
}

impl ForecastResult {
    /// Validator alpha accrued over `blocks`, over the staked alpha at the start (percent).
    pub fn yield_pct(&self, netuid: u16, blocks: u32) -> Option<f64> {
        let p = self.points.iter().find(|p| p.blocks == blocks)?;
        let a = *p.validator_alpha.get(&netuid)? as f64;
        let s = *self.staked.get(&netuid)? as f64;
        (s > 0.0).then(|| a / s * 100.0)
    }

    /// Price drop in percent at `blocks` (positive = the price fell), from tao_in/alpha_in.
    pub fn drop_pct(&self, netuid: u16, blocks: u32) -> Option<f64> {
        let (t0, a0, _) = *self.start.get(&netuid)?;
        let p = self.points.iter().find(|p| p.blocks == blocks)?;
        let (t1, a1, _) = *p.pools.get(&netuid)?;
        if a0 == 0 || a1 == 0 || t0 == 0 {
            return None;
        }
        let p0 = t0 as f64 / a0 as f64;
        let p1 = t1 as f64 / a1 as f64;
        Some((1.0 - p1 / p0) * 100.0)
    }
}

fn pools() -> BTreeMap<u16, (u64, u64, f64)> {
    netuids()
        .into_iter()
        .map(|n| {
            (
                u16::from(n),
                (
                    st::SubnetTAO::<Runtime>::get(n).into(),
                    st::SubnetAlphaIn::<Runtime>::get(n).into(),
                    pallet_subtensor_swap::Pallet::<Runtime>::current_price(n).to_num::<f64>(),
                ),
            )
        })
        .collect()
}

/// Step `horizons` (block counts, ascending) forward from the state in `store` (block `n`,
/// hash `hash_n`). `progress` is called at each horizon with the partial result.
pub fn forecast(
    store: Store,
    n: u32,
    hash_n: H256,
    horizons: &[u32],
    sc: Scenario,
    mut progress: impl FnMut(&ForecastResult),
) -> Result<ForecastResult, String> {
    let t0 = std::time::Instant::now();
    let mut chain = Chain::new(store);
    let mut res = ForecastResult { scenario: sc.label(), from_block: n, ..Default::default() };
    let start = chain.run_batched(crate::sim::SPEC_ROUNDS, || {
        // Neurons that set weights in the last day keep doing so (with the same weights): their
        // `LastUpdate` is refreshed every tempo, so the activity cutoff does not silence the
        // epochs over a long horizon. Nobody else becomes active.
        let now = n as u64;
        let active: Vec<(subtensor_runtime_common::NetUidStorageIndex, Vec<bool>)> = if sc.keep_active {
            st::LastUpdate::<Runtime>::iter()
                .map(|(idx, v)| (idx, v.iter().map(|lu| now.saturating_sub(*lu) <= 7200).collect()))
                .collect()
        } else {
            Vec::new()
        };
        let staked: BTreeMap<u16, u64> =
            netuids().into_iter().map(|x| (u16::from(x), st::TotalAlphaStaked::<Runtime>::get(x).into())).collect();
        (pools(), sim::current_slot(), active, staked)
    })?;
    let (start, mut slot, active, staked) = (start.0, start.1, start.2, start.3);
    res.start = start;
    res.staked = staked;
    let mut val_alpha: BTreeMap<u16, u64> = BTreeMap::new();
    let max = horizons.iter().copied().max().unwrap_or(0);
    let mut parent = hash_n;
    let mut last_acc: BTreeMap<u16, (u64, u64, u64, u64)> = BTreeMap::new();
    let mut pending_sell: BTreeMap<u16, f64> = BTreeMap::new();
    let skip_baskets = skip_basket_accounting();
    let every = sell_every();
    if skip_baskets {
        chain.run(drop_basket_queue)?;
    }
    for i in 1..=max {
        slot += 1;
        let number = n + i;
        let la = &last_acc;
        let pend = &pending_sell;
        // Accrued sales are sold together every SELL_EVERY blocks (and at each horizon).
        let do_sell = i % every == 0 || horizons.contains(&i);
        let (header, sold, errs, vacc, upd, accrued) = chain.run_batched(crate::sim::SPEC_ROUNDS, || -> Result<_, String> {
            let mut upd: Vec<(u16, (u64, u64, u64, u64))> = Vec::new();
            let mut accrued: Vec<(u16, f64)> = Vec::new();
            let subnets = netuids();
            let before: Vec<(NetUid, Snap)> = subnets.iter().map(|x| (*x, snap(*x))).collect();
            let header = sim::empty_block(number, parent, slot)?;
            if skip_baskets {
                drop_basket_queue();
            }
            let mut sold: Vec<(u16, u64)> = Vec::new();
            let mut vacc: Vec<(u16, u64)> = Vec::new();
            let mut errs = 0u64;
            {
                for (net, b) in before {
                    let a = snap(net);
                    let epoch = st::LastEpochBlock::<Runtime>::get(net) == number as u64;
                    let key = u16::from(net);
                    let last = la.get(&key).copied().unwrap_or((0, 0, 0, 0));
                    let acc_r = accrual(b.pr, a.pr, epoch, last.0);
                    let acc_s = accrual(b.ps, a.ps, epoch, last.1);
                    let acc_v = accrual(b.pv, a.pv, epoch, last.2);
                    let acc_o = accrual(b.po, a.po, epoch, last.3);
                    if !epoch {
                        upd.push((key, (acc_r, acc_s, acc_v, acc_o)));
                    }
                    vacc.push((key, acc_v));
                    if !sc.sells() {
                        continue;
                    }
                    let burned = st::MinerBurned::<Runtime>::get(net).to_num::<f64>().clamp(0.0, 1.0);
                    let amount = acc_r as f64 * sc.root
                        + acc_s as f64 * (1.0 - burned) * sc.miners
                        + acc_v as f64 * sc.validators
                        + acc_o as f64 * sc.owner;
                    let amount_f = amount + pend.get(&key).copied().unwrap_or(0.0);
                    accrued.push((key, amount_f));
                    let amount = amount_f as u64;
                    if !do_sell || amount == 0 {
                        continue;
                    }
                    match Sub::swap_alpha_for_tao(net, AlphaBalance::from(amount), TaoBalance::from(0u64), false) {
                        Ok(_) => {
                            // The sold alpha leaves the sellers' stake.
                            st::TotalAlphaStaked::<Runtime>::mutate(net, |s| {
                                *s = AlphaBalance::from(u64::from(*s).saturating_sub(amount))
                            });
                            sold.push((key, amount));
                        }
                        Err(_) => errs += 1,
                    }
                }
            }
            Ok((header, sold, errs, vacc, upd, accrued))
        })??;
        last_acc.extend(upd);
        for (k, a) in accrued {
            pending_sell.insert(k, if do_sell { a - a.floor() } else { a });
        }
        for (k, a) in vacc {
            *val_alpha.entry(k).or_default() += a;
        }
        if !active.is_empty() && i % 360 == 0 {
            chain.run(|| {
                for (idx, mask) in &active {
                    st::LastUpdate::<Runtime>::mutate(*idx, |v| {
                        for (j, m) in mask.iter().enumerate() {
                            if *m {
                                if let Some(x) = v.get_mut(j) {
                                    *x = number as u64;
                                }
                            }
                        }
                    });
                }
            })?;
        }
        chain.commit();
        parent = sim::header_hash(&header);
        if i % 100 == 0 {
            log::debug!(
                "forecast {}: {} blocks in {:.1}s ({:.1} blocks/s), {} node posts",
                res.scenario,
                i,
                t0.elapsed().as_secs_f64(),
                i as f64 / t0.elapsed().as_secs_f64().max(1e-9),
                chain.backend.store.borrow().rpc.as_ref().map(|r| r.stats.snapshot().0).unwrap_or(0)
            );
        }
        res.swap_errors += errs;
        for (k, a) in sold {
            *res.sold_alpha.entry(k).or_default() += a;
        }
        if i % 7200 == 0 && !horizons.contains(&i) {
            let p = chain.run(pools)?;
            res.daily.push(HorizonPoint { blocks: i, block: number, pools: p, validator_alpha: val_alpha.clone() });
        }
        if horizons.contains(&i) {
            let p = chain.run(pools)?;
            let point = HorizonPoint { blocks: i, block: number, pools: p, validator_alpha: val_alpha.clone() };
            if i % 7200 == 0 {
                res.daily.push(point.clone());
            }
            res.points.push(point);
            res.run_s = t0.elapsed().as_secs_f64();
            res.blocks_per_s = i as f64 / res.run_s.max(1e-9);
            progress(&res);
        }
    }
    res.run_s = t0.elapsed().as_secs_f64();
    res.blocks_per_s = max as f64 / res.run_s.max(1e-9);
    Ok(res)
}

/// Development aid (`bench` command): after warming the state with `warm` forecast blocks, time
/// the parts of the block hooks for `blocks` blocks (each part re-run on the block's state and
/// rolled back). Prints milliseconds per block per part.
pub fn bench(store: Store, n: u32, hash_n: H256, warm: u32, blocks: u32) -> Result<(), String> {
    let mut chain = Chain::new(store);
    let mut slot = chain.run_batched(crate::sim::SPEC_ROUNDS, sim::current_slot)?;
    let mut parent = hash_n;
    let mut totals: BTreeMap<&'static str, f64> = BTreeMap::new();
    for i in 1..=(warm + blocks) {
        slot += 1;
        let number = n + i;
        let t = std::time::Instant::now();
        let header = chain.run_batched(crate::sim::SPEC_ROUNDS, || sim::empty_block(number, parent, slot))??;
        let block_ms = t.elapsed().as_secs_f64() * 1e3;
        chain.commit();
        parent = sim::header_hash(&header);
        if i > warm {
            *totals.entry("whole block (Executive)").or_default() += block_ms;
            chain.overlay.start_transaction();
            let parts = chain.run(|| {
                let mut v: Vec<(&'static str, f64)> = Vec::new();
                let mut time = |name: &'static str, f: &mut dyn FnMut()| {
                    let t = std::time::Instant::now();
                    f();
                    v.push((name, t.elapsed().as_secs_f64() * 1e3));
                };
                time("update_registration_prices", &mut || Sub::update_registration_prices_for_networks());
                time("reveal_crv3_commits", &mut || Sub::reveal_crv3_commits());
                time("run_coinbase", &mut || Sub::run_coinbase(Sub::get_block_emission()));
                time("flush_pending_basket_deposits", &mut || {
                    let _ = Sub::flush_pending_basket_deposits_block();
                });
                time("update_moving_prices", &mut || Sub::update_moving_prices());
                time("update_root_prop", &mut || Sub::update_root_prop());
                time("populate_root_coldkey_maps", &mut || Sub::populate_root_coldkey_staking_maps_v2());
                time("snapshot x2 (ours)", &mut || {
                    let s = netuids();
                    let _a: Vec<Snap> = s.iter().map(|x| snap(*x)).collect();
                    let _b: Vec<Snap> = s.iter().map(|x| snap(*x)).collect();
                });
                time("134 sells (ours)", &mut || {
                    for net in netuids() {
                        let _ = Sub::swap_alpha_for_tao(net, AlphaBalance::from(1_000_000u64), TaoBalance::from(0u64), false);
                    }
                });
                v
            })?;
            let _ = chain.overlay.rollback_transaction();
            for (k, ms) in parts {
                *totals.entry(k).or_default() += ms;
            }
        }
    }
    for (k, v) in &totals {
        log::info!("{k:>32}: {:8.2} ms/block", v / blocks as f64);
    }
    Ok(())
}
