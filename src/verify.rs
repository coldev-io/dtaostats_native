//! `--verify BLOCK`: run the runtime's block hooks for BLOCK from the state of BLOCK - 1, and
//! check the result against what the chain stored at BLOCK. This is the acceptance test for
//! a subtensor upgrade.
//!
//! Four checks:
//! 1. Hook-written values, per subnet (root included), byte for byte. A subnet named in one of
//!    the block's extrinsic events (a trade, say) is reported but not counted against: those
//!    changes are made after the hooks, by transactions we do not run.
//! 2. Every other key the hooks wrote, byte for byte, reported by storage item (not counted
//!    against: transactions touch many of them).
//! 3. The horizon stepper (`horizon::step`, selling nothing) against the full hooks on the
//!    pool values, for every subnet whose epoch did not fall in this block. These must be
//!    equal, or the stepper has drifted from the hook.
//! 4. Root's dividend and the TAO/USD feed in the stepper: the basket drain's cursor must end
//!    where the hooks left it, the root α queued for each epoch subnet's baskets must be within
//!    0.1% of what the hooks queued (the takes are staked, not queued; the split between
//!    validators uses the last epoch's), and after the block the oracle's feed must be fresh.
//!
//! On a gate block (BLOCK % 360 == 0) the emission gate bar must have been rewritten by our
//! hooks and match the chain.

use crate::horizon::{self, Sells, StepStats};
use crate::node::{self, Key, Node, Val};
use crate::state::{Ext, Remote, storage_name};
use codec::Decode;
use frame_support::traits::OnInitialize;
use node_subtensor_runtime::{AllPalletsWithSystem, Runtime, RuntimeEvent};
use pallet_subtensor as st;
use sp_core::H256;
use std::collections::{BTreeMap, BTreeSet};
use subtensor_runtime_common::NetUid;

type System = frame_system::Pallet<Runtime>;

/// Values the coinbase and the epoch schedule write each block, per subnet.
fn per_subnet(n: NetUid) -> Vec<(&'static str, Key)> {
    vec![
        ("SubnetTAO", st::SubnetTAO::<Runtime>::hashed_key_for(n)),
        ("SubnetAlphaIn", st::SubnetAlphaIn::<Runtime>::hashed_key_for(n)),
        ("SubnetAlphaOut", st::SubnetAlphaOut::<Runtime>::hashed_key_for(n)),
        ("SubnetProtocolAlpha", st::SubnetProtocolAlpha::<Runtime>::hashed_key_for(n)),
        ("SubnetTaoInEmission", st::SubnetTaoInEmission::<Runtime>::hashed_key_for(n)),
        ("SubnetAlphaInEmission", st::SubnetAlphaInEmission::<Runtime>::hashed_key_for(n)),
        ("SubnetAlphaOutEmission", st::SubnetAlphaOutEmission::<Runtime>::hashed_key_for(n)),
        ("SubnetExcessTao", st::SubnetExcessTao::<Runtime>::hashed_key_for(n)),
        ("SubnetMovingPrice", st::SubnetMovingPrice::<Runtime>::hashed_key_for(n)),
        ("RootProp", st::RootProp::<Runtime>::hashed_key_for(n)),
        ("PendingServerEmission", st::PendingServerEmission::<Runtime>::hashed_key_for(n)),
        ("PendingValidatorEmission", st::PendingValidatorEmission::<Runtime>::hashed_key_for(n)),
        ("PendingRootAlphaDivs", st::PendingRootAlphaDivs::<Runtime>::hashed_key_for(n)),
        ("PendingOwnerCut", st::PendingOwnerCut::<Runtime>::hashed_key_for(n)),
        ("PendingGammaEmission", st::PendingGammaEmission::<Runtime>::hashed_key_for(n)),
        ("LastEpochBlock", st::LastEpochBlock::<Runtime>::hashed_key_for(n)),
        ("BlocksSinceLastStep", st::BlocksSinceLastStep::<Runtime>::hashed_key_for(n)),
        ("MinerBurned", st::MinerBurned::<Runtime>::hashed_key_for(n)),
        ("SubnetFastMovingPrice", st::SubnetFastMovingPrice::<Runtime>::hashed_key_for(n)),
        ("SubnetGammaPrice", st::SubnetGammaPrice::<Runtime>::hashed_key_for(n)),
        ("BalancerTaoReservoir", pallet_subtensor_swap::BalancerTaoReservoir::<Runtime>::hashed_key_for(n)),
        ("BalancerAlphaReservoir", pallet_subtensor_swap::BalancerAlphaReservoir::<Runtime>::hashed_key_for(n)),
        ("SwapBalancer", pallet_subtensor_swap::SwapBalancer::<Runtime>::hashed_key_for(n)),
    ]
}

