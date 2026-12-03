//! The emission terms of block B+1 from the state at B (step mode only): each subnet's TAO
//! emission and the split of its alpha_out (etao), taken from the runtime's own public functions.
//!
//! They are computed on the seed state at block B+1 (System::initialize as the step does it),
//! inside a storage transaction that is rolled back before the step, with the runtime log off, so
//! the replayed step, its log and its candidate do not change. The step then checks them against
//! the hook it replays (the guards):
//!   - the hook's own debug lines (run_coinbase.rs:33-35, :50, :55-56) must equal the same lines
//!     made from our values: the block number and emission, the emit set, the emissions map;
//!   - each emit-set subnet's alpha_out, floored, must equal SubnetAlphaOutEmission at B+1
//!     (run_coinbase.rs:313-314);
//!   - its owner, validator and miner parts, unfloored, must equal the hook's owner_cut_i,
//!     total_validator_alpha and pending_server_alpha lines (run_coinbase.rs:346, :361-362), three per
//!     emit-set subnet in emit order. The burn, recycle and gamma parts have no hook line: they are
//!     checked only through alpha_out.
//! A failed line check nulls every value; a failed alpha_out or part check nulls that subnet's etao,
//! and a wrong count of part lines every etao. Each null carries its reason. No value is ever
//! guessed, and no value is ever taken from a log line.
//!
//! tao_emission_rao: the subnet's entry of get_subnet_block_emissions (subnet_emissions.rs:34-75)
//! for the block emission of get_block_emission (block_emission.rs:21-29) and the emit set of
//! get_subnets_to_emit_to (subnet_emissions.rs:21-32), floored to rao.
//! etao_rao: alpha_out from get_subnet_terms (run_coinbase.rs:233-283) times
//! emission_weight_to_fixed of each slot of the subnet's emission weights (burn, recycle, owner,
//! validator: the whole slot, before root's part; miner) and of its gamma shares summed
//! (SubnetGammaEmission), each floored to rao (run_coinbase.rs:316-392). A subnet outside the emit
//! set gets nothing from the hook: 0 everywhere.
//!
//! The two inputs of the observed yields:
//! validator_pending_rao (a): what the hook's emit_to_subnets (run_coinbase.rs:289-408) adds to
//! the subnet's PendingValidatorEmission: the validator slot less root's part, floored
//! (run_coinbase.rs:359-396). It is taken by running emit_to_subnets itself, with the block's
//! credit and get_network_root_sell_flag, in the same rolled-back transaction, after the values
//! above: PendingValidatorEmission after it less before it. Its guard: the hook logs
//! "pending_validator_alpha: <U96F32>" once per emit-set subnet (run_coinbase.rs:376), in the order
//! of the emit set; the whole part of each line must equal a. A failed guard nulls a.
//! stake_base_rao (S0): the staked alpha base at B, read from the seed state: SubnetAlphaOut less
//! SubnetProtocolAlpha, AlphaAssets.AlphaBurned, the five pending amounts (PendingOwnerCut,
//! PendingServerEmission, PendingGammaEmission, PendingValidatorEmission, PendingRootAlphaDivs)
//! and the gamma the subnet has allotted to other subnets and not yet converted
//! (UnconvertedGammaEmission of the subnet, summed over its targets). It can be 0 or below.
//!
//! emission_share_bits and gate_bits (U64F64 bits): the share code the hook runs is private to the
//! runtime crate, so mod port below is a line-for-line port of it from the pinned source
//! (pallets/subtensor/src/coinbase/subnet_emissions.rs), run on the same state at B+1 before
//! get_subnet_block_emissions, reading storage only. The share is the one after the gate and the
//! enable switch; the gate is the Hill factor of a subnet whose share before the gate is above 0
//! (none when the bar is 0). Its guards: the hook's own line "Subnet emission shares = {shares:?}"
//! (subnet_emissions.rs:41) must equal the port's shares before the enable switch, and the block
//! emission times each final share must give get_subnet_block_emissions' entry exactly
//! (subnet_emissions.rs:72-73). A failed guard nulls both keys on every row.

use frame_support::traits::Imbalance as _;
use node_subtensor_runtime::{Runtime, SubtensorModule, System};
use pallet_subtensor as st;
use serde_json::{Map, Value, json};
use sp_consensus_aura::{AURA_ENGINE_ID, Slot};
use sp_core::H256;
use sp_runtime::{Digest, DigestItem};
use std::collections::BTreeMap;
use std::sync::Mutex;
use std::sync::atomic::AtomicBool;
use std::time::Instant;
use substrate_fixed::types::U96F32;
use subtensor_runtime_common::{AlphaBalance, NetUid};

use codec::Encode;

/// The etao parts, in the Python program's order.
pub const ETAO_PARTS: [&str; 6] = ["burn", "recycle", "owner", "validator", "miner", "gamma"];

/// The starts of the hook's debug lines that the guards compare.
const BLOCK_LINE: &str = "Running coinbase for block ";
const EMIT_LINE: &str = "Subnets to emit to: ";
const EMISSIONS_LINE: &str = "Subnet emissions: ";
const PVA_LINE: &str = "pending_validator_alpha: ";
const SHARES_LINE: &str = "Subnet emission shares = ";
/// The three etao parts the hook logs for each emit-set subnet, in its order (run_coinbase.rs:346,
/// :361-362): the owner, validator and miner slots, unfloored.
const PART_LINES: [&str; 3] = ["owner_cut_i: ", "total_validator_alpha: ", "pending_server_alpha: "];

/// On while the step runs: the runtime logger hands each record's text to capture_line.
pub static CAPTURE: AtomicBool = AtomicBool::new(false);
static CAPTURED: Mutex<Vec<String>> = Mutex::new(Vec::new());

/// Keep one runtime log line if it is one of the hook lines the guards compare.
pub fn capture_line(text: String) {
    if [BLOCK_LINE, EMIT_LINE, EMISSIONS_LINE, PVA_LINE, SHARES_LINE].iter().chain(&PART_LINES).any(|p| text.starts_with(p)) {
        if let Ok(mut g) = CAPTURED.lock() {
            g.push(text);
        }
    }
}

fn take_captured() -> Vec<String> {
    CAPTURED.lock().map(|mut g| std::mem::take(&mut *g)).unwrap_or_default()
}

