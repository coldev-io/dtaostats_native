//! The simulate mode's refusals, run on the built binary: each case exits 2 and creates nothing
//! (its output directory stays empty). One good run beside them shows a valid seed is not refused.
//! The cases use the golden-2 fixtures and write only under cargo's temporary directory for tests.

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

/// A fresh case directory with an empty in/ and out/.
fn fresh(case: &str) -> PathBuf {
    let d = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("simulate-refusals-{case}"));
    let _ = fs::remove_dir_all(&d);
    fs::create_dir_all(d.join("in")).unwrap();
    fs::create_dir_all(d.join("out")).unwrap();
    d
}

fn names(dir: &Path) -> Vec<String> {
    let mut v: Vec<String> = fs::read_dir(dir).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
    v.sort();
    v
}

/// simulate on `seed` with out/ as the output directory and label r: exit 2, a REFUSE line
/// that holds `want`, nothing in out/ and nothing new beside in/ and out/. NATIVE_NODE_SPEC is the
/// fixture's spec, so on a build of a newer runtime each case still reaches its own check.
fn refused(d: &Path, seed: &Path, extra: &[String], want: &str) {
    refused_as(d, seed, extra, want, Some(fixture_spec()))
}

/// As `refused`, with NATIVE_NODE_SPEC set to `node_spec`, or not set at all for None.
fn refused_as(d: &Path, seed: &Path, extra: &[String], want: &str, node_spec: Option<String>) {
    let ins = names(&d.join("in"));
    let mut cmd = Command::new(BIN);
    cmd.arg("simulate")
        .arg(seed)
        .arg(fixture("decls.txt"))
        .arg(d.join("out"))
        .args(["--label", "r", "--blocks", "2", "--horizons", "1,2"])
        .args(extra);
    match node_spec {
        Some(v) => cmd.env("NATIVE_NODE_SPEC", v),
        None => cmd.env_remove("NATIVE_NODE_SPEC"),
    };
    let o = cmd.output().expect("run the binary");
    let err = String::from_utf8_lossy(&o.stderr);
    assert_eq!(o.status.code(), Some(2), "stderr: {err}");
    assert!(err.contains("REFUSE") && err.contains(want), "want {want:?} in stderr: {err}");
    assert_eq!(names(&d.join("out")), Vec::<String>::new(), "files left in out/");
    assert_eq!(names(d), ["in", "out"], "files left beside in/ and out/");
    assert_eq!(names(&d.join("in")), ins, "files changed in in/");
}

#[test]
fn a_missing_seed_is_refused_with_nothing_created() {
    let d = fresh("missing");
    refused(&d, &d.join("in/none.json"), &[], "seed file");
}

#[test]
fn a_seed_that_is_not_json_is_refused_with_nothing_created() {
    let d = fresh("not-json");
    fs::write(d.join("in/bad.json"), b"{\"block\": ").unwrap();
    refused(&d, &d.join("in/bad.json"), &[], "is not JSON");
}

#[test]
fn a_seed_that_fails_the_spec_check_is_refused_with_nothing_created() {
    let d = fresh("sa09");
    let mut seed: serde_json::Value = serde_json::from_slice(&fs::read(fixture("seed-9631888.json")).unwrap()).unwrap();
    seed["spec_version"] = serde_json::json!(1);
    fs::write(d.join("in/spec1.json"), serde_json::to_vec(&seed).unwrap()).unwrap();
    refused_as(&d, &d.join("in/spec1.json"), &[], "SA09 check failed", None);
    refused(&d, &d.join("in/spec1.json"), &[], "SA09 check failed");
}

/// --state-dump and --unseeded-log that name another output of the run, each other, or a file in
/// a directory that does not exist: refused before the seed is read.
#[test]
fn an_output_path_used_twice_is_refused_with_nothing_created() {
    let d = fresh("paths");
    let out = d.join("out");
    let p = |rel: &str| out.join(rel).to_string_lossy().into_owned();
    let opt = |name: &str, rel: &str| vec![name.to_string(), p(rel)];
    let seed = fixture("seed-9631888.json");
    refused(&d, &seed, &opt("--state-dump", "sim-r.json"), "--state-dump and the final file are the same file");
    refused(&d, &seed, &opt("--unseeded-log", "sim-r.upto-1.json.tmp"), "--unseeded-log and the upto-1 file's temporary name are the same file");
    refused(&d, &seed, &opt("--state-dump", "../out/./sim-r.upto-2.json"), "--state-dump and the upto-2 file are the same file");
    refused(&d, &seed, &opt("--state-dump", "sim-r.log"), "--state-dump and the log are the same file");
    let both = [opt("--state-dump", "s.txt"), opt("--unseeded-log", "s.txt")].concat();
    refused(&d, &seed, &both, "--unseeded-log and --state-dump are the same file");
    refused(&d, &seed, &opt("--state-dump", "no-such-dir/s.txt"), "its directory does not exist");
}

/// The fixture seed with one field changed, written to in/<file>.
fn seed_with(d: &Path, file: &str, field: &str, value: serde_json::Value) -> PathBuf {
    let mut seed: serde_json::Value = serde_json::from_slice(&fs::read(fixture("seed-9631888.json")).unwrap()).unwrap();
    seed[field] = value;
    let p = d.join("in").join(file);
    fs::write(&p, serde_json::to_vec(&seed).unwrap()).unwrap();
    p
}

#[test]
fn a_seed_whose_status_is_not_ok_is_refused_with_nothing_created() {
    let d = fresh("status");
    let seed = seed_with(&d, "partial.json", "status", serde_json::json!("PARTIAL"));
    refused(&d, &seed, &[], "seed status is \"PARTIAL\", not \"OK\"");
}

