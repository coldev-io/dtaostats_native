//! `simulate`: a multi-block forecast from a seed at block B with no trades (scenario `none`, the
//! default; or `root-basket` or `root`, below).
//!
//! `simulate <seed.json> <decls.txt> <out_dir> --label L --blocks N [--horizons h1,h2,...]
//! [--scenario none|root-basket|root|root-miner] [--engine exact|fast] [--step <k>] [--oracle maintained|frozen] [--corrections on|off] [--state-dump <file>]
//! [--unseeded-log <file>]`
//!
//! It runs blocks B+1 .. B+N with the per-block path of `run` in its default store (the flat
//! store, no storage root): System::initialize with an Aura slot digest, SubtensorModule's
//! on_initialize, on_idle with the remaining weight, then the end of the block. Between
//! on_initialize and on_idle (the point a real extrinsic would run) it applies, in this order:
//!
//! 1. The epoch corrections (`--corrections on`, the default). A seed holds no neuron state, so
//!    the chain's own epoch on it pays server alpha to nobody, recycles the whole root share and
//!    rewrites MinerBurned to 0. The corrections, each a named harness write counted in the
//!    result's meta:
//!    - pending set aside, every block: each subnet's PendingServerEmission and
//!      PendingRootAlphaDivs are moved into harness buckets (storage set to 0). Their alpha stays
//!      in SubnetAlphaOut, where it was put when it was minted.
//!    - drain-block accrual undo, at each drain: inside one on_initialize the coinbase accrues
//!      the pendings (run_coinbase.rs:62, writes at :379-405) before it drains them (:70), so the
//!      set-aside above cannot reach the drain block's own accrual. The amounts that block's
//!      drain took (from the observer) go to the buckets, and the empty-neuron recycle of the
//!      root amount (run_coinbase.rs:1079-1085, recycle_subnet_alpha in coinbase/alpha.rs:39-49)
//!      is undone: SubnetAlphaOut += r, AlphaRecycled -= r, TotalAlphaIssuance += r (the exact
//!      reverse of pallets/alpha-assets/src/lib.rs:377-388). The recycle must be found in the
//!      block's record as an exact, unsaturated write, or the run fails.
//!    - miner burn split, at each drain: x = floor(MinerBurned x the server bucket), with
//!      MinerBurned as it stood before this drain (its value at B until the first drain), in
//!      integers on MinerBurned's U96F32 bits; x is recycled (RecycleOrBurn = Recycle) or burned
//!      (Burn, or unset) with the chain's own pub functions; the rest of the bucket is alpha held
//!      (no write).
//!    - miner burned as the runtime's drain writes it, at each drain: MinerBurned[d] = x / the
//!      server bucket, the withheld incentive over the total incentive as U96F32, truncating, 0
//!      when the bucket is 0 (run_coinbase.rs:887-892). The empty-neuron epoch has no incentive
//!      to divide and writes 0, so the harness writes the runtime's value for x.
//!    - root held, at each drain: the root bucket is alpha held, unsold (no write).
//!    - root basket (`--scenario root-basket` only), at each drain of a subnet with a record in
//!      RootAlphaDividendsPerSubnet at B, in place of root held: the root bucket is paid by the
//!      runtime's own distribute_dividends_and_incentives (run_coinbase.rs:782, root part
//!      :940-975) with no owner cut, no incentives and no alpha dividends. Each validator's take is
//!      staked and the rest queued for its basket (enqueue_root_dividend); the chain's per-block
//!      flush deposits it. The ONE assumption beyond the runtime is the split: the chain derives
//!      it from each epoch, the harness takes it from that record at B, in fixed proportions of
//!      each hotkey's recorded amount grossed up by its take (the record holds the amount after
//!      the take). The call runs before the MinerBurned write below, since it writes MinerBurned
//!      from its empty incentives. A subnet with no record at B keeps root held.
//!    - root sell (`--scenario root` only), at each drain, in place of root held: the root bucket
//!      (plus any lot carried from an earlier drain of the subnet) is sold into the subnet's pool
//!      as the root claim sells basket alpha (claim_root.rs:886-911, 2179-2246, 2361-2366): the
//!      runtime's own swap_alpha_for_tao, fee-free, at the swap's minimum price, in chunks of at
//!      most 1000 x SubnetAlphaIn on a dynamic subnet; the TAO moves from the subnet account to
//!      the root subnet account (transfer_tao_from_subnet), the protocol outflow is recorded
//!      (record_protocol_outflow), SubnetRootSellTao grows, and the root reserves are credited
//!      (SubnetTAO, SubnetAlphaOut and TotalStake of root, as credit_root_reserves). The whole
//!      bucket is sold, with no validator take and no per-hotkey root stake, as the Python program's root
//!      mode does. A terminal-liquidity failure (ReservesTooLow) writes the lot off with
//!      burn_subnet_alpha; any other failure rolls the sale back and carries the lot to the
//!      subnet's next drain.
//! 2. The TAO/USD oracle (`--oracle maintained`, the default): the feed transition the feed
//!    extrinsic writes (subnets/tao_usd_price.rs:38-51), re-sent every block with the start
//!    block's feed value. `frozen` writes nothing, so the start record ages out.
//!
//! The observer (drain.rs) watches the three pendings, SubnetAlphaOut, AlphaRecycled and
//! TotalAlphaIssuance; its drains give the validator alpha drained in (B, B+h] for the yield.
//!
//! Read-out at each horizon h, per subnet of the emit set at B: alpha_yield_pct = 100 x A / S0
//! (simyield.rs) and price_drop_pct = 100 x (p_B - p_{B+h}) / p_B, p = the pool's spot price
//! (the swap pallet's current_price; 1.0 for a non-dynamic subnet), p_B read on the seeded
//! state before any step and p_{B+h} read after block B+h's on_initialize and harness writes.
//! At each horizon the pass writes <out_dir>/sim-<label>.upto-<h>.json (complete = false) under
//! a temporary name and links it into place; at the end, sim-<label>.json (complete = true).
//! The run-level checks run only at the end: an upto file's meta.run_checks_pending names them
//! (drains against epochs; with the corrections on, bucket conservation), and in the final file,
//! written only after they pass, the list is empty.
//! Exit 0 only after the final file. A failed check exits 3 with no further result file: no final
//! file, and no upto file once a check has failed (one written before stays); the log and both
//! CSVs stay. A seed that is
//! missing, unreadable or not a seed file, or that fails a seed check (SA09 among them), exits 2
//! before any file is created; so does an output path that already exists, that names another
//! output (--state-dump and --unseeded-log are checked against every output name, the temporary
//! names included) or whose directory does not exist.

use crate::drain::{self, DrainExt, DrainRow, Ev, ReadLog, Trace, Watched, ROOT, SERVER, VALIDATOR};
use crate::simyield::{self, S0, SeedView};
use codec::{Compact, Decode, Encode};
use frame_support::{dispatch::DispatchClass, traits::Hooks, weights::Weight};
use node_subtensor_runtime::{BlockWeights, Runtime, RuntimeEvent, SubtensorModule, System};
use serde_json::{Map, Value, json};
use sp_consensus_aura::{AURA_ENGINE_ID, Slot};
use sp_core::H256;
use sp_runtime::{Digest, DigestItem};
use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::time::Instant;
use substrate_fixed::types::U96F32;
use subtensor_runtime_common::{AlphaBalance, NetUid};

#[path = "ff.rs"]
mod ff;

/// The default horizons: one day, one week and four weeks of 12-second blocks.
pub const DEFAULT_HORIZONS: &str = "7200,50400,201600";

/// The watched items of the simulate observer, in trace order (the first three are the
/// pendings, indexes drain::VALIDATOR, drain::SERVER, drain::ROOT).
const ALPHA_OUT: u8 = 3;
const RECYCLED: u8 = 4;
const ISSUANCE: u8 = 5;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Oracle {
    Maintained,
    Frozen,
}

#[derive(Debug)]
pub struct SimArgs {
    pub seed: String,
    pub decls: String,
    pub out: String,
    pub label: String,
    pub blocks: u32,
    pub horizons: Vec<u32>,
    pub oracle: Oracle,
    pub corrections: bool,
    pub scenario: Scenario,
    pub state_dump: Option<String>,
    pub unseeded_log: Option<String>,
    /// `--engine fast` (ff.rs): the step engine; `exact` (the default): the block hook every block.
    pub fast: bool,
    /// `--step k`: the fast engine's step in blocks (default 360); the exact engine takes only 1.
    pub step: u32,
}

/// `--scenario`: none (the default: root dividends held), root-basket (root dividends paid into
/// the validators' baskets by the runtime, with one assumed split), root (root dividends sold into
/// the subnet's pool at each drain, as the root claim sells; the miners keep their alpha) or
/// root-miner (root sells as in root, and the miners sell their server alpha at each drain).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Scenario {
    None,
    RootBasket,
    Root,
    RootMiner,
}

impl Scenario {
    fn name(self) -> &'static str {
        match self {
            Scenario::None => "none",
            Scenario::RootBasket => "root-basket",
            Scenario::Root => "root",
            Scenario::RootMiner => "root-miner",
        }
    }

    /// Root sells its alpha at each drain: root and root-miner.
    fn root_sells(self) -> bool {
        matches!(self, Scenario::Root | Scenario::RootMiner)
    }
}

/// `--horizons`: a strictly increasing list of positive block counts, each at most `blocks`.
pub fn parse_horizons(s: &str, blocks: u32) -> Result<Vec<u32>, String> {
    let mut out: Vec<u32> = Vec::new();
    for part in s.split(',') {
        let h: u32 = part.trim().parse().map_err(|_| format!("horizon {part:?} is not a positive integer"))?;
        if h == 0 {
            return Err("a horizon must be positive".into());
        }
        if h > blocks {
            return Err(format!("horizon {h} is past the last simulated block (--blocks {blocks})"));
        }
        if let Some(&p) = out.last() {
            if h <= p {
                return Err(format!("horizons must be strictly increasing ({h} after {p})"));
            }
        }
        out.push(h);
    }
    Ok(out)
}

pub fn parse_args(a: &[String]) -> Result<SimArgs, String> {
    if a.len() < 3 || a[..3].iter().any(|x| x.starts_with("--")) {
        return Err("simulate needs <seed.json> <decls.txt> <out_dir> before its options".into());
    }
    let (mut label, mut blocks, mut horizons) = (None, None, None);
    let (mut oracle, mut corrections) = (Oracle::Maintained, true);
    let mut scenario = Scenario::None;
    let (mut state_dump, mut unseeded_log) = (None, None);
    let (mut fast, mut step) = (false, None);
    let mut i = 3;
    while i < a.len() {
        let v = a.get(i + 1).cloned().ok_or_else(|| format!("{} needs a value", a[i]))?;
        if v.starts_with("--") {
            return Err(format!("{} needs a value, not the option {v}", a[i]));
        }
        match a[i].as_str() {
            "--label" => label = Some(v),
            "--blocks" => blocks = Some(v.parse::<u32>().map_err(|_| format!("--blocks {v} is not a block count"))?),
            "--horizons" => horizons = Some(v),
            "--scenario" => {
                scenario = match v.as_str() {
                    "none" => Scenario::None,
                    "root-basket" => Scenario::RootBasket,
                    "root" => Scenario::Root,
                    "root-miner" => Scenario::RootMiner,
                    other => {
                        return Err(format!(
                            "scenario {other} is not built in this binary: only none (no discretionary sales, the default), root-basket (root dividends paid into the validators' baskets by the runtime, with one assumed split), root (root dividends sold into the subnet's pool at each drain) and root-miner (root sells as in root, and the miners sell their server alpha at each drain) are"
                        ));
                    }
                }
            }
            "--oracle" => {
                oracle = match v.as_str() {
                    "maintained" => Oracle::Maintained,
                    "frozen" => Oracle::Frozen,
                    other => return Err(format!("--oracle takes maintained|frozen, not {other}")),
                }
            }
            "--corrections" => {
                corrections = match v.as_str() {
                    "on" => true,
                    "off" => false,
                    other => return Err(format!("--corrections takes on|off, not {other}")),
                }
            }
            "--state-dump" => state_dump = Some(v),
            "--unseeded-log" => unseeded_log = Some(v),
            "--engine" => {
                fast = match v.as_str() {
                    "exact" => false,
                    "fast" => true,
                    other => return Err(format!("--engine takes exact|fast, not {other}")),
                }
            }
            "--step" => {
                step = Some(v.parse::<u32>().ok().filter(|k| *k >= 1).ok_or_else(|| format!("--step {v} is not a positive block count"))?)
            }
            other => return Err(format!("unknown simulate option {other}")),
        }
        i += 2;
    }
    if !fast && step.is_some_and(|k| k != 1) {
        return Err("--step above 1 needs --engine fast; the exact engine steps one block at a time".into());
    }
    if fast && scenario == Scenario::RootBasket {
        return Err("--engine fast does not build the root-basket scenario; use --engine exact".into());
    }
    if fast && !corrections {
        return Err("--engine fast runs with the corrections only; leave --corrections on".into());
    }
    let step = step.unwrap_or(if fast { 360 } else { 1 });
    let label: String = label.ok_or("simulate needs --label")?;
    if label.is_empty() || !label.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'-' || c == b'_') {
        return Err("--label takes letters, digits, - and _ only".into());
    }
    let blocks: u32 = blocks.ok_or("simulate needs --blocks")?;
    if blocks == 0 {
        return Err("--blocks must be positive".into());
    }
    let horizons = parse_horizons(horizons.as_deref().unwrap_or(DEFAULT_HORIZONS), blocks)?;
    Ok(SimArgs {
        seed: a[0].clone(),
        decls: a[1].clone(),
        out: a[2].clone(),
        label,
        blocks,
        horizons,
        oracle,
        corrections,
        scenario,
        state_dump,
        unseeded_log,
        fast,
        step,
    })
}

/// What happens to the withheld miner share at a drain: RecycleOrBurn at B, unset = Burn
/// (distribute_dividends_and_incentives matches try_get: Err(_) burns, run_coinbase.rs:840-849).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Disposal {
    Recycle,
    Burn,
}

/// RecycleOrBurn's raw value at B (SCALE enum: 0 = Burn, 1 = Recycle); None = the key is absent.
pub fn disposal_of(raw: Option<&[u8]>) -> Result<Disposal, String> {
    match raw {
        None => Ok(Disposal::Burn),
        Some([0]) => Ok(Disposal::Burn),
        Some([1]) => Ok(Disposal::Recycle),
        Some(other) => Err(format!("RecycleOrBurn value {other:?} is not a known variant")),
    }
}

/// floor(MinerBurned x bucket) in integers: MinerBurned is a U96F32 (32 fraction bits) stored as
/// its u128 bits, so the product is (bits x bucket) >> 32.
pub fn miner_burn_amount(bits: u128, bucket: u64) -> Result<u64, String> {
    let p = bits.checked_mul(u128::from(bucket)).ok_or("MinerBurned x bucket overflows u128")?;
    u64::try_from(p >> 32).map_err(|_| "the withheld amount does not fit a u64".to_string())
}

/// The TAO/USD record (pallet lib.rs:771-778).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Feed {
    pub accepted: u64,
    pub feed: u64,
    pub fed_at: u64,
}

/// The accepted price at `now` (tao_usd_price.rs:11-18): accepted raised by the per-block step of
/// itself, rounded up, per block since fed_at, never above the feed.
pub fn price_at(st: &Feed, now: u64) -> u64 {
    let blocks = now.saturating_sub(st.fed_at);
    let step: u64 = pallet_subtensor::TAO_USD_PRICE_MAX_STEP.mul_ceil(st.accepted);
    st.accepted.saturating_add(step.saturating_mul(blocks)).min(st.feed)
}

/// The record the feed extrinsic writes at block `now` with feed `price`
/// (do_feed_tao_usd_price, tao_usd_price.rs:38-51): at most one feed a block, the accepted price
/// settles at `now` and never exceeds the new feed.
pub fn feed_transition(st: &Feed, now: u64, price: u64) -> Result<Feed, String> {
    if price == 0 {
        return Err("a zero feed is refused by the chain".into());
    }
    if st.fed_at >= now {
        return Err(format!("already fed at block {} (now {now}): one feed a block", st.fed_at));
    }
    Ok(Feed { accepted: price_at(st, now).min(price), feed: price, fed_at: now })
}