/// The values computed before the step, and the hook lines they predict.
#[derive(Default)]
pub struct Pre {
    pub block_b1: u32,
    pub emission_rao: u64,
    pub emit: Vec<u16>,
    pub tao_rao: BTreeMap<u16, u64>,
    pub alpha_out_rao: BTreeMap<u16, u64>,
    pub etao_rao: BTreeMap<u16, [u64; 6]>,
    /// The hook lines our owner, validator and miner parts predict, per emit-set subnet.
    pub part_lines: BTreeMap<u16, [String; 3]>,
    pub want_lines: [(&'static str, String); 3],
    /// S0 at B of every subnet but root.
    pub base_rao: BTreeMap<u16, i128>,
    /// a: what emit_to_subnets adds to PendingValidatorEmission, per emit-set subnet.
    pub vpend_rao: BTreeMap<u16, u64>,
    pub secs: f64,
    pub failed: Option<String>,
    /// Why a is not there, when only its part of the computation failed.
    pub vpend_failed: Option<String>,
    /// The ported share after the gate and the enable switch, per emit-set subnet (U64F64 bits).
    pub share_bits: BTreeMap<u16, u128>,
    /// The ported gate factor of each gated emit-set subnet (U64F64 bits).
    pub gate_bits: BTreeMap<u16, u128>,
    /// The hook line the port predicts, "Subnet emission shares = {shares:?}".
    pub want_shares_line: String,
    /// Why the share and gate are not there: the port failed, or its emissions are not the hook's.
    pub share_failed: Option<String>,
}

/// Line-for-line ports of the private share code of pallets/subtensor/src/coinbase/
/// subnet_emissions.rs at the pinned rev (line numbers below are that file's), with
/// FixedExt::safe_div of primitives/safe-math/src/lib.rs:222-224. They read storage only: the bar
/// that maybe_update_emission_gate_bar would store is returned instead, and apply_emission_gate
/// takes it and returns each subnet's gate factor besides gating the shares in place.
mod port {
    use super::*;
    use substrate_fixed::transcendental::{exp, ln};
    use substrate_fixed::types::{I32F32, U64F64};

    /// FixedExt::safe_div.
    fn safe_div(a: U64F64, b: U64F64) -> U64F64 {
        a.checked_div(b).unwrap_or_default()
    }

    /// safe_pow (:181-194).
    pub fn safe_pow(val: U64F64, p: U64F64) -> U64F64 {
        // If val is too low so that ln(val) doesn't fit I32F32::MIN,
        // return 0 from the function
        let zero = U64F64::saturating_from_num(0);
        let i32f32_max = I32F32::saturating_from_num(i32::MAX);
        if let Ok(val_ln) = ln(I32F32::saturating_from_num(val)) {
            // If exp doesn't fit, do the best we can - max out on I32F32::MAX
            U64F64::saturating_from_num(I32F32::saturating_from_num(
                exp(I32F32::saturating_from_num(p).saturating_mul(val_ln)).unwrap_or(i32f32_max),
            ))
        } else {
            zero
        }
    }

    /// get_shares_price_ema (:513-538).
    fn get_shares_price_ema(subnets_to_emit_to: &[NetUid]) -> BTreeMap<NetUid, U64F64> {
        let total_moving_prices = subnets_to_emit_to
            .iter()
            .map(|netuid| U64F64::saturating_from_num(SubtensorModule::get_moving_alpha_price(*netuid)))
            .fold(U64F64::saturating_from_num(0.0), |acc, ema| acc.saturating_add(ema));
        subnets_to_emit_to
            .iter()
            .map(|netuid| {
                let moving_price = U64F64::saturating_from_num(SubtensorModule::get_moving_alpha_price(*netuid));
                let share = moving_price.checked_div(total_moving_prices).unwrap_or(U64F64::saturating_from_num(0));
                (*netuid, share)
            })
            .collect::<BTreeMap<NetUid, U64F64>>()
    }

    /// scale_price_shares_by_miner_burn (:366-394).
    fn scale_price_shares_by_miner_burn(price_shares: BTreeMap<NetUid, U64F64>) -> BTreeMap<NetUid, U64F64> {
        let zero = U64F64::saturating_from_num(0);
        let one = U64F64::saturating_from_num(1);
        let weighted: BTreeMap<NetUid, U64F64> = price_shares
            .iter()
            .map(|(netuid, share)| {
                let burned = U64F64::saturating_from_num(st::MinerBurned::<Runtime>::get(netuid)).min(one);
                let factor = one.saturating_sub(burned);
                (*netuid, share.saturating_mul(factor))
            })
            .collect();
        let total_weight = weighted.values().copied().fold(zero, |acc, weight| acc.saturating_add(weight));
        if total_weight > zero {
            weighted.into_iter().map(|(netuid, weight)| (netuid, safe_div(weight, total_weight))).collect()
        } else {
            price_shares
        }
    }

    /// maybe_update_emission_gate_bar (:415-457): the bar apply_emission_gate then reads, which is
    /// the new theta when the update is due (or no bar is set) and theta is above 0, else the bar in
    /// storage.
    pub fn gate_bar(shares: &BTreeMap<NetUid, U64F64>) -> U64F64 {
        let zero = U64F64::saturating_from_num(0);
        let current_bar = st::EmissionGateBar::<Runtime>::get();
        let block = SubtensorModule::get_current_block_as_u64();
        let update_due = block.checked_rem(SubtensorModule::EMISSION_BAR_UPDATE_INTERVAL).unwrap_or_default() == 0;
        if current_bar > zero && !update_due {
            return current_bar;
        }
        let mut sorted: Vec<U64F64> = shares.values().copied().collect();
        sorted.sort_unstable_by(|a, b| b.cmp(a));
        let rank = st::EmissionBarRank::<Runtime>::get();
        let theta = if rank > 0 {
            sorted
                .iter()
                .filter(|share| **share > zero)
                .nth(usize::from(rank).saturating_sub(1))
                .or_else(|| sorted.iter().filter(|share| **share > zero).next_back())
                .copied()
                .unwrap_or(zero)
        } else {
            let q = st::EmissionBarQuantile::<Runtime>::get();
            let mut cumulative = zero;
            let mut crossing = zero;
            for share in sorted {
                cumulative = cumulative.saturating_add(share);
                crossing = share;
                if cumulative >= q {
                    break;
                }
            }
            crossing
        };
        if theta > zero { theta } else { current_bar }
    }

    /// apply_emission_gate (:470-509) with the bar `theta`; returns the gate factor of each subnet
    /// it gates (a share above 0, a bar above 0).
    pub fn apply_emission_gate(shares: &mut BTreeMap<NetUid, U64F64>, theta: U64F64) -> BTreeMap<NetUid, U64F64> {
        let zero = U64F64::saturating_from_num(0);
        let one = U64F64::saturating_from_num(1);
        let mut gates = BTreeMap::new();
        if theta <= zero {
            return gates;
        }
        let h = st::EmissionGateExponent::<Runtime>::get();
        let ungated = shares.clone();
        for (netuid, share) in shares.iter_mut() {
            if *share <= zero {
                continue;
            }
            let ratio = safe_div(theta, *share);
            let gate = safe_div(one, one.saturating_add(safe_pow(ratio, h)));
            gates.insert(*netuid, gate);
            *share = share.saturating_mul(gate);
        }
        let total = shares.values().copied().fold(zero, |acc, s| acc.saturating_add(s));
        if total > zero {
            for share in shares.values_mut() {
                *share = safe_div(*share, total);
            }
        } else {
            *shares = ungated;
        }
        gates
    }

    /// The enable switch of get_subnet_block_emissions (:43-71): a disabled subnet's share goes
    /// to the enabled ones.
    pub fn enable_switch(shares: &BTreeMap<NetUid, U64F64>) -> BTreeMap<NetUid, U64F64> {
        let zero = U64F64::saturating_from_num(0.0);
        let mut shares_with_emission_enabled = Vec::with_capacity(shares.len());
        let mut has_disabled_subnets = false;
        let mut enabled_share_sum = zero;
        for (netuid, share) in shares.iter() {
            let emission_enabled = st::SubnetEmissionEnabled::<Runtime>::get(netuid);
            if emission_enabled {
                enabled_share_sum = enabled_share_sum.saturating_add(*share);
            } else {
                has_disabled_subnets = true;
            }
            shares_with_emission_enabled.push((*netuid, *share, emission_enabled));
        }
        shares_with_emission_enabled
            .into_iter()
            .map(|(netuid, share, emission_enabled)| {
                let share = if has_disabled_subnets {
                    if emission_enabled && enabled_share_sum > zero { safe_div(share, enabled_share_sum) } else { zero }
                } else {
                    share
                };
                (netuid, share)
            })
            .collect()
    }

    /// get_shares (:354-361) and the enable switch: (shares as the hook logs them, final shares,
    /// gate factors).
    #[allow(clippy::type_complexity)]
    pub fn shares(
        subnets_to_emit_to: &[NetUid],
    ) -> (BTreeMap<NetUid, U64F64>, BTreeMap<NetUid, U64F64>, BTreeMap<NetUid, U64F64>) {
        let price_shares = get_shares_price_ema(subnets_to_emit_to);
        let mut shares = scale_price_shares_by_miner_burn(price_shares);
        let theta = gate_bar(&shares);
        let gates = apply_emission_gate(&mut shares, theta);
        let fin = enable_switch(&shares);
        (shares, fin, gates)
    }

    /// The emission get_subnet_block_emissions gives a final share (:72-73).
    pub fn emission(block_emission: U96F32, share: U64F64) -> U96F32 {
        U96F32::saturating_from_num(U64F64::saturating_from_num(block_emission).saturating_mul(share))
    }
}

/// The share port's emission guard: the emit-set subnets whose emission from the ported final share
/// is not get_subnet_block_emissions' entry, as "snN ours vs the hook's"; empty when all are equal.
fn emissions_off(
    emit: &[NetUid],
    block_emission: U96F32,
    fin: &BTreeMap<NetUid, substrate_fixed::types::U64F64>,
    emissions: &BTreeMap<NetUid, U96F32>,
) -> Vec<String> {
    emit.iter()
        .filter_map(|n| {
            let mine = port::emission(block_emission, fin.get(n).copied().unwrap_or_default());
            let hooks = emissions.get(n).copied().unwrap_or_default();
            (mine != hooks).then(|| format!("sn{} {mine:?} vs {hooks:?}", u16::from(*n)))
        })
        .collect()
}

/// An amount of alpha as a signed rao count.
fn signed(a: AlphaBalance) -> i128 {
    i128::from(u64::from(a))
}

/// S0 of one subnet at the current state (see the module doc).
fn stake_base(n: NetUid) -> i128 {
    let owed: i128 = st::UnconvertedGammaEmission::<Runtime>::iter_prefix_values(n).map(signed).sum();
    signed(st::SubnetAlphaOut::<Runtime>::get(n))
        - signed(st::SubnetProtocolAlpha::<Runtime>::get(n))
        - signed(pallet_alpha_assets::AlphaBurned::<Runtime>::get(n))
        - signed(st::PendingOwnerCut::<Runtime>::get(n))
        - signed(st::PendingServerEmission::<Runtime>::get(n))
        - signed(st::PendingGammaEmission::<Runtime>::get(n))
        - signed(st::PendingValidatorEmission::<Runtime>::get(n))
        - signed(st::PendingRootAlphaDivs::<Runtime>::get(n))
        - owed
}

fn panic_text(e: &(dyn std::any::Any + Send)) -> String {
    e.downcast_ref::<String>().cloned().or_else(|| e.downcast_ref::<&str>().map(|s| s.to_string())).unwrap_or_default()
}

/// Run inside the seed's externalities, before the step: the terms of block b1, rolled back.
pub fn compute(seed_hash: &str, b1: u32) -> Pre {
    let t = Instant::now();
    let parent = H256::from_slice(&hex::decode(seed_hash.trim_start_matches("0x")).expect("seed hash hex"));
    let digest = Digest { logs: vec![DigestItem::PreRuntime(AURA_ENGINE_ID, Slot::from(u64::from(b1)).encode())] };
    let level = log::max_level();
    log::set_max_level(log::LevelFilter::Off);
    sp_io::storage::start_transaction();
    let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        // At B, before the block starts: S0 and PendingValidatorEmission of every subnet but root.
        let all: Vec<NetUid> =
            SubtensorModule::get_all_subnet_netuids().into_iter().filter(|n| *n != NetUid::ROOT).collect();
        let base_rao: BTreeMap<u16, i128> = all.iter().map(|n| (u16::from(*n), stake_base(*n))).collect();
        let pv_before: BTreeMap<u16, u64> =
            all.iter().map(|n| (u16::from(*n), u64::from(st::PendingValidatorEmission::<Runtime>::get(*n)))).collect();
        System::initialize(&b1, &parent, &digest);
        let credit = SubtensorModule::get_block_emission();
        let block_emission = U96F32::saturating_from_num(credit.peek());
        let emission_rao = u64::from(credit.peek());
        let subnets: Vec<NetUid> =
            SubtensorModule::get_all_subnet_netuids().into_iter().filter(|n| *n != NetUid::ROOT).collect();
        let emit = SubtensorModule::get_subnets_to_emit_to(&subnets);
        // The ported share code first: get_subnet_block_emissions below may store a new gate bar.
        let ported = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| port::shares(&emit)));
        let emissions = SubtensorModule::get_subnet_block_emissions(&emit, block_emission);
        let (_, _, alpha_out, _) = SubtensorModule::get_subnet_terms(&emissions);
        let mut pre = Pre {
            block_b1: b1,
            emission_rao,
            emit: emit.iter().map(|n| u16::from(*n)).collect(),
            want_lines: [
                (BLOCK_LINE, format!("{BLOCK_LINE}{:?} with block emission: {block_emission:?}", u64::from(b1))),
                (EMIT_LINE, format!("{EMIT_LINE}{emit:?}")),
                (EMISSIONS_LINE, format!("{EMISSIONS_LINE}{emissions:?}")),
            ],
            ..Pre::default()
        };
        for n in &emit {
            let tao = emissions.get(n).copied().unwrap_or(U96F32::from_num(0));
            let a_out = alpha_out.get(n).copied().unwrap_or(U96F32::from_num(0));
            let gamma = pallet_subtensor::SubnetGammaEmission::<Runtime>::get(*n)
                .iter()
                .fold(0u64, |total, (_, share)| total.saturating_add(*share));
            let slots = [
                SubtensorModule::get_subnet_burn_emission(*n),
                SubtensorModule::get_subnet_recycle_emission(*n),
                SubtensorModule::get_subnet_owner_emission_cut(*n),
                SubtensorModule::get_subnet_validator_emission_cut(*n),
                SubtensorModule::get_subnet_miner_emission_cut(*n),
                gamma,
            ];
            let fixed = |w: u64| a_out.saturating_mul(SubtensorModule::emission_weight_to_fixed(w));
            pre.tao_rao.insert(u16::from(*n), tao.saturating_to_num::<u64>());
            pre.alpha_out_rao.insert(u16::from(*n), a_out.saturating_to_num::<u64>());
            pre.etao_rao.insert(u16::from(*n), slots.map(|w| fixed(w).saturating_to_num::<u64>()));
            pre.part_lines.insert(
                u16::from(*n),
                [
                    format!("{}{:?}", PART_LINES[0], fixed(slots[2])),
                    format!("{}{:?}", PART_LINES[1], fixed(slots[3])),
                    format!("{}{:?}", PART_LINES[2], fixed(slots[4])),
                ],
            );
        }
        pre.base_rao = base_rao;
        match ported {
            Ok((logged, fin, gates)) => {
                pre.want_shares_line = format!("{SHARES_LINE}{logged:?}");
                let off = emissions_off(&emit, block_emission, &fin, &emissions);
                if off.is_empty() && fin.len() == emit.len() {
                    pre.share_bits = fin.iter().map(|(n, s)| (u16::from(*n), s.to_bits())).collect();
                    pre.gate_bits = gates.iter().map(|(n, g)| (u16::from(*n), g.to_bits())).collect();
                } else {
                    pre.share_failed = Some(format!(
                        "guard: the ported shares give other emissions than get_subnet_block_emissions on these rows: {}",
                        off.join("; ")
                    ));
                }
            }
            Err(e) => pre.share_failed = Some(format!("the share port panicked: {}", panic_text(&*e))),
        }
        (pre, credit, emit, emissions, pv_before)
    }));
    let mut pre = match r {
        Ok((mut pre, credit, emit, emissions, pv_before)) => {
            // Then the hook's own emit_to_subnets on the same state, with the block's credit: a.
            let r2 = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
                let root_sell_flag = SubtensorModule::get_network_root_sell_flag(&emit);
                SubtensorModule::emit_to_subnets(&emit, &emissions, credit, root_sell_flag);
                emit.iter()
                    .map(|n| {
                        let k = u16::from(*n);
                        let after = u64::from(st::PendingValidatorEmission::<Runtime>::get(*n));
                        let before = pv_before.get(&k).copied().unwrap_or(0);
                        after.checked_sub(before).map(|a| (k, a)).ok_or_else(|| {
                            format!("PendingValidatorEmission of sn{k} fell from {before} to {after} in emit_to_subnets")
                        })
                    })
                    .collect::<Result<BTreeMap<u16, u64>, String>>()
            }));
            match r2 {
                Ok(Ok(a)) => pre.vpend_rao = a,
                Ok(Err(why)) => pre.vpend_failed = Some(why),
                Err(e) => pre.vpend_failed = Some(format!("the validator-alpha computation panicked: {}", panic_text(&*e))),
            }
            pre
        }
        Err(e) => {
            Pre { block_b1: b1, failed: Some(format!("the terms computation panicked: {}", panic_text(&*e))), ..Pre::default() }
        }
    };
    sp_io::storage::rollback_transaction();
    log::set_max_level(level);
    pre.secs = t.elapsed().as_secs_f64();
    pre
}

