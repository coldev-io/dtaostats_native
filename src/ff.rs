//! The fast forecast (`simulate --engine fast --step k`): the same chain state, stepped k blocks at
//! a time. The exact engine (`--engine exact`, the default) runs the runtime's whole block hook in
//! every block; this one runs the chain's own coinbase pieces once per step, with the per-block
//! terms scaled by the step's length.
//!
//! A step of n blocks (t, t+n], n <= k, shortened so that every horizon ends a step:
//! 1. The per-block terms, once, from the state at the step's start, by the chain's own code:
//!    the block emission (calculate_block_emission), its split across subnets
//!    (get_subnet_block_emissions: the moving-price shares) and each subnet's TAO in, alpha in,
//!    alpha out and excess TAO (get_subnet_terms, which caps alpha in at one block's emission).
//!    Each term is then scaled by the number of blocks it covers. The terms are read at the
//!    step's first block, or at the first block of the step on the emission gate bar's grid
//!    (a multiple of EMISSION_BAR_UPDATE_INTERVAL) when there is one, so that the shares refresh
//!    the bar as the chain refreshes it.
//! 2. Per subnet, the accrual of those blocks: the TAO and alpha injection and the chain buy by
//!    the chain's own inject_and_maybe_swap with a credit minted for exactly that TAO, then the
//!    alpha-out split of emit_to_subnets (run_coinbase.rs:289-410) into burn, recycle, owner,
//!    validator, miner, root and gamma, as the chain writes it each block.
//! 3. The epoch, one per step per subnet (rule M): a subnet whose epoch blocks fall in (t, t+n]
//!    is drained once, at the LAST of them (e), on all that is pending up to e: the blocks up to e
//!    accrue first, the drain runs at e, then the rest of the step accrues. The drain is the exact
//!    engine's drain with its corrections: the validator pending is drained into nobody (it stays
//!    outstanding) and recorded for the yield; the miner share withheld by MinerBurned is recycled
//!    or burned and MinerBurned is written from it; root's alpha is sold (root, root-miner) or held
//!    (none); in root-miner the miners' held alpha is sold after root's sale; the owner cut is paid
//!    out (it stays outstanding); the pending gamma alpha is converted as mint_gamma_emission
//!    converts it (sold on d's pool, the TAO buys and burns the target's alpha). The schedule then
//!    moves as the chain moves it: LastEpochBlock
//!    and LastMechansimStepBlock = e, PendingEpochAt = 0, BlocksSinceLastStep = 0.
//! 4. The moving prices, in closed form for n blocks at the step-start spot price p:
//!    m' = p + (m - p) x prod(1 - a_b), a_b the chain's per-block weight (stake_utils.rs:53-90),
//!    and the fast moving price the same way; then the root proportion and the oracle feed, once.
//!
//! What it leaves out, listed in meta.fast.left_out: the per-block cap on epochs (an epoch the
//! chain defers by a block or more is drained at its scheduled block), the gamma conversion's sale
//! floor, purchase ceiling and fee settlement, the hook's other per-block work (registration
//! prices, the basket flush, the root maps), which moves no forecast value, and the epoch
//! consensus: a subnet on Null consensus is drained by the same rule as a Yuma subnet.

use super::*;
use pallet_subtensor::subnets::emission_weights::EmissionIndex;
use subtensor_runtime_common::TaoBalance;

fn to_u64(x: U96F32) -> u64 {
    x.saturating_to_num::<u64>()
}

/// v += x, saturating, as the chain's storage mutations add.
fn add_alpha(v: &mut AlphaBalance, x: u64) {
    *v = AlphaBalance::from(alpha_u64(*v).saturating_add(x));
}

/// The per-block terms of one step, per subnet of the emit set.
struct Terms {
    tao_in: BTreeMap<NetUid, U96F32>,
    alpha_in: BTreeMap<NetUid, U96F32>,
    alpha_out: BTreeMap<NetUid, U96F32>,
    excess: BTreeMap<NetUid, U96F32>,
    root_sell_flag: bool,
}