/// 100 x (p_b - p_h) / p_b; None when p_b is not a positive finite price.
pub fn price_drop_pct(p_b: f64, p_h: f64) -> Option<f64> {
    (p_b.is_finite() && p_h.is_finite() && p_b > 0.0).then(|| 100.0 * (p_b - p_h) / p_b)
}

/// One horizon cell of the result: each value, or null with the reason.
#[derive(Clone, Debug, PartialEq)]
pub struct Cell {
    pub alpha_yield_pct: Option<f64>,
    pub price_drop_pct: Option<f64>,
    pub reason: Option<String>,
}

/// The read-out at horizons `hs` (all reached). `s0`: S0 at B per subnet of the emit set at B;
/// `drains`: the validator drains of the run; `prices`: block -> netuid -> spot price, holding
/// block `b` (read before any step) and each block b + h (read after that block's step).
pub fn readout(
    b: u32,
    hs: &[u32],
    s0: &BTreeMap<u16, S0>,
    drains: &[DrainRow],
    prices: &BTreeMap<u32, BTreeMap<u16, f64>>,
) -> BTreeMap<u16, BTreeMap<u32, Cell>> {
    let p_b = &prices[&b];
    let mut out = BTreeMap::new();
    for (&n, s) in s0 {
        let mut row = BTreeMap::new();
        for &h in hs {
            let mut reasons = Vec::new();
            let alpha = match s {
                S0::Rao(s0_rao) => {
                    Some(simyield::alpha_yield_pct(simyield::a_over_horizon(drains, n, b, h), *s0_rao))
                }
                S0::Null { alpha_out, subtracted, .. } => {
                    reasons.push(format!(
                        "alpha_yield_pct: the outstanding alpha base at the start block is not positive (SubnetAlphaOut {alpha_out} rao, subtracted {subtracted} rao)"
                    ));
                    None
                }
            };
            let ph = prices[&(b + h)].get(&n).copied().unwrap_or(f64::NAN);
            let pb = p_b.get(&n).copied().unwrap_or(f64::NAN);
            let drop = price_drop_pct(pb, ph);
            if drop.is_none() {
                reasons.push(format!("price_drop_pct: no positive pool price at the start block (price {pb})"));
            }
            let reason = (!reasons.is_empty()).then(|| reasons.join("; "));
            row.insert(h, Cell { alpha_yield_pct: alpha, price_drop_pct: drop, reason });
        }
        out.insert(n, row);
    }
    out
}

/// The subnets part of the result: {"<netuid>": {"<scenario>": {"<h>": cell}}}, keyed by the
/// scenario's own name ("none" or "root-basket").
pub fn subnets_json(cells: &BTreeMap<u16, BTreeMap<u32, Cell>>, scenario: &str) -> Value {
    let num = |x: Option<f64>| x.filter(|v| v.is_finite()).map(|v| json!(v)).unwrap_or(Value::Null);
    let mut subnets = Map::new();
    for (n, row) in cells {
        let mut hm = Map::new();
        for (h, c) in row {
            let mut cm = Map::new();
            cm.insert("alpha_yield_pct".into(), num(c.alpha_yield_pct));
            cm.insert("price_drop_pct".into(), num(c.price_drop_pct));
            if let Some(r) = &c.reason {
                cm.insert("reason".into(), json!(r));
            }
            hm.insert(h.to_string(), Value::Object(cm));
        }
        let mut sc = Map::new();
        sc.insert(scenario.into(), Value::Object(hm));
        subnets.insert(n.to_string(), Value::Object(sc));
    }
    Value::Object(subnets)
}

/// Write `bytes` to `path` atomically and write-once: first to `<path>.tmp` (create-new, synced),
/// then hard-linked to `path` (fails if `path` exists) and the temporary name removed.
fn write_atomic(path: &Path, bytes: &[u8]) {
    let tmp = tmp_of(path);
    crate::write_new(&tmp, bytes);
    fs::hard_link(&tmp, path).unwrap_or_else(|e| panic!("{} must not exist yet (write-once): {e}", path.display()));
    fs::remove_file(&tmp).expect("remove the temporary name");
}

fn tmp_of(path: &Path) -> PathBuf {
    let mut s = path.as_os_str().to_owned();
    s.push(".tmp");
    PathBuf::from(s)
}

/// The rest of the write-once preflight: the outputs (each named for the message) must be files
/// of their own. The finish writes --state-dump and --unseeded-log under the names given, so one
/// that names another output (the final file, an upto file, a temporary name, the log, a CSV) or
/// the other option would take that name first or break the final link. Paths are compared by
/// their resolved directory and file name; a directory that does not exist is a problem too, as
/// nothing could be written there. One line per problem; none when all is well.
fn output_clashes(outputs: &[(String, PathBuf)]) -> Vec<String> {
    let mut seen: BTreeMap<(PathBuf, std::ffi::OsString), &str> = BTreeMap::new();
    let mut out = Vec::new();
    for (what, p) in outputs {
        let Some(name) = p.file_name() else {
            out.push(format!("{what} {} names no file", p.display()));
            continue;
        };
        let dir = p.parent().filter(|d| !d.as_os_str().is_empty()).unwrap_or(Path::new("."));
        let Some(dir) = fs::canonicalize(dir).ok().filter(|d| d.is_dir()) else {
            out.push(format!("{what} {}: its directory does not exist", p.display()));
            continue;
        };
        if let Some(first) = seen.insert((dir, name.to_owned()), what.as_str()) {
            out.push(format!("{what} and {first} are the same file: {}", p.display()));
        }
    }
    out
}

/// A harness line at DEBUG: it goes to the run's log file only.
fn debug(text: &str) {
    if let Ok(mut g) = crate::LOGGER.file.lock() {
        if let Some(f) = g.as_mut() {
            let _ = writeln!(f, "DEBUG harness {text}");
        }
    }
}

/// A queue at B, from the seed: not read (the key is not in the seed), empty, or a count.
fn queue_status(kv: &Map<String, Value>, key: &[u8], count: impl Fn(&[u8]) -> Option<u64>) -> Value {
    match kv.get(&crate::tohex(key)) {
        None => json!("not read"),
        Some(Value::Null) => json!(0),
        Some(Value::String(s)) => count(&crate::unhex(s)).map(|c| json!(c)).unwrap_or_else(|| json!("undecodable")),
        Some(_) => json!("undecodable"),
    }
}

/// The run-level checks still to run when a result is written. They run only at the end of the
/// pass (Run::finish), after the last upto file: the drains of each pending against the epochs
/// of each subnet, and with the corrections on, the conservation of the harness buckets. An
/// upto file lists them; the final file is written only after they pass, so its list is empty.
fn checks_pending(complete: bool, corrections: bool) -> Vec<&'static str> {
    if complete {
        return Vec::new();
    }
    let mut v = vec!["drains_vs_epochs"];
    if corrections {
        v.push("bucket_conservation");
    }
    v
}

/// The queued-work flag from the queues at B: true when a queue read from the seed holds work;
/// false only when every queue was read and none holds any; otherwise "unknown" (a queue the
/// seed did not read, or could not decode, may hold work).
fn queued_work(queues: &[&Value]) -> Value {
    if queues.iter().any(|q| q.as_u64().is_some_and(|c| c > 0)) {
        json!(true)
    } else if queues.iter().all(|q| q.as_u64().is_some()) {
        json!(false)
    } else {
        json!("unknown")
    }
}

/// Item names for 32-byte storage prefixes, from the runtime's own storage info.
fn item_names() -> BTreeMap<Vec<u8>, String> {
    use frame_support::traits::StorageInfoTrait;
    let mut m = BTreeMap::new();
    for i in <node_subtensor_runtime::AllPalletsWithSystem as StorageInfoTrait>::storage_info() {
        let name = format!("{}.{}", String::from_utf8_lossy(&i.pallet_name), String::from_utf8_lossy(&i.storage_name));
        m.insert(i.prefix.to_vec(), name);
    }
    m
}

/// The assumptions this run applies, in plain words.
fn assumptions(oracle: Oracle, corrections: bool, scenario: Scenario) -> Vec<&'static str> {
    let mut a = vec![
        "every value names its phase: start prices are read on the seeded state before any step, later prices after the block's subtensor hook and the harness writes",
        match scenario {
            Scenario::None | Scenario::RootBasket => "no discretionary sales: miners and validators keep their alpha, root dividends stay unsold",
            Scenario::Root => "no discretionary sales but root's: miners and validators keep their alpha; root's dividends are sold as the scenario line says",
            Scenario::RootMiner => "no discretionary sales but root's and the miners': validators keep their alpha; root's dividends and the miners' held alpha are sold as the scenario line says",
        },
        "a fixed stand-in block author receives the pool fees",
        "no user extrinsics; governance and owner parameters stay as at the start block; queued scheduler and encrypted calls are logged, never run",
        "the chain's own epoch schedule runs as seeded, with its per-block cap and deferral; every epoch slot is taken as consistent",
        "gamma conversion runs as chain code inside the step, on the seeded inputs",
        "runtime code is pinned at the compiled spec version; no upgrade inside the horizon",
    ];
    a.push(match oracle {
        Oracle::Maintained => "the TAO/USD feed is re-sent after every block's subtensor hook with the start block's feed value",
        Oracle::Frozen => "the TAO/USD record is kept as at the start block, so it ages out",
    });
    if corrections {
        a.extend([
            "server and root pending emission are set aside every block, so the empty-neuron epoch pays and recycles nothing of them",
            "at a drain, the drain block's own server and root amounts are set aside and the root recycle is undone",
            "miner burned as the runtime's drain writes it: the withheld share over the server alpha, U96F32, truncating",
            "at a drain, the withheld miner share of the set-aside server alpha is recycled or burned per the subnet's recycle-or-burn setting (unset means burn); the rest is alpha held",
            match scenario {
                Scenario::None => "root dividends are alpha held, unsold",
                Scenario::RootBasket => {
                    "root basket (the one assumption of this scenario): at a drain, the runtime's own distribute_dividends_and_incentives pays the root alpha, split over the hotkeys of RootAlphaDividendsPerSubnet at the start block in fixed proportions of each recorded amount grossed up by the hotkey's take (the chain derives the split from each epoch); each take is staked, the rest is queued for the validator's basket and the chain's flush deposits it; a subnet with no record at the start block keeps its root alpha held"
                }
                Scenario::Root => {
                    "root sell: at each drain the whole root bucket (no validator take), with any lot carried from the subnet's earlier drain, is sold into that subnet's pool as the root claim sells basket alpha: the runtime's swap_alpha_for_tao, fee-free, at the swap's minimum price, in chunks of at most 1000 x SubnetAlphaIn; the TAO goes to the root subnet account and root reserves, with no per-hotkey root stake; a ReservesTooLow failure writes the lot off (burned), any other failure carries it to the next drain"
                }
                Scenario::RootMiner => {
                    "root and miner sell: root sells as in the root scenario (the whole root bucket and any carried lot, fee-free, at the swap's minimum price, in chunks of at most 1000 x SubnetAlphaIn, the TAO to the root subnet account; a ReservesTooLow failure writes the lot off, any other failure carries it); then, at the same drain, the miners' server alpha that is held (the server bucket less the withheld share), with any lot carried from the subnet's earlier drain, is sold into that subnet's pool as remove_stake sells it: one swap with the swap fee, at the swap's minimum price; the TAO leaves the subnet to a stand-in miner account (32 bytes of 8, no secret) and is recorded as a TAO outflow; the block author's share of the alpha fee is burned, as the chain burns it when a block has no author (a forecast block has none); alpha the price limit leaves unsold, and any lot whose sale fails, is carried to the next drain"
                }
            },
            "after a drain correction the stored root proportion is recomputed from the corrected alpha outstanding",
            "validator alpha credited to nobody by the empty-neuron epoch stays outstanding, as real stake would",
        ]);
    } else {
        a.push("no epoch corrections: the chain's empty-neuron epoch runs as is");
    }
    a
}

/// Correction counts and amounts (rao), for the meta.
#[derive(Default, Debug)]
struct Corr {
    set_aside: u64,
    undo: u64,
    mb_held: u64,
    split: u64,
    root_held: u64,
    root_basket: u64,
    root_sold: u64,
    root_written_off: u64,
    root_carried: u64,
    oracle: u64,
    server_set_aside_rao: u128,
    root_set_aside_rao: u128,
    drain_server_rao: u128,
    root_recycle_undone_rao: u128,
    miner_recycled_rao: u128,
    miner_burned_rao: u128,
    server_held_rao: u128,
    root_held_rao: u128,
    root_basket_rao: u128,
    root_sold_rao: u128,
    root_sold_tao_rao: u128,
    root_written_off_rao: u128,
    miner_sold: u64,
    miner_carried: u64,
    miner_sold_rao: u128,
    miner_sold_tao_rao: u128,
}

impl Corr {
    fn counts(&self) -> Value {
        json!({
            "pending_set_aside": self.set_aside,
            "drain_block_accrual_undo": self.undo,
            "miner_burned_held": self.mb_held,
            "miner_burn_split": self.split,
            "root_held": self.root_held,
        })
    }
    fn amounts(&self) -> Value {
        let s = |x: u128| json!(x.to_string());
        json!({
            "server_set_aside": s(self.server_set_aside_rao),
            "root_set_aside": s(self.root_set_aside_rao),
            "drain_block_server": s(self.drain_server_rao),
            "drain_block_root_recycle_undone": s(self.root_recycle_undone_rao),
            "miner_share_recycled": s(self.miner_recycled_rao),
            "miner_share_burned": s(self.miner_burned_rao),
            "server_held": s(self.server_held_rao),
            "root_held": s(self.root_held_rao),
        })
    }
}

/// RootAlphaDividendsPerSubnet (netuid Identity, hotkey Blake2_128Concat, u64) at B per subnet,
/// nonzero entries in key order; and the hotkeys of that record and of PendingBasketDeposits
/// (hotkey Blake2_128Concat, netuid Identity) at B.
fn basket_at_b(kv: &Map<String, Value>) -> (BTreeMap<u16, Vec<([u8; 32], u64)>>, Vec<[u8; 32]>) {
    let radps = crate::tohex(&crate::prefix("SubtensorModule", "RootAlphaDividendsPerSubnet"));
    let pbd = crate::tohex(&crate::prefix("SubtensorModule", "PendingBasketDeposits"));
    let mut split: BTreeMap<u16, Vec<([u8; 32], u64)>> = BTreeMap::new();
    let mut hot: BTreeSet<[u8; 32]> = BTreeSet::new();
    for (k, v) in kv {
        let raw = crate::unhex(k);
        if k.starts_with(&radps) && raw.len() == 32 + 2 + 16 + 32 {
            let n = u16::from_le_bytes([raw[32], raw[33]]);
            let h: [u8; 32] = raw[50..82].try_into().expect("32 bytes");
            let w = match v {
                Value::String(s) => <[u8; 8]>::try_from(crate::unhex(s).as_slice()).map(u64::from_le_bytes).unwrap_or(0),
                _ => 0,
            };
            if w > 0 {
                split.entry(n).or_default().push((h, w));
                hot.insert(h);
            }
        } else if k.starts_with(&pbd) && raw.len() == 32 + 16 + 32 + 2 && !v.is_null() {
            hot.insert(raw[48..80].try_into().expect("32 bytes"));
        }
    }
    (split, hot.into_iter().collect())
}

fn id_key(pallet: &str, item: &str, n: u16) -> Vec<u8> {
    [crate::prefix(pallet, item), n.to_le_bytes().to_vec()].concat()
}

fn read_raw(kv: &Map<String, Value>, key: &[u8]) -> Result<Option<Vec<u8>>, ()> {
    match kv.get(&crate::tohex(key)) {
        None => Err(()),
        Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => Ok(Some(crate::unhex(s))),
        Some(_) => Err(()),
    }
}

/// The value of a watched item at the end of the accrual phase: the old value of its first
/// write after the phase mark (None when the drain phase did not write it).
fn pre_drain(evs: &[Ev], item: u8, n: u16) -> Option<u64> {
    evs.iter()
        .skip_while(|e| **e != Ev::PhaseMark)
        .find_map(|e| match e {
            Ev::Write { item: i, netuid, old, .. } if *i == item && *netuid == n => Some(*old),
            _ => None,
        })
}