/// The whole part of a logged U96F32, as its decimal digits.
fn whole_part(logged: &str) -> &str {
    logged.split('.').next().unwrap_or("")
}

/// None when the hook's "pending_validator_alpha" lines confirm a on every emit-set subnet; else the
/// reason for all of them (a wrong line count), or the subnets whose line differs.
fn vpend_verdict(captured: &[String], pre: &Pre) -> (Option<String>, Vec<u16>) {
    let got: Vec<&str> = captured.iter().filter_map(|l| l.strip_prefix(PVA_LINE)).collect();
    if got.len() != pre.emit.len() {
        let why = format!(
            "guard: the hook logged {} \"pending_validator_alpha\" lines for {} emit-set subnets",
            got.len(),
            pre.emit.len()
        );
        return (Some(why), Vec::new());
    }
    let differ = pre
        .emit
        .iter()
        .zip(got)
        .filter(|(n, line)| pre.vpend_rao.get(*n).map(|a| a.to_string()).as_deref() != Some(whole_part(line)))
        .map(|(n, _)| *n)
        .collect();
    (None, differ)
}

/// None when the hook's etao part lines (owner_cut_i, total_validator_alpha, pending_server_alpha:
/// three per emit-set subnet, in the order of the emit set) equal the lines our parts make; else the
/// reason for every etao (a wrong line count), or the subnets whose lines differ. Compared only.
fn parts_verdict(captured: &[String], pre: &Pre) -> (Option<String>, Vec<u16>) {
    let got: Vec<&String> = captured.iter().filter(|l| PART_LINES.iter().any(|p| l.starts_with(p))).collect();
    if got.len() != 3 * pre.emit.len() {
        let why = format!(
            "guard: the hook logged {} etao part lines (owner_cut_i, total_validator_alpha, pending_server_alpha) for {} emit-set subnets",
            got.len(),
            pre.emit.len()
        );
        return (Some(why), Vec::new());
    }
    let differ = pre
        .emit
        .iter()
        .zip(got.chunks(3))
        .filter(|(n, lines)| match pre.part_lines.get(*n) {
            Some(want) => lines.iter().zip(want).any(|(g, w)| g.as_str() != w.as_str()),
            None => true,
        })
        .map(|(n, _)| *n)
        .collect();
    (None, differ)
}

