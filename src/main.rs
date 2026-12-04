//! Native replay of subtensor's runtime, parameterized: one binary, seven modes: step, dump,
//! roundtrip, run, rawkeys, simulate and version.
//!
//! Every output file is write-once (create-new; nothing is ever truncated). Before any seeding or
//! stepping, each mode refuses to start (exit 2, naming the file) if one of its outputs exists.
//!
//! `step <seed.json> <label> <outdir> [<counter-decls.txt>]`: a one-block replay.
//! Seed raw chain storage at block B
//! into an EMPTY TestExternalities (no genesis build) plus the one harness write (Aura
//! Authorities), step block B+1 against subtensor's REAL runtime (System::initialize with an
//! Aura pre-runtime digest, then SubtensorModule::on_initialize; NO on_idle), read the 20
//! counter items and freeze them as <outdir>/candidate-<label>.json (write-once). After the
//! freeze, on_idle runs as a separate labelled extra. This mode never opens the B+1 recording.
//! Before the step, the emission terms of B+1 are computed on the seed state and rolled back, then
//! checked against the replayed hook: <outdir>/s3-terms-<label>.json (write-once; terms.rs).
//!
//! `dump <seed.json> <label> <outdir> <frozen-candidate.json>`: writes p3-<label>-pair-<B>.json.
//! The same seed and step; decodes the item set with the runtime's typed getters at B (observed)
//! and at B+1 (projected), calls the functions behind two runtime APIs, and checks that the
//! re-stepped counters reproduce the frozen candidate.
//!
//! `roundtrip <seed.json> <p3.json> <outdir>`: parse each decoded value at B back into its
//! chain type, SCALE-encode it, and compare with the seed's raw bytes.
//!
//! `run --seed <seed.json> --blocks K --commit-every N [--out <dir>] [--label <x>]
//! [--store trie|flat] [--root on|off] [--drain-log <file>]` (many blocks): the same seed load
//! (raw kv + the Aura write), then K pure chain steps (System::initialize with an Aura slot
//! digest, SubtensorModule::on_initialize, on_idle with the remaining weight, then the end of the
//! block). One timing CSV row per block (write-once). Runtime log at Warn, no stderr echo.
//!   --store trie: TestExternalities::new(seed storage), the overlay committed every N blocks.
//!   --store flat: an EMPTY TestExternalities (its backend holds only `:code`), every seed kv set
//!                 into the OVERLAY, never committed, so no read walks a trie.
//!   --root on:    System::finalize (storage root; the header hash is the next parent).
//!   --root off:   finalize_no_root (only what the next initialize does not reset) and a synthetic
//!                 parent blake2_256(b"coldev-sim" ++ block_number_u32_le).
//! The default is mode c, flat + off (adopted after a 3,600-block equality run against the trie
//! path); `--store trie --root on` is the earlier path. After the last block, ALL top-level
//! storage (key -> value, via next_key) goes to s4-state-<label>.txt, with its sha12 and the
//! golden-13 sha12. `--drain-log <file>` (write-once) turns on the drain observer (drain.rs): one
//! CSV row per drain of PendingValidatorEmission (block, netuid, drained_rao), checked per block;
//! a failed check exits 3 after the outputs are written. Over the run, the drains seen per netuid
//! must equal the epochs that ran per netuid (counted without the observer). Without
//! --drain-log, the step is not wrapped.
//!
//! `rawkeys <seed.json> <keys.txt> <outdir> <label>`: the step mode's seed and B+1 step (no
//! on_idle), then the raw value of each key in keys.txt, frozen as <outdir>/rawkeys-<label>.json.
//!
//! `simulate <seed.json> <decls.txt> <out_dir> --label L --blocks N ...`: a multi-block forecast
//! with no trades, on the per-block path of `run`'s default store, with the epoch corrections,
//! the TAO/USD oracle setting and the horizon read-out (sim.rs has the details).
//!
//! `version`: one JSON line with the compiled runtime's spec_name, spec_version, impl_version
//! and transaction_version.
//!
//! The decls files are read from the seed's directory (decls-counters.txt, decls.txt); step's
//! optional fourth argument names the counter decls instead.

mod drain;
mod items;
mod sim;
mod terms;
// The alpha_yield_pct read-out: its functions are used by its tests and by the forecast.
#[allow(dead_code)]
mod simyield;

use codec::{Compact, Decode, Encode};
use frame_support::{dispatch::DispatchClass, traits::Hooks, weights::Weight};
use items::Item;
use node_subtensor_runtime::{Block, BlockWeights, Runtime, RuntimeEvent, SubtensorModule, System};
use pallet_subtensor_swap_runtime_api::runtime_decl_for_swap_runtime_api::SwapRuntimeApi;
use serde_json::{Map, Value, json};
use sp_consensus_aura::{AURA_ENGINE_ID, Slot, sr25519::AuthorityId as AuraId};
use sp_core::{H256, sr25519, storage::Storage};
use sp_io::{
    TestExternalities,
    hashing::{blake2_128, blake2_256, sha2_256, twox_128, twox_64},
};
use sp_runtime::{AccountId32, Digest, DigestItem};
use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Instant;
// The runtime implements SubnetInfoRuntimeApi at api_version 4 (runtime/src/lib.rs:2607).
use subtensor_custom_rpc_runtime_api::runtime_decl_for_subnet_info_runtime_api::SubnetInfoRuntimeApiV4;
use subtensor_runtime_common::{AuthorshipInfo, NetUid};

/// Stand-in Aura authority: 32 bytes of 7, no secret behind it.
const AURA_KEY: [u8; 32] = [7; 32];

const GOLDEN13: [&str; 13] = [
    "SubtensorModule.SubnetTaoInEmission",
    "SubtensorModule.SubnetExcessTao",
    "SubtensorModule.SubnetAlphaInEmission",
    "SubtensorModule.SubnetAlphaOutEmission",
    "SubtensorModule.SubnetProtocolAlpha",
    "SubtensorModule.EmissionGateBar",
    "SubtensorModule.PendingGammaEmission",
    "SubtensorModule.PendingOwnerCut",
    "SubtensorModule.PendingRootAlphaDivs",
    "SubtensorModule.PendingServerEmission",
    "SubtensorModule.PendingValidatorEmission",
    "SubtensorModule.SubnetMovingPrice",
    "SubtensorModule.RootProp",
];
const OTHER7: [&str; 7] = [
    "SubtensorModule.SubnetTAO",
    "SubtensorModule.SubnetAlphaIn",
    "SubtensorModule.SubnetAlphaOut",
    "SubtensorModule.TotalIssuance",
    "AlphaAssets.AlphaBurned",
    "AlphaAssets.AlphaRecycled",
    "AlphaAssets.TotalAlphaIssuance",
];

// ---- runtime log capture -------------------------------------------------------------------

/// Runtime `log` records at or above the chosen level go to a buffered log file; warn / error
/// are also echoed to stderr unless echo is off (the `run` timing mode turns it off).
struct FileLog {
    file: Mutex<Option<std::io::BufWriter<fs::File>>>,
    warns: AtomicU64,
    errors: AtomicU64,
    echo: AtomicBool,
}

impl log::Log for FileLog {
    fn enabled(&self, m: &log::Metadata) -> bool {
        m.level() <= log::max_level()
    }
    fn log(&self, r: &log::Record) {
        if !self.enabled(r.metadata()) {
            return;
        }
        if terms::CAPTURE.load(Ordering::Relaxed) {
            terms::capture_line(r.args().to_string());
        }
        match r.level() {
            log::Level::Error => self.errors.fetch_add(1, Ordering::Relaxed),
            log::Level::Warn => self.warns.fetch_add(1, Ordering::Relaxed),
            _ => 0,
        };
        if r.level() <= log::Level::Warn && self.echo.load(Ordering::Relaxed) {
            eprintln!("RUNTIME_LOG {} {} {}", r.level(), r.target(), r.args());
        }
        if let Ok(mut g) = self.file.lock() {
            if let Some(f) = g.as_mut() {
                let _ = writeln!(f, "{} {} {}", r.level(), r.target(), r.args());
            }
        }
    }
    fn flush(&self) {
        if let Ok(mut g) = self.file.lock() {
            if let Some(f) = g.as_mut() {
                let _ = f.flush();
            }
        }
    }
}

static LOGGER: FileLog = FileLog {
    file: Mutex::new(None),
    warns: AtomicU64::new(0),
    errors: AtomicU64::new(0),
    echo: AtomicBool::new(true),
};

fn start_log(path: &Path, level: log::LevelFilter, echo: bool) {
    let mut f = std::io::BufWriter::new(open_new(path));
    let early: Vec<String> = std::mem::take(&mut *SAID_EARLY.lock().unwrap());
    for line in early {
        let _ = writeln!(f, "DEBUG harness {line}");
    }
    *LOGGER.file.lock().unwrap() = Some(f);
    LOGGER.echo.store(echo, Ordering::Relaxed);
    log::set_logger(&LOGGER).expect("logger");
    log::set_max_level(level);
}

fn log_marker(text: &str) {
    if let Ok(mut g) = LOGGER.file.lock() {
        if let Some(f) = g.as_mut() {
            let _ = writeln!(f, "==== {text}");
        }
    }
}

/// When set (the simulate mode), the seed-loading lines go to the run's log file at DEBUG
/// instead of stdout.
static QUIET: AtomicBool = AtomicBool::new(false);

/// The lines said while QUIET is set and before the log file is open (the simulate mode reads
/// and checks its seed before it creates any file); start_log writes them first.
static SAID_EARLY: Mutex<Vec<String>> = Mutex::new(Vec::new());

fn say(line: String) {
    if QUIET.load(Ordering::Relaxed) {
        if let Ok(mut g) = LOGGER.file.lock() {
            match g.as_mut() {
                Some(f) => {
                    let _ = writeln!(f, "DEBUG harness {line}");
                }
                None => SAID_EARLY.lock().unwrap().push(line),
            }
        }
    } else {
        println!("{line}");
    }
}

/// The spec version the upgrade-marker check (System.LastRuntimeUpgrade at B) requires: the
/// compiled runtime's own, so a runtime bump needs no edit here.
fn upgrade_marker_spec() -> u32 {
    node_subtensor_runtime::VERSION.spec_version
}

/// The environment variable that lets a seed of another runtime spec through the upgrade-marker
/// check: NATIVE_NODE_SPEC=<n> accepts a seed whose spec_version and LastRuntimeUpgrade are both n.
/// The block loop sets it, for one step or one forecast, only when the node already runs spec n
/// and this build does not: the replay then runs this build's runtime on the newer chain state, and
/// the loop's live next-block check shows whether its values still match the chain's. Unset or
/// empty: only the compiled spec is accepted.
const NODE_SPEC_VAR: &str = "NATIVE_NODE_SPEC";

/// The node spec NODE_SPEC_VAR accepts besides the compiled one; an error when it is set but is
/// not a spec version number.
fn accepted_node_spec() -> Result<Option<u32>, String> {
    match std::env::var(NODE_SPEC_VAR) {
        Err(_) => Ok(None),
        Ok(v) if v.trim().is_empty() => Ok(None),
        Ok(v) => v.trim().parse::<u32>().map(Some).map_err(|e| format!("SA09: {NODE_SPEC_VAR}={v:?} is not a spec version number: {e}")),
    }
}