/// Counts and amounts of a fast run, for meta.fast and the run checks.
#[derive(Default)]
struct Fast {
    steps: u64,
    epochs: u64,
    epochs_merged: u64,
    inject_calls: u64,
    gate_bar_reads: u64,
    gamma_pending_left: u64,
    gamma_converted: u64,
    gamma_failed: u64,
    gamma_alpha_sold: u128,
    root_sold: u64,
    root_sold_rao: u128,
    root_sold_tao_rao: u128,
    root_written_off_rao: u128,
    root_carried: u64,
    miner_sold: u64,
    miner_sold_rao: u128,
    miner_sold_tao_rao: u128,
    miner_carried: u64,
    miner_withheld_rao: u128,
    server_held_rao: u128,
    root_held_rao: u128,
    /// The gamma shares at the start: (subnet, target, share).
    gamma_pairs: Vec<(u16, u16, u64)>,
    errors: Vec<String>,
}

struct FastRun<'a> {
    a: &'a SimArgs,
    p: &'a Plan,
    non_root: Vec<NetUid>,
    mb_bits: BTreeMap<u16, u128>,
    next_epoch: BTreeMap<u16, u64>,
    unsold_r: BTreeMap<u16, u128>,
    unsold_s: BTreeMap<u16, u128>,
    drains_v: Vec<DrainRow>,
    prices: BTreeMap<u32, BTreeMap<u16, f64>>,
    f: Fast,
}