/// Run inside the externalities after the step: SubnetAlphaOutEmission at B+1 of the emit set.
pub fn alpha_out_emission(pre: &Pre) -> BTreeMap<u16, u64> {
    pre.emit
        .iter()
        .map(|&n| (n, u64::from(pallet_subtensor::SubnetAlphaOutEmission::<Runtime>::get(NetUid::from(n)))))
        .collect()
}

/// "equal", "differs", "missing" or "repeated": one hook line against the line our values make.
fn line_verdict(captured: &[String], start: &str, want: &str) -> &'static str {
    let got: Vec<&String> = captured.iter().filter(|l| l.starts_with(start)).collect();
    match got.as_slice() {
        [] => "missing",
        [one] if one.as_str() == want => "equal",
        [_] => "differs",
        _ => "repeated",
    }
}

/// The s3-terms file (pretty JSON) and its one-line summary, from the values computed before the
/// step, the hook lines captured during it and SubnetAlphaOutEmission after it.
pub fn document(label: &str, seed_block: u64, seed_sha12: &str, netuids: &[u16], pre: &Pre, aoe: &BTreeMap<u16, u64>) -> (String, String) {
    let captured = take_captured();
    let mut whole: Option<String> = pre.failed.clone();
    let mut lines = Map::new();
    for (start, want) in &pre.want_lines {
        if pre.failed.is_some() {
            break;
        }
        let v = line_verdict(&captured, start, want);
        lines.insert(start.trim_end().trim_end_matches(':').to_string(), json!(v));
        if v != "equal" && whole.is_none() {
            whole = Some(format!("guard: the hook's line \"{}...\" is {v} against the terms computed before the step", start.trim_end()));
        }
    }
    let differ: Vec<u16> = pre.emit.iter().copied().filter(|n| aoe.get(n) != pre.alpha_out_rao.get(n)).collect();
    let n_equal = pre.emit.len() - differ.len();
    // the owner, validator and miner parts: compared with the hook's own lines, never taken from them
    let (pwhole, pdiffer) = if whole.is_none() { parts_verdict(&captured, pre) } else { (None, Vec::new()) };
    let p_equal = if whole.is_none() && pwhole.is_none() { pre.emit.len() - pdiffer.len() } else { 0 };
    // a: nulled with the whole file, when its own computation failed, or by its line guard.
    let (vwhole, vdiffer) = match (&whole, &pre.vpend_failed) {
        (Some(why), _) | (None, Some(why)) => (Some(why.clone()), Vec::new()),
        (None, None) => vpend_verdict(&captured, pre),
    };
    let v_equal = if vwhole.is_none() { pre.emit.len() - vdiffer.len() } else { 0 };
    // share and gate: nulled with the whole file, when the port failed or its emissions are not the
    // hook's, or when the hook's shares line is not the port's.
    let shares_verdict = if whole.is_none() && pre.share_failed.is_none() {
        line_verdict(&captured, SHARES_LINE, &pre.want_shares_line)
    } else {
        "not checked"
    };
    let swhole: Option<String> = whole.clone().or_else(|| pre.share_failed.clone()).or_else(|| {
        (shares_verdict != "equal").then(|| {
            format!("guard: the hook's line \"{}...\" is {shares_verdict} against the ported share code", SHARES_LINE.trim_end())
        })
    });
    let mut no_gate = Vec::new();
    let mut per = Map::new();
    let rao = |v: u64| json!(v.to_string());
    let mut no_base = Vec::new();
    for &n in netuids.iter().filter(|&&n| n != 0) {
        let in_emit = pre.emit.contains(&n);
        let tao = pre.tao_rao.get(&n).copied().unwrap_or(0);
        let parts = pre.etao_rao.get(&n).copied().unwrap_or([0; 6]);
        let etao: Map<String, Value> = ETAO_PARTS.iter().zip(parts).map(|(p, v)| (p.to_string(), rao(v))).collect();
        let ok_etao = whole.is_none() && pwhole.is_none() && !differ.contains(&n) && !pdiffer.contains(&n);
        let ok_vpend = vwhole.is_none() && !vdiffer.contains(&n);
        let base = pre.base_rao.get(&n);
        if base.is_none() {
            no_base.push(n);
        }
        let gate = pre.gate_bits.get(&n);
        if swhole.is_none() && gate.is_none() {
            no_gate.push(if in_emit { format!("sn{n} share 0 before the gate") } else { format!("sn{n} not in the emit set") });
        }
        let ok_share = swhole.is_none();
        per.insert(
            n.to_string(),
            json!({
                "in_emit_set": in_emit,
                "tao_emission_rao": if whole.is_none() { rao(tao) } else { Value::Null },
                "etao_rao": if ok_etao { Value::Object(etao) } else { Value::Null },
                "validator_pending_rao": if ok_vpend { rao(pre.vpend_rao.get(&n).copied().unwrap_or(0)) } else { Value::Null },
                "stake_base_rao": base.map_or(Value::Null, |s| json!(s.to_string())),
                "emission_share_bits": if ok_share { json!(pre.share_bits.get(&n).copied().unwrap_or(0).to_string()) } else { Value::Null },
                "gate_bits": match gate { Some(g) if ok_share => json!(g.to_string()), _ => Value::Null },
            }),
        );
    }
    let mut reasons = Map::new();
    if let Some(why) = &swhole {
        reasons.insert("emission_share_bits".into(), json!(why));
        reasons.insert("gate_bits".into(), json!(why));
    } else if !no_gate.is_empty() {
        let why = if pre.gate_bits.is_empty() {
            "no gate factor: the gate bar is 0 in this block, so the hook gates no subnet".to_string()
        } else {
            format!("no gate factor on these rows: {}", no_gate.join("; "))
        };
        reasons.insert("gate_bits".into(), json!(why));
    }
    if let Some(why) = &vwhole {
        reasons.insert("validator_pending_rao".into(), json!(why));
    } else if !vdiffer.is_empty() {
        let rows: Vec<String> = vdiffer.iter().map(|n| format!("sn{n} a {:?}", pre.vpend_rao.get(n))).collect();
        reasons.insert(
            "validator_pending_rao".into(),
            json!(format!("guard: the hook's \"pending_validator_alpha\" line differs on these rows: {}", rows.join("; "))),
        );
    }
    if !no_base.is_empty() {
        let why = whole.clone().unwrap_or_else(|| {
            let rows: Vec<String> = no_base.iter().map(|n| format!("sn{n}")).collect();
            format!("the seed state at B has no such subnet for S0: {}", rows.join(", "))
        });
        reasons.insert("stake_base_rao".into(), json!(why));
    }
    if let Some(why) = &whole {
        reasons.insert("tao_emission_rao".into(), json!(why));
        reasons.insert("etao_rao".into(), json!(why));
    } else {
        let mut why = Vec::new();
        if !differ.is_empty() {
            let rows: Vec<String> = differ
                .iter()
                .map(|n| format!("sn{n} alpha_out {} vs SubnetAlphaOutEmission {:?}", pre.alpha_out_rao[n], aoe.get(n)))
                .collect();
            why.push(format!("guard: the floored alpha_out is not SubnetAlphaOutEmission at B+1 on these rows: {}", rows.join("; ")));
        }
        if let Some(p) = &pwhole {
            why.push(p.clone());
        } else if !pdiffer.is_empty() {
            let rows: Vec<String> = pdiffer.iter().map(|n| format!("sn{n}")).collect();
            why.push(format!(
                "guard: the hook's etao part lines (owner_cut_i, total_validator_alpha, pending_server_alpha) differ on these rows: {}",
                rows.join(", ")
            ));
        }
        if !why.is_empty() {
            reasons.insert("etao_rao".into(), json!(why.join(". ")));
        }
    }
    let doc = json!({
        "label": label,
        "kind": "PROJECTED emission terms of block B+1 from the state at B: computed before the step in a rolled-back storage transaction, then checked against the replayed hook",
        "block_b": seed_block, "block_b1": pre.block_b1, "seed_sha12": seed_sha12,
        "sources": {
            "tao_emission_rao": "get_subnet_block_emissions(get_subnets_to_emit_to, get_block_emission) floored to rao (subnet_emissions.rs:34-75)",
            "etao_rao": "get_subnet_terms alpha_out times emission_weight_to_fixed of each emission-weight slot and of the summed SubnetGammaEmission shares, floored to rao (run_coinbase.rs:316-392); validator is the whole slot. Checked: alpha_out against SubnetAlphaOutEmission, and owner, validator and miner, unfloored, against the hook's owner_cut_i, total_validator_alpha and pending_server_alpha lines; burn, recycle and gamma have no hook line and are checked only through alpha_out",
            "validator_pending_rao": "what emit_to_subnets (run_coinbase.rs:289-408), run with the block's credit and get_network_root_sell_flag after the values above, adds to PendingValidatorEmission: the validator slot less root's part, floored (run_coinbase.rs:359-396)",
            "stake_base_rao": "S0 at B: SubnetAlphaOut - SubnetProtocolAlpha - AlphaAssets.AlphaBurned - PendingOwnerCut - PendingServerEmission - PendingGammaEmission - PendingValidatorEmission - PendingRootAlphaDivs - the summed UnconvertedGammaEmission of the subnet; can be 0 or below",
            "emission_share_bits": "the share after the gate and the enable switch, U64F64 bits, from a line-for-line port of the private share code (subnet_emissions.rs:354-361, :513-538, :366-394, :415-457, :470-509, :181-194, :43-71) run on the state at B+1 before get_subnet_block_emissions; 0 outside the emit set",
            "gate_bits": "the Hill gate factor 1 / (1 + safe_pow(theta / share, h)) of a subnet whose share before the gate is above 0, U64F64 bits, from the same port (subnet_emissions.rs:482-492); null where the hook computes none",
        },
        "block_emission_rao": if pre.failed.is_none() { rao(pre.emission_rao) } else { Value::Null },
        "emit_set": pre.emit,
        "guards": {
            "hook_lines": lines,
            "alpha_out_emission": {"checked": pre.emit.len(), "equal": n_equal, "differ": &differ},
            "etao_parts": {"checked": pre.emit.len(), "equal": p_equal, "differ": &pdiffer},
            "pending_validator_alpha": {"checked": pre.emit.len(), "equal": v_equal, "differ": &vdiffer},
            "emission_shares": {"hook_line": shares_verdict, "emissions": if pre.share_failed.is_some() { "differ or not made" } else { "equal" }},
        },
        "null_reasons": reasons,
        "per_netuid": per,
    });
    let text = serde_json::to_string_pretty(&doc).expect("terms json");
    let summary = format!(
        "emit_set={} guards: hook_lines={} alpha_out_emission={}/{} etao_parts={}/{} pending_validator_alpha={}/{} emission_shares={} nulls={} compute_secs={:.3}",
        pre.emit.len(),
        if whole.is_none() { "equal".into() } else { whole.clone().unwrap_or_default() },
        n_equal,
        pre.emit.len(),
        p_equal,
        pre.emit.len(),
        v_equal,
        pre.emit.len(),
        shares_verdict,
        doc["null_reasons"].as_object().map(|m| m.len()).unwrap_or(0),
        pre.secs
    );
    (text, summary)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_hook_line_must_be_seen_once_and_equal() {
        let lines = vec!["Subnet emissions: {1: 2}".to_string(), "other".to_string()];
        assert_eq!(line_verdict(&lines, EMISSIONS_LINE, "Subnet emissions: {1: 2}"), "equal");
        assert_eq!(line_verdict(&lines, EMISSIONS_LINE, "Subnet emissions: {1: 3}"), "differs");
        assert_eq!(line_verdict(&lines, EMIT_LINE, "Subnets to emit to: []"), "missing");
        let twice = vec![lines[0].clone(), lines[0].clone()];
        assert_eq!(line_verdict(&twice, EMISSIONS_LINE, "Subnet emissions: {1: 2}"), "repeated");
    }

    fn sample() -> Pre {
        Pre {
            block_b1: 11,
            emission_rao: 500,
            emit: vec![1, 2],
            tao_rao: [(1, 300), (2, 200)].into(),
            alpha_out_rao: [(1, 1000), (2, 1000)].into(),
            etao_rao: [(1, [0, 0, 180, 410, 410, 0]), (2, [1, 2, 3, 4, 5, 6])].into(),
            part_lines: [(1, three(&PARTS_OK[..3])), (2, three(&PARTS_OK[3..]))].into(),
            want_lines: [
                (BLOCK_LINE, format!("{BLOCK_LINE}11 with block emission: 500")),
                (EMIT_LINE, format!("{EMIT_LINE}[1, 2]")),
                (EMISSIONS_LINE, format!("{EMISSIONS_LINE}{{1: 300, 2: 200}}")),
            ],
            base_rao: [(1, 5000), (2, -7), (3, 0)].into(),
            vpend_rao: [(1, 354), (2, 4)].into(),
            want_shares_line: SHARES_OK.to_string(),
            share_bits: [(1, 6u128 << 60), (2, 10u128 << 60)].into(),
            gate_bits: [(1, 1u128 << 63), (2, 3u128 << 62)].into(),
            ..Pre::default()
        }
    }

    /// The hook's "pending_validator_alpha" lines that confirm sample()'s a.
    const PVA_OK: [&str; 2] = ["pending_validator_alpha: 354.796", "pending_validator_alpha: 4"];
    fn three(l: &[&str]) -> [String; 3] {
        [l[0].to_string(), l[1].to_string(), l[2].to_string()]
    }

    /// The hook's etao part lines that confirm sample()'s owner, validator and miner parts.
    const PARTS_OK: [&str; 6] = [
        "owner_cut_i: 180.5",
        "total_validator_alpha: 410.25",
        "pending_server_alpha: 410.25",
        "owner_cut_i: 3",
        "total_validator_alpha: 4",
        "pending_server_alpha: 5",
    ];
    /// The hook's shares line that confirms sample()'s port.
    const SHARES_OK: &str = "Subnet emission shares = {1: 0.375, 2: 0.625}";
    /// sample() has no gate factor for sn3, which is outside the emit set.
    const GATE_SN3: &str = "no gate factor on these rows: sn3 not in the emit set";

    #[test]
    fn share_and_gate_are_kept_only_when_the_hook_logs_the_ported_shares() {
        let pre = sample();
        let mut lines: Vec<&str> = pre.want_lines.iter().map(|(_, l)| l.as_str()).collect();
        lines.extend(PVA_OK);
        lines.extend(PARTS_OK);
        let aoe = [(1, 1000), (2, 1000)];
        let d = doc_of(&pre, &[&lines[..], &[SHARES_OK][..]].concat(), &aoe);
        assert_eq!(d["guards"]["emission_shares"], json!({"hook_line": "equal", "emissions": "equal"}));
        assert_eq!(d["null_reasons"], json!({"gate_bits": GATE_SN3}));
        assert_eq!(d["per_netuid"]["1"]["emission_share_bits"], json!((6u128 << 60).to_string()));
        assert_eq!(d["per_netuid"]["2"]["gate_bits"], json!((3u128 << 62).to_string()));
        assert_eq!((&d["per_netuid"]["3"]["emission_share_bits"], &d["per_netuid"]["3"]["gate_bits"]), (&json!("0"), &Value::Null));
        // the hook's line differs, is missing, or comes twice: both keys null on every row, the rest kept
        for (extra, verdict) in [(&["Subnet emission shares = {1: 0.375, 2: 0.6250}"][..], "differs"), (&[][..], "missing"), (&[SHARES_OK, SHARES_OK][..], "repeated")] {
            let d = doc_of(&pre, &[&lines[..], extra].concat(), &aoe);
            assert_eq!(d["guards"]["emission_shares"]["hook_line"], verdict);
            assert!(["1", "2", "3"].iter().all(|n| d["per_netuid"][*n]["emission_share_bits"].is_null() && d["per_netuid"][*n]["gate_bits"].is_null()));
            let why = format!("guard: the hook's line \"Subnet emission shares =...\" is {verdict} against the ported share code");
            assert_eq!((&d["null_reasons"]["emission_share_bits"], &d["null_reasons"]["gate_bits"]), (&json!(why), &json!(why)));
            assert_eq!(d["per_netuid"]["1"]["validator_pending_rao"], "354");
        }
        // the port failed, or its emissions were not the hook's: that reason
        let failed = Pre { share_failed: Some("guard: the ported shares give other emissions".into()), ..sample() };
        let d = doc_of(&failed, &[&lines[..], &[SHARES_OK][..]].concat(), &aoe);
        assert_eq!(d["guards"]["emission_shares"], json!({"hook_line": "not checked", "emissions": "differ or not made"}));
        assert_eq!(d["null_reasons"]["gate_bits"], "guard: the ported shares give other emissions");
        assert!(d["per_netuid"]["2"]["emission_share_bits"].is_null());
        // a bar of 0: no subnet is gated, the shares stay
        let no_bar = Pre { gate_bits: BTreeMap::new(), ..sample() };
        let d = doc_of(&no_bar, &[&lines[..], &[SHARES_OK][..]].concat(), &aoe);
        assert_eq!(d["null_reasons"], json!({"gate_bits": "no gate factor: the gate bar is 0 in this block, so the hook gates no subnet"}));
        assert_eq!(d["per_netuid"]["2"]["emission_share_bits"], json!((10u128 << 60).to_string()));
    }

    #[test]
    fn the_gate_passes_half_at_the_bar_and_the_shares_renormalize() {
        use substrate_fixed::types::U64F64;
        sp_io::TestExternalities::default().execute_with(|| {
            let f = |x: f64| U64F64::from_num(x);
            let n = |x: u16| NetUid::from(x);
            assert_eq!(port::safe_pow(f(1.0), f(3.0)), f(1.0));
            assert_eq!(port::safe_pow(f(0.0), f(3.0)), f(0.0));
            let mut shares: BTreeMap<NetUid, U64F64> = [(n(1), f(0.5)), (n(2), f(0.25)), (n(3), f(0.0))].into();
            let gates = port::apply_emission_gate(&mut shares, f(0.25));
            assert_eq!(gates.len(), 2); // a share of 0 gets no factor
            assert_eq!(gates[&n(2)], f(0.5)); // at the bar: one half (h = 3, the default)
            assert!(gates[&n(1)] > f(0.888) && gates[&n(1)] < f(0.889), "{:?}", gates[&n(1)]); // 1 / (1 + 1/8)
            let total = shares.values().fold(f(0.0), |a, s| a + *s);
            let off = if total > f(1.0) { total - f(1.0) } else { f(1.0) - total };
            assert!(off < f(0.000001), "{total:?}");
            assert_eq!(shares[&n(3)], f(0.0));
            // a bar of 0: no gate, the shares as they were
            let mut same: BTreeMap<NetUid, U64F64> = [(n(1), f(0.5))].into();
            assert!(port::apply_emission_gate(&mut same, f(0.0)).is_empty());
            assert_eq!(same[&n(1)], f(0.5));
        });
    }

    #[test]
    fn the_bar_is_refreshed_only_when_due_and_a_disabled_subnet_passes_its_share_on() {
        use substrate_fixed::types::U64F64;
        sp_io::TestExternalities::default().execute_with(|| {
            let f = |x: f64| U64F64::from_num(x);
            let n = |x: u16| NetUid::from(x);
            let shares: BTreeMap<NetUid, U64F64> = [(n(1), f(0.5)), (n(2), f(0.3)), (n(3), f(0.2)), (n(4), f(0.0))].into();
            // no bar stored: refreshed in any block; rank 32 (the default) with 3 shares above 0 gives the smallest
            System::set_block_number(361);
            assert_eq!(port::gate_bar(&shares), f(0.2));
            // a bar stored: kept until the block is a multiple of 360
            st::EmissionGateBar::<Runtime>::put(f(0.25));
            assert_eq!(port::gate_bar(&shares), f(0.25));
            System::set_block_number(720);
            assert_eq!(port::gate_bar(&shares), f(0.2));
            // rank 2: the second largest share
            st::EmissionBarRank::<Runtime>::put(2);
            assert_eq!(port::gate_bar(&shares), f(0.3));
            // rank 0: the share at which the running total reaches q (0.61, the default)
            st::EmissionBarRank::<Runtime>::put(0);
            assert_eq!(port::gate_bar(&shares), f(0.3));
            // no share above 0: theta is 0, so the stored bar stays
            let none: BTreeMap<NetUid, U64F64> = [(n(1), f(0.0))].into();
            assert_eq!(port::gate_bar(&none), f(0.25));
            // the enable switch: all enabled, the shares as they are; sn2 disabled, its share goes to the others
            assert_eq!(port::enable_switch(&shares), shares);
            st::SubnetEmissionEnabled::<Runtime>::insert(n(2), false);
            let fin = port::enable_switch(&shares);
            let enabled = f(0.5) + f(0.2);
            assert_eq!(fin[&n(2)], f(0.0));
            assert_eq!(fin[&n(1)], f(0.5).checked_div(enabled).unwrap());
            assert_eq!(fin[&n(3)], f(0.2).checked_div(enabled).unwrap());
            // the emission of a share: the block emission times it, as U96F32
            assert_eq!(port::emission(U96F32::from_num(1000), f(0.25)), U96F32::from_num(250));
        });
    }

    #[test]
    fn the_emissions_guard_names_a_subnet_whose_ported_share_gives_another_emission() {
        use substrate_fixed::types::U64F64;
        let n = |x: u16| NetUid::from(x);
        let emit = [n(1), n(2)];
        let fin: BTreeMap<NetUid, U64F64> = [(n(1), U64F64::from_num(0.25)), (n(2), U64F64::from_num(0.75))].into();
        let mut hook: BTreeMap<NetUid, U96F32> = [(n(1), U96F32::from_num(250)), (n(2), U96F32::from_num(750))].into();
        assert!(emissions_off(&emit, U96F32::from_num(1000), &fin, &hook).is_empty());
        hook.insert(n(2), U96F32::from_num(751));
        let off = emissions_off(&emit, U96F32::from_num(1000), &fin, &hook);
        assert_eq!(off.len(), 1, "{off:?}");
        assert!(off[0].starts_with("sn2 "), "{off:?}");
        // a subnet the port gives no share: emission 0, not the hook's
        let other: BTreeMap<NetUid, U96F32> = [(n(1), U96F32::from_num(250)), (n(3), U96F32::from_num(5))].into();
        let off = emissions_off(&[n(1), n(3)], U96F32::from_num(1000), &fin, &other);
        assert_eq!(off.len(), 1, "{off:?}");
        assert!(off[0].starts_with("sn3 "), "{off:?}");
    }

    #[test]
    fn etao_is_kept_only_when_the_hook_logs_the_same_owner_validator_and_miner_parts() {
        let pre = sample();
        let mut lines: Vec<&str> = pre.want_lines.iter().map(|(_, l)| l.as_str()).collect();
        lines.extend(PVA_OK);
        lines.push(SHARES_OK);
        let aoe = [(1, 1000), (2, 1000)];
        let d = doc_of(&pre, &[&lines[..], &PARTS_OK[..]].concat(), &aoe);
        assert_eq!(d["guards"]["etao_parts"], json!({"checked": 2, "equal": 2, "differ": []}));
        assert_eq!(d["per_netuid"]["1"]["etao_rao"]["owner"], "180");
        // sn2's miner line differs: only sn2's etao is null, named; the rest kept
        let mut off = PARTS_OK;
        off[5] = "pending_server_alpha: 5.5";
        let d = doc_of(&pre, &[&lines[..], &off[..]].concat(), &aoe);
        assert!(d["per_netuid"]["2"]["etao_rao"].is_null());
        assert_eq!(d["per_netuid"]["1"]["etao_rao"]["validator"], "410");
        assert_eq!(d["per_netuid"]["2"]["tao_emission_rao"], "200");
        assert_eq!(d["guards"]["etao_parts"], json!({"checked": 2, "equal": 1, "differ": [2]}));
        assert!(d["null_reasons"]["etao_rao"].as_str().unwrap().ends_with("differ on these rows: sn2"));
        // the owner and validator lines swapped on sn1: sn1's etao is null
        let mut swapped = PARTS_OK;
        swapped.swap(0, 1);
        let d = doc_of(&pre, &[&lines[..], &swapped[..]].concat(), &aoe);
        assert_eq!(d["guards"]["etao_parts"]["differ"], json!([1]));
        // one line missing, or one too many: every etao null, the other values kept
        let extra = [&PARTS_OK[..], &PARTS_OK[..1]].concat();
        for parts in [&PARTS_OK[..5], &extra[..]] {
            let d = doc_of(&pre, &[&lines[..], parts].concat(), &aoe);
            assert!(["1", "2", "3"].iter().all(|n| d["per_netuid"][*n]["etao_rao"].is_null()));
            assert!(d["null_reasons"]["etao_rao"].as_str().unwrap().starts_with("guard: the hook logged"));
            assert_eq!(d["guards"]["etao_parts"]["equal"], 0);
            assert_eq!(d["per_netuid"]["1"]["validator_pending_rao"], "354");
        }
        // with an alpha_out mismatch too: both reasons
        let d = doc_of(&pre, &[&lines[..], &off[..]].concat(), &[(1, 999), (2, 1000)]);
        let why = d["null_reasons"]["etao_rao"].as_str().unwrap();
        assert!(why.contains("sn1 alpha_out 1000") && why.ends_with("differ on these rows: sn2"), "{why}");
    }

    #[test]
    fn s0_takes_off_the_protocol_alpha_the_burned_the_pending_and_the_gamma_the_subnet_owes() {
        sp_io::TestExternalities::default().execute_with(|| {
            let n = |x: u16| NetUid::from(x);
            let a = |x: u64| AlphaBalance::from(x);
            st::SubnetAlphaOut::<Runtime>::insert(n(7), a(10_000));
            st::SubnetProtocolAlpha::<Runtime>::insert(n(7), a(1));
            pallet_alpha_assets::AlphaBurned::<Runtime>::insert(n(7), a(2));
            st::PendingOwnerCut::<Runtime>::insert(n(7), a(4));
            st::PendingServerEmission::<Runtime>::insert(n(7), a(8));
            st::PendingGammaEmission::<Runtime>::insert(n(7), a(16));
            st::PendingValidatorEmission::<Runtime>::insert(n(7), a(32));
            st::PendingRootAlphaDivs::<Runtime>::insert(n(7), a(64));
            // gamma sn7 owes to sn8 and sn9 is taken off; gamma sn8 owes to sn7 is not
            st::UnconvertedGammaEmission::<Runtime>::insert(n(7), n(8), a(128));
            st::UnconvertedGammaEmission::<Runtime>::insert(n(7), n(9), a(256));
            st::UnconvertedGammaEmission::<Runtime>::insert(n(8), n(7), a(512));
            assert_eq!(stake_base(n(7)), 10_000 - 511);
            assert_eq!(stake_base(n(8)), -512);
            st::SubnetAlphaOut::<Runtime>::insert(n(7), a(500));
            assert_eq!(stake_base(n(7)), -11);
        });
    }

    #[test]
    fn a_is_kept_only_when_the_hook_logs_it_once_per_emit_subnet_in_order() {
        let pre = sample();
        let mut lines: Vec<&str> = pre.want_lines.iter().map(|(_, l)| l.as_str()).collect();
        lines.extend(PVA_OK);
        lines.extend(PARTS_OK);
        lines.push(SHARES_OK);
        let d = doc_of(&pre, &lines, &[(1, 1000), (2, 1000)]);
        assert_eq!(d["null_reasons"], json!({"gate_bits": GATE_SN3}));
        assert_eq!(d["guards"]["pending_validator_alpha"], json!({"checked": 2, "equal": 2, "differ": []}));
        assert_eq!((d["per_netuid"]["1"]["validator_pending_rao"].as_str(), d["per_netuid"]["2"]["validator_pending_rao"].as_str()), (Some("354"), Some("4")));
        assert_eq!(d["per_netuid"]["3"]["validator_pending_rao"], "0"); // outside the emit set
        assert_eq!(
            [&d["per_netuid"]["1"]["stake_base_rao"], &d["per_netuid"]["2"]["stake_base_rao"], &d["per_netuid"]["3"]["stake_base_rao"]],
            ["5000", "-7", "0"]
        );

        // a line whose whole part differs (355 for 354): only that subnet's a is null, named
        let base: Vec<&str> = pre.want_lines.iter().map(|(_, l)| l.as_str()).collect();
        let d = doc_of(&pre, &[&base[..], &["pending_validator_alpha: 355.0", PVA_OK[1]][..]].concat(), &[(1, 1000), (2, 1000)]);
        assert!(d["per_netuid"]["1"]["validator_pending_rao"].is_null());
        assert_eq!(d["per_netuid"]["2"]["validator_pending_rao"], "4");
        assert_eq!(d["guards"]["pending_validator_alpha"]["differ"], json!([1]));
        assert!(d["null_reasons"]["validator_pending_rao"].as_str().unwrap().contains("sn1"));
        // the same lines in the other order: both differ
        let d = doc_of(&pre, &[&base[..], &[PVA_OK[1], PVA_OK[0]][..]].concat(), &[(1, 1000), (2, 1000)]);
        assert_eq!(d["guards"]["pending_validator_alpha"]["differ"], json!([1, 2]));
        // one line missing, or one too many: every a is null, outside rows too
        for extra in [&PVA_OK[..1], &[PVA_OK[0], PVA_OK[1], PVA_OK[1]][..]] {
            let d = doc_of(&pre, &[&base[..], extra].concat(), &[(1, 1000), (2, 1000)]);
            assert!(["1", "2", "3"].iter().all(|n| d["per_netuid"][*n]["validator_pending_rao"].is_null()));
            assert!(d["null_reasons"]["validator_pending_rao"].as_str().unwrap().starts_with("guard: the hook logged"));
            assert_eq!(d["per_netuid"]["1"]["tao_emission_rao"], "300"); // the other values stay
        }
        // its own computation failed: null with that reason, the rest kept
        let failed = Pre { vpend_failed: Some("the validator-alpha computation panicked: x".into()), ..sample() };
        let d = doc_of(&failed, &lines, &[(1, 1000), (2, 1000)]);
        assert_eq!(d["null_reasons"]["validator_pending_rao"], "the validator-alpha computation panicked: x");
        assert_eq!(d["per_netuid"]["2"]["etao_rao"]["gamma"], "6");
        assert!(d["per_netuid"]["2"]["validator_pending_rao"].is_null());
    }

    /// The captured lines are one store for the whole process: one doc_of at a time.
    static ONE_AT_A_TIME: Mutex<()> = Mutex::new(());

    fn doc_of(pre: &Pre, captured: &[&str], aoe: &[(u16, u64)]) -> Value {
        let _one = ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
        for l in captured {
            capture_line(l.to_string());
        }
        let (text, _) = document("t", 10, "abc", &[0, 1, 2, 3], pre, &aoe.iter().copied().collect());
        serde_json::from_str(&text).unwrap()
    }

    #[test]
    fn values_are_kept_only_when_every_guard_holds() {
        let pre = sample();
        let mut lines: Vec<&str> = pre.want_lines.iter().map(|(_, l)| l.as_str()).collect();
        lines.extend(PVA_OK);
        lines.extend(PARTS_OK);
        lines.push(SHARES_OK);
        let d = doc_of(&pre, &lines, &[(1, 1000), (2, 1000)]);
        assert_eq!(d["null_reasons"], json!({"gate_bits": GATE_SN3}));
        assert_eq!(d["per_netuid"]["1"]["tao_emission_rao"], "300");
        assert_eq!(d["per_netuid"]["2"]["etao_rao"]["gamma"], "6");
        // Outside the emit set: the hook gives nothing.
        assert_eq!(d["per_netuid"]["3"], json!({"in_emit_set": false, "tao_emission_rao": "0",
            "etao_rao": {"burn": "0", "recycle": "0", "owner": "0", "validator": "0", "miner": "0", "gamma": "0"},
            "validator_pending_rao": "0", "stake_base_rao": "0", "emission_share_bits": "0", "gate_bits": null}));
        assert!(d["per_netuid"].get("0").is_none());

        // One subnet's alpha_out off: only its etao is null, with the reason naming it.
        let d = doc_of(&pre, &lines, &[(1, 1000), (2, 999)]);
        assert_eq!(d["per_netuid"]["2"]["etao_rao"], Value::Null);
        assert_eq!(d["per_netuid"]["2"]["tao_emission_rao"], "200");
        assert!(d["null_reasons"]["etao_rao"].as_str().unwrap().contains("sn2 alpha_out 1000"));
        assert!(d["null_reasons"].get("tao_emission_rao").is_none());

        // A hook line that differs, or is missing: every value null, with the reason.
        let d = doc_of(&pre, &[lines[0], lines[1], "Subnet emissions: {1: 301, 2: 200}"], &[(1, 1000), (2, 1000)]);
        assert_eq!(d["guards"]["hook_lines"]["Subnet emissions"], "differs");
        assert!(d["per_netuid"].as_object().unwrap().values().all(|r| r["tao_emission_rao"].is_null() && r["etao_rao"].is_null()));
        assert!(d["null_reasons"]["tao_emission_rao"].as_str().unwrap().starts_with("guard: the hook's line"));
        let d = doc_of(&pre, &[lines[0], lines[2]], &[(1, 1000), (2, 1000)]);
        assert_eq!(d["guards"]["hook_lines"]["Subnets to emit to"], "missing");
        assert!(d["per_netuid"]["1"]["tao_emission_rao"].is_null());
    }
}