/// The `version` line: the compiled runtime's version, one JSON object.
fn version_line() -> String {
    let v = &node_subtensor_runtime::VERSION;
    let mut m = Map::new();
    m.insert("spec_name".into(), json!(v.spec_name.to_string()));
    m.insert("spec_version".into(), json!(v.spec_version));
    m.insert("impl_version".into(), json!(v.impl_version));
    m.insert("transaction_version".into(), json!(v.transaction_version));
    serde_json::to_string(&Value::Object(m)).expect("version json")
}

fn log_counts() -> (u64, u64) {
    (LOGGER.warns.load(Ordering::Relaxed), LOGGER.errors.load(Ordering::Relaxed))
}

// ---- small helpers -------------------------------------------------------------------------

fn unhex(s: &str) -> Vec<u8> {
    hex::decode(s.strip_prefix("0x").unwrap_or(s)).expect("hex string")
}

fn try_unhex(s: &str) -> Result<Vec<u8>, String> {
    hex::decode(s.strip_prefix("0x").unwrap_or(s)).map_err(|e| format!("not hex ({e})"))
}

fn tohex(b: &[u8]) -> String {
    format!("0x{}", hex::encode(b))
}

fn sha12(b: &[u8]) -> String {
    hex::encode(sha2_256(b))[..12].to_string()
}

fn prefix(pallet: &str, item: &str) -> Vec<u8> {
    [twox_128(pallet.as_bytes()).to_vec(), twox_128(item.as_bytes()).to_vec()].concat()
}

fn hashed(hasher: &str, enc: &[u8]) -> Vec<u8> {
    match hasher {
        "Identity" => enc.to_vec(),
        "Twox64Concat" => [twox_64(enc).to_vec(), enc.to_vec()].concat(),
        "Blake2_128Concat" => [blake2_128(enc).to_vec(), enc.to_vec()].concat(),
        other => panic!("hasher {other} not handled"),
    }
}

fn json_str(s: &str) -> String {
    serde_json::to_string(s).expect("json string")
}

/// Open a file that must not exist yet (create-new: an existing file is never truncated).
fn open_new(path: &Path) -> fs::File {
    fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
        .unwrap_or_else(|e| panic!("{} must not exist yet (write-once): {e}", path.display()))
}

/// Write a file that must not exist yet, then sync it to disk.
fn write_new(path: &Path, bytes: &[u8]) {
    let mut f = open_new(path);
    f.write_all(bytes).expect("write");
    f.sync_all().expect("sync");
}

/// Write-once preflight, run by every mode before any seeding or stepping and before its
/// runtime log is opened: if any output path already exists (or cannot be checked), name each
/// such file (file name only), create and touch nothing, and exit 2.
fn refuse_existing(paths: &[PathBuf]) {
    let mut refused = 0;
    for p in paths {
        let name = p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| p.display().to_string());
        match fs::symlink_metadata(p) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Ok(_) => {
                eprintln!("REFUSE output file exists: {name} (write-once; nothing created or changed)");
                refused += 1;
            }
            Err(e) => {
                eprintln!("REFUSE output file cannot be checked: {name} ({:?})", e.kind());
                refused += 1;
            }
        }
    }
    if refused > 0 {
        eprintln!("REFUSE {refused} output file(s); exit 2 before any seeding or stepping");
        std::process::exit(2);
    }
}

// ---- seed ----------------------------------------------------------------------------------

struct Seed {
    block: u64,
    hash: String,
    parent: String,
    spec: u64,
    netuids: Vec<u16>,
    kv: Map<String, Value>,
    sha12: String,
    dir: PathBuf,
}

fn load_seed(path: &str) -> Seed {
    try_load_seed(path).unwrap_or_else(|e| panic!("{e}"))
}

/// Read a seed file and its fields. A missing or unreadable file, bad JSON, a status other than
/// OK or a missing field is an error naming it (the simulate mode refuses with exit 2; the other
/// modes panic through load_seed).
fn try_load_seed(path: &str) -> Result<Seed, String> {
    let bytes = fs::read(path).map_err(|e| format!("seed file {path}: {e}"))?;
    let sha = sha12(&bytes);
    say(format!("SEED file={path} bytes={} sha12={sha}", bytes.len()));
    let seed: Value = serde_json::from_slice(&bytes).map_err(|e| format!("seed file {path} is not JSON: {e}"))?;
    if seed["status"].as_str() != Some("OK") {
        return Err(format!("seed status is {}, not \"OK\"", seed["status"]));
    }
    let netuids = seed["netuids"]
        .as_array()
        .ok_or("seed netuids is not a list")?
        .iter()
        .map(|v| v.as_u64().and_then(|n| u16::try_from(n).ok()).ok_or_else(|| format!("seed netuid {v} is not a u16")))
        .collect::<Result<Vec<u16>, String>>()?;
    let number = |k: &str| seed[k].as_u64().ok_or_else(|| format!("seed {k} is not a number"));
    let text = |k: &str| seed[k].as_str().map(str::to_string).ok_or_else(|| format!("seed {k} is not a string"));
    Ok(Seed {
        block: number("block")?,
        hash: text("hash")?,
        parent: text("parent")?,
        spec: number("spec_version")?,
        netuids,
        kv: seed["kv"].as_object().ok_or("seed kv is not an object")?.clone(),
        sha12: sha,
        dir: Path::new(path).parent().unwrap_or(Path::new(".")).to_path_buf(),
    })
}

struct SeedStats {
    present: usize,
    absent: usize,
    lru_spec: u32,
    lru_name: String,
    runtime_spec: u32,
}

/// Step 1: empty storage + every non-null seed kv as raw bytes + harness write (a).
fn build_ext(seed: &Seed) -> (TestExternalities, SeedStats) {
    let (storage, stats) = seed_storage(seed);
    (TestExternalities::new(storage), stats)
}

/// The flat store: an EMPTY TestExternalities (its constructor puts `:code` = [] in the backend,
/// as for the trie store) and every seed kv (plus the harness write) set into the OVERLAY.
fn build_flat(storage: &Storage) -> TestExternalities {
    let mut ext = TestExternalities::new(Storage::default());
    ext.execute_with(|| {
        for (k, v) in storage.top.iter() {
            sp_io::storage::set(k, v);
        }
    });
    ext
}

/// The seed storage map that build_ext hands to TestExternalities::new (checks and prints included).
fn seed_storage(seed: &Seed) -> (Storage, SeedStats) {
    try_seed_storage(seed).unwrap_or_else(|e| panic!("{e}"))
}

/// seed_storage with every seed check (each kv key and value, SA09, no Aura authorities in the
/// seed) as an error naming it instead of a panic. SA09 also accepts the spec NODE_SPEC_VAR names.
fn try_seed_storage(seed: &Seed) -> Result<(Storage, SeedStats), String> {
    try_seed_storage_as(seed, accepted_node_spec()?)
}

/// try_seed_storage with the other spec SA09 accepts given here (None: the compiled spec only).
fn try_seed_storage_as(seed: &Seed, node_spec: Option<u32>) -> Result<(Storage, SeedStats), String> {
    let mut storage = Storage::default();
    let (mut present, mut absent) = (0usize, 0usize);
    for (k, v) in &seed.kv {
        let key = try_unhex(k).map_err(|e| format!("seed kv key {k} is {e}"))?;
        match v {
            Value::Null => absent += 1,
            Value::String(s) => {
                storage.top.insert(key, try_unhex(s).map_err(|e| format!("seed kv value of key {k} is {e}"))?);
                present += 1;
            }
            other => return Err(format!("kv value not hex or null: {other}")),
        }
    }
    say(format!(
        "SEED block={} hash={} spec_version={} netuids={} kv_keys={} loaded={present} null_skipped={absent}",
        seed.block,
        seed.hash,
        seed.spec,
        seed.netuids.len(),
        seed.kv.len()
    ));

    // SA09: the seed's System.LastRuntimeUpgrade, decoded from the raw bytes.
    let lru_raw = storage.top.get(&prefix("System", "LastRuntimeUpgrade")).ok_or("SA09: System.LastRuntimeUpgrade is not in the seed")?.clone();
    let mut r = &lru_raw[..];
    let lru_spec = Compact::<u32>::decode(&mut r).map_err(|e| format!("SA09: LastRuntimeUpgrade spec_version does not decode: {e}"))?.0;
    let lru_name = String::decode(&mut r).map_err(|e| format!("SA09: LastRuntimeUpgrade spec_name does not decode: {e}"))?;
    let runtime_spec = node_subtensor_runtime::VERSION.spec_version;
    let want = upgrade_marker_spec();
    let marker_is = |spec: u32| u64::from(lru_spec) == u64::from(spec) && seed.spec == u64::from(spec) && r.is_empty();
    let sa09 = marker_is(want);
    // Another spec only when the caller names it (NODE_SPEC_VAR), and only that one.
    let accepted = !sa09 && node_spec.is_some_and(|n| n != want && marker_is(n));
    say(format!(
        "SA09 LastRuntimeUpgrade spec_version={lru_spec} spec_name={lru_name} raw={} seed.spec_version={} compiled_runtime_spec={runtime_spec} -> {}",
        tohex(&lru_raw),
        seed.spec,
        if sa09 {
            "OK".to_string()
        } else if accepted {
            format!("ACCEPTED: {NODE_SPEC_VAR}={lru_spec}, the node's spec; replayed with the compiled spec {want}")
        } else {
            "FAIL".to_string()
        }
    ));
    if !sa09 && !accepted {
        return Err(format!(
            "SA09 check failed: the seed's LastRuntimeUpgrade spec_version {lru_spec} and spec_version {} must both be the compiled runtime's {want}, with no bytes left over ({} left)",
            seed.spec,
            r.len()
        ));
    }

    // Harness write (a): Aura Authorities = [stand-in key], so BlockAuthorFromAura resolves.
    let aura_key = prefix("Aura", "Authorities");
    assert_eq!(aura_key, pallet_aura::Authorities::<Runtime>::hashed_key().to_vec(), "Aura key layout");
    if storage.top.contains_key(&aura_key) {
        return Err("Aura Authorities unexpectedly in the seed".into());
    }
    let aura_val = vec![AuraId::from(sr25519::Public::from_raw(AURA_KEY))].encode();
    say(format!(
        "HARNESS_WRITE a Aura.Authorities key={} value_len={} value=compact(1)++[7;32] reason=BlockAuthorFromAura needs an authority to name the author",
        tohex(&aura_key),
        aura_val.len()
    ));
    storage.top.insert(aura_key, aura_val);
    let code_in_seed = storage.top.contains_key(sp_core::storage::well_known_keys::CODE);
    say(format!(
        "CONSTRUCTOR_SIDE_EFFECT :code = 0 bytes (sp-state-machine testing.rs:97 TestExternalities::new); in_seed={code_in_seed}; not read by the step"
    ));
    Ok((storage, SeedStats { present, absent, lru_spec, lru_name, runtime_spec }))
}