/// The pool values the horizon stepper must get exactly as the full hooks do.
const POOL: [&str; 12] = [
    "SubnetTAO", "SubnetAlphaIn", "SubnetAlphaOut", "SubnetProtocolAlpha", "SubnetTaoInEmission",
    "SubnetAlphaInEmission", "SubnetAlphaOutEmission", "SubnetExcessTao", "SubnetMovingPrice", "RootProp",
    "BalancerTaoReservoir", "BalancerAlphaReservoir",
];

fn gate_bar_key() -> Key {
    st::EmissionGateBar::<Runtime>::hashed_key().to_vec()
}

/// Netuids named in the block's extrinsic events (trades and the like move pool totals), and
/// the validators whose baskets a staker claimed from in them (`BasketClaimed`). A claim sells
/// the claimant's slice of every holding in that basket, so it moves pools its event does not
/// name.
fn netuids_in_events(node: &dyn Node, hash: &str) -> Result<(BTreeSet<u16>, Vec<sp_runtime::AccountId32>), String> {
    let key = [sp_core::twox_128(b"System"), sp_core::twox_128(b"Events")].concat();
    let raw = node::values(node, &[key], hash)?.pop().flatten().unwrap_or_default();
    let events = Vec::<frame_system::EventRecord<RuntimeEvent, H256>>::decode(&mut &raw[..]).map_err(|e| format!("events: {e}"))?;
    let mut out = BTreeSet::new();
    let mut claimed = Vec::new();
    for e in events.iter().filter(|e| !matches!(e.phase, frame_system::Phase::Initialization)) {
        if let RuntimeEvent::SubtensorModule(st::Event::BasketClaimed { hotkey, .. }) = &e.event {
            claimed.push(hotkey.clone());
        }
        let text = format!("{:?}", e.event);
        for part in text.split("NetUid(").skip(1) {
            if let Some(n) = part.split(')').next().and_then(|x| x.parse().ok()) {
                out.insert(n);
            }
        }
    }
    Ok((out, claimed))
}

fn read_keys(keys: &[Key]) -> Vec<Val> {
    keys.iter().map(|k| sp_io::storage::get(k).map(|b| b.to_vec())).collect()
}