/// The empty-neuron root recycle of `r` rao on subnet `n` in the drain phase: three consecutive
/// watched writes, SubnetAlphaOut old -> old - r, AlphaRecycled old -> old + r, TotalAlphaIssuance
/// old -> old - r (recycle_subnet_alpha, coinbase/alpha.rs:44-48, then alpha-assets lib.rs:377-388).
/// A saturated subtraction (SubnetAlphaOut or TotalAlphaIssuance below r) does not match.
pub fn root_recycle_found(evs: &[Ev], n: u16, r: u64) -> bool {
    let drain: Vec<&Ev> = evs.iter().skip_while(|e| **e != Ev::PhaseMark).collect();
    drain.windows(3).any(|w| match (w[0], w[1], w[2]) {
        (
            Ev::Write { item: ALPHA_OUT, netuid: a, old: ao, new: an, .. },
            Ev::Write { item: RECYCLED, netuid: b, old: ro, new: rn, .. },
            Ev::Write { item: ISSUANCE, netuid: c, old: io, new: inew, .. },
        ) => {
            *a == n
                && *b == n
                && *c == n
                && ao.checked_sub(*an) == Some(r)
                && rn.checked_sub(*ro) == Some(r)
                && io.checked_sub(*inew) == Some(r)
        }
        _ => false,
    })
}

/// Subnet n's drain-phase writes of the server and root pendings and the three alpha counters,
/// in the order the runtime made them (for check messages).
fn drain_trail(evs: &[Ev], n: u16) -> String {
    let names = ["validator_pending", "server_pending", "root_pending", "SubnetAlphaOut", "AlphaRecycled", "TotalAlphaIssuance"];
    let w: Vec<String> = evs
        .iter()
        .skip_while(|e| **e != Ev::PhaseMark)
        .filter_map(|e| match e {
            Ev::Write { item, netuid, old, new, .. } if *netuid == n && *item >= SERVER => {
                names.get(usize::from(*item)).map(|name| format!("{name} {old}->{new}"))
            }
            _ => None,
        })
        .collect();
    if w.is_empty() { "none".into() } else { w.join(", ") }
}

/// The parts of subnet n's issuance gap now (for check messages).
fn issuance_parts(n: u16) -> String {
    let nn = NetUid::from(n);
    let total = alpha_u64(pallet_alpha_assets::TotalAlphaIssuance::<Runtime>::get(nn));
    let a_in = alpha_u64(pallet_subtensor::SubnetAlphaIn::<Runtime>::get(nn));
    let a_out = alpha_u64(pallet_subtensor::SubnetAlphaOut::<Runtime>::get(nn));
    let all = alpha_u64(SubtensorModule::get_alpha_issuance(nn));
    format!(
        "TotalAlphaIssuance {total} SubnetAlphaIn {a_in} SubnetAlphaOut {a_out} reservoir {}",
        i128::from(all) - i128::from(a_in) - i128::from(a_out)
    )
}

fn alpha_u64(a: AlphaBalance) -> u64 {
    use subtensor_runtime_common::Token;
    a.to_u64()
}

/// TotalAlphaIssuance - (SubnetAlphaIn + SubnetAlphaOut + the swap's alpha reservoir): the chain
/// mints into and recycles out of both sides alike, so a block's corrections must leave it as it
/// was before the block.
fn issuance_gap(n: u16) -> i128 {
    let nn = NetUid::from(n);
    i128::from(alpha_u64(pallet_alpha_assets::TotalAlphaIssuance::<Runtime>::get(nn)))
        - i128::from(alpha_u64(SubtensorModule::get_alpha_issuance(nn)))
}

fn spot_prices(netuids: &[u16]) -> BTreeMap<u16, f64> {
    netuids
        .iter()
        .map(|n| (*n, node_subtensor_runtime::Swap::current_price(NetUid::from(*n)).to_num::<f64>()))
        .collect()
}

/// The values a run takes from B (read on the seeded state, before any step).
struct AtB {
    emit: Vec<u16>,
    prices: BTreeMap<u16, f64>,
    feed: Option<Feed>,
    open_server: BTreeMap<u16, u64>,
    open_root: BTreeMap<u16, u64>,
    block_number: u32,
}

fn read_at_b(netuids: &[u16]) -> AtB {
    let emit = crate::emit_set();
    let prices = spot_prices(&emit);
    let feed = pallet_subtensor::TaoUsdPrice::<Runtime>::get().map(|s| Feed { accepted: s.accepted, feed: s.feed, fed_at: s.fed_at });
    let pend = |f: fn(NetUid) -> AlphaBalance| netuids.iter().map(|n| (*n, alpha_u64(f(NetUid::from(*n))))).collect();
    AtB {
        emit,
        prices,
        feed,
        open_server: pend(pallet_subtensor::PendingServerEmission::<Runtime>::get),
        open_root: pend(pallet_subtensor::PendingRootAlphaDivs::<Runtime>::get),
        block_number: System::block_number(),
    }
}

/// Refuse a content problem found before stepping: name it, remove the run's own log file (the
/// only output created so far) and exit 2.
fn refuse_run(log_path: &Path, why: &str) -> ! {
    eprintln!("REFUSE {why} (exit 2 before any stepping; nothing kept)");
    if let Ok(mut g) = crate::LOGGER.file.lock() {
        *g = None;
    }
    let _ = fs::remove_file(log_path);
    std::process::exit(2);
}

/// Everything from B a run needs, checked before stepping.
struct Plan {
    b0: u32,
    emit: Vec<u16>,
    p_b: BTreeMap<u16, f64>,
    feed_h: Option<Feed>,
    open_server: BTreeMap<u16, u64>,
    open_root: BTreeMap<u16, u64>,
    mb_raw: BTreeMap<u16, Option<Vec<u8>>>,
    mb_bits: BTreeMap<u16, u128>,
    rob_raw: BTreeMap<u16, Option<Vec<u8>>>,
    disposal: BTreeMap<u16, Disposal>,
    s0: BTreeMap<u16, S0>,
    queues: Value,
    queue_flag: Value,
    paged_notes: Vec<String>,
    /// RootAlphaDividendsPerSubnet at B per subnet: (hotkey, recorded alpha), in key order.
    root_split: BTreeMap<u16, Vec<([u8; 32], u64)>>,
    /// The hotkeys of that record and of PendingBasketDeposits at B (the basket counters).
    basket_hot: Vec<[u8; 32]>,
}

fn plan(a: &SimArgs, seed: &crate::Seed, decls: &str, at: AtB, log_path: &Path) -> Plan {
    let b0 = u32::try_from(seed.block).expect("u32 block");
    let refuse = |why: String| -> ! { refuse_run(log_path, &why) };
    if at.block_number != b0 {
        debug(&format!("System.Number on the seeded state is {} (start block {b0})", at.block_number));
    }
    // The oracle record at B: maintained needs it present and not stale at B+1.
    let feed_key = crate::prefix("SubtensorModule", "TaoUsdPrice");
    if a.oracle == Oracle::Maintained {
        match (read_raw(&seed.kv, &feed_key), at.feed) {
            (Err(()), _) => refuse("oracle maintained: the TAO/USD record was not read into the seed".into()),
            (Ok(_), None) => refuse(
                "oracle maintained: the TAO/USD record is missing at the start block, so gamma success cannot be claimed without an explicit initialization".into(),
            ),
            (Ok(_), Some(f)) => {
                let age = u64::from(b0 + 1).saturating_sub(f.fed_at);
                if age > pallet_subtensor::TAO_USD_PRICE_MAX_AGE {
                    refuse(format!(
                        "oracle maintained: the TAO/USD record is already stale at block {} (fed at {}, age {age} > {})",
                        b0 + 1,
                        f.fed_at,
                        pallet_subtensor::TAO_USD_PRICE_MAX_AGE
                    ));
                }
            }
        }
    }
    // MinerBurned and RecycleOrBurn at B for every subnet (a drain can come from any of them).
    let (mut mb_raw, mut mb_bits, mut rob_raw, mut disposal) = (BTreeMap::new(), BTreeMap::new(), BTreeMap::new(), BTreeMap::new());
    for &n in seed.netuids.iter().filter(|n| **n != 0) {
        let mb = read_raw(&seed.kv, &id_key("SubtensorModule", "MinerBurned", n));
        let rob = read_raw(&seed.kv, &id_key("SubtensorModule", "RecycleOrBurn", n));
        if !a.corrections {
            continue;
        }
        let mb = mb.unwrap_or_else(|_| refuse(format!("MinerBurned of netuid {n} was not read into the seed")));
        let rob = rob.unwrap_or_else(|_| refuse(format!("RecycleOrBurn of netuid {n} was not read into the seed")));
        let bits = match &mb {
            None => 0u128,
            Some(raw) => <[u8; 16]>::try_from(raw.as_slice())
                .map(u128::from_le_bytes)
                .unwrap_or_else(|_| refuse(format!("MinerBurned of netuid {n} is not 16 bytes"))),
        };
        if bits > 1u128 << 32 {
            refuse(format!("MinerBurned of netuid {n} is above 1"));
        }
        let d = disposal_of(rob.as_deref()).unwrap_or_else(|e| refuse(format!("netuid {n}: {e}")));
        mb_raw.insert(n, mb);
        mb_bits.insert(n, bits);
        rob_raw.insert(n, rob);
        disposal.insert(n, d);
    }
    // S0 per subnet of the emit set at B; an input the seed did not read is refused.
    let view = SeedView::from_seed(&seed.kv, decls).unwrap_or_else(|e| refuse(format!("seed view: {e}")));
    let mut s0 = BTreeMap::new();
    for &n in &at.emit {
        match simyield::s0_at_b(&view, n) {
            Ok(v) => {
                s0.insert(n, v);
            }
            Err(e) => refuse(format!("the outstanding alpha base of netuid {n} needs an input the seed did not read: {e:?}")),
        }
    }
    // The queues at B (logged, never run): Scheduler.Agenda[B+1] and the encrypted-extrinsic count.
    let agenda = [crate::prefix("Scheduler", "Agenda"), crate::hashed("Twox64Concat", &(b0 + 1).to_le_bytes())].concat();
    let shield = crate::prefix("MevShield", "CounterForPendingExtrinsics");
    let q_agenda = queue_status(&seed.kv, &agenda, |raw| Compact::<u32>::decode(&mut &raw[..]).ok().map(|c| u64::from(c.0)));
    let q_shield = queue_status(&seed.kv, &shield, |raw| <[u8; 4]>::try_from(raw).ok().map(|b| u64::from(u32::from_le_bytes(b))));
    // The subnet lifecycle queues on_idle works through: dissolution clean-up and network
    // registration (SCALE vectors: a compact length first), and a clean-up in progress.
    let vec_len = |raw: &[u8]| Compact::<u32>::decode(&mut &raw[..]).ok().map(|c| u64::from(c.0));
    let q_dissolve = queue_status(&seed.kv, &crate::prefix("SubtensorModule", "DissolveCleanupQueue"), vec_len);
    let q_dissolving =
        queue_status(&seed.kv, &crate::prefix("SubtensorModule", "CurrentDissolveCleanupStatus"), |raw| (!raw.is_empty()).then_some(1));
    let q_register = queue_status(&seed.kv, &crate::prefix("SubtensorModule", "NetworkRegistrationQueue"), vec_len);
    let queue_flag = queued_work(&[&q_agenda, &q_shield, &q_dissolve, &q_dissolving, &q_register]);
    let queues = json!({
        "scheduler_agenda_next_block": q_agenda,
        "encrypted_extrinsics_pending": q_shield,
        "dissolve_cleanup_queue": q_dissolve,
        "dissolve_cleanup_in_progress": q_dissolving,
        "network_registration_queue": q_register,
    });
    // Prefixes the decls declare as read in full that hold no key: an empty read and no read
    // look the same in a seed (it records no per-prefix read), so this is noted, not refused.
    let mut paged_notes = Vec::new();
    for line in decls.lines() {
        let t: Vec<&str> = line.split('#').next().unwrap_or("").split_whitespace().collect();
        if t.len() >= 3 && t[2] == "DMAP" {
            let p = crate::tohex(&crate::prefix(t[0], t[1]));
            if !seed.kv.keys().any(|k| k.starts_with(&p)) {
                paged_notes.push(format!(
                    "{}.{} is declared as read in full but the seed holds none of its keys; the seed cannot show whether it was read",
                    t[0], t[1]
                ));
            }
        }
    }
    let (root_split, basket_hot) = basket_at_b(&seed.kv);
    if a.scenario == Scenario::RootBasket && root_split.is_empty() {
        refuse("--scenario root-basket needs RootAlphaDividendsPerSubnet in the seed, and the seed holds none of its keys".into());
    }
    Plan {
        b0,
        emit: at.emit,
        p_b: at.prices,
        feed_h: at.feed,
        open_server: at.open_server,
        open_root: at.open_root,
        mb_raw,
        mb_bits,
        rob_raw,
        disposal,
        s0,
        queues,
        queue_flag,
        paged_notes,
        root_split,
        basket_hot,
    }
}

/// The state of one simulate pass.
struct Run<'a> {
    a: &'a SimArgs,
    p: &'a Plan,
    label: String,
    outd: PathBuf,
    shas: [String; 3],
    netuids: Vec<u16>,
    non_root: Vec<u16>,
    trace: &'a RefCell<Trace>,
    rl: Option<&'a RefCell<ReadLog>>,
    parent: H256,
    server_bucket: BTreeMap<u16, u128>,
    root_bucket: BTreeMap<u16, u128>,
    inflow_s: BTreeMap<u16, u128>,
    inflow_r: BTreeMap<u16, u128>,
    acc_s: BTreeMap<u16, u128>,
    acc_r: BTreeMap<u16, u128>,
    held_s: BTreeMap<u16, u128>,
    held_r: BTreeMap<u16, u128>,
    /// root-basket: the root bucket paid through the runtime's payout, per subnet.
    basket_r: BTreeMap<u16, u128>,
    /// root: the root alpha sold, written off, and carried unsold to the next drain, per subnet;
    /// and the carried sales' errors by name.
    sold_r: BTreeMap<u16, u128>,
    written_r: BTreeMap<u16, u128>,
    unsold_r: BTreeMap<u16, u128>,
    root_fail: BTreeMap<String, u64>,
    /// root-miner: the miners' held server alpha sold, and carried unsold to the next drain, per
    /// subnet; and the carried sales' errors by name.
    sold_s: BTreeMap<u16, u128>,
    unsold_s: BTreeMap<u16, u128>,
    miner_fail: BTreeMap<String, u64>,
    /// The basket counters (escrow alpha of the basket hotkeys, pending deposits, entries): at B
    /// and at the latest mark.
    bk0: Option<(u128, u128, u64)>,
    bk_now: Option<(u32, u128, u128, u64)>,
    miner_x: BTreeMap<u16, u128>,
    /// MinerBurned of each subnet as it stands (U96F32 bits): its value at B, then each drain's write.
    mb_now: BTreeMap<u16, u128>,
    epochs: BTreeMap<u16, u64>,
    tots: [drain::RunTotals; 3],
    drains_v: Vec<DrainRow>,
    corr: Corr,
    chk: drain::RunTotals,
    prices: BTreeMap<u32, BTreeMap<u16, f64>>,
    dlog: std::io::BufWriter<fs::File>,
    csv: std::io::BufWriter<fs::File>,
    us_tot: [u64; 5],
    kinds: BTreeMap<&'static str, u64>,
    next_h: usize,
    t_all: Instant,
    /// Per pending (validator, server, root): the drains that moved alpha (count, rao) and the
    /// first of them.
    nz: [(u64, u128); 3],
    nz_first: [Option<DrainRow>; 3],
    /// The first block with a committed gamma conversion (a GammaEmissionMinted event).
    gm_first: Option<u32>,
    root_prop_refreshes: u64,
}