impl FastRun<'_> {
    fn terms(&self) -> Terms {
        let emit = SubtensorModule::get_subnets_to_emit_to(&self.non_root);
        let e1 = SubtensorModule::calculate_block_emission().map(u64::from).unwrap_or(0);
        let em = SubtensorModule::get_subnet_block_emissions(&emit, U96F32::saturating_from_num(e1));
        let root_sell_flag = SubtensorModule::get_network_root_sell_flag(&emit);
        let (tao_in, alpha_in, alpha_out, excess) = SubtensorModule::get_subnet_terms(&em);
        Terms { tao_in, alpha_in, alpha_out, excess, root_sell_flag }
    }

    /// nb blocks of subnet d's coinbase at the step's terms: the injection and chain buy, then the
    /// alpha-out split (run_coinbase.rs:289-410 with alpha_out_i = nb x the per-block amount).
    fn accrue(&mut self, d: NetUid, nb: u64, tm: &Terms) {
        use pallet_subtensor::{
            PendingGammaEmission, PendingOwnerCut, PendingRootAlphaDivs, PendingServerEmission, PendingValidatorEmission,
            SubnetAlphaOutEmission, SubnetGammaEmission, SubnetOwnerCutAccrued,
        };
        if nb == 0 || !tm.alpha_out.contains_key(&d) {
            return;
        }
        let s = U96F32::saturating_from_num(nb);
        let zero = U96F32::saturating_from_num(0);
        let get = |m: &BTreeMap<NetUid, U96F32>| m.get(&d).copied().unwrap_or(zero).saturating_mul(s);
        let (ti, ai, ex, ao) = (get(&tm.tao_in), get(&tm.alpha_in), get(&tm.excess), get(&tm.alpha_out));
        let credit = SubtensorModule::mint_tao(TaoBalance::from(to_u64(ti).saturating_add(to_u64(ex))).into());
        let one = |v: U96F32| BTreeMap::from([(d, v)]);
        SubtensorModule::inject_and_maybe_swap(&[d], &one(ti), &one(ai), &one(ex), credit);
        self.f.inject_calls += 1;

        let per_block = tm.alpha_out.get(&d).copied().unwrap_or(zero);
        SubnetAlphaOutEmission::<Runtime>::insert(d, AlphaBalance::from(to_u64(per_block)));
        SubtensorModule::resolve_to_alpha_out(SubtensorModule::mint_alpha(d, AlphaBalance::from(to_u64(ao))));
        let weights = SubtensorModule::get_subnet_emission_weights(d);
        let share = |i: EmissionIndex| ao.saturating_mul(SubtensorModule::emission_weight_to_fixed(weights.get(i as usize).copied().unwrap_or(0)));
        let burn = share(EmissionIndex::Burn);
        if burn > zero {
            SubtensorModule::burn_subnet_alpha(d, AlphaBalance::from(to_u64(burn)));
        }
        let recycle = share(EmissionIndex::Recycle);
        if recycle > zero {
            SubtensorModule::recycle_subnet_alpha(d, AlphaBalance::from(to_u64(recycle)));
        }
        let owner = share(EmissionIndex::Owner);
        if owner > zero {
            let o = to_u64(owner);
            PendingOwnerCut::<Runtime>::mutate(d, |v| add_alpha(v, o));
            SubnetOwnerCutAccrued::<Runtime>::mutate(d, |v| add_alpha(v, o));
        }
        let total_validator = share(EmissionIndex::Validator);
        let server = share(EmissionIndex::Miner);
        let root_alpha = ao.saturating_mul(SubtensorModule::get_root_emission_share(d)).min(total_validator);
        let validator = total_validator.saturating_sub(root_alpha);
        PendingServerEmission::<Runtime>::mutate(d, |v| add_alpha(v, to_u64(server)));
        let gamma_share = SubnetGammaEmission::<Runtime>::get(d).iter().fold(0u64, |acc, (_, x)| acc.saturating_add(*x));
        if gamma_share > 0 {
            let g = ao.saturating_mul(SubtensorModule::emission_weight_to_fixed(gamma_share));
            PendingGammaEmission::<Runtime>::mutate(d, |v| add_alpha(v, to_u64(g)));
        }
        PendingValidatorEmission::<Runtime>::mutate(d, |v| add_alpha(v, to_u64(validator)));
        if tm.root_sell_flag {
            PendingRootAlphaDivs::<Runtime>::mutate(d, |v| add_alpha(v, to_u64(root_alpha)));
        } else {
            SubtensorModule::recycle_subnet_alpha(d, AlphaBalance::from(to_u64(root_alpha)));
        }
    }

    /// The drain of subnet d at its epoch block e (rule M): the exact engine's drain with its
    /// corrections, on everything pending up to e.
    fn drain(&mut self, d: NetUid, e: u64) {
        use pallet_subtensor::{
            BlocksSinceLastStep, LastEpochBlock, LastMechansimStepBlock, PendingEpochAt, PendingGammaEmission, PendingOwnerCut,
            PendingRootAlphaDivs, PendingServerEmission, PendingValidatorEmission, SubnetEpochIndex,
        };
        let n = u16::from(d);
        let take = alpha_u64;
        frame_system::Pallet::<Runtime>::set_block_number(u32::try_from(e).unwrap_or(u32::MAX));

        // Validator: drained into nobody; it stays outstanding. Recorded for the yield.
        let v = take(PendingValidatorEmission::<Runtime>::take(d));
        self.drains_v.push(DrainRow { block: u32::try_from(e).unwrap_or(u32::MAX), netuid: n, drained_rao: v });

        // Server: the withheld share recycled or burned, MinerBurned written from it.
        let bucket = take(PendingServerEmission::<Runtime>::take(d));
        let bits = self.mb_bits.get(&n).copied().unwrap_or(0);
        let x = match miner_burn_amount(bits, bucket) {
            Ok(x) => x,
            Err(err) => {
                self.f.errors.push(format!("block {e} netuid {n}: the withheld share: {err}"));
                0
            }
        };
        let mb = U96F32::saturating_from_num(x).checked_div(U96F32::saturating_from_num(bucket)).unwrap_or_else(|| U96F32::saturating_from_num(0));
        pallet_subtensor::MinerBurned::<Runtime>::insert(d, mb);
        self.mb_bits.insert(n, mb.to_bits());
        match self.p.disposal.get(&n) {
            Some(Disposal::Recycle) => SubtensorModule::recycle_subnet_alpha(d, AlphaBalance::from(x)),
            _ => SubtensorModule::burn_subnet_alpha(d, AlphaBalance::from(x)),
        }
        self.f.miner_withheld_rao += u128::from(x);
        let kept = u128::from(bucket - x.min(bucket));
        if self.a.scenario == Scenario::RootMiner {
            *self.unsold_s.entry(n).or_default() += kept;
        } else {
            self.f.server_held_rao += kept;
        }

        // Root: sold at the drain (root, root-miner), else held.
        let r = u128::from(take(PendingRootAlphaDivs::<Runtime>::take(d)));
        if self.a.scenario.root_sells() {
            let lot = r + self.unsold_r.remove(&n).unwrap_or(0);
            if lot > 0 {
                let lot64 = u64::try_from(lot).unwrap_or(u64::MAX);
                let terminal: sp_runtime::DispatchError = pallet_subtensor_swap::Error::<Runtime>::ReservesTooLow.into();
                match root_sell(d, lot64) {
                    Ok(tao) => {
                        use sp_runtime::Saturating as _;
                        let t = TaoBalance::from(tao);
                        pallet_subtensor::SubnetRootSellTao::<Runtime>::mutate(d, |v| *v = (*v).saturating_add(t));
                        pallet_subtensor::SubnetTAO::<Runtime>::mutate(NetUid::ROOT, |v| *v = (*v).saturating_add(t));
                        pallet_subtensor::SubnetAlphaOut::<Runtime>::mutate(NetUid::ROOT, |v| *v = AlphaBalance::from(alpha_u64(*v).saturating_add(tao)));
                        pallet_subtensor::TotalStake::<Runtime>::mutate(|v| *v = (*v).saturating_add(t));
                        self.f.root_sold += 1;
                        self.f.root_sold_rao += lot;
                        self.f.root_sold_tao_rao += u128::from(tao);
                    }
                    Err(e) if e == terminal => {
                        SubtensorModule::burn_subnet_alpha(d, AlphaBalance::from(lot64));
                        self.f.root_written_off_rao += lot;
                    }
                    Err(_) => {
                        *self.unsold_r.entry(n).or_default() += lot;
                        self.f.root_carried += 1;
                    }
                }
            }
        } else {
            self.f.root_held_rao += r;
        }

        // Miners (root-miner): their held alpha sold after root's sale.
        if self.a.scenario == Scenario::RootMiner {
            let lot = self.unsold_s.remove(&n).unwrap_or(0);
            if lot > 0 {
                match miner_sell(d, u64::try_from(lot).unwrap_or(u64::MAX)) {
                    Ok((tao, sold)) => {
                        let sold = u128::from(sold);
                        if lot > sold {
                            *self.unsold_s.entry(n).or_default() += lot - sold;
                            self.f.miner_carried += 1;
                        }
                        self.f.miner_sold += 1;
                        self.f.miner_sold_rao += sold;
                        self.f.miner_sold_tao_rao += u128::from(tao);
                    }
                    Err(_) => {
                        *self.unsold_s.entry(n).or_default() += lot;
                        self.f.miner_carried += 1;
                    }
                }
            }
        }

        // The owner cut is paid out (it stays outstanding).
        PendingOwnerCut::<Runtime>::remove(d);
        self.gamma(d);
        if alpha_u64(PendingGammaEmission::<Runtime>::get(d)) > 0 {
            self.f.gamma_pending_left += 1;
        }
        LastEpochBlock::<Runtime>::insert(d, e);
        PendingEpochAt::<Runtime>::insert(d, 0);
        SubnetEpochIndex::<Runtime>::mutate(d, |i| *i = i.saturating_add(1));
        LastMechansimStepBlock::<Runtime>::insert(d, e);
        BlocksSinceLastStep::<Runtime>::insert(d, 0);
        self.f.epochs += 1;
    }

    /// The gamma conversion at d's drain, as the chain's mint_gamma_emission does it
    /// (subnets/gamma.rs:306-400, crate-private, so built from its pub pieces): the pending gamma
    /// alpha is allotted to d's gamma shares in proportion (the remainder stays pending); each
    /// share's alpha is sold on d's pool (fees on), recorded as a TAO outflow, and the TAO moves to
    /// the target's subnet account, buys the target's alpha (fees on, recorded as an inflow) and
    /// that alpha is burned. Left out: the sale floor and the purchase ceiling (the chain sells
    /// only as much as they allow and keeps the rest), the block author's fee settlement and the
    /// gamma deposit, which moves no price. All or nothing per share: a failure keeps its alpha.
    fn gamma(&mut self, d: NetUid) {
        use frame_support::storage::{TransactionOutcome, with_transaction};
        use pallet_subtensor::{PendingGammaEmission, SubnetGammaEmission, UnconvertedGammaEmission};
        let shares = SubnetGammaEmission::<Runtime>::get(d);
        let total = shares.iter().fold(0u64, |acc, (_, x)| acc.saturating_add(*x));
        let pending = alpha_u64(PendingGammaEmission::<Runtime>::get(d));
        if pending == 0 || total == 0 {
            return;
        }
        let mut allotted = 0u64;
        for (target, share) in shares.iter() {
            let alpha = u64::try_from(u128::from(pending) * u128::from(*share) / u128::from(total)).unwrap_or(u64::MAX);
            UnconvertedGammaEmission::<Runtime>::mutate(d, *target, |v| add_alpha(v, alpha));
            allotted = allotted.saturating_add(alpha);
        }
        PendingGammaEmission::<Runtime>::insert(d, AlphaBalance::from(pending.saturating_sub(allotted)));
        for (target, _) in shares.iter() {
            let target = *target;
            let un = alpha_u64(UnconvertedGammaEmission::<Runtime>::get(d, target));
            if un == 0 {
                continue;
            }
            let r = with_transaction(|| {
                let r = (|| -> Result<u64, sp_runtime::DispatchError> {
                    let sale = SubtensorModule::swap_alpha_for_tao(d, AlphaBalance::from(un), TaoBalance::from(1_000u64), false)?;
                    let sold = alpha_u64(sale.amount_paid_in).saturating_add(alpha_u64(sale.fee_paid));
                    let tao = sale.amount_paid_out;
                    SubtensorModule::record_tao_outflow(d, tao);
                    let to = SubtensorModule::get_subnet_account_id(target).ok_or(pallet_subtensor::Error::<Runtime>::SubnetNotExists)?;
                    SubtensorModule::transfer_tao_from_subnet(d, &to, tao)?;
                    let buy = SubtensorModule::swap_tao_for_alpha(target, tao, TaoBalance::from(1_000_000_000_000_000u64), false)?;
                    SubtensorModule::record_tao_inflow(target, buy.amount_paid_in);
                    SubtensorModule::burn_subnet_alpha(target, buy.amount_paid_out);
                    Ok(sold)
                })();
                match r {
                    Ok(x) => TransactionOutcome::Commit(Ok(x)),
                    Err(e) => TransactionOutcome::Rollback(Err(e)),
                }
            });
            match r {
                Ok(sold) => {
                    let rest = un.saturating_sub(sold);
                    if rest == 0 {
                        UnconvertedGammaEmission::<Runtime>::remove(d, target);
                    } else {
                        UnconvertedGammaEmission::<Runtime>::insert(d, target, AlphaBalance::from(rest));
                    }
                    self.f.gamma_converted += 1;
                    self.f.gamma_alpha_sold += u128::from(sold);
                }
                Err(_) => self.f.gamma_failed += 1,
            }
        }
    }

    /// The moving prices after n blocks at the step-start spot prices `spot` (stake_utils.rs:53-120,
    /// in closed form: every block moves the gap to a constant price by the same factor).
    fn move_prices(&mut self, t: u64, n: u64, spot: &BTreeMap<NetUid, f64>) {
        use pallet_subtensor::{EMAPriceHalvingBlocks, FirstEmissionBlockNumber, SubnetFastMovingPrice, SubnetMechanism, SubnetMovingAlpha, SubnetMovingPrice};
        use substrate_fixed::types::{I96F32, U64F64};
        let sma: f64 = SubnetMovingAlpha::<Runtime>::get().to_num::<f64>();
        let w_fast = std::f64::consts::LN_2 / (pallet_subtensor::BASKET_FAST_EMA_HALF_LIFE_BLOCKS.max(1) as f64);
        let keep_fast = (1.0 - w_fast).powf(n as f64);
        for &d in &self.non_root {
            if SubnetMechanism::<Runtime>::get(d) != 1 {
                continue;
            }
            let p = spot.get(&d).copied().unwrap_or(0.0);
            if let Some(first) = FirstEmissionBlockNumber::<Runtime>::get(d) {
                let start_call = first.saturating_sub(1) as f64;
                let h = EMAPriceHalvingBlocks::<Runtime>::get(d) as f64;
                let mut keep = 1.0f64;
                for blk in t + 1..=t + n {
                    let b = (blk as f64 - start_call).max(0.0);
                    keep *= 1.0 - sma * (b / (b + h));
                }
                let m = SubnetMovingPrice::<Runtime>::get(d).to_num::<f64>();
                let pc = p.min(1.0);
                SubnetMovingPrice::<Runtime>::insert(d, I96F32::saturating_from_num(pc + (m - pc) * keep));
            }
            let fast = SubnetFastMovingPrice::<Runtime>::get(d).map(|f| f.to_num::<f64>()).unwrap_or(p);
            SubnetFastMovingPrice::<Runtime>::insert(d, U64F64::saturating_from_num((p + (fast - p) * keep_fast).max(0.0)));
        }
    }

    /// One step of n blocks after block t.
    fn step(&mut self, t: u64, n: u64) {
        frame_system::Pallet::<Runtime>::set_block_number(u32::try_from(t + 1).unwrap_or(u32::MAX));
        let spot: BTreeMap<NetUid, f64> =
            self.non_root.iter().map(|d| (*d, node_subtensor_runtime::Swap::current_price(*d).to_num::<f64>())).collect();
        // The emission gate bar (EmissionGateBar): the chain's get_shares refreshes it only at a block
        // that is a multiple of EMISSION_BAR_UPDATE_INTERVAL (subnet_emissions.rs:415-450). Read at
        // block t + 1 alone, the terms would never meet such a block when t + 1 is off that grid,
        // and the bar would stay at the seed's value. So when the step holds one, the terms are read
        // at the first of them: the bar is refreshed once per step, from the step-start state.
        let iv = SubtensorModule::EMISSION_BAR_UPDATE_INTERVAL.max(1);
        let bar_block = (t + 1).div_ceil(iv) * iv;
        if bar_block <= t + n {
            frame_system::Pallet::<Runtime>::set_block_number(u32::try_from(bar_block).unwrap_or(u32::MAX));
            self.f.gate_bar_reads += 1;
        }
        let tm = self.terms();
        frame_system::Pallet::<Runtime>::set_block_number(u32::try_from(t + 1).unwrap_or(u32::MAX));
        let end = t + n;
        let subnets = self.non_root.clone();
        for d in subnets {
            let du = u16::from(d);
            // The epoch blocks of d in (t, t+n]: rule M drains once, at the last of them.
            let mut e_last = None;
            if let Some(&first) = self.next_epoch.get(&du) {
                if first <= end {
                    let tempo = u64::from(SubtensorModule::get_tempo(d)).max(1);
                    let m = (end - first) / tempo;
                    let last = first + m * tempo;
                    self.f.epochs_merged += m;
                    e_last = Some(last.max(t + 1));
                    self.next_epoch.insert(du, last + tempo);
                }
            }
            match e_last {
                Some(e) => {
                    frame_system::Pallet::<Runtime>::set_block_number(u32::try_from(t + 1).unwrap_or(u32::MAX));
                    self.accrue(d, e - t, &tm);
                    self.drain(d, e);
                    frame_system::Pallet::<Runtime>::set_block_number(u32::try_from((e + 1).min(end)).unwrap_or(u32::MAX));
                    self.accrue(d, end - e, &tm);
                }
                None => self.accrue(d, n, &tm),
            }
        }
        frame_system::Pallet::<Runtime>::set_block_number(u32::try_from(end).unwrap_or(u32::MAX));
        self.move_prices(t, n, &spot);
        SubtensorModule::update_root_prop();
        if self.a.oracle == Oracle::Maintained {
            if let Some(fh) = self.p.feed_h {
                let st = pallet_subtensor::TaoUsdPrice::<Runtime>::get().map(|s| Feed { accepted: s.accepted, feed: s.feed, fed_at: s.fed_at });
                match st.map(|s| feed_transition(&s, end, fh.feed)) {
                    Some(Ok(x)) => pallet_subtensor::TaoUsdPrice::<Runtime>::put(pallet_subtensor::TaoUsdPriceState {
                        accepted: x.accepted,
                        feed: x.feed,
                        fed_at: x.fed_at,
                    }),
                    Some(Err(e)) => self.f.errors.push(format!("block {end}: the oracle write: {e}")),
                    None => self.f.errors.push(format!("block {end}: the TAO/USD record is gone")),
                }
            }
        }
        self.f.steps += 1;
    }
}