#[test]
fn a_seed_hash_that_is_not_32_bytes_is_refused_with_nothing_created() {
    let d = fresh("hash");
    let seed = seed_with(&d, "hash2.json", "hash", serde_json::json!("0x1234"));
    refused(&d, &seed, &[], "seed hash 0x1234 is not 32 bytes of hex");
}

#[test]
fn a_seed_block_with_no_room_for_the_run_is_refused_with_nothing_created() {
    let d = fresh("block");
    let seed = seed_with(&d, "last.json", "block", serde_json::json!(4_294_967_295u64));
    refused(&d, &seed, &[], "seed block 4294967295 plus --blocks 2 is past the last u32 block number");
}

/// A good seed runs: the golden-2 fixture, 2 blocks, horizons 1 and 2. Exit 0; the six outputs;
/// each upto file lists the run-level checks still pending and the final file none; the
/// queued-work flag is "unknown" (the fixture does not hold three of the five queues); and the
/// log's first line is the seed line said before the log was open.
#[test]
fn a_good_seed_runs_and_writes_its_six_outputs() {
    let d = fresh("good");
    let out = d.join("out");
    let o = Command::new(BIN)
        .arg("simulate")
        .arg(fixture("seed-9631888.json"))
        .arg(fixture("decls.txt"))
        .arg(&out)
        .args(["--label", "r", "--blocks", "2", "--horizons", "1,2"])
        .env("NATIVE_NODE_SPEC", fixture_spec())
        .output()
        .expect("run the binary");
    assert_eq!(o.status.code(), Some(0), "stderr: {}", String::from_utf8_lossy(&o.stderr));
    assert_eq!(
        names(&out),
        ["sim-r-blocks.csv", "sim-r-drains.csv", "sim-r.json", "sim-r.log", "sim-r.upto-1.json", "sim-r.upto-2.json"]
    );
    let meta = |f: &str| -> serde_json::Value {
        serde_json::from_slice::<serde_json::Value>(&fs::read(out.join(f)).unwrap()).unwrap()["meta"].clone()
    };
    for upto in ["sim-r.upto-1.json", "sim-r.upto-2.json"] {
        assert_eq!(meta(upto)["run_checks_pending"], serde_json::json!(["drains_vs_epochs", "bucket_conservation"]), "{upto}");
    }
    let fin = meta("sim-r.json");
    assert_eq!(fin["run_checks_pending"], serde_json::json!([]));
    assert_eq!(fin["queued_work_flag"], serde_json::json!("unknown"));
    let log = fs::read_to_string(out.join("sim-r.log")).unwrap();
    let first = log.lines().next().unwrap_or("");
    assert!(first.starts_with("DEBUG harness SEED file="), "first log line: {first}");
}

/// A seed of another runtime spec (spec_version and LastRuntimeUpgrade both the compiled spec + 1):
/// refused by the spec check, with nothing created, unless NATIVE_NODE_SPEC names that spec; then it
/// runs on the compiled runtime and says so in its log. Another value, or one that is not a number,
/// is refused as before.
#[test]
fn a_seed_of_another_spec_runs_only_when_named() {
    use codec::{Compact, Encode};
    let v = Command::new(BIN).arg("version").output().expect("run the binary");
    let line: serde_json::Value = serde_json::from_slice(&v.stdout).expect("the version line");
    let next = line["spec_version"].as_u64().expect("spec_version") as u32 + 1;
    let d = fresh("other-spec");
    let mut seed: serde_json::Value = serde_json::from_slice(&fs::read(fixture("seed-9631888.json")).unwrap()).unwrap();
    // System.LastRuntimeUpgrade: twox128("System") ++ twox128("LastRuntimeUpgrade").
    let lru_key = "0x26aa394eea5630e07c48ae0c9558cef7f9cce9c888469bb1a0dceaa129672ef8";
    let lru = [Compact(next).encode(), String::from("node-subtensor").encode()].concat();
    let lru_hex: String = lru.iter().map(|b| format!("{b:02x}")).collect();
    assert!(seed["kv"].get(lru_key).is_some(), "the fixture holds LastRuntimeUpgrade");
    seed["kv"][lru_key] = serde_json::json!(format!("0x{lru_hex}"));
    seed["spec_version"] = serde_json::json!(next);
    let p = d.join("in/next.json");
    fs::write(&p, serde_json::to_vec(&seed).unwrap()).unwrap();
    refused_as(&d, &p, &[], "SA09 check failed", None);
    let run = |value: &str| {
        Command::new(BIN)
            .arg("simulate")
            .arg(&p)
            .arg(fixture("decls.txt"))
            .arg(d.join("out"))
            .args(["--label", "n", "--blocks", "1", "--horizons", "1"])
            .env("NATIVE_NODE_SPEC", value)
            .output()
            .expect("run the binary")
    };
    for bad in [(next + 1).to_string(), "x".to_string()] {
        let o = run(&bad);
        assert_eq!(o.status.code(), Some(2), "NATIVE_NODE_SPEC={bad}: {}", String::from_utf8_lossy(&o.stderr));
        assert_eq!(names(&d.join("out")), Vec::<String>::new(), "files left in out/");
    }
    let o = run(&next.to_string());
    assert_eq!(o.status.code(), Some(0), "stderr: {}", String::from_utf8_lossy(&o.stderr));
    let log = fs::read_to_string(d.join("out/sim-n.log")).unwrap();
    assert!(log.contains(&format!("ACCEPTED: NATIVE_NODE_SPEC={next}")), "no ACCEPTED line in the log");
}
