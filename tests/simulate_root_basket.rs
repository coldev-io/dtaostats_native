//! The root-basket scenario on a small fixture, run on the built binary: the golden-2 seed plus one
//! root validator's own keys for netuid 17 (tests/fixtures/golden2/basket-17.json, read from the
//! chain at the same block hash), 8 blocks. Netuid 17's first root drain falls in them and the
//! runtime pays it through the basket path. The credit queued at block B+2 is not dust: its value
//! is far above the dust bar. The runtime's deposit admission re-queues it until block B+507 (most
//! likely the NAV admission check; the cause is not proven), so in these 8 blocks it stays in the
//! pending basket queue. The test therefore pins the alpha the basket path took in (escrow alpha
//! credited plus the growth of the pending deposits, both from the result's meta.basket) and that
//! the result files its cells under the scenario's own name. Writes only under cargo's temporary
//! directory for tests.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

const BIN: &str = env!("CARGO_BIN_EXE_dtaostats-native-s3");

fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/golden2").join(name)
}

/// The golden-2 fixture's runtime spec, accepted by the binary through NATIVE_NODE_SPEC, so a
/// build of a newer runtime (whose own spec the fixture is not) runs these tests on it too.
fn fixture_spec() -> String {
    let seed: serde_json::Value = serde_json::from_slice(&fs::read(fixture("seed-9631888.json")).unwrap()).unwrap();
    seed["spec_version"].as_u64().expect("the fixture's spec_version").to_string()
}

fn json(p: &Path) -> serde_json::Value {
    serde_json::from_slice(&fs::read(p).unwrap()).unwrap()
}

#[test]
fn root_basket_pays_root_alpha_into_the_basket_within_eight_blocks() {
    let d = Path::new(env!("CARGO_TARGET_TMPDIR")).join("simulate-root-basket");
    let _ = fs::remove_dir_all(&d);
    fs::create_dir_all(d.join("out")).unwrap();
    let mut seed = json(&fixture("seed-9631888.json"));
    let add = json(&fixture("basket-17.json"));
    assert_eq!(add["hash"], seed["hash"], "the fixture was read at the seed's block hash");
    let kv = seed["kv"].as_object_mut().unwrap();
    for (k, v) in add["kv"].as_object().unwrap() {
        assert!(kv.insert(k.clone(), v.clone()).is_none(), "fixture key {k} is already in the seed");
    }
    let seed_path = d.join("seed.json");
    fs::write(&seed_path, serde_json::to_vec(&seed).unwrap()).unwrap();
    let o = Command::new(BIN)
        .arg("simulate")
        .arg(&seed_path)
        .arg(fixture("decls.txt"))
        .arg(d.join("out"))
        .args(["--label", "rb", "--blocks", "8", "--horizons", "8", "--scenario", "root-basket"])
        .env("NATIVE_NODE_SPEC", fixture_spec())
        .output()
        .unwrap();
    assert_eq!(o.status.code(), Some(0), "stderr: {}", String::from_utf8_lossy(&o.stderr));
    let fin = json(&d.join("out/sim-rb.json"));
    let m = &fin["meta"];
    assert_eq!(m["scenario"], "root-basket");
    assert!(m["corrections"]["root_basket"].as_u64().unwrap() >= 1, "no root drain was paid: {m}");
    let b = &m["basket"];
    let num = |k: &str| -> i128 { b[k].as_str().unwrap().parse().unwrap() };
    let credited = num("escrow_alpha_credited");
    let queued = num("pending_deposits_now") - num("pending_deposits_start");
    assert!(credited >= 0 && queued >= 0, "the basket path lost alpha: {b}");
    assert!(credited + queued > 0, "the basket path took in no alpha: {b}");
    for (net, s) in fin["subnets"].as_object().unwrap() {
        assert!(s.get("root-basket").is_some() && s.get("none").is_none(), "netuid {net}: cells not under root-basket: {s}");
    }
}