/// One counter key: item name, netuid (None for a VALUE), raw storage key.
struct CounterKey {
    item: String,
    netuid: Option<u16>,
    key: Vec<u8>,
}

/// Keys in decls-counters.txt order, netuids in seed order: tools/fixture/record_seed.py's order.
fn counter_keys(decls: &Path, netuids: &[u16]) -> Vec<CounterKey> {
    let mut out = Vec::new();
    for line in fs::read_to_string(decls).expect("decls-counters.txt").lines() {
        let t: Vec<&str> = line.split_whitespace().collect();
        if t.is_empty() {
            continue;
        }
        let (pallet, item, kind) = (t[0], t[1], t[2]);
        let pfx = prefix(pallet, item);
        match kind {
            "VALUE" => out.push(CounterKey { item: item.into(), netuid: None, key: pfx }),
            "MAP" => {
                assert_eq!(t[4], "NetUid", "{item}: key type");
                for &n in netuids {
                    let key = [pfx.clone(), hashed(t[3], &n.to_le_bytes())].concat();
                    out.push(CounterKey { item: item.into(), netuid: Some(n), key });
                }
            }
            other => panic!("{item}: kind {other} not handled"),
        }
    }
    out
}

/// Key layout self-check: every generated counter key is a seed key; typed keys agree.
fn check_keys(seed: &Seed, ckeys: &[CounterKey]) {
    let missing_in_seed = ckeys.iter().filter(|k| !seed.kv.contains_key(&tohex(&k.key))).count();
    let n1 = NetUid::from(1u16);
    let typed = [
        ("SubnetTAO", Some(1u16), pallet_subtensor::SubnetTAO::<Runtime>::hashed_key_for(n1)),
        ("SubnetMovingPrice", Some(1), pallet_subtensor::SubnetMovingPrice::<Runtime>::hashed_key_for(n1)),
        ("TotalAlphaIssuance", Some(1), pallet_alpha_assets::TotalAlphaIssuance::<Runtime>::hashed_key_for(n1)),
        ("EmissionGateBar", None, pallet_subtensor::EmissionGateBar::<Runtime>::hashed_key().to_vec()),
        ("TotalIssuance", None, pallet_subtensor::TotalIssuance::<Runtime>::hashed_key().to_vec()),
    ];
    let typed_ok = typed
        .iter()
        .all(|(item, n, key)| ckeys.iter().any(|k| k.item == *item && k.netuid == *n && &k.key == key));
    println!(
        "KEYS counter_items={} counter_keys={} not_in_seed_keyset={missing_in_seed} typed_key_check={}",
        ckeys.iter().map(|k| k.item.as_str()).collect::<BTreeSet<_>>().len(),
        ckeys.len(),
        if typed_ok { "OK" } else { "FAIL" }
    );
    assert!(missing_in_seed == 0 && typed_ok, "counter key layout check failed");
}

fn read_counters(keys: &[CounterKey]) -> Vec<Option<Vec<u8>>> {
    keys.iter().map(|k| sp_io::storage::get(&k.key).map(|b| b.to_vec())).collect()
}

fn emit_set() -> Vec<u16> {
    let subnets: Vec<NetUid> =
        SubtensorModule::get_all_subnet_netuids().into_iter().filter(|n| *n != NetUid::ROOT).collect();
    SubtensorModule::get_subnets_to_emit_to(&subnets).into_iter().map(u16::from).collect()
}

/// Step 2: System::initialize(B+1, parent = seed hash, Aura slot B+1) + on_initialize. No on_idle.
fn step_b1(ext: &mut TestExternalities, seed: &Seed) -> (u32, Weight, Weight, f64) {
    let b: u32 = u32::try_from(seed.block + 1).expect("u32 block");
    let parent = H256::from_slice(&unhex(&seed.hash));
    let digest = Digest {
        logs: vec![DigestItem::PreRuntime(AURA_ENGINE_ID, Slot::from(u64::from(b)).encode())],
    };
    log_marker(&format!("STEP B+1={b} on_initialize"));
    let t_step = Instant::now();
    let (init, block_weight) = ext.execute_with(|| {
        System::reset_events();
        System::initialize(&b, &parent, &digest);
        let init = SubtensorModule::on_initialize(b);
        let limits = BlockWeights::get();
        System::register_extra_weight_unchecked(init.saturating_add(limits.base_block), DispatchClass::Mandatory);
        (init, System::block_weight().total())
    });
    let secs = t_step.elapsed().as_secs_f64();
    ext.commit_all().expect("overlay commits");
    let (w, e) = log_counts();
    println!(
        "STEP B+1={b} parent={} slot={b} on_initialize ref_time={} proof_size={} block_weight_total ref_time={} proof_size={} secs={secs:.3} runtime_log warn={w} error={e}",
        seed.hash,
        init.ref_time(),
        init.proof_size(),
        block_weight.ref_time(),
        block_weight.proof_size()
    );
    (b, init, block_weight, secs)
}

/// The candidate file: the JSON layout tools/fixture/record_seed.py writes, minus wall time.
/// "seconds" is kept OUT of the candidate (the wall time goes to s3-step-<label>.json as
/// candidate_wall_seconds), so the candidate's whole-file sha depends on the state only.
/// Keys keep the counter-key order; a key with no value after the step is written as null.
fn candidate_json(seed: &Seed, b: u32, ckeys: &[CounterKey], values: &[Option<Vec<u8>>]) -> String {
    let netuid_list = seed.netuids.iter().map(|n| n.to_string()).collect::<Vec<_>>().join(", ");
    let mut kv_json = String::new();
    for (i, (k, v)) in ckeys.iter().zip(values.iter()).enumerate() {
        if i > 0 {
            kv_json.push_str(", ");
        }
        let val = v.as_ref().map(|b| json_str(&tohex(b))).unwrap_or_else(|| "null".into());
        let _ = write!(kv_json, "{}: {val}", json_str(&tohex(&k.key)));
    }
    let cand = format!(
        "{{\"endpoint\": \"native-replay (no node)\", \"agent\": \"coldev-n-s3 replay\", \"block\": {b}, \"hash\": null, \"parent\": {}, \"state_root\": null, \"spec_version\": {}, \"netuids\": [{netuid_list}], \"kv\": {{{kv_json}}}, \"status\": \"OK\", \"calls\": 0, \"bytes_up\": 0, \"bytes_down\": 0}}",
        json_str(&seed.hash),
        seed.spec
    );
    let _: Value = serde_json::from_str(&cand).expect("candidate is valid json");
    cand
}

// ---- mode: step ----------------------------------------------------------------------------

/// Epoch outcome events of the step, one line each, netuids only (no account data).
fn epoch_event_lines(events: &[frame_system::EventRecord<RuntimeEvent, H256>]) -> Vec<String> {
    let mut out = Vec::new();
    for rec in events {
        if let RuntimeEvent::SubtensorModule(ev) = &rec.event {
            match ev {
                pallet_subtensor::Event::EpochDeferred { netuid, from_block, to_block } => {
                    out.push(format!("EPOCH_EVENT EpochDeferred netuid={netuid} from_block={from_block} to_block={to_block}"))
                }
                pallet_subtensor::Event::EpochSkipped { netuid, block } => {
                    out.push(format!("EPOCH_EVENT EpochSkipped netuid={netuid} block={block}"))
                }
                pallet_subtensor::Event::IncentiveAlphaEmittedToMiners { netuid, emissions } => {
                    let nonzero = emissions.iter().filter(|a| **a != Default::default()).count();
                    let sum: u128 = emissions.iter().map(|a| u128::from(u64::from(*a))).sum();
                    out.push(format!(
                        "EPOCH_EVENT IncentiveAlphaEmittedToMiners netuid_index={netuid} uids={} nonzero={nonzero} sum={sum}",
                        emissions.len()
                    ))
                }
                _ => {}
            }
        }
    }
    out
}

/// SA04 and the extra seed items (raw, from the seed's kv): counts and small numbers only, no text.
fn seed_extras(seed: &Seed) -> Value {
    let get = |k: &[u8]| -> Option<Option<Vec<u8>>> {
        seed.kv.get(&tohex(k)).map(|v| v.as_str().map(unhex))
    };
    let u32_of = |k: &[u8]| get(k).flatten().map(|b| u32::decode(&mut &b[..]).ok());
    let b1 = u32::try_from(seed.block + 1).expect("u32");
    let agenda_key = [prefix("Scheduler", "Agenda"), hashed("Twox64Concat", &b1.encode())].concat();
    let agenda = get(&agenda_key);
    let agenda_slots = agenda.clone().flatten().map(|b| Compact::<u32>::decode(&mut &b[..]).map(|c| c.0).ok());
    let count_present = |pallet: &str, item: &str| {
        let p = tohex(&prefix(pallet, item));
        let ks: Vec<&Value> = seed.kv.iter().filter(|(k, _)| k.starts_with(&p)).map(|(_, v)| v).collect();
        (ks.len(), ks.iter().filter(|v| !v.is_null()).count())
    };
    let (tok_keys, tok_present) = count_present("SubtensorModule", "TokenSymbol");
    let (id_keys, id_present) = count_present("SubtensorModule", "SubnetIdentitiesV3");
    let number = u32_of(&prefix("System", "Number"));
    let pending = u32_of(&prefix("MevShield", "CounterForPendingExtrinsics"));
    let next_idx = u32_of(&prefix("MevShield", "NextPendingExtrinsicIndex"));
    let v = json!({
        "system_number_in_seed": format!("{number:?}"),
        "mevshield_pending_count": format!("{pending:?}"),
        "mevshield_next_pending_index": format!("{next_idx:?}"),
        "scheduler_agenda_b1_key_in_seed": agenda.is_some(),
        "scheduler_agenda_b1_present": agenda.as_ref().map(|a| a.is_some()),
        "scheduler_agenda_b1_bytes": agenda.clone().flatten().map(|b| b.len()),
        "scheduler_agenda_b1_slots": format!("{agenda_slots:?}"),
        "token_symbol_keys_present": [tok_keys, tok_present],
        "subnet_identities_v3_keys_present": [id_keys, id_present],
    });
    println!(
        "SA04 Scheduler.Agenda[B+1={b1}] key_in_seed={} present={:?} bytes={:?} slots={agenda_slots:?} | MevShield CounterForPendingExtrinsics={pending:?} NextPendingExtrinsicIndex={next_idx:?}",
        agenda.is_some(),
        agenda.as_ref().map(|a| a.is_some()),
        agenda.clone().flatten().map(|b| b.len())
    );
    println!(
        "SEED_EXTRAS System.Number={number:?} (seed block {}; System::initialize overwrites it) TokenSymbol keys/present={tok_keys}/{tok_present} SubnetIdentitiesV3 keys/present={id_keys}/{id_present} (identity text never printed)",
        seed.block
    );
    v
}

const REPORT_ITEMS: [&str; 6] =
    ["SubnetAlphaIn", "SubnetAlphaOut", "BalancerAlphaReservoir", "SubnetTAO[0]", "TaoWeight", "RootProp"];

