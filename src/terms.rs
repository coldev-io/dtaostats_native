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
//!     (run_coinbase.rs:313-314).
//! A failed line check nulls every value; a failed alpha_out check nulls that subnet's etao. Each
//! null carries its reason. No value is ever guessed.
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

/// On while the step runs: the runtime logger hands each record's text to capture_line.
pub static CAPTURE: AtomicBool = AtomicBool::new(false);
static CAPTURED: Mutex<Vec<String>> = Mutex::new(Vec::new());

/// Keep one runtime log line if it is one of the hook lines the guards compare.
pub fn capture_line(text: String) {
    if [BLOCK_LINE, EMIT_LINE, EMISSIONS_LINE, PVA_LINE].iter().any(|p| text.starts_with(p)) {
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
    pub want_lines: [(&'static str, String); 3],
    /// S0 at B of every subnet but root.
    pub base_rao: BTreeMap<u16, i128>,
    /// a: what emit_to_subnets adds to PendingValidatorEmission, per emit-set subnet.
    pub vpend_rao: BTreeMap<u16, u64>,
    pub secs: f64,
    pub failed: Option<String>,
    /// Why a is not there, when only its part of the computation failed.
    pub vpend_failed: Option<String>,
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
            let part = |w: u64| a_out.saturating_mul(SubtensorModule::emission_weight_to_fixed(w)).saturating_to_num::<u64>();
            pre.tao_rao.insert(u16::from(*n), tao.saturating_to_num::<u64>());
            pre.alpha_out_rao.insert(u16::from(*n), a_out.saturating_to_num::<u64>());
            pre.etao_rao.insert(u16::from(*n), slots.map(part));
        }
        pre.base_rao = base_rao;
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
    // a: nulled with the whole file, when its own computation failed, or by its line guard.
    let (vwhole, vdiffer) = match (&whole, &pre.vpend_failed) {
        (Some(why), _) | (None, Some(why)) => (Some(why.clone()), Vec::new()),
        (None, None) => vpend_verdict(&captured, pre),
    };
    let v_equal = if vwhole.is_none() { pre.emit.len() - vdiffer.len() } else { 0 };
    let mut per = Map::new();
    let rao = |v: u64| json!(v.to_string());
    let mut no_base = Vec::new();
    for &n in netuids.iter().filter(|&&n| n != 0) {
        let in_emit = pre.emit.contains(&n);
        let tao = pre.tao_rao.get(&n).copied().unwrap_or(0);
        let parts = pre.etao_rao.get(&n).copied().unwrap_or([0; 6]);
        let etao: Map<String, Value> = ETAO_PARTS.iter().zip(parts).map(|(p, v)| (p.to_string(), rao(v))).collect();
        let ok_etao = whole.is_none() && !differ.contains(&n);
        let ok_vpend = vwhole.is_none() && !vdiffer.contains(&n);
        let base = pre.base_rao.get(&n);
        if base.is_none() {
            no_base.push(n);
        }
        per.insert(
            n.to_string(),
            json!({
                "in_emit_set": in_emit,
                "tao_emission_rao": if whole.is_none() { rao(tao) } else { Value::Null },
                "etao_rao": if ok_etao { Value::Object(etao) } else { Value::Null },
                "validator_pending_rao": if ok_vpend { rao(pre.vpend_rao.get(&n).copied().unwrap_or(0)) } else { Value::Null },
                "stake_base_rao": base.map_or(Value::Null, |s| json!(s.to_string())),
            }),
        );
    }
    let mut reasons = Map::new();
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
    } else if !differ.is_empty() {
        let rows: Vec<String> = differ
            .iter()
            .map(|n| format!("sn{n} alpha_out {} vs SubnetAlphaOutEmission {:?}", pre.alpha_out_rao[n], aoe.get(n)))
            .collect();
        reasons.insert(
            "etao_rao".into(),
            json!(format!("guard: the floored alpha_out is not SubnetAlphaOutEmission at B+1 on these rows: {}", rows.join("; "))),
        );
    }
    let doc = json!({
        "label": label,
        "kind": "PROJECTED emission terms of block B+1 from the state at B: computed before the step in a rolled-back storage transaction, then checked against the replayed hook",
        "block_b": seed_block, "block_b1": pre.block_b1, "seed_sha12": seed_sha12,
        "sources": {
            "tao_emission_rao": "get_subnet_block_emissions(get_subnets_to_emit_to, get_block_emission) floored to rao (subnet_emissions.rs:34-75)",
            "etao_rao": "get_subnet_terms alpha_out times emission_weight_to_fixed of each emission-weight slot and of the summed SubnetGammaEmission shares, floored to rao (run_coinbase.rs:316-392); validator is the whole slot",
            "validator_pending_rao": "what emit_to_subnets (run_coinbase.rs:289-408), run with the block's credit and get_network_root_sell_flag after the values above, adds to PendingValidatorEmission: the validator slot less root's part, floored (run_coinbase.rs:359-396)",
            "stake_base_rao": "S0 at B: SubnetAlphaOut - SubnetProtocolAlpha - AlphaAssets.AlphaBurned - PendingOwnerCut - PendingServerEmission - PendingGammaEmission - PendingValidatorEmission - PendingRootAlphaDivs - the summed UnconvertedGammaEmission of the subnet; can be 0 or below",
        },
        "block_emission_rao": if pre.failed.is_none() { rao(pre.emission_rao) } else { Value::Null },
        "emit_set": pre.emit,
        "guards": {
            "hook_lines": lines,
            "alpha_out_emission": {"checked": pre.emit.len(), "equal": n_equal, "differ": &differ},
            "pending_validator_alpha": {"checked": pre.emit.len(), "equal": v_equal, "differ": &vdiffer},
        },
        "null_reasons": reasons,
        "per_netuid": per,
    });
    let text = serde_json::to_string_pretty(&doc).expect("terms json");
    let summary = format!(
        "emit_set={} guards: hook_lines={} alpha_out_emission={}/{} pending_validator_alpha={}/{} nulls={} compute_secs={:.3}",
        pre.emit.len(),
        if whole.is_none() { "equal".into() } else { whole.clone().unwrap_or_default() },
        n_equal,
        pre.emit.len(),
        v_equal,
        pre.emit.len(),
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
            want_lines: [
                (BLOCK_LINE, format!("{BLOCK_LINE}11 with block emission: 500")),
                (EMIT_LINE, format!("{EMIT_LINE}[1, 2]")),
                (EMISSIONS_LINE, format!("{EMISSIONS_LINE}{{1: 300, 2: 200}}")),
            ],
            base_rao: [(1, 5000), (2, -7), (3, 0)].into(),
            vpend_rao: [(1, 354), (2, 4)].into(),
            ..Pre::default()
        }
    }

    /// The hook's "pending_validator_alpha" lines that confirm sample()'s a.
    const PVA_OK: [&str; 2] = ["pending_validator_alpha: 354.796", "pending_validator_alpha: 4"];

    #[test]
    fn a_is_kept_only_when_the_hook_logs_it_once_per_emit_subnet_in_order() {
        let pre = sample();
        let mut lines: Vec<&str> = pre.want_lines.iter().map(|(_, l)| l.as_str()).collect();
        lines.extend(PVA_OK);
        let d = doc_of(&pre, &lines, &[(1, 1000), (2, 1000)]);
        assert_eq!(d["null_reasons"], json!({}));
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
        let d = doc_of(&pre, &lines, &[(1, 1000), (2, 1000)]);
        assert_eq!(d["null_reasons"], json!({}));
        assert_eq!(d["per_netuid"]["1"]["tao_emission_rao"], "300");
        assert_eq!(d["per_netuid"]["2"]["etao_rao"]["gamma"], "6");
        // Outside the emit set: the hook gives nothing.
        assert_eq!(d["per_netuid"]["3"], json!({"in_emit_set": false, "tao_emission_rao": "0",
            "etao_rao": {"burn": "0", "recycle": "0", "owner": "0", "validator": "0", "miner": "0", "gamma": "0"},
            "validator_pending_rao": "0", "stake_base_rao": "0"}));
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