impl Run<'_> {
    fn on(&self, on: bool, t: u32) {
        if let Some(rl) = self.rl {
            let mut r = rl.borrow_mut();
            r.on = on;
            r.block = t;
        }
    }

    fn meta(&self, hs: &[u32], complete: bool, blocks_run: u32) -> Value {
        let v = &node_subtensor_runtime::VERSION;
        let mut m = Map::new();
        m.insert("complete".into(), json!(complete));
        m.insert("run_checks_pending".into(), json!(checks_pending(complete, self.a.corrections)));
        m.insert("sim_block".into(), json!(self.p.b0));
        m.insert("horizons".into(), json!(hs));
        m.insert("blocks".into(), json!(self.a.blocks));
        m.insert("blocks_run".into(), json!(blocks_run));
        m.insert("sim_s".into(), json!((self.t_all.elapsed().as_secs_f64() * 1000.0).round() / 1000.0));
        m.insert("scenario".into(), json!(self.a.scenario.name()));
        m.insert("oracle".into(), json!(if self.a.oracle == Oracle::Maintained { "maintained" } else { "frozen" }));
        m.insert("corrections_enabled".into(), json!(self.a.corrections));
        m.insert("corrections".into(), self.corr.counts());
        m.insert("correction_amounts_rao".into(), self.corr.amounts());
        if self.a.scenario.root_sells() {
            if let Some(Value::Object(c)) = m.get_mut("corrections") {
                c.insert("root_sold".into(), json!(self.corr.root_sold));
                c.insert("root_written_off".into(), json!(self.corr.root_written_off));
                c.insert("root_carried".into(), json!(self.corr.root_carried));
            }
            if let Some(Value::Object(c)) = m.get_mut("correction_amounts_rao") {
                c.insert("root_sold".into(), json!(self.corr.root_sold_rao.to_string()));
                c.insert("root_written_off".into(), json!(self.corr.root_written_off_rao.to_string()));
            }
            let unsold: u128 = self.unsold_r.values().sum();
            let per_block = if blocks_run > 0 { self.corr.root_sold_tao_rao as f64 / 1e9 / f64::from(blocks_run) } else { 0.0 };
            m.insert(
                "root_sell".into(),
                json!({
                    "lots_sold": self.corr.root_sold,
                    "alpha_sold": self.corr.root_sold_rao.to_string(),
                    "tao_received": self.corr.root_sold_tao_rao.to_string(),
                    "tao_per_block": per_block,
                    "lots_written_off": self.corr.root_written_off,
                    "alpha_written_off": self.corr.root_written_off_rao.to_string(),
                    "lots_carried": self.corr.root_carried,
                    "alpha_unsold_now": unsold.to_string(),
                    "carry_errors": self.root_fail,
                }),
            );
        }
        if self.a.scenario == Scenario::RootMiner {
            let unsold: u128 = self.unsold_s.values().sum();
            let per_block = if blocks_run > 0 { self.corr.miner_sold_tao_rao as f64 / 1e9 / f64::from(blocks_run) } else { 0.0 };
            m.insert(
                "miner_sell".into(),
                json!({
                    "lots_sold": self.corr.miner_sold,
                    "alpha_sold": self.corr.miner_sold_rao.to_string(),
                    "tao_received": self.corr.miner_sold_tao_rao.to_string(),
                    "tao_per_block": per_block,
                    "lots_carried": self.corr.miner_carried,
                    "alpha_unsold_now": unsold.to_string(),
                    "carry_errors": self.miner_fail,
                }),
            );
        }
        if self.a.scenario == Scenario::RootBasket {
            if let Some(Value::Object(c)) = m.get_mut("corrections") {
                c.insert("root_basket".into(), json!(self.corr.root_basket));
            }
            if let Some(Value::Object(c)) = m.get_mut("correction_amounts_rao") {
                c.insert("root_basket".into(), json!(self.corr.root_basket_rao.to_string()));
            }
            let (e0, p0, c0) = self.bk0.unwrap_or_default();
            let (at, e, p, c) = self.bk_now.unwrap_or((self.p.b0, e0, p0, c0));
            m.insert(
                "basket".into(),
                json!({
                    "hotkeys": self.p.basket_hot.len(),
                    "split_subnets": self.p.root_split.len(),
                    "at_block": at,
                    "escrow_alpha_start": e0.to_string(),
                    "escrow_alpha_now": e.to_string(),
                    "escrow_alpha_credited": (i128::try_from(e).unwrap_or(i128::MAX) - i128::try_from(e0).unwrap_or(i128::MAX)).to_string(),
                    "pending_deposits_start": p0.to_string(),
                    "pending_deposits_now": p.to_string(),
                    "pending_entries_start": c0,
                    "pending_entries_now": c,
                }),
            );
        }
        m.insert("oracle_writes".into(), json!(self.corr.oracle));
        m.insert("root_prop_refreshes".into(), json!(self.root_prop_refreshes));
        m.insert("gamma_conversions_committed".into(), json!(self.kinds.get("gamma_emission_minted").copied().unwrap_or(0)));
        m.insert("seed_sha12".into(), json!(self.shas[0]));
        m.insert("decls_sha12".into(), json!(self.shas[1]));
        m.insert("binary_sha12".into(), json!(self.shas[2]));
        m.insert("spec_version".into(), json!(v.spec_version));
        m.insert("queues_at_start".into(), self.p.queues.clone());
        m.insert("queued_work_flag".into(), self.p.queue_flag.clone());
        m.insert("emit_set_size".into(), json!(self.p.emit.len()));
        m.insert("assumptions".into(), json!(assumptions(self.a.oracle, self.a.corrections, self.a.scenario)));
        m.insert("seed_notes".into(), json!(self.p.paged_notes));
        m.insert(
            "author".into(),
            json!("a fixed stand-in block author: one Aura authority, a public key of 32 bytes of 7 with no secret"),
        );
        Value::Object(m)
    }

    fn result(&self, hs: &[u32], complete: bool, blocks_run: u32) -> Vec<u8> {
        let cells = readout(self.p.b0, hs, &self.p.s0, &self.drains_v, &self.prices);
        let mut top = Map::new();
        top.insert("meta".into(), self.meta(hs, complete, blocks_run));
        top.insert("subnets".into(), subnets_json(&cells, self.a.scenario.name()));
        let mut s = serde_json::to_string(&Value::Object(top)).expect("result json");
        s.push('\n');
        s.into_bytes()
    }
}

impl Run<'_> {
    /// One block t, inside the observer's externalities.
    fn block(&mut self, t: u32) {
        let tb = u64::from(t);
        let limits = BlockWeights::get();
        let digest = Digest { logs: vec![DigestItem::PreRuntime(AURA_ENGINE_ID, Slot::from(tb).encode())] };
        // Before the step, for the alpha check of the subnets that will drain.
        let gap0: BTreeMap<u16, i128> =
            if self.a.corrections { self.non_root.iter().map(|n| (*n, issuance_gap(*n))).collect() } else { BTreeMap::new() };

        self.on(true, t);
        let c0 = Instant::now();
        System::reset_events();
        System::initialize(&t, &self.parent, &digest);
        let c1 = Instant::now();
        let init = SubtensorModule::on_initialize(t);
        System::register_extra_weight_unchecked(init.saturating_add(limits.base_block), DispatchClass::Mandatory);
        let c2 = Instant::now();
        self.on(false, t);

        // The block's record: drains of the three pendings, checked.
        let stepped: Vec<u16> = self
            .netuids
            .iter()
            .filter(|n| pallet_subtensor::LastMechansimStepBlock::<Runtime>::get(NetUid::from(**n)) == tb)
            .copied()
            .collect();
        for n in &stepped {
            *self.epochs.entry(*n).or_default() += 1;
        }
        let (evs, open) = self.trace.borrow_mut().take();
        if open != 0 {
            self.chk.error(format!("block {t}: {open} storage transaction(s) open after on_initialize"));
        }
        let rv = drain::analyze_item(t, &evs, &stepped, VALIDATOR, "PendingValidatorEmission");
        let rs = drain::analyze_item(t, &evs, &stepped, SERVER, "PendingServerEmission");
        let rr = drain::analyze_item(t, &evs, &stepped, ROOT, "PendingRootAlphaDivs");
        // The validator and server pendings accrue for every emitting subnet in every block
        // (run_coinbase.rs:379, :394); the root pending only while the root sell flag is on.
        if !rv.no_accrual.is_empty() || !rs.no_accrual.is_empty() {
            let emit = crate::emit_set();
            for n in rv.no_accrual.iter().chain(rs.no_accrual.iter()) {
                if emit.contains(n) {
                    self.chk.error(format!("block {t} netuid {n}: a drain without an accrual write, yet in the emit set"));
                }
            }
        }
        for (n, (o, nw)) in &rs.accrual {
            *self.acc_s.entry(*n).or_default() += u128::from(nw.saturating_sub(*o));
        }
        for (n, (o, nw)) in &rr.accrual {
            *self.acc_r.entry(*n).or_default() += u128::from(nw.saturating_sub(*o));
        }
        let server_drained: BTreeMap<u16, u64> = rs.drains.iter().map(|d| (d.netuid, d.drained_rao)).collect();
        let root_drained: BTreeMap<u16, u64> = rr.drains.iter().map(|d| (d.netuid, d.drained_rao)).collect();
        for (item, res) in [("validator", &rv), ("server", &rs), ("root", &rr)] {
            for d in &res.drains {
                writeln!(self.dlog, "{},{},{item},{}", d.block, d.netuid, d.drained_rao).expect("drain log row");
            }
        }
        for (i, res) in [&rv, &rs, &rr].into_iter().enumerate() {
            for d in res.drains.iter().filter(|d| d.drained_rao > 0) {
                self.nz[i].0 += 1;
                self.nz[i].1 += u128::from(d.drained_rao);
                if self.nz_first[i].is_none() {
                    self.nz_first[i] = Some(*d);
                }
            }
        }
        self.drains_v.extend(rv.drains.iter().copied());
        let n_drains = [rv.drains.len(), rs.drains.len(), rr.drains.len()];
        for (i, res) in [rv, rs, rr].into_iter().enumerate() {
            self.tots[i].add(res, false);
            self.tots[i].rows.clear();
        }

        // The corrections, then the oracle write: harness writes between the hook and on_idle.
        let mut bc = [0u64; 6];
        if self.a.corrections {
            self.correct(t, &evs, &stepped, &server_drained, &root_drained, &gap0, &mut bc);
            if bc[1] > 0 || bc[3] > 0 {
                // The chain stored RootProp in its hook from the uncorrected alpha outstanding;
                // recompute it from the corrected state (block_step.rs update_root_prop).
                SubtensorModule::update_root_prop();
                self.root_prop_refreshes += 1;
            }
        }
        if self.a.oracle == Oracle::Maintained {
            self.feed(t);
            bc[5] = 1;
        }
        let (hev, hopen) = self.trace.borrow_mut().take();
        if hopen != 0 || hev.iter().any(|e| !matches!(e, Ev::Write { .. })) {
            self.chk.error(format!("block {t}: the harness writes touched the phase mark or left a transaction open"));
        }
        if self.a.horizons.contains(&(t - self.p.b0)) {
            let p = spot_prices(&self.p.emit);
            self.prices.insert(t, p);
        }
        let c3 = Instant::now();

        self.on(true, t);
        let remaining = limits.max_block.saturating_sub(System::block_weight().total());
        if remaining.all_gt(Weight::zero()) {
            let idle = SubtensorModule::on_idle(t, remaining);
            System::register_extra_weight_unchecked(idle, DispatchClass::Mandatory);
        }
        self.on(false, t);
        let c4 = Instant::now();
        let (iev, iopen) = self.trace.borrow_mut().take();
        for e in &iev {
            match e {
                Ev::Write { item, netuid, .. } if *item <= ROOT => {
                    self.chk.error(format!("block {t} netuid {netuid}: on_idle wrote the pending item {item}"))
                }
                Ev::Unexpected(s) => self.chk.error(format!("block {t}: on_idle: {s}")),
                _ => {}
            }
        }
        if iopen != 0 {
            self.chk.error(format!("block {t}: {iopen} storage transaction(s) open after on_idle"));
        }
        let (mut events, mut gm, mut def, mut skip) = (0u64, 0u64, 0u64, 0u64);
        for rec in System::events() {
            events += 1;
            if let RuntimeEvent::SubtensorModule(ev) = &rec.event {
                match ev {
                    pallet_subtensor::Event::GammaEmissionMinted { .. } => gm += 1,
                    pallet_subtensor::Event::EpochDeferred { .. } => def += 1,
                    pallet_subtensor::Event::EpochSkipped { .. } => skip += 1,
                    _ => {}
                }
            }
        }
        if gm > 0 && self.gm_first.is_none() {
            self.gm_first = Some(t);
        }
        for (k, v) in [("events", events), ("gamma_emission_minted", gm), ("epoch_deferred", def), ("epoch_skipped", skip)] {
            *self.kinds.entry(k).or_default() += v;
        }

        let c5 = Instant::now();
        self.on(true, t);
        crate::finalize_no_root();
        self.parent = crate::synthetic_parent(t);
        self.on(false, t);
        let c6 = Instant::now();
        let us = |a: Instant, b: Instant| b.duration_since(a).as_micros() as u64;
        let row = [us(c0, c1), us(c1, c2), us(c2, c3), us(c3, c4), us(c5, c6)];
        for k in 0..5 {
            self.us_tot[k] += row[k];
        }
        writeln!(
            self.csv,
            "{t},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{}",
            row[0], row[1], row[2], row[3], row[4],
            stepped.len(), n_drains[0], n_drains[1], n_drains[2],
            bc[0], bc[1], bc[2], bc[3], bc[4], bc[5],
            events, gm, def, skip, init.ref_time()
        )
        .expect("csv row");
    }
}

impl Run<'_> {
    /// The corrections of block t, in order, each checked; `bc` counts them for the block row.
    #[allow(clippy::too_many_arguments)]
    fn correct(
        &mut self,
        t: u32,
        evs: &[Ev],
        stepped: &[u16],
        server_drained: &BTreeMap<u16, u64>,
        root_drained: &BTreeMap<u16, u64>,
        gap0: &BTreeMap<u16, i128>,
        bc: &mut [u64; 6],
    ) {
        use pallet_alpha_assets::{AlphaRecycled, TotalAlphaIssuance};
        use pallet_subtensor::{PendingRootAlphaDivs, PendingServerEmission, SubnetAlphaOut};
        let get = |f: fn(NetUid) -> AlphaBalance, n: u16| alpha_u64(f(NetUid::from(n)));

        // Pending set aside: every subnet's server and root pending into the buckets.
        for &n in &self.non_root {
            let nn = NetUid::from(n);
            let s = get(PendingServerEmission::<Runtime>::get, n);
            if s != 0 {
                *self.server_bucket.entry(n).or_default() += u128::from(s);
                *self.inflow_s.entry(n).or_default() += u128::from(s);
                self.corr.server_set_aside_rao += u128::from(s);
                PendingServerEmission::<Runtime>::insert(nn, AlphaBalance::from(0u64));
                self.corr.set_aside += 1;
                bc[0] += 1;
            }
            let r = get(PendingRootAlphaDivs::<Runtime>::get, n);
            if r != 0 {
                *self.root_bucket.entry(n).or_default() += u128::from(r);
                *self.inflow_r.entry(n).or_default() += u128::from(r);
                self.corr.root_set_aside_rao += u128::from(r);
                PendingRootAlphaDivs::<Runtime>::insert(nn, AlphaBalance::from(0u64));
                self.corr.set_aside += 1;
                bc[0] += 1;
            }
        }
        for &n in &self.non_root {
            if get(PendingServerEmission::<Runtime>::get, n) != 0 || get(PendingRootAlphaDivs::<Runtime>::get, n) != 0 {
                self.chk.error(format!("block {t} netuid {n}: a server or root pending is not zero after the set-aside"));
            }
        }

        for &d in stepped.iter().filter(|n| **n != 0) {
            let dn = NetUid::from(d);
            let s_d = server_drained.get(&d).copied().unwrap_or(0);
            let r_d = root_drained.get(&d).copied().unwrap_or(0);
            let pre_rec = pre_drain(evs, RECYCLED, d).unwrap_or_else(|| get(AlphaRecycled::<Runtime>::get, d));
            let pre_iss = pre_drain(evs, ISSUANCE, d).unwrap_or_else(|| get(TotalAlphaIssuance::<Runtime>::get, d));

            // Drain-block accrual undo: the amounts this drain took go to the buckets, and the
            // empty-neuron recycle of the root amount is reversed.
            if s_d > 0 || r_d > 0 {
                *self.server_bucket.entry(d).or_default() += u128::from(s_d);
                *self.inflow_s.entry(d).or_default() += u128::from(s_d);
                *self.root_bucket.entry(d).or_default() += u128::from(r_d);
                *self.inflow_r.entry(d).or_default() += u128::from(r_d);
                self.corr.drain_server_rao += u128::from(s_d);
                if r_d > 0 {
                    let rec = get(AlphaRecycled::<Runtime>::get, d);
                    if !root_recycle_found(evs, d, r_d) || rec < r_d {
                        self.chk.error(format!(
                            "block {t} netuid {d}: the root recycle of {r_d} rao at the drain is not in the block's record as one exact, unsaturated recycle (root pending at the start {}; AlphaRecycled now {rec}; drain-phase writes: {})",
                            self.p.open_root.get(&d).copied().unwrap_or(0),
                            drain_trail(evs, d)
                        ));
                    } else {
                        let out = get(SubnetAlphaOut::<Runtime>::get, d);
                        let iss = get(TotalAlphaIssuance::<Runtime>::get, d);
                        match (out.checked_add(r_d), iss.checked_add(r_d)) {
                            (Some(o), Some(i)) => {
                                SubnetAlphaOut::<Runtime>::insert(dn, AlphaBalance::from(o));
                                AlphaRecycled::<Runtime>::insert(dn, AlphaBalance::from(rec - r_d));
                                TotalAlphaIssuance::<Runtime>::insert(dn, AlphaBalance::from(i));
                                self.corr.root_recycle_undone_rao += u128::from(r_d);
                            }
                            _ => self.chk.error(format!("block {t} netuid {d}: undoing the root recycle overflows")),
                        }
                    }
                }
                self.corr.undo += 1;
                bc[1] += 1;
            }
            let trail = drain_trail(evs, d);
            self.at_drain(t, d, pre_rec, pre_iss, gap0, bc, &trail);
        }
    }
}

