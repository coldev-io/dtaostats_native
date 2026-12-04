//! The fast engine (--engine fast, src/ff.rs) on the recorded golden-2 fixture, run on the built
//! binary:
//! - at --step 1 it follows the exact engine (the runtime's whole block hook, every block) within
//!   a stated tolerance, for both forecast scenarios, over 720 blocks;
//! - at its default step it writes a complete file: every subnet row carries the scenario's cells
//!   at every horizon, and the meta names the engine and the step;
//! - every step that holds a block of the emission gate bar's grid (a multiple of 360) reads its
//!   terms there, so the bar is refreshed as the chain refreshes it, also when the steps start off
//!   that grid (golden-2's block + 1 is 89 past a multiple of 360).
//! Writes only under cargo's temporary directory for tests.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

const BIN: &str = env!("CARGO_BIN_EXE_dtaostats-native-s3");

/// The k = 1 tolerance, from the measured gap (golden-2, 720 blocks, 12-04): price_drop_pct at
/// most 0.017 percentage points apart (subnet 76 at block 360), alpha_yield_pct at most 7e-5 pct
/// relative. The bounds leave about 3x room and stay far under the forecast's accuracy bar.
const PRICE_DROP_PP: f64 = 0.05;
const ALPHA_YIELD_REL_PCT: f64 = 0.001;

fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/golden2").join(name)
}

fn fixture_spec() -> String {
    let seed: serde_json::Value = serde_json::from_slice(&fs::read(fixture("seed-9631888.json")).unwrap()).unwrap();
    seed["spec_version"].as_u64().expect("the fixture's spec_version").to_string()
}

fn run(out: &Path, extra: &[&str]) -> (serde_json::Value, String) {
    let _ = fs::remove_dir_all(out);
    fs::create_dir_all(out).unwrap();
    let o = Command::new(BIN)
        .arg("simulate")
        .arg(fixture("seed-9631888.json"))
        .arg(fixture("decls.txt"))
        .arg(out)
        .args(["--label", "f"])
        .args(extra)
        .env("NATIVE_NODE_SPEC", fixture_spec())
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&o.stdout).into_owned();
    assert_eq!(o.status.code(), Some(0), "{extra:?} stderr: {}", String::from_utf8_lossy(&o.stderr));
    (serde_json::from_slice(&fs::read(out.join("sim-f.json")).unwrap()).unwrap(), stdout)
}

fn k1_follows_exact(scenario: &str) {
    let d = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("simulate-fast-k1-{scenario}"));
    let common = ["--blocks", "720", "--horizons", "360,720", "--scenario", scenario];
    let (exact, _) = run(&d.join("exact"), &common);
    let mut fast_args = common.to_vec();
    fast_args.extend_from_slice(&["--engine", "fast", "--step", "1"]);
    let (fast, out) = run(&d.join("fast"), &fast_args);
    assert!(out.contains("engine=fast"), "{out}");
    // At step 1 every block is its own step: the bar's grid blocks in (9631888, 9632608] are 2.
    assert_eq!(fast["meta"]["fast"]["gate_bar_reads"].as_u64(), Some(2), "{}", fast["meta"]["fast"]);
    assert_eq!((fast["meta"]["engine"].as_str(), fast["meta"]["step_k"].as_u64()), (Some("fast"), Some(1)));
    let (es, fs_) = (exact["subnets"].as_object().unwrap(), fast["subnets"].as_object().unwrap());
    assert_eq!(es.len(), fs_.len());
    let mut compared = 0;
    for (net, cells) in es {
        for h in ["360", "720"] {
            let (e, f) = (&cells[scenario][h], &fs_[net][scenario][h]);
            for col in ["price_drop_pct", "alpha_yield_pct"] {
                match (e[col].as_f64(), f[col].as_f64()) {
                    (None, None) => {}
                    (Some(x), Some(y)) if col == "price_drop_pct" => {
                        assert!((x - y).abs() <= PRICE_DROP_PP, "netuid {net} h {h} {col}: exact {x} fast {y}");
                        compared += 1;
                    }
                    (Some(x), Some(y)) => {
                        let rel = if x == 0.0 { (y - x).abs() } else { (y - x).abs() / x.abs() * 100.0 };
                        assert!(rel <= ALPHA_YIELD_REL_PCT, "netuid {net} h {h} {col}: exact {x} fast {y}");
                        compared += 1;
                    }
                    (x, y) => panic!("netuid {net} h {h} {col}: one engine is null: exact {x:?} fast {y:?}"),
                }
            }
        }
    }
    assert!(compared >= 400, "only {compared} cells compared");
}

#[test]
fn fast_step_1_follows_the_exact_engine_miners_hold() {
    k1_follows_exact("root");
}

#[test]
fn fast_step_1_follows_the_exact_engine_miners_sell() {
    k1_follows_exact("root-miner");
}

#[test]
fn fast_default_step_writes_every_cell_at_every_horizon() {
    let d = Path::new(env!("CARGO_TARGET_TMPDIR")).join("simulate-fast-default");
    let (v, out) = run(&d, &["--blocks", "7200", "--horizons", "3600,7200", "--scenario", "root-miner", "--engine", "fast"]);
    assert!(out.contains("engine=fast"), "{out}");
    let m = &v["meta"];
    assert_eq!((m["engine"].as_str(), m["step_k"].as_u64(), m["complete"].as_bool()), (Some("fast"), Some(360), Some(true)), "{m}");
    let f = &m["fast"];
    assert_eq!(f["steps"].as_u64(), Some(20), "{f}");
    // 20 steps of 360 blocks from block 9631889: each holds exactly one multiple of 360.
    assert_eq!(f["gate_bar_reads"].as_u64(), Some(20), "{f}");
    assert!(f["epochs_drained"].as_u64().unwrap() > 0, "{f}");
    assert!(f["miner_lots_sold"].as_u64().unwrap() > 0 && f["root_lots_sold"].as_u64().unwrap() > 0, "{f}");
    let subnets = v["subnets"].as_object().unwrap();
    assert!(subnets.len() >= 100, "{} subnet rows", subnets.len());
    let mut filled = 0;
    for (net, cells) in subnets {
        for h in ["3600", "7200"] {
            let c = &cells["root-miner"][h];
            assert!(c.is_object(), "netuid {net}: no cells at {h}: {cells}");
            if c["price_drop_pct"].is_f64() {
                filled += 1;
            }
        }
    }
    assert!(filled >= 2 * 100, "only {filled} price cells filled");
}
