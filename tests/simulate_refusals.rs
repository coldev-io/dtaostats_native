//! The simulate mode's refusals, run on the built binary: each case exits 2 and creates nothing
//! (its output directory stays empty). The cases use the golden-2 fixtures and write only under
//! cargo's temporary directory for tests.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

const BIN: &str = env!("CARGO_BIN_EXE_dtaostats-native-s3");

fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/golden2").join(name)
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
/// that holds `want`, nothing in out/ and nothing new beside in/ and out/.
fn refused(d: &Path, seed: &Path, extra: &[String], want: &str) {
    let ins = names(&d.join("in"));
    let o = Command::new(BIN)
        .arg("simulate")
        .arg(seed)
        .arg(fixture("decls.txt"))
        .arg(d.join("out"))
        .args(["--label", "r", "--blocks", "2", "--horizons", "1,2"])
        .args(extra)
        .output()
        .expect("run the binary");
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