impl Run<'_> {
    /// At the drain of subnet d, after the undo: miner burn split, miner burned as the drain writes it, root held,
    /// then the checks of the alpha counters.
    #[allow(clippy::too_many_arguments)]
    fn at_drain(&mut self, t: u32, d: u16, pre_rec: u64, pre_iss: u64, gap0: &BTreeMap<u16, i128>, bc: &mut [u64; 6], trail: &str) {
        use pallet_alpha_assets::{AlphaBurned, AlphaRecycled, TotalAlphaIssuance};
        use pallet_subtensor::SubnetAlphaOut;
        let get = |f: fn(NetUid) -> AlphaBalance, n: u16| alpha_u64(f(NetUid::from(n)));
        let dn = NetUid::from(d);

        // Root basket (--scenario root-basket): the root bucket through the runtime's own payout,
        // before the MinerBurned write below (the call writes MinerBurned from its empty incentives).
        let mut rb_paid = false;
        if self.a.scenario == Scenario::RootBasket {
            let rb = self.root_bucket.get(&d).copied().unwrap_or(0);
            if let (Some(split), true) = (self.p.root_split.get(&d), rb > 0) {
                let divs = root_basket_split(split, u64::try_from(rb).unwrap_or(u64::MAX));
                if !divs.is_empty() {
                    SubtensorModule::distribute_dividends_and_incentives(dn, AlphaBalance::from(0u64), BTreeMap::new(), BTreeMap::new(), divs);
                    self.root_bucket.remove(&d);
                    *self.basket_r.entry(d).or_default() += rb;
                    self.corr.root_basket += 1;
                    self.corr.root_basket_rao += rb;
                    rb_paid = true;
                }
            }
        }

        // Miner burn split: floor(MinerBurned x the server bucket), MinerBurned as it stood before
        // this drain, recycled or burned.
        let bucket = self.server_bucket.remove(&d).unwrap_or(0);
        let bucket64 = u64::try_from(bucket).unwrap_or(u64::MAX);
        let bits = self.mb_now[&d];
        let x = match miner_burn_amount(bits, bucket64) {
            Ok(x) => x,
            Err(e) => {
                self.chk.error(format!("block {t} netuid {d}: {e}"));
                0
            }
        };
        // The same floor through the chain's fixed-point type, as a cross-check.
        let fx: u64 = U96F32::from_bits(bits).saturating_mul(U96F32::saturating_from_num(bucket64)).to_num::<u64>();
        if fx != x || u128::from(bucket64) != bucket {
            self.chk.error(format!("block {t} netuid {d}: the withheld amount {x} differs from the fixed-point floor {fx}"));
        }
        // Miner burned as the runtime's drain writes it (run_coinbase.rs:887-892): the withheld
        // incentive over the total incentive, U96F32, truncating, 0 when the total is 0.
        let mb = U96F32::saturating_from_num(x)
            .checked_div(U96F32::saturating_from_num(bucket64))
            .unwrap_or_else(|| U96F32::saturating_from_num(0));
        pallet_subtensor::MinerBurned::<Runtime>::insert(dn, mb);
        self.mb_now.insert(d, mb.to_bits());
        self.corr.mb_held += 1;
        bc[2] += 1;
        if pallet_subtensor::MinerBurned::<Runtime>::get(dn) != mb {
            self.chk.error(format!("block {t} netuid {d}: MinerBurned is not the drain's withheld proportion after the drain"));
        }
        let state = || (get(AlphaRecycled::<Runtime>::get, d), get(AlphaBurned::<Runtime>::get, d), get(SubnetAlphaOut::<Runtime>::get, d));
        let before = state();
        match self.p.disposal[&d] {
            Disposal::Recycle => SubtensorModule::recycle_subnet_alpha(dn, AlphaBalance::from(x)),
            Disposal::Burn => SubtensorModule::burn_subnet_alpha(dn, AlphaBalance::from(x)),
        }
        let after = state();
        // The expected way, decoded again from the start block's raw value: 1 = Recycle.
        let recycle = self.p.rob_raw[&d].as_deref() == Some(&[1u8][..]);
        let moved = (
            i128::from(after.0) - i128::from(before.0),
            i128::from(after.1) - i128::from(before.1),
            i128::from(before.2) - i128::from(after.2),
        );
        let xi = i128::from(x);
        if moved != if recycle { (xi, 0, xi) } else { (0, xi, 0) } {
            self.chk.error(format!(
                "block {t} netuid {d}: the withheld share {x} moved (recycled, burned, alpha out down) = {moved:?}, recycle expected: {recycle}"
            ));
        }
        if recycle {
            self.corr.miner_recycled_rao += u128::from(x);
        } else {
            self.corr.miner_burned_rao += u128::from(x);
        }
        *self.miner_x.entry(d).or_default() += u128::from(x);
        let kept = bucket - u128::from(x);
        if self.a.scenario == Scenario::RootMiner {
            // Sold below, after root's sale.
            *self.unsold_s.entry(d).or_default() += kept;
        } else {
            *self.held_s.entry(d).or_default() += kept;
            self.corr.server_held_rao += kept;
        }
        self.corr.split += 1;
        bc[3] += 1;

        // Root sell (--scenario root and root-miner): the bucket and any carried lot sold as the
        // root claim sells.
        if self.a.scenario.root_sells() {
            let lot = self.root_bucket.remove(&d).unwrap_or(0) + self.unsold_r.remove(&d).unwrap_or(0);
            if lot > 0 {
                let lot64 = u64::try_from(lot).unwrap_or(u64::MAX);
                let terminal: sp_runtime::DispatchError = pallet_subtensor_swap::Error::<Runtime>::ReservesTooLow.into();
                match root_sell(dn, lot64) {
                    Ok(tao) => {
                        use sp_runtime::Saturating as _;
                        use subtensor_runtime_common::TaoBalance;
                        let t = TaoBalance::from(tao);
                        pallet_subtensor::SubnetRootSellTao::<Runtime>::mutate(dn, |v| *v = (*v).saturating_add(t));
                        pallet_subtensor::SubnetTAO::<Runtime>::mutate(NetUid::ROOT, |v| *v = (*v).saturating_add(t));
                        pallet_subtensor::SubnetAlphaOut::<Runtime>::mutate(NetUid::ROOT, |v| *v = AlphaBalance::from(alpha_u64(*v).saturating_add(tao)));
                        pallet_subtensor::TotalStake::<Runtime>::mutate(|v| *v = (*v).saturating_add(t));
                        *self.sold_r.entry(d).or_default() += lot;
                        self.corr.root_sold += 1;
                        self.corr.root_sold_rao += lot;
                        self.corr.root_sold_tao_rao += u128::from(tao);
                    }
                    Err(e) if e == terminal => {
                        SubtensorModule::burn_subnet_alpha(dn, AlphaBalance::from(lot64));
                        *self.written_r.entry(d).or_default() += lot;
                        self.corr.root_written_off += 1;
                        self.corr.root_written_off_rao += lot;
                    }
                    Err(e) => {
                        *self.unsold_r.entry(d).or_default() += lot;
                        *self.root_fail.entry(format!("{e:?}")).or_default() += 1;
                        self.corr.root_carried += 1;
                    }
                }
            }
            rb_paid = true;
        }

        // Miner sell (--scenario root-miner): the miners' held server alpha and any carried lot,
        // sold as an unstake sells, after root's sale.
        if self.a.scenario == Scenario::RootMiner {
            let lot = self.unsold_s.remove(&d).unwrap_or(0);
            if lot > 0 {
                let lot64 = u64::try_from(lot).unwrap_or(u64::MAX);
                match miner_sell(dn, lot64) {
                    Ok((tao, sold)) => {
                        let sold = u128::from(sold);
                        *self.sold_s.entry(d).or_default() += sold;
                        if lot > sold {
                            *self.unsold_s.entry(d).or_default() += lot - sold;
                            self.corr.miner_carried += 1;
                        }
                        self.corr.miner_sold += 1;
                        self.corr.miner_sold_rao += sold;
                        self.corr.miner_sold_tao_rao += u128::from(tao);
                    }
                    Err(e) => {
                        *self.unsold_s.entry(d).or_default() += lot;
                        *self.miner_fail.entry(format!("{e:?}")).or_default() += 1;
                        self.corr.miner_carried += 1;
                    }
                }
            }
        }

        // Root held: the bucket is alpha held, unsold; no write (unless root basket paid it above).
        if !rb_paid {
            let rb = self.root_bucket.remove(&d).unwrap_or(0);
            *self.held_r.entry(d).or_default() += rb;
            self.corr.root_held_rao += rb;
            self.corr.root_held += 1;
            bc[4] += 1;
        }

        // AlphaRecycled and TotalAlphaIssuance are back at their values before the drain, moved
        // only by the withheld share's recycle; the issuance gap is as before the block.
        let xr = if recycle { x } else { 0 };
        let (rec_now, iss_now) = (get(AlphaRecycled::<Runtime>::get, d), get(TotalAlphaIssuance::<Runtime>::get, d));
        if u128::from(rec_now) != u128::from(pre_rec) + u128::from(xr) || u128::from(iss_now) + u128::from(xr) != u128::from(pre_iss) {
            self.chk.error(format!(
                "block {t} netuid {d}: after the drain AlphaRecycled {rec_now} (before the drain {pre_rec}) and TotalAlphaIssuance {iss_now} (before {pre_iss}), withheld share recycled {xr}; drain-phase writes: {trail}"
            ));
        }
        let g = issuance_gap(d);
        if gap0.get(&d) != Some(&g) {
            self.chk.error(format!(
                "block {t} netuid {d}: the issuance gap moved from {:?} to {g} over the drain block ({}; drain-phase writes: {trail})",
                gap0.get(&d),
                issuance_parts(d)
            ));
        }
    }

    /// The oracle write: the feed transition with the start block's feed value.
    fn feed(&mut self, t: u32) {
        let feed_h = self.p.feed_h.expect("checked before stepping").feed;
        let st = pallet_subtensor::TaoUsdPrice::<Runtime>::get().map(|s| Feed { accepted: s.accepted, feed: s.feed, fed_at: s.fed_at });
        match st.map(|s| feed_transition(&s, u64::from(t), feed_h)) {
            Some(Ok(n)) => {
                pallet_subtensor::TaoUsdPrice::<Runtime>::put(pallet_subtensor::TaoUsdPriceState {
                    accepted: n.accepted,
                    feed: n.feed,
                    fed_at: n.fed_at,
                });
                self.corr.oracle += 1;
                // The record now holds this block's feed of the start block's value.
                let back = pallet_subtensor::TaoUsdPrice::<Runtime>::get().map(|s| (s.accepted, s.feed, s.fed_at));
                if back != Some((n.accepted, feed_h, u64::from(t))) {
                    self.chk.error(format!("block {t}: the TAO/USD record after the oracle write is {back:?}"));
                }
            }
            Some(Err(e)) => self.chk.error(format!("block {t}: the oracle write: {e}")),
            None => self.chk.error(format!("block {t}: the TAO/USD record is gone")),
        }
    }
}

