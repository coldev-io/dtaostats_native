//! Offline tests: recorded node answers, replayed with no node.
//!
//! - tests/fixtures/verify-9640440.jsonl.gz: every answer `--verify 9640440` needed (a gate
//!   block, with an epoch: sn107). Recorded from a finney node (spec 498) on 3 Dec 2026.
//! - tests/fixtures/verify-9640647.jsonl.gz: the same for 9640647 (an epoch: sn132, no trades).
//! - tests/fixtures/once-9640439.jsonl.gz: every answer `--once 9640439` needed.
//! - tests/fixtures/part2-9640439/: Part 2's (dtaostats_python) files for the same block.
//!
//! Run with `cargo test --release -p dtaostats-native` (a debug build of the runtime is slow).

use serde_json::Value;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

const BIN: &str = env!("CARGO_BIN_EXE_dtaostats-native");

fn fixture(name: &str) -> String {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures").join(name).display().to_string()
}

fn run(args: &[&str], out_dir: &Path) -> (Output, String) {
    let out = Command::new(BIN).args(args).env("OUTPUT_DIR", out_dir).env("NODE_URL", "ws://127.0.0.1:1").output().expect("run binary");
    let log = String::from_utf8_lossy(&out.stderr).to_string();
    (out, log)
}

fn temp(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("dtaostats-native-test-{name}-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("temp dir");
    dir
}

#[test]
fn gate_block_is_byte_exact_offline() {
    let (out, log) = run(&["--verify", "9640440", "--replay", &fixture("verify-9640440.jsonl.gz")], &temp("verify"));
    assert!(out.status.success(), "verify failed:\n{log}");
    assert!(log.contains("check 1, hook-written values: 3059/3059 byte-exact over 133 netuids; differ on traded netuids 0; differ elsewhere 0"), "{log}");
    assert!(log.contains("rewritten and byte-exact"), "gate bar not checked:\n{log}");
    assert!(log.contains("check 3, horizon stepper v full hooks: 1584/1584 pool values equal"), "{log}");
    assert!(log.contains("epochs={107}"), "{log}");
    assert!(log.contains("verify block=9640440: PASS"), "{log}");
}

/// Fixes 2 and 3 in the stepper: at sn107's epoch it queues for the baskets what the chain's
/// hooks queued (the takes go to the validators, not the queue), its basket drain ends on the
/// chain's cursor, and the oracle's TAO/USD feed is fresh after the block, so gamma can mint.
#[test]
fn stepper_queues_root_dividends_and_holds_the_feed() {
    let (out, log) = run(&["--verify", "9640440", "--replay", &fixture("verify-9640440.jsonl.gz")], &temp("root"));
    assert!(out.status.success(), "verify failed:\n{log}");
    let line = log.lines().find(|l| l.contains("check 4,")).unwrap_or_else(|| panic!("no check 4:\n{log}"));
    assert!(line.contains("drain cursor same true"), "{line}");
    assert!(line.contains("sn107 hooks 77.815863931 stepper 77.81249"), "{line}");
    assert!(line.contains("TAO/USD fed at this block true"), "{line}");
}

/// The `WEIGHTS=refresh` path (the chain's whole epoch, run by the stepper) against the full
/// hooks, sn107's epoch included: every pool value and the root queue equal.
#[test]
fn whole_epoch_step_matches_the_hooks() {
    let (out, log) = run(&["--verify", "9640440", "--replay", &fixture("verify-9640440.jsonl.gz")], &temp("whole"));
    assert!(out.status.success(), "verify failed:\n{log}");
    let line = log.lines().find(|l| l.contains("check 5,")).unwrap_or_else(|| panic!("no check 5:\n{log}"));
    assert!(line.contains("1596/1596 pool values equal on untraded subnets, epochs included; 0 differ"), "{line}");
    assert!(line.contains("root queue and cursor equal true"), "{line}");
    assert!(line.contains("sn107 rel 0.0e0"), "{line}");
}

#[test]
fn epoch_block_is_byte_exact_offline() {
    let (out, log) = run(&["--verify", "9640647", "--replay", &fixture("verify-9640647.jsonl.gz")], &temp("epoch"));
    assert!(out.status.success(), "verify failed:\n{log}");
    assert!(log.contains("check 1, hook-written values: 3059/3059 byte-exact over 133 netuids; differ on traded netuids 0; differ elsewhere 0"), "{log}");
    assert!(log.contains("epochs={132}"), "{log}");
    assert!(log.contains("drain cursor same true"), "{log}");
    assert!(log.contains("verify block=9640647: PASS"), "{log}");
}

#[test]
fn replay_refuses_a_read_it_did_not_record() {
    let (out, log) = run(&["--verify", "9640441", "--replay", &fixture("verify-9640440.jsonl.gz")], &temp("refuse"));
    assert!(!out.status.success(), "a block not in the fixture passed:\n{log}");
    assert!(log.contains("not in the fixture"), "{log}");
}

/// Keys of a JSON object in the order they are written (serde_json's map sorts them).
fn key_order(text: &str) -> Vec<String> {
    let mut keys = Vec::new();
    let mut rest = text;
    while let Some(i) = rest.find("\": ") {
        let before = &rest[..i];
        if let Some(j) = before.rfind('"') {
            keys.push(before[j + 1..].to_string());
        }
        rest = &rest[i + 3..];
    }
    keys
}

fn rel(a: f64, b: f64) -> f64 {
    if a == b { 0.0 } else { (a - b).abs() / b.abs().max(f64::MIN_POSITIVE) }
}

/// Equal, or two floats within 2 ulp. Part 2's `x ** 2` is the platform's `pow`, and the Part 2
/// fixture was made on macOS, whose `pow` can differ from Linux's in the last bit. On the
/// platform that made the fixture every one of these is text-identical.
fn same(a: &str, b: &str) -> bool {
    a == b || matches!((a.parse::<f64>(), b.parse::<f64>()), (Ok(x), Ok(y)) if rel(x, y) <= 4.5e-16)
}

#[test]
fn current_state_matches_part2() {
    let dir = temp("parity");
    let (out, log) = run(&["--once", "9640439", "--replay", &fixture("once-9640439.jsonl.gz")], &dir);
    assert!(out.status.success(), "--once failed:\n{log}");
    let ours_text = std::fs::read_to_string(dir.join("dtaostats.json")).expect("our json");
    let theirs_text = std::fs::read_to_string(fixture("part2-9640439/dtaostats.json")).expect("part 2 json");
    let ours: Value = serde_json::from_str(&ours_text).expect("our json parses");
    let theirs: Value = serde_json::from_str(&theirs_text).expect("part 2 json parses");
    assert_eq!(ours["block"], theirs["block"]);

    // Part 2's keys up to its `horizons`, in Part 2's order, come first; Part 3 then adds
    // `spec_version` before its own `horizons`.
    let (ok, tk) = (key_order(&ours_text), key_order(&theirs_text));
    let top = tk.iter().position(|k| k == "horizons").expect("part 2 horizons");
    assert_eq!(&ok[..top], &tk[..top], "key order differs from Part 2");
    assert_eq!(&ok[top..top + 2], ["spec_version", "horizons"], "{:?}", &ok[top..]);

    let subnets: Vec<&String> = theirs.as_object().expect("object").keys().filter(|k| k.starts_with("sn")).collect();
    assert_eq!(subnets.len(), 130);
    for sn in subnets {
        for (k, b) in theirs[sn].as_object().expect("subnet object") {
            let a = &ours[sn][k];
            match k.as_str() {
                // The swap pallet's own price v Part 2's float of the Balancer formula.
                "trading_price" => assert!(rel(a.as_f64().unwrap(), b.as_f64().unwrap()) < 1e-14, "{sn} {k}: {a} v {b}"),
                // Needs the 28-day horizon, which Part 3's --once does not run.
                "yield_4wpct" => assert!(a.is_null(), "{sn} {k}"),
                _ => assert!(same(&a.to_string(), &b.to_string()), "{sn} {k}: {a} v {b}"),
            }
        }
    }
    let (a, b) = (&ours["totals"], &theirs["totals"]);
    assert_eq!(a["emission"], b["emission"]);
    // A sum of floats in a different order: equal to the last bit or one ulp off.
    assert!(rel(a["burned_as_alpha"].as_f64().unwrap(), b["burned_as_alpha"].as_f64().unwrap()) < 1e-15);
    // Root's share is the runtime's fixed point here and a float in Part 2: 2e-9 apart at this
    // block. (Before v2, Part 2 used 0.41 for the default validator share and this was 5.6e-6.)
    assert!(rel(a["root_selling"].as_f64().unwrap(), b["root_selling"].as_f64().unwrap()) < 1e-8);

    // CSV: same header and rows; every column the same text, but for the horizon columns, which
    // Part 3's --once leaves empty. Yields may differ in the last printed digit: root's share is
    // the runtime's fixed point here and Part 2's float there.
    let ours_csv = std::fs::read_to_string(dir.join("dtaostats.csv")).expect("our csv");
    let theirs_csv = std::fs::read_to_string(fixture("part2-9640439/dtaostats.csv")).expect("part 2 csv");
    let (ol, tl): (Vec<&str>, Vec<&str>) = (ours_csv.lines().collect(), theirs_csv.lines().collect());
    assert_eq!(ol[0], tl[0], "CSV header");
    assert_eq!(ol.len(), tl.len());
    let header: Vec<&str> = tl[0].split(',').collect();
    for (o, t) in ol[1..].iter().zip(&tl[1..]) {
        for ((col, a), b) in header.iter().zip(o.split(',')).zip(t.split(',')) {
            if col.starts_with("price_drop_") || col.starts_with("net_yield") || col.starts_with("est_yield") {
                assert_eq!(a, "", "{col}");
            } else if col.starts_with("yield_per_") {
                let (x, y): (f64, f64) = (a.parse().unwrap(), b.parse().unwrap());
                assert!((x - y).abs() <= 0.0001 + 1e-3 * y.abs(), "{col}: {a} v {b}");
            } else {
                assert!(same(a, b), "row {} column {col}: {a} v {b}", &o[..o.find(',').unwrap()]);
            }
        }
    }
}