/// RootProp and its 5 inputs for netuid n (root_proportion, block_step.rs:89-97; get_alpha_issuance,
/// stake_utils.rs:34-38), as raw keys; each is checked against the typed storage key.
fn report_keys(n: u16) -> Vec<(&'static str, Vec<u8>)> {
    let id = |item: &str, m: u16| [prefix("SubtensorModule", item), m.to_le_bytes().to_vec()].concat();
    let keys = vec![
        ("SubnetAlphaIn", id("SubnetAlphaIn", n)),
        ("SubnetAlphaOut", id("SubnetAlphaOut", n)),
        ("BalancerAlphaReservoir", [prefix("Swap", "BalancerAlphaReservoir"), hashed("Twox64Concat", &n.to_le_bytes())].concat()),
        ("SubnetTAO[0]", id("SubnetTAO", 0)),
        ("TaoWeight", prefix("SubtensorModule", "TaoWeight")),
        ("RootProp", id("RootProp", n)),
    ];
    let nu = NetUid::from(n);
    let typed = [
        pallet_subtensor::SubnetAlphaIn::<Runtime>::hashed_key_for(nu),
        pallet_subtensor::SubnetAlphaOut::<Runtime>::hashed_key_for(nu),
        pallet_subtensor_swap::pallet::BalancerAlphaReservoir::<Runtime>::hashed_key_for(nu),
        pallet_subtensor::SubnetTAO::<Runtime>::hashed_key_for(NetUid::ROOT),
        pallet_subtensor::TaoWeight::<Runtime>::hashed_key().to_vec(),
        pallet_subtensor::RootProp::<Runtime>::hashed_key_for(nu),
    ];
    for ((name, k), t) in keys.iter().zip(typed.iter()) {
        assert_eq!(k, t, "report key layout {name}");
    }
    keys
}

fn report_val(name: &str, raw: &Option<Vec<u8>>) -> Value {
    match raw {
        None => json!({"raw": null, "value": null}),
        Some(b) => {
            let v = if name == "RootProp" {
                let bits = u128::from_le_bytes(b.as_slice().try_into().expect("RootProp 16 bytes"));
                json!({"bits": bits.to_string(), "approx": format!("{:.15}", bits as f64 / 4294967296.0)})
            } else {
                json!(u64::from_le_bytes(b.as_slice().try_into().expect("8 bytes")).to_string())
            };
            json!({"raw": tohex(b), "value": v})
        }
    }
}