fn meta(a: &SimArgs, p: &Plan, f: &Fast, hs: &[u32], complete: bool, blocks_run: u32, sim_s: f64, shas: &[String; 3]) -> Value {
    let v = &node_subtensor_runtime::VERSION;
    json!({
        "complete": complete,
        "run_checks_pending": [],
        "sim_block": p.b0,
        "horizons": hs,
        "blocks": a.blocks,
        "blocks_run": blocks_run,
        "sim_s": (sim_s * 1000.0).round() / 1000.0,
        "scenario": a.scenario.name(),
        "engine": "fast",
        "step_k": a.step,
        "oracle": if a.oracle == Oracle::Maintained { "maintained" } else { "frozen" },
        "spec_version": v.spec_version,
        "seed_sha12": shas[0],
        "decls_sha12": shas[1],
        "bin_sha12": shas[2],
        "fast": {
            "steps": f.steps,
            "epochs_drained": f.epochs,
            "epoch_blocks_merged": f.epochs_merged,
            "inject_calls": f.inject_calls,
            "gate_bar_reads": f.gate_bar_reads,
            "gamma_pending_left": f.gamma_pending_left,
            "gamma_shares_converted": f.gamma_converted,
            "gamma_shares_failed": f.gamma_failed,
            "gamma_alpha_sold": f.gamma_alpha_sold.to_string(),
            "gamma_shares_at_start": f.gamma_pairs,
            "root_lots_sold": f.root_sold,
            "root_alpha_sold": f.root_sold_rao.to_string(),
            "root_tao_received": f.root_sold_tao_rao.to_string(),
            "root_alpha_written_off": f.root_written_off_rao.to_string(),
            "root_lots_carried": f.root_carried,
            "miner_lots_sold": f.miner_sold,
            "miner_alpha_sold": f.miner_sold_rao.to_string(),
            "miner_tao_received": f.miner_sold_tao_rao.to_string(),
            "miner_lots_carried": f.miner_carried,
            "miner_alpha_withheld": f.miner_withheld_rao.to_string(),
            "server_alpha_held": f.server_held_rao.to_string(),
            "root_alpha_held": f.root_held_rao.to_string(),
            "left_out": [
                "the per-block cap on epochs: a deferred epoch is drained at its scheduled block",
                "in the gamma conversion: the sale floor, the purchase ceiling and the author fee settlement",
                "the block hook's other work (registration prices, the basket flush, the root maps), which moves no forecast value",
                "the epoch consensus: a subnet on Null consensus (SubnetEpochConsensus) is drained by the same rule as a Yuma subnet; the chain's non-Yuma epoch rules are not modelled"
            ],
        },
    })
}

