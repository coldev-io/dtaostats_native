//! Offline tests: recorded node answers, replayed with no node.
//!
//! - tests/fixtures/verify-9633600.jsonl.gz: every answer `--verify 9633600` needed (a gate
//!   block, with an epoch: sn107). Recorded from a finney node on 2 Dec 2026.
//! - tests/fixtures/once-9633599.jsonl.gz: every answer `--once 9633599` needed.
//! - tests/fixtures/part2-9633599/: Part 2's (dtaostats_python) files for the same block.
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
    let (out, log) = run(&["--verify", "9633600", "--replay", &fixture("verify-9633600.jsonl.gz")], &temp("verify"));
    assert!(out.status.success(), "verify failed:\n{log}");
    // Trades in the block's transactions explain the 3 differences (sn51, sn68, sn116).
    assert!(log.contains("check 1, hook-written values: 3033/3036 byte-exact over 132 netuids; differ on traded netuids 3; differ elsewhere 0"), "{log}");
    assert!(log.contains("rewritten and byte-exact"), "gate bar not checked:\n{log}");
    assert!(log.contains("check 3, horizon stepper v full hooks: 1572/1572 pool values equal"), "{log}");
    assert!(log.contains("epochs={107}"), "{log}");
    assert!(log.contains("verify block=9633600: PASS"), "{log}");
}

#[test]
fn replay_refuses_a_read_it_did_not_record() {
    let (out, log) = run(&["--verify", "9633601", "--replay", &fixture("verify-9633600.jsonl.gz")], &temp("refuse"));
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
    let (out, log) = run(&["--once", "9633599", "--replay", &fixture("once-9633599.jsonl.gz")], &dir);
    assert!(out.status.success(), "--once failed:\n{log}");
    let ours_text = std::fs::read_to_string(dir.join("dtaostats.json")).expect("our json");
    let theirs_text = std::fs::read_to_string(fixture("part2-9633599/dtaostats.json")).expect("part 2 json");
    let ours: Value = serde_json::from_str(&ours_text).expect("our json parses");
    let theirs: Value = serde_json::from_str(&theirs_text).expect("part 2 json parses");
    assert_eq!(ours["block"], theirs["block"]);

    // Part 2's keys, in Part 2's order, come first; Part 3 only appends.
    let (ok, tk) = (key_order(&ours_text), key_order(&theirs_text));
    assert_eq!(&ok[..tk.len()], &tk[..], "key order differs from Part 2");
    assert_eq!(&ok[tk.len()..tk.len() + 2], ["spec_version", "horizons"], "{:?}", &ok[tk.len()..]);

    let subnets: Vec<&String> = theirs.as_object().expect("object").keys().filter(|k| k.starts_with("sn")).collect();
    assert_eq!(subnets.len(), 128);
    for sn in subnets {
        for (k, b) in theirs[sn].as_object().expect("subnet object") {
            let a = &ours[sn][k];
            match k.as_str() {
                // The swap pallet's own price v Part 2's float of the Balancer formula.
                "trading_price" => assert!(rel(a.as_f64().unwrap(), b.as_f64().unwrap()) < 1e-14, "{sn} {k}: {a} v {b}"),
                // Needs the 28-day horizon, which --once does not run.
                "yield_4wpct" => assert!(a.is_null(), "{sn} {k}"),
                _ => assert!(same(&a.to_string(), &b.to_string()), "{sn} {k}: {a} v {b}"),
            }
        }
    }
    let (a, b) = (&ours["totals"], &theirs["totals"]);
    assert_eq!(a["emission"], b["emission"]);
    assert_eq!(a["burned_as_alpha"], b["burned_as_alpha"]);
    // The chain's default validator share is (1 - 11796/65535) / 2 = 0.4100023; Part 2 uses 0.41.
    assert!(rel(a["root_selling"].as_f64().unwrap(), b["root_selling"].as_f64().unwrap()) < 1e-5);

    // CSV: same header and rows; every column the same text, but for the yields and the horizon
    // columns. A yield is the validator slot less root's share, and root's share is 5.6e-6 higher
    // on chain than in Part 2 (above). Where root takes nearly all the slot the gap is large in
    // relative terms: sn78 (slot 0.40, root 0.3972) at this block, 8e-4 of its yield.
    let ours_csv = std::fs::read_to_string(dir.join("dtaostats.csv")).expect("our csv");
    let theirs_csv = std::fs::read_to_string(fixture("part2-9633599/dtaostats.csv")).expect("part 2 csv");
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