pub fn cmd_simulate(argv: &[String]) {
    let a = parse_args(argv).unwrap_or_else(|e| {
        eprintln!("REFUSE {e} (exit 2; nothing created)");
        std::process::exit(2)
    });
    let t_all = Instant::now();
    let outd = PathBuf::from(&a.out);
    let label = a.label.clone();
    let final_path = outd.join(format!("sim-{label}.json"));
    let upto = |h: u32| outd.join(format!("sim-{label}.upto-{h}.json"));
    let log_path = outd.join(format!("sim-{label}.log"));
    let drains_path = outd.join(format!("sim-{label}-drains.csv"));
    let blocks_path = outd.join(format!("sim-{label}-blocks.csv"));
    let mut outputs: Vec<(String, PathBuf)> = vec![
        ("the final file".into(), final_path.clone()),
        ("the final file's temporary name".into(), tmp_of(&final_path)),
        ("the log".into(), log_path.clone()),
        ("the drain log".into(), drains_path.clone()),
        ("the block CSV".into(), blocks_path.clone()),
    ];
    for &h in &a.horizons {
        outputs.push((format!("the upto-{h} file"), upto(h)));
        outputs.push((format!("the upto-{h} file's temporary name"), tmp_of(&upto(h))));
    }
    outputs.extend(a.state_dump.iter().map(|p| ("--state-dump".to_string(), PathBuf::from(p))));
    outputs.extend(a.unseeded_log.iter().map(|p| ("--unseeded-log".to_string(), PathBuf::from(p))));
    crate::refuse_existing(&outputs.iter().map(|(_, p)| p.clone()).collect::<Vec<_>>());
    let clashes = output_clashes(&outputs);
    if !clashes.is_empty() {
        for c in &clashes {
            eprintln!("REFUSE {c}");
        }
        eprintln!("REFUSE {} output path problem(s); exit 2 before any seeding or stepping; nothing created", clashes.len());
        std::process::exit(2);
    }
    crate::QUIET.store(true, std::sync::atomic::Ordering::Relaxed);

    // The seed is read and checked before any file is created: a missing or unreadable seed, a
    // bad seed file or a failed seed check (SA09 among them) exits 2 with nothing created. Its
    // lines go to the log once the log is open.
    let refuse_seed = |why: String| -> ! {
        eprintln!("REFUSE {why} (exit 2 before any stepping; nothing created)");
        std::process::exit(2)
    };
    let seed = crate::try_load_seed(&a.seed).unwrap_or_else(|e| refuse_seed(e));
    let (storage, _) = crate::try_seed_storage(&seed).unwrap_or_else(|e| refuse_seed(e));
    let parent = crate::try_unhex(&seed.hash)
        .ok()
        .filter(|h| h.len() == 32)
        .map(|h| H256::from_slice(&h))
        .unwrap_or_else(|| refuse_seed(format!("seed hash {} is not 32 bytes of hex", seed.hash)));
    if u32::try_from(seed.block).ok().and_then(|b| b.checked_add(a.blocks)).is_none() {
        refuse_seed(format!("seed block {} plus --blocks {} is past the last u32 block number", seed.block, a.blocks));
    }
    crate::start_log(&log_path, log::LevelFilter::Warn, false);

    let decls_bytes = fs::read(&a.decls).unwrap_or_else(|e| refuse_run(&log_path, &format!("decls file: {e}")));
    let decls = String::from_utf8(decls_bytes.clone()).unwrap_or_else(|_| refuse_run(&log_path, "decls file is not UTF-8"));
    let bin_sha = fs::read("/proc/self/exe").map(|b| crate::sha12(&b)).unwrap_or_else(|_| "unknown".into());
    let shas = [seed.sha12.clone(), crate::sha12(&decls_bytes), bin_sha];
    let mut ext = crate::build_flat(&storage);
    let netuids: Vec<u16> = seed.netuids.clone();
    let non_root: Vec<u16> = netuids.iter().copied().filter(|n| *n != 0).collect();
    let at = ext.execute_with(|| read_at_b(&non_root));
    let p = plan(&a, &seed, &decls, at, &log_path);
    let b0 = p.b0;
    println!(
        "INFO simulate start label={label} sim_block={b0} blocks={} horizons={:?} scenario={} oracle={} corrections={} emit_set={} seed_sha12={}",
        a.blocks,
        a.horizons,
        a.scenario.name(),
        if a.oracle == Oracle::Maintained { "maintained" } else { "frozen" },
        if a.corrections { "on" } else { "off" },
        p.emit.len(),
        shas[0]
    );
    println!("INFO queues at start {} flag={}", p.queues, p.queue_flag);
    for n in &p.paged_notes {
        debug(n);
    }
    if a.fast {
        ff::run(&a, &p, &mut ext, &label, &outd, shas, t_all, &non_root);
    }

    // The observer: the three pendings and the three alpha counters, keys checked against the
    // runtime's typed keys.
    let w = |name: &'static str, pallet: &str, len: usize| Watched { name, prefix: crate::prefix(pallet, name), key_len: len };
    let items = vec![
        w("PendingValidatorEmission", "SubtensorModule", 34),
        w("PendingServerEmission", "SubtensorModule", 34),
        w("PendingRootAlphaDivs", "SubtensorModule", 34),
        w("SubnetAlphaOut", "SubtensorModule", 34),
        w("AlphaRecycled", "AlphaAssets", 42),
        w("TotalAlphaIssuance", "AlphaAssets", 42),
    ];
    let n1 = NetUid::from(1u16);
    let typed = [
        pallet_subtensor::PendingValidatorEmission::<Runtime>::hashed_key_for(n1),
        pallet_subtensor::PendingServerEmission::<Runtime>::hashed_key_for(n1),
        pallet_subtensor::PendingRootAlphaDivs::<Runtime>::hashed_key_for(n1),
        pallet_subtensor::SubnetAlphaOut::<Runtime>::hashed_key_for(n1),
        pallet_alpha_assets::AlphaRecycled::<Runtime>::hashed_key_for(n1),
        pallet_alpha_assets::TotalAlphaIssuance::<Runtime>::hashed_key_for(n1),
    ];
    for (it, k) in items.iter().zip(typed.iter()) {
        assert!(k.starts_with(&it.prefix) && k.len() == it.key_len && k.ends_with(&1u16.to_le_bytes()), "{} key layout", it.name);
    }
    assert_eq!(id_key("SubtensorModule", "MinerBurned", 1), pallet_subtensor::MinerBurned::<Runtime>::hashed_key_for(n1));
    let trace = RefCell::new(Trace::with_items(items, crate::prefix("SubtensorModule", "BlocksSinceLastStep")));
    let full: Vec<Vec<u8>> = decls
        .lines()
        .map(|l| l.split('#').next().unwrap_or("").split_whitespace().collect::<Vec<_>>())
        .filter(|t| t.len() >= 3 && t[2] == "DMAP")
        .map(|t| crate::prefix(t[0], t[1]))
        .collect();
    let rlog = a.unseeded_log.as_ref().map(|_| {
        let mut keys: HashSet<Vec<u8>> = storage.top.keys().cloned().collect();
        keys.extend(seed.kv.keys().map(|k| crate::unhex(k)));
        keys.insert(sp_core::storage::well_known_keys::CODE.to_vec());
        RefCell::new(ReadLog::new(keys, full.clone(), b0 + 1, 1000))
    });

    let mut dlog = std::io::BufWriter::new(crate::open_new(&drains_path));
    writeln!(dlog, "block,netuid,item,drained_rao").expect("drain log header");
    let mut csv = std::io::BufWriter::new(crate::open_new(&blocks_path));
    writeln!(
        csv,
        "block,us_sys_init,us_on_initialize,us_harness,us_on_idle,us_finalize,epochs_run,drains_validator,drains_server,drains_root,pending_set_aside,drain_block_accrual_undo,miner_burned_held,miner_burn_split,root_held,oracle_write,events,gamma_emission_minted,epoch_deferred,epoch_skipped,init_ref_time"
    )
    .expect("csv header");
    let mut prices = BTreeMap::new();
    prices.insert(b0, p.p_b.clone());
    let mut run = Run {
        a: &a,
        p: &p,
        label: label.clone(),
        outd: outd.clone(),
        shas,
        netuids,
        non_root,
        trace: &trace,
        rl: rlog.as_ref(),
        parent,
        server_bucket: BTreeMap::new(),
        root_bucket: BTreeMap::new(),
        inflow_s: BTreeMap::new(),
        inflow_r: BTreeMap::new(),
        acc_s: BTreeMap::new(),
        acc_r: BTreeMap::new(),
        held_s: BTreeMap::new(),
        held_r: BTreeMap::new(),
        basket_r: BTreeMap::new(),
        sold_r: BTreeMap::new(),
        written_r: BTreeMap::new(),
        unsold_r: BTreeMap::new(),
        root_fail: BTreeMap::new(),
        sold_s: BTreeMap::new(),
        unsold_s: BTreeMap::new(),
        miner_fail: BTreeMap::new(),
        bk0: None,
        bk_now: None,
        miner_x: BTreeMap::new(),
        mb_now: p.mb_bits.clone(),
        epochs: BTreeMap::new(),
        tots: Default::default(),
        drains_v: Vec::new(),
        corr: Corr::default(),
        chk: drain::RunTotals::default(),
        prices,
        dlog,
        csv,
        us_tot: [0; 5],
        kinds: BTreeMap::new(),
        next_h: 0,
        t_all,
        nz: [(0, 0); 3],
        nz_first: [None; 3],
        gm_first: None,
        root_prop_refreshes: 0,
    };
    let t_loop = Instant::now();
    {
        let mut e = ext.ext();
        let mut de = DrainExt { inner: &mut e, tr: &trace, rl: rlog.as_ref() };
        sp_externalities::set_and_run_with_externalities(&mut de, || {
            if a.scenario == Scenario::RootBasket {
                run.bk0 = Some(run.basket_counters());
            }
            for t in b0 + 1..=b0 + a.blocks {
                run.block(t);
                run.checkpoint(t);
            }
            if a.scenario == Scenario::RootBasket {
                let (e, p, c) = run.basket_counters();
                run.bk_now = Some((b0 + a.blocks, e, p, c));
            }
        });
    }
    let loop_s = t_loop.elapsed().as_secs_f64();
    run.finish(&mut ext, &final_path, loop_s);
}

/// The root claim's sale of alpha for root TAO (claim_root.rs:2179-2246:
/// sell_basket_alpha_for_root_tao and swap_basket_alpha_for_tao_chunks), built from the runtime's
/// pub pieces, which the harness can call: swap_alpha_for_tao fee-free at the swap's minimum price
/// (swap/src/pallet/impls.rs:397-399, 1000), in chunks of at most the alpha reserve x 1000
/// (impls.rs:589-594, swap_step.rs:10) on a dynamic subnet, then the TAO from the subnet account to
/// the root subnet account and the protocol outflow. All or nothing: a failure rolls every chunk
/// back. Returns the TAO received.
fn root_sell(dn: NetUid, alpha: u64) -> Result<u64, sp_runtime::DispatchError> {
    use frame_support::storage::{TransactionOutcome, with_transaction};
    use subtensor_runtime_common::TaoBalance;
    with_transaction(|| {
        let r = (|| -> Result<u64, sp_runtime::DispatchError> {
            if alpha == 0 {
                return Ok(0);
            }
            let total = swap_alpha_chunks(dn, alpha)?;
            let root_account = SubtensorModule::get_subnet_account_id(NetUid::ROOT).ok_or(pallet_subtensor::Error::<Runtime>::RootNetworkDoesNotExist)?;
            SubtensorModule::transfer_tao_from_subnet(dn, &root_account, total.into())?;
            SubtensorModule::record_protocol_outflow(dn, TaoBalance::from(total));
            Ok(total)
        })();
        match r {
            Ok(t) => TransactionOutcome::Commit(Ok(t)),
            Err(e) => TransactionOutcome::Rollback(Err(e)),
        }
    })
}

/// The swap of root_sell: swap_alpha_for_tao fee-free at the swap's minimum price, in chunks of at
/// most the alpha reserve x 1000 on a dynamic subnet. Returns the TAO paid out. The caller holds
/// the transaction.
fn swap_alpha_chunks(dn: NetUid, alpha: u64) -> Result<u64, sp_runtime::DispatchError> {
    use subtensor_runtime_common::TaoBalance;
    const MIN_PRICE: u64 = 1_000;
    const RESERVE_MULTIPLIER: u64 = 1_000;
    let min_price = TaoBalance::from(MIN_PRICE);
    if pallet_subtensor::SubnetMechanism::<Runtime>::get(dn) != 1 {
        return Ok(u64::from(SubtensorModule::swap_alpha_for_tao(dn, AlphaBalance::from(alpha), min_price, true)?.amount_paid_out));
    }
    let (mut remaining, mut total) = (alpha, 0u64);
    while remaining > 0 {
        let maximum = alpha_u64(pallet_subtensor::SubnetAlphaIn::<Runtime>::get(dn)).saturating_mul(RESERVE_MULTIPLIER);
        let chunk = if maximum == 0 { remaining } else { remaining.min(maximum) };
        let out = SubtensorModule::swap_alpha_for_tao(dn, AlphaBalance::from(chunk), min_price, true)?;
        let consumed = alpha_u64(out.amount_paid_in).saturating_add(alpha_u64(out.fee_paid));
        if consumed == 0 {
            return Err(pallet_subtensor::Error::<Runtime>::AmountTooLow.into());
        }
        remaining = remaining.saturating_sub(consumed);
        total = total.saturating_add(u64::from(out.amount_paid_out));
    }
    Ok(total)
}

/// The miners' sale of their held server alpha (--scenario root-miner), as remove_stake sells it
/// (stake_utils.rs unstake_from_subnet_with_flush_work), built from the runtime's pub pieces:
/// - ONE swap_alpha_for_tao with the swap fee, at the swap's minimum price (a user unstake: no
///   chunks, those belong to the root claim);
/// - the TAO from the subnet account to a stand-in miner account (32 bytes of 8, no secret);
/// - the block author's alpha fee settled as settle_alpha_fee_to_author settles it (crate-private,
///   so rebuilt here): sold fee-free and paid to the author, or burned when the block has no
///   author, as in this forecast;
/// - record_tao_outflow of the TAO that left the pool. In v498 no forecast value reads that
///   record: the emission shares follow the moving price.
/// All or nothing: a failure rolls the sale back. Returns (TAO received, alpha sold); alpha the
/// price limit leaves unsold stays with the miners.
fn miner_sell(dn: NetUid, alpha: u64) -> Result<(u64, u64), sp_runtime::DispatchError> {
    use frame_support::storage::{TransactionOutcome, with_transaction};
    use subtensor_runtime_common::{AuthorshipInfo, TaoBalance};
    const MIN_PRICE: u64 = 1_000;
    with_transaction(|| {
        let r = (|| -> Result<(u64, u64), sp_runtime::DispatchError> {
            if alpha == 0 {
                return Ok((0, 0));
            }
            let min_price = TaoBalance::from(MIN_PRICE);
            let out = SubtensorModule::swap_alpha_for_tao(dn, AlphaBalance::from(alpha), min_price, false)?;
            let sold = alpha_u64(out.amount_paid_in).saturating_add(alpha_u64(out.fee_paid)).min(alpha);
            if sold == 0 {
                return Err(pallet_subtensor::Error::<Runtime>::AmountTooLow.into());
            }
            let tao = u64::from(out.amount_paid_out);
            SubtensorModule::transfer_tao_from_subnet(dn, &sp_runtime::AccountId32::new([8u8; 32]), tao.into())?;
            let author = <<Runtime as pallet_subtensor::Config>::AuthorshipProvider as AuthorshipInfo<sp_runtime::AccountId32>>::author();
            let fee_tao = match author {
                Some(author) => {
                    let s = SubtensorModule::swap_alpha_for_tao(dn, out.fee_to_block_author, min_price, true)?;
                    SubtensorModule::transfer_tao_from_subnet(dn, &author, s.amount_paid_out.into())?;
                    u64::from(s.amount_paid_out)
                }
                None => {
                    SubtensorModule::burn_subnet_alpha(dn, out.fee_to_block_author);
                    0
                }
            };
            SubtensorModule::record_tao_outflow(dn, TaoBalance::from(tao.saturating_add(fee_tao)));
            Ok((tao, sold))
        })();
        match r {
            Ok(t) => TransactionOutcome::Commit(Ok(t)),
            Err(e) => TransactionOutcome::Rollback(Err(e)),
        }
    })
}

/// The root-basket split of rb over the record at B: each recorded amount grossed up by the hotkey's
/// take (the record holds the amount after the take), then the chain's own arithmetic
/// (run_coinbase.rs:712-726): share = w / total in U96F32, root alpha = rb x share. A hotkey with a
/// take of 100% is left out (its recorded amount is 0 and the record drops it).
fn root_basket_split(split: &[([u8; 32], u64)], rb: u64) -> BTreeMap<sp_runtime::AccountId32, U96F32> {
    let one = U96F32::saturating_from_num(1);
    let gross: Vec<(sp_runtime::AccountId32, U96F32)> = split
        .iter()
        .filter_map(|(h, w)| {
            let acct = sp_runtime::AccountId32::new(*h);
            let keep = one.saturating_sub(SubtensorModule::get_hotkey_take_float(&acct));
            U96F32::saturating_from_num(*w).checked_div(keep).map(|g| (acct, g))
        })
        .collect();
    let total = gross.iter().fold(U96F32::saturating_from_num(0), |t, (_, g)| t.saturating_add(*g));
    let mut out = BTreeMap::new();
    for (acct, g) in gross {
        let share = g.checked_div(total).unwrap_or_else(|| U96F32::saturating_from_num(0));
        out.insert(acct, U96F32::saturating_from_num(rb).saturating_mul(share));
    }
    out
}

