//! Offline tests: the binary runs against recorded node answers (RPC_REPLAY), no network.
//!
//! * `stats_match_dtaostats_io`: block 9,651,270, the block of the live site's files captured on
//!   2026-12-04 (tests/fixtures/dtaostats-9651270.json/.csv). Every original key we compute
//!   must equal the site's value.
//! * `verify_replays_block_exactly`: a real block re-executed natively from its parent state;
//!   every written key, every event and the state root must equal the chain's.

use std::path::{Path, PathBuf};
use std::process::Command;

fn fixtures() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures")
}

fn bin() -> Command {
    let mut c = Command::new(env!("CARGO_BIN_EXE_dtaostats-native"));
    c.env("NODE_URL", "ws://127.0.0.1:1") // never contacted: every answer is replayed
        .env("LOG_LEVEL", "warn")
        // The fixtures were recorded with this batch size (it shapes the requests).
        .env("RPC_MAX_BATCH", "16")
        .env_remove("FETCH")
        .env_remove("RPC_MAX_SCAN_BATCH")
        .env_remove("RPC_RECORD");
    c
}

fn rel(a: f64, b: f64) -> f64 {
    if a == b {
        0.0
    } else {
        (a - b).abs() / b.abs().max(1e-300)
    }
}

#[test]
fn stats_match_dtaostats_io() {
    let out = std::env::temp_dir().join(format!("dtaostats-test-{}", std::process::id()));
    let st = bin()
        .env("RPC_REPLAY", fixtures().join("block-9651270.json.gz"))
        .env("FORECAST", "off")
        .env("NEXT_BLOCK", "off")
        .env("OUT_DIR", &out)
        .args(["once", "9651270"])
        .status()
        .expect("run binary");
    assert!(st.success(), "once 9651270 failed");
    let ours: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(out.join("dtaostats.json")).unwrap()).unwrap();
    let site: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(fixtures().join("dtaostats-9651270.json")).unwrap()).unwrap();
    assert_eq!(ours["block"], site["block"]);
    let site_subnets: Vec<&String> = site.as_object().unwrap().keys().filter(|k| k.starts_with("sn")).collect();
    let our_subnets: Vec<&String> = ours.as_object().unwrap().keys().filter(|k| k.starts_with("sn")).collect();
    // Same subnets, in the same (ascending price) order.
    assert_eq!(site_subnets, our_subnets);
    // Exact (to the last bit or two of a float) for everything computed from state at this block.
    let exact = [
        "price", "trading_price", "low_price", "tao_in", "alpha_in", "alpha_out", "alpha_held", "alpha_burned",
        "alpha_ratio", "tao_locked", "liq_price", "root_prop",
    ];
    let mut worst = (0.0f64, String::new());
    let mut burn_diff: Vec<String> = Vec::new();
    for sn in &site_subnets {
        for k in exact {
            let a = ours[sn.as_str()][k].as_f64().unwrap();
            let b = site[sn.as_str()][k].as_f64().unwrap();
            let r = rel(a, b);
            if r > worst.0 {
                worst = (r, format!("{sn}.{k}: ours {a} site {b}"));
            }
            assert!(r < 1e-9, "{sn}.{k}: ours {a}, site {b}");
        }
        // The site's dereg excess differs in the 6th digit on some subnets (see README).
        let a = ours[sn.as_str()]["tao_dereg_excess"].as_f64().unwrap();
        let b = site[sn.as_str()]["tao_dereg_excess"].as_f64().unwrap();
        assert!(rel(a, b) < 1e-4 || (a - b).abs() < 1e-6, "{sn}.tao_dereg_excess: ours {a}, site {b}");
        // burnpct = 0.41 x the chain's MinerBurned; the site's own miner-burn source differs on
        // six subnets at this block (12, 43, 44, 57, 93, 120; see README).
        let a = ours[sn.as_str()]["burnpct"].as_f64().unwrap();
        let b = site[sn.as_str()]["burnpct"].as_f64().unwrap();
        if (a - b).abs() >= 1e-3 {
            burn_diff.push(sn.to_string());
        }
    }
    assert!(burn_diff.len() <= 6, "burnpct differs on {burn_diff:?}");
    eprintln!("largest relative difference: {:e} ({})", worst.0, worst.1);

    // CSV: the site's 29 columns first, in order, then ours.
    let csv = std::fs::read_to_string(out.join("dtaostats.csv")).unwrap();
    let site_csv = std::fs::read_to_string(fixtures().join("dtaostats-9651270.csv")).unwrap();
    let ours_header: Vec<&str> = csv.lines().next().unwrap().split(',').collect();
    let site_header: Vec<&str> = site_csv.lines().next().unwrap().split(',').collect();
    assert_eq!(&ours_header[..site_header.len()], &site_header[..]);
    // Yields and the static columns agree to the printed precision.
    let col = |h: &[&str], name: &str| h.iter().position(|x| *x == name).unwrap();
    let site_rows: Vec<Vec<&str>> = site_csv.lines().skip(1).map(|l| l.split(',').collect()).collect();
    let our_rows: Vec<Vec<&str>> = csv.lines().skip(1).map(|l| l.split(',').collect()).collect();
    assert_eq!(site_rows.len(), our_rows.len());
    for (s, o) in site_rows.iter().zip(our_rows.iter()) {
        assert_eq!(s[0], o[0], "row order");
        for name in [
            "registered_at", "tao_in", "alpha_in", "alpha_out", "alpha_protocol", "low_price/price%", "eq_price",
            "alpha_burned%", "liq_price/price%", "yield_per_day%", "yield_per_week%", "yield_per_4week%",
            "yield_per_year%",
        ] {
            let (a, b) = (o[col(&ours_header, name)], s[col(&site_header, name)]);
            if a != b {
                let (x, y): (f64, f64) = (a.parse().unwrap(), b.parse().unwrap());
                assert!(rel(x, y) < 1e-9 || (x - y).abs() <= 0.00011, "sn{} {name}: ours {a}, site {b}", s[0]);
            }
        }
    }
    let _ = std::fs::remove_dir_all(&out);
}

#[test]
fn verify_replays_block_exactly() {
    let dir = fixtures();
    let Some(f) = std::fs::read_dir(&dir)
        .unwrap()
        .filter_map(|e| e.ok())
        .map(|e| e.file_name().to_string_lossy().to_string())
        .find(|n| n.starts_with("verify-") && n.ends_with(".json.gz"))
    else {
        panic!("no verify fixture");
    };
    let block = f.trim_start_matches("verify-").trim_end_matches(".json.gz").to_string();
    let out = bin().env("RPC_REPLAY", dir.join(&f)).args(["verify", &block]).output().expect("run binary");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "verify {block} failed:\n{stdout}\n{stderr}");
    let r: serde_json::Value = serde_json::from_str(stdout.lines().next().unwrap()).unwrap();
    assert_eq!(r["pass"], true);
    assert_eq!(r["state_root_equal"], true, "{r}");
    assert_eq!(r["events_equal"], true);
    assert_eq!(r["hook_records_equal"], true);
    assert_eq!(r["keys_written"], r["keys_equal"]);
}