/// Run the check. Ok(true) when it passes; the report goes to the log.
pub fn run(node: &dyn Node, block: u32) -> Result<bool, String> {
    let parent_hash = node::block_hash(node, block - 1)?;
    let hash = node::block_hash(node, block)?;
    let spec = node.call("state_getRuntimeVersion", serde_json::json!([hash]))?["specVersion"].as_u64().unwrap_or(0) as u32;
    let native = node_subtensor_runtime::VERSION.spec_version;
    if spec != native {
        return Err(format!("block {block} runs spec {spec}, this build is spec {native}: rebuild with the matching SUBTENSOR_TAG"));
    }
    let digest = node::digest(&node::header(node, &hash)?)?;
    let parent = H256::from_slice(&node::unhex(&parent_hash)?);
    let gate_block = block % 360 == 0;
    log::info!(target: "dtaostats", "verify block={block} parent={} spec={spec} gate_block={gate_block}", block - 1);

    // 1. Full hooks from the parent state.
    let mut ext = Ext::new(node, Remote::new(&parent_hash), true);
    let t = std::time::Instant::now();
    let (netuids, epochs, gate_before, hooks_root) = sp_externalities::set_and_run_with_externalities(&mut ext, || {
        let before = sp_io::storage::get(&gate_bar_key()).map(|b| b.to_vec());
        System::initialize(&block, &parent, &digest);
        <AllPalletsWithSystem as OnInitialize<u32>>::on_initialize(block);
        let all = st::Pallet::<Runtime>::get_all_subnet_netuids();
        let epochs: BTreeSet<u16> =
            all.iter().filter(|n| st::LastEpochBlock::<Runtime>::get(**n) == u64::from(block)).map(|n| u16::from(*n)).collect();
        let root = root_queue(&epochs);
        (all, epochs, before, root)
    });
    log::info!(
        target: "dtaostats",
        "hooks ran in {:.2}s: reads={} misses={} pages={} keys_written={} epochs={:?}",
        t.elapsed().as_secs_f64(), ext.stats.reads, ext.stats.misses, ext.stats.pages, ext.writes().len(), epochs
    );
    let named: Vec<(u16, &str, Key)> =
        netuids.iter().flat_map(|n| per_subnet(*n).into_iter().map(move |(name, k)| (u16::from(*n), name, k))).collect();
    let named_keys: Vec<Key> = named.iter().map(|(_, _, k)| k.clone()).collect();
    let ours: Vec<Val> = sp_externalities::set_and_run_with_externalities(&mut ext, || read_keys(&named_keys));
    let full_writes: BTreeMap<Key, Val> = ext.writes().clone();

    // The chain at BLOCK. A basket claim's pools are those its basket held (at the parent).
    let (mut traded, claimed) = netuids_in_events(node, &hash)?;
    if !claimed.is_empty() {
        ext.reset();
        let held: BTreeSet<u16> = sp_externalities::set_and_run_with_externalities(&mut ext, || {
            claimed.iter().flat_map(st::Pallet::<Runtime>::get_basket_holdings).map(|(n, _)| u16::from(n)).collect()
        });
        log::info!(target: "dtaostats", "basket claims in the block: {} baskets, {} subnets held", claimed.len(), held.len());
        traded.extend(held);
    }
    let chain = node::values(node, &named_keys, &hash)?;
    let mut by_name: BTreeMap<&str, [u32; 3]> = BTreeMap::new();
    let (mut exact, mut bad, mut bad_traded) = (0u32, 0u32, 0u32);
    let mut examples = Vec::new();
    for (((n, name, _), a), b) in named.iter().zip(&ours).zip(&chain) {
        let e = by_name.entry(name).or_default();
        if a == b {
            exact += 1;
            e[0] += 1;
        } else if traded.contains(n) {
            bad_traded += 1;
            e[2] += 1;
        } else {
            bad += 1;
            e[1] += 1;
            if examples.len() < 12 {
                examples.push(format!("sn{n} {name}: ours {} chain {}", show(a), show(b)));
            }
        }
    }
    log::info!(
        target: "dtaostats",
        "check 1, hook-written values: {exact}/{} byte-exact over {} netuids; differ on traded netuids {bad_traded}; differ elsewhere {bad} (traded netuids: {:?})",
        named.len(), netuids.len(), traded
    );
    for (name, [ok, b, bt]) in &by_name {
        if *b > 0 || *bt > 0 {
            log::info!(target: "dtaostats", "  {name:26} exact {ok:4} differ {b:3} differ (traded) {bt:3}");
        }
    }
    for e in &examples {
        log::warn!(target: "dtaostats", "  {e}");
    }

    // 2. Every key the hooks wrote.
    let skip = |k: &Key| storage_name(k).starts_with("System.");
    let written: Vec<Key> = full_writes.keys().filter(|k| !skip(k)).cloned().collect();
    let chain_written = node::values(node, &written, &hash)?;
    let mut differ: BTreeMap<String, u32> = BTreeMap::new();
    let mut same = 0u32;
    for (k, b) in written.iter().zip(&chain_written) {
        if full_writes.get(k).cloned().flatten() == *b {
            same += 1;
        } else {
            *differ.entry(storage_name(k)).or_default() += 1;
        }
    }
    log::info!(
        target: "dtaostats",
        "check 2, all keys the hooks wrote (System excluded): {same}/{} byte-exact; differing by item (transactions also write these): {}",
        written.len(),
        if differ.is_empty() { "none".into() } else { differ.iter().map(|(k, v)| format!("{k}={v}")).collect::<Vec<_>>().join(" ") }
    );

    // Gate block: the bar must have been rewritten by our hooks and match the chain.
    let gate_ok = if gate_block {
        let key = gate_bar_key();
        let ours = full_writes.get(&key).cloned().flatten();
        let theirs = node::values(node, &[key], &hash)?.pop().flatten();
        let ok = ours.is_some() && ours == theirs;
        log::info!(
            target: "dtaostats",
            "gate bar: before {} ours {} chain {} -> {}",
            show(&gate_before), show(&ours), show(&theirs), if ok { "rewritten and byte-exact" } else { "MISMATCH" }
        );
        ok
    } else {
        true
    };

    // 3. The horizon stepper against the full hooks, from the same parent state.
    ext.reset();
    let mut stats = StepStats::default();
    let (stepped, step_root, fed) = sp_externalities::set_and_run_with_externalities(&mut ext, || {
        let sells = Sells { root: false, miners: false, epoch: horizon::EpochModel::Held };
        let drained = horizon::step(block, sells, &mut stats);
        let values = read_keys(&named_keys);
        let root = root_queue(&epochs);
        horizon::after_hooks(&drained, sells, &mut stats);
        let fed = st::TaoUsdPrice::<Runtime>::get().map(|p| p.fed_at);
        (values, root, fed)
    });
    let (mut step_same, mut step_bad, mut step_epoch_diff, mut step_compared) = (0u32, 0u32, 0u32, 0u32);
    let mut step_examples = Vec::new();
    for (((n, name, _), a), b) in named.iter().zip(&ours).zip(&stepped) {
        if !POOL.contains(name) {
            continue;
        }
        if epochs.contains(n) {
            step_epoch_diff += u32::from(a != b);
            continue;
        }
        step_compared += 1;
        if a == b {
            step_same += 1;
        } else {
            step_bad += 1;
            if step_examples.len() < 12 {
                step_examples.push(format!("sn{n} {name}: hooks {} stepper {}", show(a), show(b)));
            }
        }
    }
    log::info!(
        target: "dtaostats",
        "check 3, horizon stepper v full hooks: {step_same}/{step_compared} pool values equal on subnets without an epoch; {step_bad} differ; {} epochs in block, {step_epoch_diff} values differ on those (the stepper does not distribute stake)",
        epochs.len()
    );
    for e in &step_examples {
        log::warn!(target: "dtaostats", "  {e}");
    }

    // 4. Root's dividend and the feed.
    let cursor_same = hooks_root.0 == step_root.0;
    let mut queued_ok = true;
    let mut queued = Vec::new();
    for n in &epochs {
        let (h, s) = (hooks_root.1.get(n).copied().unwrap_or(0), step_root.1.get(n).copied().unwrap_or(0));
        let rel = if h == 0 { if s == 0 { 0.0 } else { 1.0 } } else { (s as f64 - h as f64).abs() / h as f64 };
        queued_ok &= rel <= 1e-3;
        queued.push(format!("sn{n} hooks {} stepper {} (rel {rel:.1e})", h as f64 / 1e9, s as f64 / 1e9));
    }
    let fed_ok = fed == Some(u64::from(block));
    log::info!(
        target: "dtaostats",
        "check 4, root dividend and feed: drain cursor same {cursor_same}; queued for epoch subnets: {}; TAO/USD fed at this block {fed_ok}",
        if queued.is_empty() { "no epoch".into() } else { queued.join(", ") }
    );

    // 5. The stepper with the chain's whole epoch (`full_epoch`, used by `EpochModel::Refresh`,
    //    the service's default) against the full hooks, on every untraded subnet, those with an
    //    epoch included. Run here without the weight re-set (`Void`), it must match the hooks
    //    exactly. With the re-set (`Refresh`), the only difference is `LastUpdate`, which can
    //    unmask weights a validator set before a uid registered, so the queue is reported.
    let full_step = |ext: &mut Ext, model: horizon::EpochModel| {
        ext.reset();
        let mut stats = StepStats::default();
        sp_externalities::set_and_run_with_externalities(ext, || {
            let sells = Sells { root: false, miners: false, epoch: model };
            let _ = horizon::step(block, sells, &mut stats);
            (read_keys(&named_keys), root_queue(&epochs))
        })
    };
    let (full, full_root) = full_step(&mut ext, horizon::EpochModel::Void);
    let (_, refresh_root) = full_step(&mut ext, horizon::EpochModel::Refresh);
    let (mut r_same, mut r_bad) = (0u32, 0u32);
    let mut r_examples = Vec::new();
    for (((n, name, _), a), b) in named.iter().zip(&ours).zip(&full) {
        if !POOL.contains(name) || traded.contains(n) {
            continue;
        }
        if a == b {
            r_same += 1;
        } else {
            r_bad += 1;
            if r_examples.len() < 12 {
                r_examples.push(format!("sn{n} {name}: hooks {} stepper {}", show(a), show(b)));
            }
        }
    }
    let full_queue_same = full_root == hooks_root;
    let refreshed: Vec<String> = epochs
        .iter()
        .map(|n| {
            let (h, r) = (hooks_root.1.get(n).copied().unwrap_or(0), refresh_root.1.get(n).copied().unwrap_or(0));
            let rel = if h == 0 { 0.0 } else { (r as f64 - h as f64).abs() / h as f64 };
            format!("sn{n} rel {rel:.1e}")
        })
        .collect();
    log::info!(
        target: "dtaostats",
        "check 5, stepper with the whole epoch v full hooks: {r_same}/{} pool values equal on untraded subnets, epochs included; {r_bad} differ; root queue and cursor equal {full_queue_same}; with weights re-set, root queued: {}",
        r_same + r_bad,
        if refreshed.is_empty() { "no epoch".into() } else { refreshed.join(", ") }
    );
    for e in &r_examples {
        log::warn!(target: "dtaostats", "  {e}");
    }
    let refresh_ok = r_bad == 0 && full_queue_same;

    let pass = exact > 0 && bad == 0 && gate_ok && step_compared > 0 && step_bad == 0 && cursor_same && queued_ok && fed_ok && refresh_ok;
    log::info!(target: "dtaostats", "verify block={block}: {}", if pass { "PASS" } else { "FAIL" });
    Ok(pass)
}

/// The basket drain's cursor, and the root α queued for baskets from each of `netuids`, in rao.
fn root_queue(netuids: &BTreeSet<u16>) -> (Option<Vec<u8>>, BTreeMap<u16, u128>) {
    let mut queued = BTreeMap::new();
    for (_, n, a) in st::PendingBasketDeposits::<Runtime>::iter() {
        if netuids.contains(&u16::from(n)) {
            *queued.entry(u16::from(n)).or_insert(0u128) += u128::from(u64::from(a));
        }
    }
    (st::PendingBasketFlushCursor::<Runtime>::get().map(|c| c.to_vec()), queued)
}

fn show(v: &Val) -> String {
    match v {
        None => "none".into(),
        Some(b) if b.len() == 8 => u64::decode(&mut &b[..]).map(|x| x.to_string()).unwrap_or_default(),
        Some(b) if b.len() == 16 => u128::decode(&mut &b[..]).map(|x| x.to_string()).unwrap_or_default(),
        Some(b) => format!("0x{}", hex::encode(b)),
    }
}