impl Run<'_> {
    /// The basket counters now: the escrow's alpha on every subnet for the basket hotkeys (the
    /// runtime's own stake getter), and PendingBasketDeposits (sum and entries).
    fn basket_counters(&self) -> (u128, u128, u64) {
        let escrow = SubtensorModule::get_beta_escrow_account_id();
        let mut e = 0u128;
        for h in &self.p.basket_hot {
            let acct = sp_runtime::AccountId32::new(*h);
            for n in &self.netuids {
                e += u128::from(alpha_u64(SubtensorModule::get_stake_for_hotkey_and_coldkey_on_subnet(&acct, &escrow, NetUid::from(*n))));
            }
        }
        let (mut p, mut c) = (0u128, 0u64);
        for (_, _, v) in pallet_subtensor::PendingBasketDeposits::<Runtime>::iter() {
            p += u128::from(alpha_u64(v));
            c += 1;
        }
        (e, p, c)
    }

    /// At a horizon block: the result so far, written atomically as the upto file.
    fn checkpoint(&mut self, t: u32) {
        let Some(&h) = self.a.horizons.get(self.next_h) else { return };
        if t - self.p.b0 != h {
            return;
        }
        self.next_h += 1;
        self.csv.flush().expect("csv flush");
        self.dlog.flush().expect("drain log flush");
        log::logger().flush();
        let so_far = self.errors_so_far();
        if so_far > 0 {
            println!("INFO checkpoint horizon={h} block={t} skipped: {so_far} check error(s) so far");
            return;
        }
        if self.a.scenario == Scenario::RootBasket {
            let (e, p, c) = self.basket_counters();
            self.bk_now = Some((t, e, p, c));
        }
        let path = self.outd.join(format!("sim-{}.upto-{h}.json", self.label));
        let body = self.result(&self.a.horizons[..self.next_h], false, h);
        write_atomic(&path, &body);
        println!(
            "INFO checkpoint horizon={h} block={t} s={:.3} file={} sha12={}",
            self.t_all.elapsed().as_secs_f64(),
            path.display(),
            crate::sha12(&body)
        );
    }

    /// The check errors found so far: the harness checks and the per-item drain checks.
    fn errors_so_far(&self) -> u64 {
        self.chk.n_errors + self.tots.iter().map(|t| t.n_errors).sum::<u64>()
    }

    /// What the run exercised: per pending, the drains and those that moved alpha (with the
    /// first), the committed gamma conversions and the correction amounts.
    fn coverage_line(&self) -> String {
        let mut parts = Vec::new();
        for (i, name) in ["validator", "server", "root"].iter().enumerate() {
            let first = self.nz_first[i].map(|d| format!("netuid{}@{}:{}", d.netuid, d.block, d.drained_rao)).unwrap_or_else(|| "none".into());
            parts.push(format!(
                "{name}_drains={} {name}_nonzero={} {name}_nonzero_rao={} {name}_first_nonzero={first}",
                self.tots[i].drains, self.nz[i].0, self.nz[i].1
            ));
        }
        format!(
            "INFO coverage epochs={} {} gamma_conversions_committed={} first_gamma_block={} root_prop_refreshes={} correction_counts={} correction_amounts_rao={}",
            self.epochs.values().sum::<u64>(),
            parts.join(" "),
            self.kinds.get("gamma_emission_minted").copied().unwrap_or(0),
            self.gm_first.map(|b| b.to_string()).unwrap_or_else(|| "none".into()),
            self.root_prop_refreshes,
            self.corr.counts(),
            self.corr.amounts()
        )
    }

    /// The run-level checks (an upto file lists them as pending: checks_pending), the logs and
    /// the final file.
    fn finish(mut self, ext: &mut sp_io::TestExternalities, final_path: &Path, loop_s: f64) {
        let names = ["PendingValidatorEmission", "PendingServerEmission", "PendingRootAlphaDivs"];
        for (i, name) in names.iter().enumerate() {
            for e in drain::drains_vs_epochs(&self.tots[i].per_netuid, &self.epochs) {
                self.chk.error(format!("{name}: {e}"));
            }
            let t = &self.tots[i];
            debug(&format!(
                "drains {name}: drains={} netuids={} drain_blocks={} drained_rao={} accrual_writes={} zero_accruals={} drains_without_accrual={} errors={}",
                t.drains, t.netuids.len(), t.drain_blocks, t.drained_rao, t.accruals, t.zero_accruals, t.no_accrual, t.n_errors
            ));
        }
        for i in 0..3 {
            // Each item keeps its first lines; its full count carries over.
            let errs = std::mem::take(&mut self.tots[i].errors);
            let unkept = self.tots[i].n_errors.saturating_sub(errs.len() as u64);
            for e in errs {
                self.chk.error(e);
            }
            self.chk.n_errors += unkept;
        }
        if self.a.corrections {
            // Every server and root accrual (and the pending held at B) reached a bucket once, and
            // every bucket inflow is held, withheld or still in its bucket.
            let keys: BTreeSet<u16> = self.non_root.iter().copied().collect();
            for n in keys {
                let g = |m: &BTreeMap<u16, u128>| m.get(&n).copied().unwrap_or(0);
                let open_s = u128::from(self.p.open_server.get(&n).copied().unwrap_or(0));
                let open_r = u128::from(self.p.open_root.get(&n).copied().unwrap_or(0));
                if g(&self.acc_s) + open_s != g(&self.inflow_s) {
                    self.chk.error(format!("netuid {n}: server accruals {} + pending at the start {open_s} != bucket inflows {}", g(&self.acc_s), g(&self.inflow_s)));
                }
                if g(&self.acc_r) + open_r != g(&self.inflow_r) {
                    self.chk.error(format!("netuid {n}: root accruals {} + pending at the start {open_r} != bucket inflows {}", g(&self.acc_r), g(&self.inflow_r)));
                }
                if g(&self.held_s) + g(&self.miner_x) + g(&self.sold_s) + g(&self.unsold_s) + g(&self.server_bucket) != g(&self.inflow_s) {
                    self.chk.error(format!("netuid {n}: server held + withheld + sold + carried + in the bucket != the bucket inflows"));
                }
                if g(&self.held_r) + g(&self.basket_r) + g(&self.sold_r) + g(&self.written_r) + g(&self.unsold_r) + g(&self.root_bucket) != g(&self.inflow_r) {
                    self.chk.error(format!("netuid {n}: root held + paid to baskets + sold + written off + carried + in the bucket != the bucket inflows"));
                }
            }
        }
        self.csv.flush().expect("csv flush");
        self.csv.get_ref().sync_all().expect("csv sync");
        self.dlog.flush().expect("drain log flush");
        self.dlog.get_ref().sync_all().expect("drain log sync");
        debug(&format!("corrections {:?}", self.corr));
        debug(&format!("event counts {:?}", self.kinds));
        debug(&format!(
            "timing loop_s={loop_s:.3} us_sys_init={} us_on_initialize={} us_harness={} us_on_idle={} us_finalize={}",
            self.us_tot[0], self.us_tot[1], self.us_tot[2], self.us_tot[3], self.us_tot[4]
        ));
        let (w, e) = crate::log_counts();
        debug(&format!("runtime log warn={w} error={e}"));
        for l in &self.chk.errors {
            debug(&format!("check error: {l}"));
            eprintln!("CHECK_ERROR {l}");
        }
        if let (Some(rl), Some(path)) = (self.rl, self.a.unseeded_log.as_ref()) {
            let body = unseeded_report(&rl.borrow());
            crate::write_new(Path::new(path), body.as_bytes());
            println!(
                "INFO unseeded reads: {} item(s) file={path} sha12={}",
                rl.borrow().items.len(),
                crate::sha12(body.as_bytes())
            );
        }
        if let Some(p) = &self.a.state_dump {
            crate::dump_state(ext, Path::new(p));
        }
        println!("{}", self.coverage_line());
        let ok = self.chk.n_errors == 0;
        if ok {
            let body = self.result(&self.a.horizons, true, self.a.blocks);
            write_atomic(final_path, &body);
            println!(
                "INFO simulate end checks=PASS blocks={} loop_s={loop_s:.3} file={} sha12={} corrections={}",
                self.a.blocks,
                final_path.display(),
                crate::sha12(&body),
                self.corr.counts()
            );
        } else {
            println!("INFO simulate end checks=FAIL errors={} blocks={} loop_s={loop_s:.3} no final file", self.chk.n_errors, self.a.blocks);
        }
        log::logger().flush();
        if !ok {
            std::process::exit(3);
        }
    }
}