fn result(a: &SimArgs, p: &Plan, r: &FastRun, hs: &[u32], complete: bool, blocks_run: u32, sim_s: f64, shas: &[String; 3]) -> Vec<u8> {
    let cells = readout(p.b0, hs, &p.s0, &r.drains_v, &r.prices);
    let mut top = Map::new();
    top.insert("meta".into(), meta(a, p, &r.f, hs, complete, blocks_run, sim_s, shas));
    top.insert("subnets".into(), subnets_json(&cells, a.scenario.name()));
    let mut s = serde_json::to_string(&Value::Object(top)).expect("result json");
    s.push('\n');
    s.into_bytes()
}

/// The fast run, on the seeded state; writes the upto files, the drain log, the step CSV and the
/// final file, then exits (0, or 3 when a check failed).
#[allow(clippy::too_many_arguments)]
pub(super) fn run(a: &SimArgs, p: &Plan, ext: &mut sp_io::TestExternalities, label: &str, outd: &Path, shas: [String; 3], t_all: Instant, non_root: &[u16]) -> ! {
    let mut dlog = std::io::BufWriter::new(crate::open_new(&outd.join(format!("sim-{label}-drains.csv"))));
    writeln!(dlog, "block,netuid,item,drained_rao").expect("drain log header");
    let mut csv = std::io::BufWriter::new(crate::open_new(&outd.join(format!("sim-{label}-blocks.csv"))));
    writeln!(csv, "step_start,blocks,us,epochs_drained").expect("csv header");
    let b0 = u64::from(p.b0);
    let end = b0 + u64::from(a.blocks);
    let mut r = FastRun {
        a,
        p,
        non_root: non_root.iter().map(|n| NetUid::from(*n)).collect(),
        mb_bits: p.mb_bits.clone(),
        next_epoch: BTreeMap::new(),
        unsold_r: BTreeMap::new(),
        unsold_s: BTreeMap::new(),
        drains_v: Vec::new(),
        prices: BTreeMap::from([(p.b0, p.p_b.clone())]),
        f: Fast::default(),
    };
    let t_loop = Instant::now();
    let mut written = Vec::new();
    ext.execute_with(|| {
        for &n in non_root {
            if let Some(e) = SubtensorModule::get_next_epoch_start_block(NetUid::from(n)) {
                r.next_epoch.insert(n, e.max(b0 + 1));
            }
            for (target, share) in pallet_subtensor::SubnetGammaEmission::<Runtime>::get(NetUid::from(n)).iter() {
                r.f.gamma_pairs.push((n, u16::from(*target), *share));
            }
        }
        let k = u64::from(a.step.max(1));
        let mut t = b0;
        let mut next_h = 0usize;
        while t < end {
            let h_block = a.horizons.get(next_h).map(|h| b0 + u64::from(*h)).unwrap_or(end);
            let n = k.min(h_block - t).min(end - t);
            let (e0, c0) = (r.f.epochs, Instant::now());
            r.step(t, n);
            t += n;
            writeln!(csv, "{},{n},{},{}", t - n + 1, c0.elapsed().as_micros(), r.f.epochs - e0).expect("csv row");
            if t == h_block && next_h < a.horizons.len() {
                let tb = u32::try_from(t).expect("u32 block");
                r.prices.insert(tb, spot_prices(&p.emit));
                next_h += 1;
                let hs = &a.horizons[..next_h];
                let body = result(a, p, &r, hs, false, tb - p.b0, t_all.elapsed().as_secs_f64(), &shas);
                let path = outd.join(format!("sim-{label}.upto-{}.json", a.horizons[next_h - 1]));
                write_atomic(&path, &body);
                written.push(format!("INFO checkpoint horizon={} block={t} s={:.3} file={} sha12={}", a.horizons[next_h - 1], t_all.elapsed().as_secs_f64(), path.display(), crate::sha12(&body)));
            }
        }
    });
    for line in &written {
        println!("{line}");
    }
    for d in &r.drains_v {
        writeln!(dlog, "{},{},validator,{}", d.block, d.netuid, d.drained_rao).expect("drain log row");
    }
    dlog.flush().expect("drain log flush");
    csv.flush().expect("csv flush");
    let loop_s = t_loop.elapsed().as_secs_f64();
    if !r.f.errors.is_empty() {
        for e in r.f.errors.iter().take(20) {
            eprintln!("ERROR {e}");
        }
        eprintln!("ERROR the fast run found {} problem(s); no final file (exit 3)", r.f.errors.len());
        std::process::exit(3);
    }
    let body = result(a, p, &r, &a.horizons, true, a.blocks, t_all.elapsed().as_secs_f64(), &shas);
    let final_path = outd.join(format!("sim-{label}.json"));
    write_atomic(&final_path, &body);
    println!(
        "INFO simulate done engine=fast step={} steps={} epochs={} loop_s={loop_s:.3} s={:.3} file={} sha12={}",
        a.step,
        r.f.steps,
        r.f.epochs,
        t_all.elapsed().as_secs_f64(),
        final_path.display(),
        crate::sha12(&body)
    );
    std::process::exit(0)
}