fn cmd_step(seed_path: &str, label: &str, outdir: &str, decls_path: Option<&str>) {
    let t_all = Instant::now();
    let out = |name: String| Path::new(outdir).join(name);
    refuse_existing(&[
        out(format!("s3-runtime-{label}.log")),
        out(format!("s3-events-{label}.log")),
        out(format!("candidate-{label}.json")),
        out(format!("s3-report-{label}.json")),
        out(format!("s3-step-{label}.json")),
        out(format!("s3-terms-{label}.json")),
    ]);
    start_log(&out(format!("s3-runtime-{label}.log")), log::LevelFilter::Debug, true);
    let seed = load_seed(seed_path);
    let (mut ext, stats) = build_ext(&seed);
    let decls = decls_path.map(PathBuf::from).unwrap_or_else(|| seed.dir.join("decls-counters.txt"));
    let decls_sha = sha12(&fs::read(&decls).expect("counter decls"));
    println!("DECLS counter decls={} sha12={decls_sha}", decls.display());
    let ckeys = counter_keys(&decls, &seed.netuids);
    check_keys(&seed, &ckeys);
    let extras = seed_extras(&seed);
    let gate_key = pallet_subtensor::EmissionGateBar::<Runtime>::hashed_key().to_vec();
    let gate_seed = seed.kv.get(&tohex(&gate_key)).and_then(|v| v.as_str().map(String::from));

    // Pre-step reads (read-only): typed SA09, emit set.
    let (typed_lru, emit_pre, all_pre) = ext.execute_with(|| {
        let lru = frame_system::LastRuntimeUpgrade::<Runtime>::get().map(|i| (i.spec_version.0, i.spec_name.to_string()));
        (lru, emit_set(), SubtensorModule::get_all_subnet_netuids().len())
    });
    println!("SA09_TYPED frame_system::LastRuntimeUpgrade={typed_lru:?}");
    println!("PRE networks_added_true={all_pre} emit_set={}", emit_pre.len());

    // The emission terms of B+1 on the seed state, rolled back (terms.rs); the step's hook lines
    // are kept for the guards.
    let terms_pre = ext.execute_with(|| terms::compute(&seed.hash, u32::try_from(seed.block + 1).expect("u32 block")));
    terms::CAPTURE.store(true, Ordering::Relaxed);
    let (b, init, _block_weight, _secs) = step_b1(&mut ext, &seed);
    terms::CAPTURE.store(false, Ordering::Relaxed);
    let (w_step, e_step) = log_counts();

    // Post-step reads: author, emit set, drained netuids, events, the 20 counters.
    let netuids = seed.netuids.clone();
    let (author, emit_post, drained, n_events, events_dbg, values, number, epoch_lines, gate_b1, rkeys, rpost) = ext.execute_with(|| {
        let author: Option<AccountId32> =
            <<Runtime as pallet_subtensor::Config>::AuthorshipProvider as AuthorshipInfo<AccountId32>>::author();
        let drained: Vec<u16> = netuids
            .iter()
            .copied()
            .filter(|&n| pallet_subtensor::LastMechansimStepBlock::<Runtime>::get(NetUid::from(n)) == u64::from(b))
            .collect();
        let events = System::events();
        let mut dbg = String::new();
        for e in &events {
            let _ = writeln!(dbg, "{:?}", e.event);
        }
        let gate_b1 = sp_io::storage::get(&gate_key).map(|v| tohex(&v));
        let rkeys: Vec<(u16, Vec<(&'static str, Vec<u8>)>)> = drained.iter().map(|&n| (n, report_keys(n))).collect();
        let rpost: Vec<Vec<Option<Vec<u8>>>> = rkeys
            .iter()
            .map(|(_, ks)| ks.iter().map(|(_, k)| sp_io::storage::get(k).map(|v| v.to_vec())).collect())
            .collect();
        (
            author,
            emit_set(),
            drained,
            events.len(),
            dbg,
            read_counters(&ckeys),
            System::block_number(),
            epoch_event_lines(&events),
            gate_b1,
            rkeys,
            rpost,
        )
    });
    let gate_refresh = b % 360 == 0;
    let gate_changed = gate_seed != gate_b1;
    let fix64 = |h: &Option<String>| {
        h.as_ref().map(|s| {
            let v = u128::from_le_bytes(unhex(s).try_into().expect("16 bytes"));
            format!("{:.12}", v as f64 / 18446744073709551616.0)
        })
    };
    println!(
        "EMISSION_GATE_BAR B={} raw={gate_seed:?} (~{:?}) B+1={b} raw={gate_b1:?} (~{:?}) changed={gate_changed} gate_refresh_block={gate_refresh} (B+1 % 360 == 0)",
        seed.block,
        fix64(&gate_seed),
        fix64(&gate_b1)
    );
    for l in &epoch_lines {
        println!("{l}");
    }
    println!("EPOCH_EVENTS count={}", epoch_lines.len());
    write_new(&out(format!("s3-events-{label}.log")), events_dbg.as_bytes());
    let author_ok = author.as_ref().map(|a| <AccountId32 as AsRef<[u8; 32]>>::as_ref(a) == &AURA_KEY);
    println!("AUTHOR resolves={} is_stand_in={author_ok:?} block_number={number}", author.is_some());
    println!(
        "EMIT_SET size={} (pre-step size={}, same={}) source=pallets/subtensor/src/coinbase/subnet_emissions.rs:21 get_subnets_to_emit_to",
        emit_post.len(),
        emit_pre.len(),
        emit_pre == emit_post
    );
    println!("EMIT_SET netuids={emit_post:?}");
    let not_emit: Vec<u16> = seed.netuids.iter().copied().filter(|n| !emit_post.contains(n)).collect();
    println!("NOT_EMIT netuids={not_emit:?}");
    println!(
        "DRAINED at B+1 (LastMechansimStepBlock == {b}, run_coinbase.rs:574): count={} netuids={drained:?}",
        drained.len()
    );
    println!("EVENTS count={n_events} (Debug lines in s3-events-{label}.log)");

    // Step 3: freeze the candidate.
    let wall_secs = t_all.elapsed().as_secs_f64();
    let cand = candidate_json(&seed, b, &ckeys, &values);
    let cand_path = out(format!("candidate-{label}.json"));
    write_new(&cand_path, cand.as_bytes());
    let cand_sha = sha12(cand.as_bytes());
    println!(
        "CANDIDATE wall_seconds={wall_secs:.3} (kept out of the candidate) file={} bytes={} keys={} present={} sha12={cand_sha}",
        cand_path.display(),
        cand.len(),
        ckeys.len(),
        values.iter().filter(|v| v.is_some()).count()
    );

    // Report-only file: RootProp and its inputs at each drained netuid, at B (seed) and at B+1
    // (after on_initialize). Write-once; its sha12 is on the REPORT line and in s3-step-<label>.json.
    let mut per = Map::new();
    for ((n, ks), post) in rkeys.iter().zip(rpost.iter()) {
        let (mut at_b, mut at_b1) = (Map::new(), Map::new());
        let mut line = format!("REPORT_E1 netuid={n}");
        for ((name, k), pv) in ks.iter().zip(post.iter()) {
            let sv = seed.kv.get(&tohex(k));
            let seed_raw = match sv {
                Some(Value::String(s)) => Some(unhex(s)),
                _ => None,
            };
            let mut e = report_val(name, &seed_raw);
            e["in_seed_keyset"] = json!(sv.is_some());
            let _ = write!(line, " {name}: B={} B+1={}", e["value"], report_val(name, pv)["value"]);
            at_b.insert(name.to_string(), e);
            at_b1.insert(name.to_string(), report_val(name, pv));
        }
        println!("{line}");
        per.insert(n.to_string(), json!({"B": at_b, "B+1": at_b1}));
    }
    let report = json!({
        "label": label, "kind": "REPORT ONLY (E1: post-drain, depends on the payout)",
        "block_b": seed.block, "block_b1": b, "seed_sha12": seed.sha12, "drained": drained,
        "items": REPORT_ITEMS, "rootprop": "U96F32 bits; root_proportion block_step.rs:89-97",
        "per_netuid": per,
    });
    let report_bytes = serde_json::to_string_pretty(&report).unwrap();
    write_new(&out(format!("s3-report-{label}.json")), report_bytes.as_bytes());
    let report_sha = sha12(report_bytes.as_bytes());
    println!("REPORT file=s3-report-{label}.json drained={} sha12={report_sha}", drained.len());

    // The emission terms file (write-once): the values computed before the step, with the guards.
    let t_terms = Instant::now();
    let aoe = ext.execute_with(|| terms::alpha_out_emission(&terms_pre));
    let (terms_text, terms_line) = terms::document(label, seed.block, &seed.sha12, &seed.netuids, &terms_pre, &aoe);
    write_new(&out(format!("s3-terms-{label}.json")), terms_text.as_bytes());
    let terms_sha = sha12(terms_text.as_bytes());
    println!(
        "TERMS file=s3-terms-{label}.json {terms_line} check_and_write_secs={:.3} sha12={terms_sha}",
        t_terms.elapsed().as_secs_f64()
    );

    let step_meta = json!({
        "label": label, "seed_sha12": seed.sha12,
        "block": b, "parent": seed.hash, "spec_version": seed.spec,
        "seed_kv_loaded": stats.present, "seed_kv_null": stats.absent,
        "harness_writes": [{"id": "a", "item": "Aura.Authorities", "value": "[[7;32]]",
                            "reason": "BlockAuthorFromAura needs an authority to name the author"}],
        "constructor_side_effects": [":code = empty (TestExternalities::new)"],
        "sa09": {"lru_spec": stats.lru_spec, "lru_name": stats.lru_name, "seed_spec": seed.spec, "runtime_spec": stats.runtime_spec},
        "on_initialize_weight": {"ref_time": init.ref_time(), "proof_size": init.proof_size()},
        "emit_set": emit_post, "emit_set_pre": emit_pre, "drained": drained,
        "author_resolves": author.is_some(), "events": n_events,
        "epoch_events": epoch_lines,
        "emission_gate_bar": {"seed": gate_seed, "b1": gate_b1, "changed": gate_changed, "gate_refresh_block": gate_refresh},
        "seed_extras": extras,
        "counter_decls_sha12": decls_sha, "counter_keys": ckeys.len(),
        "runtime_log": {"warn": w_step, "error": e_step},
        "candidate_sha12": cand_sha, "candidate_wall_seconds": wall_secs,
        "report_sha12": report_sha,
        "terms_sha12": terms_sha,
    });
    // Write-once, like the candidate; it holds the candidate and report sha12s.
    write_new(&out(format!("s3-step-{label}.json")), serde_json::to_string_pretty(&step_meta).unwrap().as_bytes());

    // Extra (after the freeze): on_idle, and which counter keys it changed.
    log_marker(&format!("EXTRA on_idle B+1={b}"));
    let (idle, remaining, after) = ext.execute_with(|| {
        let limits = BlockWeights::get();
        let remaining = limits.max_block.saturating_sub(System::block_weight().total());
        let mut idle = Weight::zero();
        if remaining.all_gt(Weight::zero()) {
            idle = SubtensorModule::on_idle(b, remaining);
            System::register_extra_weight_unchecked(idle, DispatchClass::Mandatory);
        }
        (idle, remaining, read_counters(&ckeys))
    });
    ext.commit_all().expect("overlay commits");
    let (w_all, e_all) = log_counts();
    let changed: Vec<String> = ckeys
        .iter()
        .zip(values.iter().zip(after.iter()))
        .filter(|(_, (a, b))| a != b)
        .map(|(k, _)| format!("{}:{}", k.item, k.netuid.map(|n| n.to_string()).unwrap_or("-".into())))
        .collect();
    let per_item: BTreeMap<&str, usize> = changed.iter().fold(BTreeMap::new(), |mut m, s| {
        *m.entry(s.split(':').next().unwrap()).or_insert(0) += 1;
        m
    });
    println!(
        "EXTRA_ON_IDLE remaining ref_time={} proof_size={} on_idle ref_time={} proof_size={} counter_keys_changed={} items={:?} runtime_log warn={} error={}",
        remaining.ref_time(),
        remaining.proof_size(),
        idle.ref_time(),
        idle.proof_size(),
        changed.len(),
        per_item.keys().collect::<BTreeSet<_>>(),
        w_all - w_step,
        e_all - e_step
    );
    for (item, count) in &per_item {
        println!("EXTRA_ON_IDLE_CHANGED item={item} keys={count}");
    }
    println!("DONE secs={:.3}", t_all.elapsed().as_secs_f64());
}

// ---- mode: dump ----------------------------------------------------------------------------

/// Every decls.txt item is classified exactly once: core / extra / excluded / not_per_subnet.
fn classify_decls(dir: &Path, core: &[Item], extra: &[Item]) -> BTreeMap<&'static str, usize> {
    let decls: Vec<String> = fs::read_to_string(dir.join("decls.txt"))
        .expect("decls.txt")
        .lines()
        .filter_map(|l| {
            let t: Vec<&str> = l.split_whitespace().collect();
            (t.len() >= 2).then(|| format!("{}.{}", t[0], t[1]))
        })
        .collect();
    let mut class: BTreeMap<String, &'static str> = BTreeMap::new();
    let mut put = |name: &str, c: &'static str| assert!(class.insert(name.to_string(), c).is_none(), "{name} twice");
    core.iter().for_each(|i| put(i.name, "core"));
    extra.iter().for_each(|i| put(i.name, "extra"));
    items::excluded_items().iter().for_each(|e| put(e.name, "excluded_account_valued"));
    put("SubtensorModule.UnconvertedGammaEmission", "not_per_subnet");
    let unclassified: Vec<&String> = decls.iter().filter(|d| !class.contains_key(*d)).collect();
    let not_in_decls: Vec<&String> = class.keys().filter(|k| !decls.contains(k)).collect();
    let mut counts: BTreeMap<&'static str, usize> = BTreeMap::new();
    for d in &decls {
        if let Some(c) = class.get(d) {
            *counts.entry(*c).or_insert(0) += 1;
        }
    }
    println!(
        "DECLS items={} classes={counts:?} unclassified={unclassified:?} not_in_decls={not_in_decls:?} (+System.Account: seed pot rows, not in decls)",
        decls.len()
    );
    assert!(unclassified.is_empty() && not_in_decls.is_empty(), "decls classification");
    counts
}

/// One block view from the current state, plus the two runtime-API results.
/// The API calls run inside a storage transaction that is rolled back.
fn observe(core: &[Item], extra: &[Item], netuids: &[u16]) -> (Map<String, Value>, Vec<u8>, usize, usize) {
    let (g, s, a) = items::render(core, netuids);
    let (eg, es, ea) = items::render(extra, netuids);
    sp_io::storage::start_transaction();
    // runtime/src/lib.rs:2907 (SwapRuntimeApi::current_alpha_price_all)
    let prices = <Runtime as SwapRuntimeApi<Block>>::current_alpha_price_all();
    // runtime/src/lib.rs:2663 (SubnetInfoRuntimeApi::get_all_dynamic_info)
    let dynamic = <Runtime as SubnetInfoRuntimeApiV4<Block>>::get_all_dynamic_info();
    sp_io::storage::rollback_transaction();
    let cap: Vec<Value> =
        prices.iter().map(|p| json!({ "netuid": u16::from(p.netuid), "price": p.price })).collect();
    let mut m = Map::new();
    m.insert("globals".into(), Value::Object(g));
    m.insert("subnets".into(), Value::Object(s));
    m.insert("absent".into(), Value::Object(a));
    m.insert("current_alpha_price_all".into(), Value::Array(cap));
    m.insert("extra_globals".into(), Value::Object(eg));
    m.insert("extra_subnets".into(), Value::Object(es));
    m.insert("extra_absent".into(), Value::Object(ea));
    m.insert("excluded_account_valued".into(), Value::Object(items::excluded_counts(netuids)));
    m.insert("not_per_subnet".into(), Value::Object(items::not_per_subnet()));
    let some = dynamic.iter().filter(|d| d.is_some()).count();
    (m, dynamic.encode(), dynamic.len(), some)
}

fn view_counts(m: &Map<String, Value>) -> String {
    let len = |k: &str| m[k].as_object().map(|o| o.len()).unwrap_or(0);
    let per_subnet = |k: &str| m[k].as_object().and_then(|o| o.values().next()).and_then(Value::as_object).map(|o| o.len()).unwrap_or(0);
    format!(
        "core globals={} core per-subnet items={} extra globals={} extra per-subnet items={} excluded={} not_per_subnet={} absent_items core={} extra={} prices={}",
        len("globals"),
        per_subnet("subnets"),
        len("extra_globals"),
        per_subnet("extra_subnets"),
        len("excluded_account_valued"),
        len("not_per_subnet"),
        len("absent"),
        len("extra_absent"),
        m["current_alpha_price_all"].as_array().map(|a| a.len()).unwrap_or(0)
    )
}

fn write_dynamic(outdir: &Path, block: u64, bytes: &[u8], entries: usize, some: usize) -> String {
    let path = outdir.join(format!("dynamic-info-{block}.scale.hex"));
    write_new(&path, tohex(bytes).as_bytes());
    let sha = sha12(bytes);
    println!(
        "DYNAMIC_INFO block={block} file={} scale_bytes={} scale_sha12={sha} entries={entries} some={some}",
        path.display(),
        bytes.len()
    );
    sha
}

fn cmd_dump(seed_path: &str, label: &str, outdir: &str, cand_path: &str) {
    let t_all = Instant::now();
    let outd = Path::new(outdir);
    // The seed file is read first (no seeding yet): two output names carry its block number.
    let seed = load_seed(seed_path);
    refuse_existing(&[
        outd.join(format!("p3-runtime-{label}.log")),
        outd.join(format!("dynamic-info-{}.scale.hex", seed.block)),
        outd.join(format!("dynamic-info-{}.scale.hex", seed.block + 1)),
        outd.join(format!("p3-{label}-pair-{}.json", seed.block)),
    ]);
    start_log(&outd.join(format!("p3-runtime-{label}.log")), log::LevelFilter::Debug, true);
    let core = items::core_items();
    let extra = items::extra_items();
    for n in GOLDEN13.iter().chain(OTHER7.iter()) {
        assert!(core.iter().any(|i| i.name == *n), "{n} not in core");
    }
    let classes = classify_decls(&seed.dir, &core, &extra);
    let (mut ext, _stats) = build_ext(&seed);
    let ckeys = counter_keys(&seed.dir.join("decls-counters.txt"), &seed.netuids);
    check_keys(&seed, &ckeys);
    let cand_bytes = fs::read(cand_path).expect("frozen candidate");
    let cand_sha = sha12(&cand_bytes);
    let cand: Value = serde_json::from_slice(&cand_bytes).expect("candidate json");
    let cand_kv = cand["kv"].as_object().expect("candidate kv").clone();
    println!("FROZEN_CANDIDATE file={cand_path} sha12={cand_sha} keys={}", cand_kv.len());

    // "<B>": OBSERVED-H, the seed state before any step.
    log_marker("OBSERVED B");
    let (mut view_b, dyn_b, dyn_b_n, dyn_b_some) = ext.execute_with(|| observe(&core, &extra, &seed.netuids));
    view_b.insert("hash".into(), json!(seed.hash));
    view_b.insert("number".into(), json!(seed.block));
    view_b.insert("parentHash".into(), json!(seed.parent));
    println!("VIEW B={} {}", seed.block, view_counts(&view_b));
    let dyn_b_sha = write_dynamic(outd, seed.block, &dyn_b, dyn_b_n, dyn_b_some);

    // "<B+1>": PROJECTED-H+1, the state after the one-block step (no on_idle).
    let (b, init, _bw, _secs) = step_b1(&mut ext, &seed);
    log_marker("PROJECTED B+1");
    let (mut view_b1, dyn_b1, dyn_b1_n, dyn_b1_some, raw) = ext.execute_with(|| {
        let (v, d, n, s) = observe(&core, &extra, &seed.netuids);
        (v, d, n, s, read_counters(&ckeys))
    });
    let mut eq = 0usize;
    let mut first: Option<String> = None;
    for (k, v) in ckeys.iter().zip(raw.iter()) {
        let ours = v.as_ref().map(|b| tohex(b));
        let theirs = cand_kv.get(&tohex(&k.key)).map(|x| x.as_str().map(String::from));
        if theirs == Some(ours) {
            eq += 1;
        } else if first.is_none() {
            first = Some(format!("{}:{}", k.item, k.netuid.map(|n| n.to_string()).unwrap_or("-".into())));
        }
    }
    let reproduces = eq == ckeys.len() && cand_kv.len() == ckeys.len();
    let det_line = if reproduces {
        format!("REPRODUCES {cand_sha} {eq}/{}", ckeys.len())
    } else {
        format!("DETERMINISM FAIL {cand_sha} {eq}/{} first_difference={first:?}", ckeys.len())
    };
    println!("{det_line}");
    let mut phase = Map::new();
    for it in core.iter().chain(extra.iter()) {
        let p = if GOLDEN13.contains(&it.name) {
            "pre-drain, certified"
        } else if OTHER7.contains(&it.name) {
            "end-of-block, report-only"
        } else {
            "after on_initialize; end-of-block value may differ; report-only"
        };
        phase.insert(it.name.into(), json!(p));
    }
    view_b1.insert("hash".into(), Value::Null);
    view_b1.insert("number".into(), json!(b));
    view_b1.insert("parentHash".into(), json!(seed.hash));
    view_b1.insert("phase".into(), Value::Object(phase));
    view_b1.insert(
        "determinism".into(),
        json!({ "candidate_sha12": cand_sha, "counter_keys": ckeys.len(), "equal": eq,
                "reproduces": reproduces, "first_difference": first, "line": det_line }),
    );
    view_b1.insert(
        "on_initialize_weight".into(),
        json!({ "ref_time": init.ref_time(), "proof_size": init.proof_size() }),
    );
    println!("VIEW B+1={b} {}", view_counts(&view_b1));
    let dyn_b1_sha = write_dynamic(outd, u64::from(b), &dyn_b1, dyn_b1_n, dyn_b1_some);

    let exe_sha = fs::read("/proc/self/exe").map(|b| sha12(&b)).unwrap_or_else(|_| "na".into());
    let decls_sha = |f: &str| fs::read(seed.dir.join(f)).map(|b| sha12(&b)).unwrap_or_else(|_| "na".into());
    let mut blocks = Map::new();
    blocks.insert(seed.block.to_string(), Value::Object(view_b));
    blocks.insert(b.to_string(), Value::Object(view_b1));
    let doc = json!({
        "blocks": blocks,
        "netuids": seed.netuids,
        "spec_version": seed.spec,
        "source_sha12": {
            "seed": seed.sha12, "decls.txt": decls_sha("decls.txt"), "decls-counters.txt": decls_sha("decls-counters.txt"),
            "frozen_candidate": cand_sha, "binary": exe_sha,
            format!("dynamic-info-{}.scale (bytes)", seed.block): dyn_b_sha,
            format!("dynamic-info-{b}.scale (bytes)"): dyn_b1_sha,
        },
        "item_classes": classes,
        "note": format!(
            "P3 ({label}): native replay against node-subtensor-runtime spec {} (no node calls). \"{}\" = OBSERVED-H: the seed state read at one block hash (raw S2 v2 storage, 106 Tier-1 items + System.LastRuntimeUpgrade + pot accounts), decoded with the runtime's typed storage getters. \"{b}\" = PROJECTED-H+1: that state after System::initialize + SubtensorModule::on_initialize only (no extrinsics, no on_idle, no on_finalize); hash null. Ints exact; fixed-point {{\"bits\": N}} as stored; absent ValueQuery keys carry the default and are listed under absent / extra_absent; absent OptionQuery keys are null. Items absent from the seed read as defaults in the runtime-API results. current_alpha_price_all = runtime/src/lib.rs:2898; get_all_dynamic_info (runtime/src/lib.rs:2663) is in dynamic-info-<block>.scale.hex, not here (account ids).",
            seed.spec, seed.block
        ),
    });
    let text = serde_json::to_string(&doc).expect("p3 json");
    let path = outd.join(format!("p3-{label}-pair-{}.json", seed.block));
    write_new(&path, text.as_bytes());
    println!("P3_FILE {} bytes={} sha12={}", path.display(), text.len(), sha12(text.as_bytes()));
    let (w, e) = log_counts();
    println!("DONE secs={:.3} runtime_log warn={w} error={e}", t_all.elapsed().as_secs_f64());
}

// ---- mode: roundtrip -----------------------------------------------------------------------

fn cmd_roundtrip(seed_path: &str, p3_path: &str, outdir: &str) {
    refuse_existing(&[Path::new(outdir).join("p3-roundtrip-runtime.log")]);
    start_log(&Path::new(outdir).join("p3-roundtrip-runtime.log"), log::LevelFilter::Debug, true);
    let seed = load_seed(seed_path);
    let (mut ext, _stats) = build_ext(&seed);
    let p3_bytes = fs::read(p3_path).expect("p3 file");
    println!("P3_FILE {p3_path} sha12={}", sha12(&p3_bytes));
    let p3: Value = serde_json::from_slice(&p3_bytes).expect("p3 json");
    let blk = p3["blocks"][seed.block.to_string()].clone();
    assert!(blk.is_object(), "block {} not in the p3 file", seed.block);
    let core = items::core_items();
    let extra = items::extra_items();
    ext.execute_with(|| {
        for (label, gsec, ssec, list) in [("core", "globals", "subnets", &core), ("extra", "extra_globals", "extra_subnets", &extra)] {
            let (mut present, mut equal, mut absent) = (0usize, 0usize, 0usize);
            let mut diffs: Vec<String> = Vec::new();
            for it in list.iter() {
                let targets: Vec<Option<u16>> =
                    if it.map { seed.netuids.iter().map(|&n| Some(n)).collect() } else { vec![None] };
                for n in targets {
                    let nu = n.map(NetUid::from).unwrap_or(NetUid::ROOT);
                    let jv = match n {
                        Some(n) => &blk[ssec][n.to_string()][it.name],
                        None => &blk[gsec][it.name],
                    };
                    match sp_io::storage::get(&(it.key)(nu)) {
                        None => absent += 1,
                        Some(raw) => {
                            present += 1;
                            if (it.reencode)(jv).as_deref() == Some(&raw[..]) {
                                equal += 1;
                            } else {
                                diffs.push(format!("{}:{}", it.name, n.map(|n| n.to_string()).unwrap_or("-".into())));
                            }
                        }
                    }
                }
            }
            println!(
                "ROUNDTRIP {label} B={} present_keys={present} reencoded_byte_equal={equal} different={} absent_keys(no raw bytes)={absent} first_difference={:?}",
                seed.block,
                diffs.len(),
                diffs.first()
            );
        }
    });
}

// ---- mode: run: mode c's end of block, the state dump ----------------------------------------

/// Mode c (--root off): what frame-system `finalize` (polkadot-sdk cacb431,
/// substrate/frame/system/src/lib.rs:1985-2027) does that the next block's `initialize`
/// (lib.rs:1913-1927) does NOT reset. Not replicated: resource_usage_report (1986, debug log
/// only), ExecutionPhase::kill (1987; initialize puts it, 1915), INTRABLOCK_ENTROPY kill (1989;
/// initialize puts it, 1918), InherentsApplied::kill (1990; initialize kills it, 1923),
/// extrinsics root (2006-2010, header only), storage root (2023), header (2026).
fn finalize_no_root() {
    // lib.rs:1988
    frame_system::AllExtrinsicsLen::<Runtime>::kill();
    // lib.rs:2006-2007: ExtrinsicCount::take, ExtrinsicData::take(i) (both pub(super): raw keys,
    // same get-then-kill-if-present as StorageValue/StorageMap::take).
    let n: u32 = frame_support::storage::unhashed::take::<u32>(&prefix("System", "ExtrinsicCount")).unwrap_or_default();
    for i in 0..n {
        let k = [prefix("System", "ExtrinsicData"), hashed("Twox64Concat", &i.encode())].concat();
        let _ = frame_support::storage::unhashed::take::<Vec<u8>>(&k);
    }
    // lib.rs:2013-2020: move the block hash pruning window by one block.
    let number: u32 = System::block_number();
    let count: u32 = <<Runtime as frame_system::Config>::BlockHashCount as frame_support::traits::Get<u32>>::get();
    let to_remove = number.saturating_sub(count).saturating_sub(1);
    if to_remove != 0 {
        frame_system::BlockHash::<Runtime>::remove(to_remove);
    }
}

/// Mode c parent for block t+1: blake2_256(b"coldev-sim" ++ t as u32 little-endian).
fn synthetic_parent(t: u32) -> H256 {
    let mut b = b"coldev-sim".to_vec();
    b.extend_from_slice(&t.to_le_bytes());
    H256::from(blake2_256(&b))
}

/// ALL top-level storage (next_key from the empty key), one "<hexkey> <hexvalue>" line per key in
/// key order. golden13 = the "<hexkey>=<hexvalue>" lines of the keys under the 13 prefixes.
fn dump_state(ext: &mut TestExternalities, path: &Path) {
    let gp: Vec<Vec<u8>> = GOLDEN13
        .iter()
        .map(|n| {
            let (p, i) = n.split_once('.').expect("Pallet.Item");
            prefix(p, i)
        })
        .collect();
    let (text, golden, nkeys) = ext.execute_with(|| {
        let (mut text, mut golden, mut nkeys) = (String::new(), String::new(), 0usize);
        let mut k: Vec<u8> = Vec::new();
        while let Some(nk) = sp_io::storage::next_key(&k) {
            let v = sp_io::storage::get(&nk).map(|b| b.to_vec()).expect("value for an iterated key");
            let (kh, vh) = (hex::encode(&nk), hex::encode(&v));
            let _ = writeln!(text, "{kh} {vh}");
            if gp.iter().any(|p| nk.starts_with(p)) {
                let _ = writeln!(golden, "{kh}={vh}");
            }
            nkeys += 1;
            k = nk;
        }
        (text, golden, nkeys)
    });
    write_new(path, text.as_bytes());
    println!(
        "STATE file={} keys={nkeys} bytes={} sha12={} golden13_keys={} golden13_sha12={}",
        path.display(),
        text.len(),
        sha12(text.as_bytes()),
        golden.lines().count(),
        sha12(golden.as_bytes())
    );
}

// ---- mode: run -------------------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq)]
enum Store {
    Trie,
    Flat,
}

struct RunArgs {
    seed: String,
    blocks: u32,
    commit_every: u32,
    out: String,
    label: String,
    store: Store,
    root: bool,
    drain_log: Option<String>,
}

fn parse_run(a: &[String]) -> RunArgs {
    // The default is mode c: flat store, root off.
    let mut r = RunArgs {
        seed: String::new(),
        blocks: 0,
        commit_every: 0,
        out: ".".into(),
        label: "run".into(),
        store: Store::Flat,
        root: false,
        drain_log: None,
    };
    let mut i = 0;
    while i < a.len() {
        let v = a.get(i + 1).cloned().unwrap_or_else(|| panic!("{} needs a value", a[i]));
        match a[i].as_str() {
            "--seed" => r.seed = v,
            "--blocks" => r.blocks = v.parse().expect("--blocks"),
            "--commit-every" => r.commit_every = v.parse().expect("--commit-every"),
            "--out" => r.out = v,
            "--label" => r.label = v,
            "--store" => {
                r.store = match v.as_str() {
                    "trie" => Store::Trie,
                    "flat" => Store::Flat,
                    other => panic!("--store takes trie|flat, not {other}"),
                }
            }
            "--root" => {
                r.root = match v.as_str() {
                    "on" => true,
                    "off" => false,
                    other => panic!("--root takes on|off, not {other}"),
                }
            }
            "--drain-log" => r.drain_log = Some(v),
            other => panic!("unknown run arg {other}"),
        }
        i += 2;
    }
    assert!(!r.seed.is_empty() && r.blocks > 0 && r.commit_every > 0, "run needs --seed, --blocks, --commit-every");
    r
}

/// Untimed per-block observations, read after on_idle and before finalize.
#[derive(Default, Clone, Copy)]
struct Obs {
    epochs_run: u32,
    events: u32,
    deferred: u32,
    skipped: u32,
    miner_ev: u32,
    miner_nonempty: u32,
    miner_nonzero: u32,
}

fn vm_hwm_kb() -> u64 {
    fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|s| {
            s.lines().find(|l| l.starts_with("VmHWM:")).and_then(|l| l.split_whitespace().nth(1)).and_then(|v| v.parse().ok())
        })
        .unwrap_or(0)
}