/// The unseeded-read report: per item a summary line, then its reads per block range.
fn unseeded_report(rl: &ReadLog) -> String {
    let names = item_names();
    let mut s = String::from("# reads of keys the seed never held: item, reads, distinct keys, first block, last block, iterations\n");
    for (id, it) in &rl.items {
        let name = names.get(id).cloned().unwrap_or_else(|| {
            if id.iter().all(|b| b.is_ascii_graphic()) { String::from_utf8_lossy(id).into_owned() } else { crate::tohex(id) }
        });
        s.push_str(&format!(
            "ITEM {name} reads={} distinct_keys={} first_block={} last_block={} iterations={}\n",
            it.reads,
            it.keys.len(),
            it.first_block,
            it.last_block,
            it.iters
        ));
        for (start, n) in &it.by_range {
            s.push_str(&format!("RANGE {name} blocks={start}..{} reads={n}\n", start + rl.range - 1));
        }
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::simyield::NullReason;

    fn args(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn horizons_are_a_setting() {
        assert_eq!(parse_horizons(DEFAULT_HORIZONS, 201_600), Ok(vec![7200, 50400, 201600]));
        assert_eq!(parse_horizons("1,2,720", 720), Ok(vec![1, 2, 720]));
        assert!(parse_horizons("7200,7200", 9000).is_err());
        assert!(parse_horizons("10,5", 9000).is_err());
        assert!(parse_horizons("0,5", 9000).is_err());
        assert!(parse_horizons("721", 720).unwrap_err().contains("past the last simulated block"));
        assert!(parse_horizons("1,x", 9).is_err());
        // The default horizons need 201,600 blocks.
        assert!(parse_args(&args(&["s.json", "d.txt", "o", "--label", "x", "--blocks", "720"])).is_err());
        let a = parse_args(&args(&["s.json", "d.txt", "o", "--label", "x", "--blocks", "720", "--horizons", "360,720"])).unwrap();
        assert_eq!((a.horizons, a.oracle, a.corrections), (vec![360, 720], Oracle::Maintained, true));
    }

    #[test]
    fn the_fast_engine_is_opt_in_and_only_it_steps() {
        let base = ["s.json", "d.txt", "o", "--label", "x", "--blocks", "720", "--horizons", "720"];
        let with = |extra: &[&str]| {
            let mut v = base.to_vec();
            v.extend_from_slice(extra);
            parse_args(&args(&v))
        };
        let a = with(&[]).unwrap();
        assert_eq!((a.fast, a.step), (false, 1));
        let a = with(&["--engine", "fast"]).unwrap();
        assert_eq!((a.fast, a.step), (true, 360));
        let a = with(&["--engine", "fast", "--step", "1800"]).unwrap();
        assert_eq!((a.fast, a.step), (true, 1800));
        assert_eq!(with(&["--engine", "exact", "--step", "1"]).unwrap().step, 1);
        assert!(with(&["--step", "360"]).unwrap_err().contains("needs --engine fast"));
        assert!(with(&["--engine", "fast", "--step", "0"]).unwrap_err().contains("not a positive block count"));
        assert!(with(&["--engine", "quick"]).unwrap_err().contains("exact|fast"));
        assert!(with(&["--engine", "fast", "--scenario", "root-basket"]).unwrap_err().contains("root-basket"));
    }

    #[test]
    fn only_scenario_none_is_built() {
        let base = ["s.json", "d.txt", "o", "--label", "x", "--blocks", "10", "--horizons", "10", "--scenario"];
        for s in ["root_miner", "miner"] {
            let mut v = base.to_vec();
            v.push(s);
            let e = parse_args(&args(&v)).unwrap_err();
            assert!(e.contains(&format!("scenario {s} is not built")), "{e}");
        }
        let mut v = base.to_vec();
        v.push("root-miner");
        assert_eq!(parse_args(&args(&v)).unwrap().scenario, Scenario::RootMiner);
        let mut v = base.to_vec();
        v.push("none");
        assert_eq!(parse_args(&args(&v)).unwrap().scenario, Scenario::None);
        let mut v = base.to_vec();
        v.push("root-basket");
        assert_eq!(parse_args(&args(&v)).unwrap().scenario, Scenario::RootBasket);
        let mut v = base.to_vec();
        v.push("root");
        assert_eq!(parse_args(&args(&v)).unwrap().scenario, Scenario::Root);
        assert_eq!(parse_args(&args(&base[..base.len() - 1])).unwrap().scenario, Scenario::None);
        let e = parse_args(&args(&["s.json", "d.txt", "o", "--label", "x", "--blocks", "10", "--horizons", "10", "--oracle", "held"]));
        assert!(e.unwrap_err().contains("maintained|frozen"));
    }

    #[test]
    fn an_option_is_not_taken_as_a_value() {
        let base = ["s.json", "d.txt", "o", "--label", "x", "--blocks", "10", "--horizons", "10"];
        let mut v = base.to_vec();
        v.extend(["--state-dump", "--scenario", "none"]);
        let e = parse_args(&args(&v)).unwrap_err();
        assert!(e.contains("--state-dump needs a value, not the option --scenario"), "{e}");
        let mut v = base.to_vec();
        v.extend(["--state-dump", "out/state.txt"]);
        assert_eq!(parse_args(&args(&v)).unwrap().state_dump.as_deref(), Some("out/state.txt"));
    }

    #[test]
    fn recycle_or_burn_unset_is_burn() {
        assert_eq!(disposal_of(None), Ok(Disposal::Burn));
        assert_eq!(disposal_of(Some(&[0])), Ok(Disposal::Burn));
        assert_eq!(disposal_of(Some(&[1])), Ok(Disposal::Recycle));
        assert!(disposal_of(Some(&[2])).is_err());
        assert!(disposal_of(Some(&[1, 0])).is_err());
    }

    #[test]
    fn miner_burn_amount_is_a_floor() {
        // 0.25 x 1,000,000,003 = 250,000,000.75 -> 250,000,000.
        assert_eq!(miner_burn_amount(1 << 30, 1_000_000_003), Ok(250_000_000));
        // floor(2^32 / 3) / 2^32 x 3,000,000,000 = 999,999,999.767... -> 999,999,999 (a round-up
        // would give 1,000,000,000).
        assert_eq!(miner_burn_amount(1_431_655_765, 3_000_000_000), Ok(999_999_999));
        // 1.0 keeps the whole bucket; 0 keeps none.
        assert_eq!(miner_burn_amount(1 << 32, 77), Ok(77));
        assert_eq!(miner_burn_amount(0, 77), Ok(0));
    }

    #[test]
    fn feed_transition_ramps_like_the_extrinsic() {
        // Step = 66,000 per billion of accepted, rounded up: 400,000,000 -> 26,400 exactly.
        let st = Feed { accepted: 400_000_000, feed: 450_000_000, fed_at: 100 };
        let s1 = feed_transition(&st, 101, 450_000_000).unwrap();
        assert_eq!(s1, Feed { accepted: 400_026_400, feed: 450_000_000, fed_at: 101 });
        // 400,026,400 x 66,000 / 10^9 = 26,401.7424 -> 26,402.
        let s2 = feed_transition(&s1, 102, 450_000_000).unwrap();
        assert_eq!(s2, Feed { accepted: 400_052_802, feed: 450_000_000, fed_at: 102 });
        // Two blocks since the last feed: two steps.
        assert_eq!(price_at(&st, 102), 400_052_800);
        // The accepted price never exceeds the feed, and falls to a lower feed at once.
        let hi = Feed { accepted: 500_000_000, feed: 500_000_000, fed_at: 100 };
        assert_eq!(feed_transition(&hi, 101, 300_000_000).unwrap(), Feed { accepted: 300_000_000, feed: 300_000_000, fed_at: 101 });
        // One feed a block, and no zero feed.
        assert!(feed_transition(&s1, 101, 450_000_000).is_err());
        assert!(feed_transition(&s1, 105, 0).is_err());
    }

    #[test]
    fn price_drop_sign() {
        assert_eq!(price_drop_pct(2.0, 1.5), Some(25.0));
        assert_eq!(price_drop_pct(2.0, 2.5), Some(-25.0));
        assert_eq!(price_drop_pct(0.0, 1.0), None);
        assert_eq!(price_drop_pct(f64::NAN, 1.0), None);
    }

    /// The read-out: start prices at B only (not B+1), each horizon's price at exactly B+h, and
    /// drains in (B, B+h].
    /// The root sale alone, on the recorded golden-2 state: it moves the pool by exactly the alpha
    /// sold, the TAO it returns leaves the subnet account for the root subnet account and the total
    /// stake, and the price falls. A sale the runtime refuses changes nothing (all chunks roll back).
    #[test]
    fn root_sell_moves_only_the_sale() {
        use pallet_subtensor::{SubnetAlphaIn, SubnetAlphaOut, SubnetMechanism, SubnetTAO, TotalStake};
        let seed = crate::load_seed(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/golden2/seed-9631888.json"));
        // The fixture's own spec is accepted, so a build of a newer runtime runs this test too.
        let (storage, _) = crate::try_seed_storage_as(&seed, u32::try_from(seed.spec).ok()).expect("the golden-2 seed");
        let mut ext = sp_io::TestExternalities::new(storage);
        ext.execute_with(|| {
            let free = |n: NetUid| u64::from(frame_system::Account::<Runtime>::get(SubtensorModule::get_subnet_account_id(n).unwrap()).data.free);
            let d = (1u16..=128)
                .map(NetUid::from)
                .find(|n| SubnetMechanism::<Runtime>::get(*n) == 1 && alpha_u64(SubnetAlphaIn::<Runtime>::get(*n)) > 1_000_000_000_000 && free(*n) > 1_000_000_000_000)
                .expect("a dynamic subnet with a pool and a funded account");
            let (ain, aout, tao_d, tao_root) = (
                alpha_u64(SubnetAlphaIn::<Runtime>::get(d)),
                alpha_u64(SubnetAlphaOut::<Runtime>::get(d)),
                u64::from(SubnetTAO::<Runtime>::get(d)),
                u64::from(SubnetTAO::<Runtime>::get(NetUid::ROOT)),
            );
            let (stake, free_d, free_root) = (u64::from(TotalStake::<Runtime>::get()), free(d), free(NetUid::ROOT));
            let p0 = node_subtensor_runtime::Swap::current_price(d).to_num::<f64>();
            let x = 1_000_000_000u64;
            let tao = root_sell(d, x).expect("the sale goes through");
            assert!(tao > 0);
            assert_eq!(alpha_u64(SubnetAlphaIn::<Runtime>::get(d)), ain + x);
            assert_eq!(alpha_u64(SubnetAlphaOut::<Runtime>::get(d)), aout - x);
            assert_eq!(u64::from(SubnetTAO::<Runtime>::get(d)), tao_d - tao);
            assert_eq!(u64::from(TotalStake::<Runtime>::get()), stake - tao);
            assert_eq!((free(d), free(NetUid::ROOT)), (free_d - tao, free_root + tao));
            assert_eq!(u64::from(SubnetTAO::<Runtime>::get(NetUid::ROOT)), tao_root, "root reserves are the caller's credit");
            assert!(node_subtensor_runtime::Swap::current_price(d).to_num::<f64>() < p0);
            let before = sp_io::storage::root(sp_core::storage::StateVersion::V1);
            assert!(root_sell(NetUid::from(60_000u16), x).is_err());
            assert_eq!(sp_io::storage::root(sp_core::storage::StateVersion::V1), before);
        });
    }

    #[test]
    fn readout_phases_and_edges() {
        let b = 1000;
        let mut s0 = BTreeMap::new();
        s0.insert(7u16, S0::Rao(1_000_000));
        s0.insert(9u16, S0::Null { reason: NullReason::S0NotPositive, alpha_out: 5, subtracted: 6 });
        let d = |block: u32, netuid: u16, drained_rao: u64| DrainRow { block, netuid, drained_rao };
        let drains = [d(1000, 7, 1), d(1001, 7, 10), d(1002, 7, 20), d(1003, 9, 99), d(1005, 7, 40), d(1006, 7, 80)];
        let pm = |v: &[(u16, f64)]| v.iter().copied().collect::<BTreeMap<u16, f64>>();
        let mut prices = BTreeMap::new();
        prices.insert(1000, pm(&[(7, 2.0), (9, 1.0)]));
        // Decoys: B+1 (a start price read after the first step), B+h-1 and B+h+1.
        prices.insert(1001, pm(&[(7, 1.0), (9, 4.0)]));
        prices.insert(1002, pm(&[(7, 1.5), (9, 0.5)]));
        prices.insert(1004, pm(&[(7, 9.0), (9, 9.0)]));
        prices.insert(1005, pm(&[(7, 2.5), (9, 1.0)]));
        prices.insert(1006, pm(&[(7, 9.9), (9, 9.9)]));
        let out = readout(b, &[2, 5], &s0, &drains, &prices);
        let c = |n: u16, h: u32| out[&n][&h].clone();
        // netuid 7, h = 2: A = 10 + 20 = 30 -> 100 x 30 / 1,000,000 = 0.003; (2.0 - 1.5) / 2.0 = 25%.
        assert!((c(7, 2).alpha_yield_pct.unwrap() - 0.003).abs() < 1e-15);
        assert_eq!(c(7, 2).price_drop_pct, Some(25.0));
        assert_eq!(c(7, 2).reason, None);
        // h = 5: A = 70 -> 0.007; (2.0 - 2.5) / 2.0 = -25%.
        assert!((c(7, 5).alpha_yield_pct.unwrap() - 0.007).abs() < 1e-15);
        assert_eq!(c(7, 5).price_drop_pct, Some(-25.0));
        // netuid 9: S0 <= 0 gives null with its reason; the price is still read: 50%, then 0%.
        assert_eq!(c(9, 2).alpha_yield_pct, None);
        assert!(c(9, 2).reason.unwrap().contains("not positive"));
        assert_eq!(c(9, 2).price_drop_pct, Some(50.0));
        assert_eq!(c(9, 5).price_drop_pct, Some(0.0));
        // The JSON: reason only on a null value; netuid, scenario, horizon keys.
        let j = subnets_json(&out, "none");
        assert_eq!(subnets_json(&out, "root-basket")["7"]["root-basket"], j["7"]["none"]);
        assert_eq!(j["7"]["none"]["2"], json!({"alpha_yield_pct": 0.003, "price_drop_pct": 25.0}));
        assert!(j["9"]["none"]["5"]["alpha_yield_pct"].is_null());
        assert!(j["9"]["none"]["5"]["reason"].is_string());
        assert!(j["7"]["none"]["5"].get("reason").is_none());
        // A zero start price gives null with a reason.
        prices.get_mut(&1000).unwrap().insert(7, 0.0);
        let z = readout(b, &[2], &s0, &drains, &prices);
        assert_eq!(z[&7][&2].price_drop_pct, None);
        assert!(z[&7][&2].reason.as_ref().unwrap().contains("price_drop_pct"));
    }

    fn wr(item: u8, netuid: u16, old: u64, new: u64) -> Ev {
        Ev::Write { item, netuid, old, new, removed: false }
    }

    #[test]
    fn root_recycle_is_found_only_exact() {
        let recycle = |out: (u64, u64)| {
            vec![
                wr(ALPHA_OUT, 7, 5, 6),
                Ev::PhaseMark,
                wr(RECYCLED, 7, 1, 2),
                wr(ALPHA_OUT, 7, out.0, out.1),
                wr(RECYCLED, 7, 50, 150),
                wr(ISSUANCE, 7, 5000, 4900),
            ]
        };
        assert!(root_recycle_found(&recycle((1000, 900)), 7, 100));
        assert!(!root_recycle_found(&recycle((1000, 900)), 7, 99));
        assert!(!root_recycle_found(&recycle((1000, 900)), 8, 100));
        // A saturated SubnetAlphaOut (60 -> 0 for a recycle of 100) does not match.
        assert!(!root_recycle_found(&recycle((60, 0)), 7, 100));
        // Before the phase mark is the accrual phase, never the drain's recycle.
        let early = vec![wr(ALPHA_OUT, 7, 1000, 900), wr(RECYCLED, 7, 50, 150), wr(ISSUANCE, 7, 5000, 4900), Ev::PhaseMark];
        assert!(!root_recycle_found(&early, 7, 100));
        // The pre-drain value is the first drain-phase write's old value.
        assert_eq!(pre_drain(&recycle((1000, 900)), RECYCLED, 7), Some(1));
        assert_eq!(pre_drain(&recycle((1000, 900)), ISSUANCE, 7), Some(5000));
        assert_eq!(pre_drain(&recycle((1000, 900)), ISSUANCE, 8), None);
    }

    /// A seed problem is an error naming it, not a panic, so the simulate mode can refuse it
    /// before it creates any file (tests/simulate_refusals.rs runs the binary on such seeds).
    #[test]
    fn seed_problems_are_errors() {
        let e = crate::try_load_seed("no-such-dir/seed.json").err().expect("a missing seed is an error");
        assert!(e.contains("seed file no-such-dir/seed.json"), "{e}");
        let want = crate::upgrade_marker_spec();
        let lru = |spec: u32| crate::tohex(&[Compact(spec).encode(), String::from("node-subtensor").encode()].concat());
        let lru_key_hex = crate::tohex(&crate::prefix("System", "LastRuntimeUpgrade"));
        let lru_key = lru_key_hex.as_str();
        let seed =|pairs: &[(&str, Value)], spec: u32| crate::Seed {
            block: 100,
            hash: format!("0x{}", "11".repeat(32)),
            parent: format!("0x{}", "22".repeat(32)),
            spec: u64::from(spec),
            netuids: vec![0],
            kv: pairs.iter().map(|(k, v)| (k.to_string(), v.clone())).collect(),
            sha12: "000000000000".into(),
            dir: PathBuf::from("."),
        };
        let check_as = |pairs: &[(&str, Value)], spec: u32, node: Option<u32>| {
            crate::try_seed_storage_as(&seed(pairs, spec), node).map(|(s, st)| (s.top.len(), st.lru_spec))
        };
        let check = |pairs: &[(&str, Value)], spec: u32| check_as(pairs, spec, None);
        // A good seed: its keys plus the harness's Aura write.
        assert_eq!(check(&[(lru_key, json!(lru(want))), ("0xab", Value::Null)], want), Ok((2, want)));
        let err = |pairs: &[(&str, Value)], spec: u32| check(pairs, spec).expect_err("a seed problem");
        assert!(err(&[("0xab", Value::Null)], want).contains("System.LastRuntimeUpgrade is not in the seed"));
        assert!(err(&[(lru_key, json!(lru(want - 1)))], want).contains("SA09 check failed"));
        assert!(err(&[(lru_key, json!(lru(want)))], want - 1).contains("SA09 check failed"));
        assert!(err(&[(lru_key, json!(format!("{}00", lru(want))))], want).contains("SA09 check failed"));
        // The node's newer spec, named by the caller (NATIVE_NODE_SPEC): accepted, that spec only, with
        // the seed's spec and its LastRuntimeUpgrade both that spec.
        let newer = [(lru_key, json!(lru(want + 1)))];
        assert_eq!(check_as(&newer, want + 1, Some(want + 1)), Ok((2, want + 1)));
        assert_eq!(check_as(&[(lru_key, json!(lru(want)))], want, Some(want + 1)), Ok((2, want)));
        for (pairs, spec, node) in [
            (&newer[..], want + 1, None),
            (&newer[..], want + 1, Some(want + 2)),
            (&newer[..], want, Some(want + 1)),
            (&[(lru_key, json!(lru(want)))][..], want + 1, Some(want + 1)),
            (&[(lru_key, json!(format!("{}00", lru(want + 1))))][..], want + 1, Some(want + 1)),
        ] {
            let e = check_as(pairs, spec, node).expect_err("refused");
            assert!(e.contains("SA09 check failed"), "{e}");
        }
        assert!(err(&[(lru_key, json!(lru(want))), ("0xzz", Value::Null)], want).contains("seed kv key 0xzz is not hex"));
        assert!(err(&[(lru_key, json!(lru(want))), ("0xab", json!("0xq1"))], want).contains("seed kv value of key 0xab is not hex"));
        assert!(err(&[(lru_key, json!(lru(want))), ("0xab", json!(7))], want).contains("kv value not hex or null"));
        let aura_hex = crate::tohex(&crate::prefix("Aura", "Authorities"));
        assert!(err(&[(lru_key, json!(lru(want))), (aura_hex.as_str(), json!("0x00"))], want).contains("Aura Authorities unexpectedly in the seed"));
    }

    #[test]
    fn upto_files_name_the_run_checks_still_pending() {
        assert_eq!(checks_pending(false, true), ["drains_vs_epochs", "bucket_conservation"]);
        assert_eq!(checks_pending(false, false), ["drains_vs_epochs"]);
        assert!(checks_pending(true, true).is_empty());
        assert!(checks_pending(true, false).is_empty());
    }

    #[test]
    fn queued_work_is_unknown_when_a_queue_was_not_read() {
        let q = |v: &[Value]| queued_work(&v.iter().collect::<Vec<_>>());
        assert_eq!(q(&[json!(0), json!(0), json!(0)]), json!(false));
        assert_eq!(q(&[json!(0), json!(2), json!("not read")]), json!(true));
        assert_eq!(q(&[json!(1), json!(0)]), json!(true));
        assert_eq!(q(&[json!(0), json!("not read"), json!(0)]), json!("unknown"));
        assert_eq!(q(&[json!(0), json!("undecodable")]), json!("unknown"));
        // The golden-2 merged seed's queues at B: three of five not read.
        assert_eq!(q(&[json!("not read"), json!("not read"), json!(0), json!("not read"), json!(0)]), json!("unknown"));
    }

    /// Each output is a file of its own: --state-dump and --unseeded-log may not name another
    /// output (however spelled) or each other, nor a directory that does not exist.
    #[test]
    fn an_output_path_is_used_once() {
        let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let o = |v: &[(&str, PathBuf)]| output_clashes(&v.iter().map(|(w, p)| (w.to_string(), p.clone())).collect::<Vec<_>>());
        let fin = src.join("sim-x.json");
        let base = [
            ("the final file", fin.clone()),
            ("the final file's temporary name", tmp_of(&fin)),
            ("the upto-5 file", src.join("sim-x.upto-5.json")),
        ];
        assert!(o(&base).is_empty());
        let with = |extra: &[(&str, PathBuf)]| o(&[&base[..], extra].concat());
        let e = with(&[("--state-dump", fin.clone())]);
        assert_eq!(e, [format!("--state-dump and the final file are the same file: {}", fin.display())]);
        // The same file spelled another way.
        let e = with(&[("--state-dump", src.join("../src/./sim-x.upto-5.json"))]);
        assert!(e.len() == 1 && e[0].starts_with("--state-dump and the upto-5 file are the same file"), "{e:?}");
        let e = with(&[("--unseeded-log", tmp_of(&fin))]);
        assert!(e.len() == 1 && e[0].starts_with("--unseeded-log and the final file's temporary name are the same file"), "{e:?}");
        let e = with(&[("--state-dump", src.join("s.txt")), ("--unseeded-log", src.join("s.txt"))]);
        assert!(e.len() == 1 && e[0].starts_with("--unseeded-log and --state-dump are the same file"), "{e:?}");
        let e = with(&[("--state-dump", src.join("no-such-dir/s.txt"))]);
        assert!(e.len() == 1 && e[0].ends_with("its directory does not exist"), "{e:?}");
        assert!(with(&[("--state-dump", src.join("s.txt")), ("--unseeded-log", src.join("u.txt"))]).is_empty());
    }

    /// The spec_version declared in the runtime source this binary is built from. Cargo's own
    /// metadata (offline, from Cargo.lock) names the node-subtensor-runtime package's manifest;
    /// the number is read from that package's src/lib.rs (runtime/src/lib.rs in the subtensor
    /// tree) as tools/bump.sh's step e reads it: the first line of the form
    /// `spec_version: N,`, underscores dropped.
    fn pinned_source_spec_version() -> u32 {
        let manifest = concat!(env!("CARGO_MANIFEST_DIR"), "/Cargo.toml");
        let out = std::process::Command::new(env!("CARGO"))
            .args(["metadata", "--offline", "--locked", "--format-version", "1", "--manifest-path", manifest])
            .output()
            .expect("run cargo metadata");
        assert!(out.status.success(), "cargo metadata failed: {}", String::from_utf8_lossy(&out.stderr));
        let meta: Value = serde_json::from_slice(&out.stdout).expect("cargo metadata output is JSON");
        let runtime: Vec<&Value> = meta["packages"]
            .as_array()
            .expect("cargo metadata lists packages")
            .iter()
            .filter(|p| p["name"] == "node-subtensor-runtime")
            .collect();
        assert_eq!(runtime.len(), 1, "one node-subtensor-runtime package in the lock");
        let dir = Path::new(runtime[0]["manifest_path"].as_str().expect("manifest_path")).parent().expect("package dir").to_path_buf();
        let lib = dir.join("src/lib.rs");
        let text = fs::read_to_string(&lib).unwrap_or_else(|e| panic!("{}: {e}", lib.display()));
        let number = text.lines().find_map(|l| {
            let rest = l.trim_start().strip_prefix("spec_version:")?.trim_start();
            let n = rest.find(|c: char| !(c.is_ascii_digit() || c == '_')).unwrap_or(rest.len());
            rest[n..].starts_with(',').then(|| rest[..n].replace('_', ""))
        });
        let number = number.unwrap_or_else(|| panic!("no `spec_version: N,` line in {}", lib.display()));
        number.parse().unwrap_or_else(|e| panic!("spec_version {number:?} in {}: {e}", lib.display()))
    }

    /// The version line: one JSON line with these four keys, and its spec_version the one the
    /// pinned runtime source declares, a value found apart from the compiled VERSION. The
    /// upgrade-marker check wants the same number. A runtime bump moves Cargo.lock and so the
    /// source this reads, so a bump needs no edit here. The test needs cargo and the pinned
    /// subtensor checkout in CARGO_HOME (cargo metadata --offline); elsewhere it fails, not skips.
    #[test]
    fn version_line_is_the_pinned_runtime_source() {
        let line = crate::version_line();
        assert!(!line.contains('\n'), "{line}");
        let v: Value = serde_json::from_str(&line).expect("the version line is JSON");
        let mut keys: Vec<&str> = v.as_object().expect("a JSON object").keys().map(String::as_str).collect();
        keys.sort_unstable();
        assert_eq!(keys, ["impl_version", "spec_name", "spec_version", "transaction_version"], "{line}");
        assert_eq!(v["spec_name"], "node-subtensor", "{line}");
        assert!(v["impl_version"].is_u64() && v["transaction_version"].is_u64(), "{line}");
        let want = pinned_source_spec_version();
        assert_eq!(v["spec_version"].as_u64(), Some(u64::from(want)), "{line}");
        assert_eq!(crate::upgrade_marker_spec(), want);
    }
}