/// "Pallet::Variant" from an event's Debug text: the first two identifiers only (no field data).
fn event_name(debug: &str) -> String {
    debug
        .split(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
        .filter(|s| !s.is_empty())
        .take(2)
        .collect::<Vec<_>>()
        .join("::")
}

/// One pure chain step at block t (inside execute_with). Returns
/// ([us_sys_init, us_on_initialize, us_on_idle, us_finalize], on_initialize weight, observations).
/// root=false (mode c): finalize_no_root + synthetic parent instead of System::finalize.
/// trace: the drain observer's record (Some only under --drain-log); each block's record is
/// checked here, untimed, and added to `dtot`. `first`: echo this block's drain trails.
#[allow(clippy::too_many_arguments)]
fn step_one(
    t: u32,
    parent: &mut H256,
    netuids: &[NetUid],
    kinds: &mut BTreeMap<(u8, u8), (String, u64)>,
    root: bool,
    trace: Option<&RefCell<drain::Trace>>,
    dtot: &mut drain::RunTotals,
    first: bool,
    epochs: &mut BTreeMap<u16, u64>,
) -> ([u64; 4], Weight, Obs) {
    let digest = Digest { logs: vec![DigestItem::PreRuntime(AURA_ENGINE_ID, Slot::from(u64::from(t)).encode())] };
    let limits = BlockWeights::get();
    let c0 = Instant::now();
    System::reset_events();
    System::initialize(&t, parent, &digest);
    let c1 = Instant::now();
    let init = SubtensorModule::on_initialize(t);
    System::register_extra_weight_unchecked(init.saturating_add(limits.base_block), DispatchClass::Mandatory);
    let c2 = Instant::now();
    let remaining = limits.max_block.saturating_sub(System::block_weight().total());
    if remaining.all_gt(Weight::zero()) {
        let idle = SubtensorModule::on_idle(t, remaining);
        System::register_extra_weight_unchecked(idle, DispatchClass::Mandatory);
    }
    let c3 = Instant::now();

    // Untimed: epochs that ran (LastMechansimStepBlock == t, run_coinbase.rs:574) and events.
    let mut o = Obs::default();
    let tb = u64::from(t);
    let stepped: Vec<u16> = netuids
        .iter()
        .filter(|n| pallet_subtensor::LastMechansimStepBlock::<Runtime>::get(**n) == tb)
        .map(|n| u16::from(*n))
        .collect();
    o.epochs_run = stepped.len() as u32;
    for n in &stepped {
        *epochs.entry(*n).or_default() += 1;
    }
    if let Some(tr) = trace {
        let (evs, open) = tr.borrow_mut().take();
        let mut res = drain::analyze_block(t, &evs, &stepped);
        if open != 0 {
            res.errors.push(format!("block {t}: {open} storage transaction(s) open after on_idle"));
        }
        if !res.no_accrual.is_empty() {
            // A drain with no accrual write must be a subnet outside the emit set (rc:394 runs over
            // subnets_to_emit_to only). The set is read after the step (read-only).
            let emit = emit_set();
            for n in &res.no_accrual {
                if emit.contains(n) {
                    res.errors.push(format!("block {t} netuid {n}: drain without an accrual write, yet in the emit set"));
                }
            }
        }
        dtot.add(res, first);
    }
    for rec in System::events() {
        o.events += 1;
        let enc = rec.event.encode();
        let id = (enc[0], enc.get(1).copied().unwrap_or(0));
        kinds.entry(id).or_insert_with(|| (event_name(&format!("{:?}", rec.event)), 0)).1 += 1;
        if let RuntimeEvent::SubtensorModule(ev) = &rec.event {
            match ev {
                pallet_subtensor::Event::EpochDeferred { .. } => o.deferred += 1,
                pallet_subtensor::Event::EpochSkipped { .. } => o.skipped += 1,
                pallet_subtensor::Event::IncentiveAlphaEmittedToMiners { emissions, .. } => {
                    o.miner_ev += 1;
                    if !emissions.is_empty() {
                        o.miner_nonempty += 1;
                    }
                    if emissions.iter().any(|a| *a != Default::default()) {
                        o.miner_nonzero += 1;
                    }
                }
                _ => {}
            }
        }
    }

    let c4 = Instant::now();
    if root {
        let header = System::finalize();
        *parent = header.hash();
    } else {
        finalize_no_root();
        *parent = synthetic_parent(t);
    }
    let c5 = Instant::now();
    if let Some(tr) = trace {
        // Nothing after on_idle (the observations, the end of the block) may touch the watched keys.
        let (evs, open) = tr.borrow_mut().take();
        if !evs.is_empty() || open != 0 {
            dtot.error(format!("block {t}: {} watched event(s), {open} open transaction(s) after on_idle", evs.len()));
        }
    }
    let us = |a: Instant, b: Instant| b.duration_since(a).as_micros() as u64;
    ([us(c0, c1), us(c1, c2), us(c2, c3), us(c4, c5)], init, o)
}

fn cmd_run(args: &[String]) {
    let r = parse_run(args);
    let t_all = Instant::now();
    let outd = Path::new(&r.out);
    let label = &r.label;
    let state_path = outd.join(format!("s4-state-{label}.txt"));
    let mut outputs =
        vec![outd.join(format!("s4-runtime-{label}.log")), outd.join(format!("s4-blocks-{label}.csv")), state_path.clone()];
    outputs.extend(r.drain_log.iter().map(PathBuf::from));
    refuse_existing(&outputs);
    start_log(&outd.join(format!("s4-runtime-{label}.log")), log::LevelFilter::Warn, false);
    let seed = load_seed(&r.seed);
    let (storage, _stats) = seed_storage(&seed);
    let load_s = t_all.elapsed().as_secs_f64();
    println!(
        "MODE label={label} store={} root={} commit={} drain_log={}",
        if r.store == Store::Trie { "trie" } else { "flat" },
        if r.root { "on (System::finalize)" } else { "off (finalize_no_root + synthetic parent)" },
        if r.store == Store::Trie { format!("every {} blocks", r.commit_every) } else { "never".to_string() },
        r.drain_log.as_deref().unwrap_or("off")
    );
    let t_build = Instant::now();
    let mut ext = match r.store {
        Store::Trie => TestExternalities::new(storage),
        Store::Flat => build_flat(&storage),
    };
    let setup_s = load_s + t_build.elapsed().as_secs_f64();
    let b0 = u32::try_from(seed.block).expect("u32 block");
    let mut parent = H256::from_slice(&unhex(&seed.hash));
    let netuids: Vec<NetUid> = seed.netuids.iter().map(|n| NetUid::from(*n)).collect();
    println!(
        "RUN start first_block={} blocks={} commit_every={} netuids={} setup_s={setup_s:.3} (seed load {load_s:.3} + ext build) vm_hwm_kb={}",
        b0 + 1,
        r.blocks,
        r.commit_every,
        netuids.len(),
        vm_hwm_kb()
    );

    // The drain observer (only under --drain-log): the two watched prefixes, checked against the
    // runtime's typed keys, and the write-once drain log.
    let pve = prefix("SubtensorModule", "PendingValidatorEmission");
    let bsls = prefix("SubtensorModule", "BlocksSinceLastStep");
    let n1 = NetUid::from(1u16);
    assert_eq!([pve.clone(), 1u16.to_le_bytes().to_vec()].concat(), pallet_subtensor::PendingValidatorEmission::<Runtime>::hashed_key_for(n1));
    assert_eq!([bsls.clone(), 1u16.to_le_bytes().to_vec()].concat(), pallet_subtensor::BlocksSinceLastStep::<Runtime>::hashed_key_for(n1));
    let trace = RefCell::new(drain::Trace::new(pve, bsls));
    let mut dtot = drain::RunTotals::default();
    let mut dlog = r.drain_log.as_ref().map(|p| {
        let mut f = std::io::BufWriter::new(open_new(Path::new(p)));
        writeln!(f, "{}", drain::CSV_HEADER).expect("drain log header");
        f
    });

    let csv_path = outd.join(format!("s4-blocks-{label}.csv"));
    let mut csv = std::io::BufWriter::new(
        fs::OpenOptions::new().write(true).create_new(true).open(&csv_path).expect("csv must not exist yet"),
    );
    writeln!(
        csv,
        "block,us_sys_init,us_on_initialize,us_on_idle,us_finalize,us_commit,cum_loop_us,epochs_run,gate_refresh,events,epoch_deferred,epoch_skipped_inconsistent,miner_emission_events,miner_emission_nonempty,miner_emission_nonzero,init_ref_time"
    )
    .unwrap();

    let mut kinds: BTreeMap<(u8, u8), (String, u64)> = BTreeMap::new();
    let mut epochs: BTreeMap<u16, u64> = BTreeMap::new();
    let mut tot = [0u64; 5];
    let mut tobs = Obs::default();
    let (mut done, mut projected, mut stopped) = (0u32, false, false);
    let t_loop = Instant::now();
    while done < r.blocks && !stopped {
        let n = r.commit_every.min(r.blocks - done);
        let mut rows: Vec<(u32, [u64; 4], Weight, Obs, u64)> = Vec::with_capacity(n as usize);
        let tr = dlog.as_ref().map(|_| &trace);
        let chunk = || {
            for i in 0..n {
                let t = b0 + done + i + 1;
                let (us, init, o) = step_one(t, &mut parent, &netuids, &mut kinds, r.root, tr, &mut dtot, t == b0 + 1, &mut epochs);
                rows.push((t, us, init, o, t_loop.elapsed().as_micros() as u64));
            }
        };
        if tr.is_some() {
            let mut e = ext.ext();
            let mut de = drain::DrainExt { inner: &mut e, tr: &trace, rl: None };
            sp_externalities::set_and_run_with_externalities(&mut de, chunk);
        } else {
            ext.execute_with(chunk);
        }
        let c = Instant::now();
        if r.store == Store::Trie {
            ext.commit_all().expect("overlay commits");
        }
        let us_commit = c.elapsed().as_micros() as u64;
        let cum_after_commit = t_loop.elapsed().as_micros() as u64;
        if let Some(f) = dlog.as_mut() {
            for d in dtot.rows.drain(..) {
                writeln!(f, "{}", drain::csv_row(&d)).expect("drain log row");
            }
            f.flush().expect("drain log flush");
            for l in dtot.trails.drain(..) {
                println!("DRAIN_TRAIL {l}");
            }
        }
        let last = rows.len() - 1;
        for (j, (t, us, init, o, cum)) in rows.iter().enumerate() {
            let (uc, cu) = if j == last { (us_commit, cum_after_commit) } else { (0, *cum) };
            writeln!(
                csv,
                "{t},{},{},{},{},{uc},{cu},{},{},{},{},{},{},{},{},{}",
                us[0],
                us[1],
                us[2],
                us[3],
                o.epochs_run,
                u8::from(t % 360 == 0),
                o.events,
                o.deferred,
                o.skipped,
                o.miner_ev,
                o.miner_nonempty,
                o.miner_nonzero,
                init.ref_time()
            )
            .unwrap();
            for k in 0..4 {
                tot[k] += us[k];
            }
            tobs.epochs_run += o.epochs_run;
            tobs.events += o.events;
            tobs.deferred += o.deferred;
            tobs.skipped += o.skipped;
            tobs.miner_ev += o.miner_ev;
            tobs.miner_nonempty += o.miner_nonempty;
            tobs.miner_nonzero += o.miner_nonzero;
        }
        tot[4] += us_commit;
        csv.flush().expect("csv flush");
        log::logger().flush();
        done += n;
        if !projected && done >= 360.min(r.blocks) {
            // Wall time at exactly block 360 of the loop (cumulative, from that block's row).
            let k = (360.min(r.blocks) - (done - n)) as usize - 1;
            let el = if k == last { cum_after_commit } else { rows[k].4 } as f64 / 1e6;
            let proj = setup_s + el * f64::from(r.blocks) / f64::from(360.min(r.blocks));
            println!("PROJECT first_360_loop_s={el:.3} setup_s={setup_s:.3} projected_total_s={proj:.1} limit_s=900");
            projected = true;
            if proj > 900.0 {
                println!("STOP projected_total_s={proj:.1} > 900: stopping after {done} blocks");
                stopped = true;
            }
        }
        if done % 1000 == 0 || done == r.blocks || stopped {
            let (w, e) = log_counts();
            println!(
                "PROGRESS blocks={done} loop_s={:.3} vm_hwm_kb={} runtime_log warn={w} error={e}",
                t_loop.elapsed().as_secs_f64(),
                vm_hwm_kb()
            );
        }
    }
    let loop_s = t_loop.elapsed().as_secs_f64();
    let (w, e) = log_counts();
    println!(
        "TOTAL blocks={done} loop_s={loop_s:.3} setup_s={setup_s:.3} wall_s={:.3} us_sys_init={} us_on_initialize={} us_on_idle={} us_finalize={} us_commit={}",
        t_all.elapsed().as_secs_f64(),
        tot[0],
        tot[1],
        tot[2],
        tot[3],
        tot[4]
    );
    println!(
        "EPOCHS epochs_run={} epoch_skipped_inconsistent={} epoch_deferred={} miner_emission_events={} nonempty={} nonzero={}",
        tobs.epochs_run, tobs.skipped, tobs.deferred, tobs.miner_ev, tobs.miner_nonempty, tobs.miner_nonzero
    );
    for ((p, v), (name, count)) in &kinds {
        println!("EVENT_KIND idx={p}.{v} name={name} count={count}");
    }
    println!("RUNTIME_LOG warn={w} error={e} vm_hwm_kb={} csv={}", vm_hwm_kb(), csv_path.display());
    if stopped {
        println!("RESULT STOP");
    }
    if r.drain_log.is_some() {
        // The run-level check: drains seen per netuid == epochs that ran per netuid.
        for e in drain::drains_vs_epochs(&dtot.per_netuid, &epochs) {
            dtot.error(format!("run: {e}"));
        }
    }
    let drain_ok = dtot.n_errors == 0;
    if let (Some(f), Some(p)) = (dlog.as_mut(), r.drain_log.as_ref()) {
        f.flush().expect("drain log flush");
        f.get_ref().sync_all().expect("drain log sync");
        let rolled_back = trace.borrow().rolled_back;
        println!(
            "DRAIN_SUMMARY drains={} netuids={} drain_blocks={} drained_rao_total={} accrual_writes={} zero_accrual_writes={} drains_without_accrual={} netuids_without_accrual={:?} rolled_back_events={rolled_back} file={p} sha12={}",
            dtot.drains,
            dtot.netuids.len(),
            dtot.drain_blocks,
            dtot.drained_rao,
            dtot.accruals,
            dtot.zero_accruals,
            dtot.no_accrual,
            dtot.no_accrual_netuids,
            fs::read(p).map(|b| sha12(&b)).unwrap_or_else(|_| "na".into())
        );
        for l in &dtot.errors {
            println!("DRAIN_ERROR {l}");
        }
        println!(
            "DRAIN_CHECK {} errors={} (per block: accrual phase new >= old; drain phase = zero writes; trail [x -> x+acc] then [x+acc -> 0], drained = the accrual's new value; drains == LastMechansimStepBlock == t, one to one; over the run, drains per netuid == epochs per netuid)",
            if drain_ok { "PASS" } else { "FAIL" },
            dtot.n_errors
        );
    }

    // The full end state.
    let t_dump = Instant::now();
    dump_state(&mut ext, &state_path);
    println!("DUMP secs={:.3} vm_hwm_kb={} wall_s={:.3}", t_dump.elapsed().as_secs_f64(), vm_hwm_kb(), t_all.elapsed().as_secs_f64());
    if !drain_ok {
        log::logger().flush();
        std::process::exit(3);
    }
}

// ---- mode: rawkeys -------------------------------------------------------------------------

/// `rawkeys <seed.json> <keys.txt> <outdir> <label>`: the step mode's seed and B+1 step (no
/// on_idle), then the raw value of each key in keys.txt (one 0x-hex key per line, '#' starts a
/// comment) in the stepped state, frozen as <outdir>/rawkeys-<label>.json (write-once). It prints
/// counts and the file's sha12, never a value.
fn cmd_rawkeys(seed_path: &str, keys_path: &str, outdir: &str, label: &str) {
    let out = |name: String| Path::new(outdir).join(name);
    refuse_existing(&[out(format!("rawkeys-runtime-{label}.log")), out(format!("rawkeys-{label}.json"))]);
    start_log(&out(format!("rawkeys-runtime-{label}.log")), log::LevelFilter::Debug, true);
    let seed = load_seed(seed_path);
    let keys_bytes = fs::read(keys_path).expect("keys file");
    let mut seen = BTreeSet::new();
    let keys: Vec<Vec<u8>> = std::str::from_utf8(&keys_bytes)
        .expect("keys file utf-8")
        .lines()
        .map(|l| l.split('#').next().unwrap_or("").trim())
        .filter(|t| !t.is_empty())
        .map(|t| {
            assert!(t.starts_with("0x"), "key not 0x-hex: {t}");
            assert!(t.len() > 2, "key has no hex digits after 0x: {t}");
            let k = unhex(t);
            assert!(seen.insert(k.clone()), "duplicate key {t}");
            k
        })
        .collect();
    println!("KEYS_FILE file={keys_path} sha12={} keys={}", sha12(&keys_bytes), keys.len());
    let (mut ext, _) = build_ext(&seed);
    let (b, ..) = step_b1(&mut ext, &seed);
    let values: Vec<Option<Vec<u8>>> =
        ext.execute_with(|| keys.iter().map(|k| sp_io::storage::get(k).map(|v| v.to_vec())).collect());
    let mut kv_json = String::new();
    for (i, (k, v)) in keys.iter().zip(values.iter()).enumerate() {
        if i > 0 {
            kv_json.push_str(", ");
        }
        let val = v.as_ref().map(|raw| json_str(&tohex(raw))).unwrap_or_else(|| "null".into());
        let _ = write!(kv_json, "{}: {val}", json_str(&tohex(k)));
    }
    let body = format!("{{\"block\": {b}, \"parent\": {}, \"keys\": {{{kv_json}}}}}", json_str(&seed.hash));
    let _: Value = serde_json::from_str(&body).expect("rawkeys file is valid json");
    let path = out(format!("rawkeys-{label}.json"));
    write_new(&path, body.as_bytes());
    let present = values.iter().filter(|v| v.is_some()).count();
    println!(
        "RAWKEYS block={b} file={} bytes={} keys={} present={present} null={} sha12={}",
        path.display(),
        body.len(),
        keys.len(),
        keys.len() - present,
        sha12(body.as_bytes())
    );
}

fn main() {
    let a: Vec<String> = std::env::args().collect();
    match a.get(1).map(String::as_str) {
        Some("step") if a.len() == 5 => cmd_step(&a[2], &a[3], &a[4], None),
        Some("step") if a.len() == 6 => cmd_step(&a[2], &a[3], &a[4], Some(&a[5])),
        Some("dump") if a.len() == 6 => cmd_dump(&a[2], &a[3], &a[4], &a[5]),
        Some("roundtrip") if a.len() == 5 => cmd_roundtrip(&a[2], &a[3], &a[4]),
        Some("run") => cmd_run(&a[2..]),
        Some("rawkeys") if a.len() == 6 => cmd_rawkeys(&a[2], &a[3], &a[4], &a[5]),
        Some("simulate") => sim::cmd_simulate(&a[2..]),
        Some("version") if a.len() == 2 => println!("{}", version_line()),
        _ => {
            eprintln!(
                "usage: step <seed.json> <label> <outdir> | dump <seed.json> <label> <outdir> <candidate.json> | roundtrip <seed.json> <p3.json> <outdir> | run --seed <seed.json> --blocks K --commit-every N [--out <dir>] [--label <x>] [--store trie|flat] [--root on|off] [--drain-log <file>] | rawkeys <seed.json> <keys.txt> <outdir> <label> | simulate <seed.json> <decls.txt> <out_dir> --label L --blocks N [--horizons h1,h2,...] [--scenario none|root-basket|root|root-miner] [--oracle maintained|frozen] [--corrections on|off] [--engine exact|fast] [--step K] [--state-dump <file>] [--unseeded-log <file>] | version"
            );
            std::process::exit(2);
        }
    }
    log::logger().flush();
}
