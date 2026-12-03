//! dtaostats-native: dtaostats figures and projections computed by the subtensor
//! runtime itself.
//!
//! README.md says what it does and how to run it. In the code, start with `sim.rs`
//! (how a block is simulated, and every deliberate difference from the chain), then
//! `state.rs` (where the runtime's storage comes from) and `report.rs` (the document).

mod follow;
mod logging;
mod metrics;
mod project;
mod report;
mod rpc;
mod settings;
mod sim;
mod state;
mod verify;

use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::{Duration, Instant};

use log::{error, info};

use crate::report::{Projection, Report};
use crate::rpc::{Rpc, RpcError};
use crate::settings::{Command, Settings};
use crate::state::Plan;
use crate::verify::{Checker, Outcome};

/// Seconds without any answer after which the node connection is considered dead.
const NODE_TIMEOUT: Duration = Duration::from_secs(90);
/// How long a command that runs once lets a rationing node hold up a single call or
/// the connection. Following the chain is less patient; see `follow.rs`.
const PATIENCE: Duration = Duration::from_secs(300);
/// The newest document, and the directory of per-block documents, inside `OUT_DIR`.
const LATEST_FILE: &str = "dtaostats.json";
const BLOCKS_DIR: &str = "blocks";
/// Where the keys the last run read are remembered, inside `OUT_DIR`.
const PLAN_FILE: &str = ".read-plan.json";

fn main() -> ExitCode {
    let cpus = std::thread::available_parallelism().map_or(1, usize::from);
    let env = |name: &str| std::env::var(name).ok();
    let (command, settings) = match settings::parse(std::env::args().skip(1), env, cpus) {
        Ok(parsed) => parsed,
        Err(message) => {
            eprintln!("error: {message}\n\n{}", settings::USAGE);
            return ExitCode::from(2);
        }
    };
    logging::init(settings.log_level, settings.runtime_log_level);
    // tungstenite does not pick a TLS backend by itself; `wss://` needs this once.
    let _ = rustls::crypto::ring::default_provider().install_default();
    // A panic inside a run is caught and reported by `RemoteState::execute`, with context.
    std::panic::set_hook(Box::new(|_| {}));

    let outcome = match command {
        Command::Help => {
            print!("{}", settings::USAGE);
            Ok(true)
        }
        Command::Run => follow::follow(&settings),
        Command::Once { at, stdout } => once(&settings, at.as_deref(), stdout).map(|()| true),
        Command::Verify { at, blocks, span } => verify(&settings, at, blocks, span),
    };
    match outcome {
        Ok(true) => ExitCode::SUCCESS,
        Ok(false) => ExitCode::FAILURE,
        Err(message) => {
            error!("{message}");
            ExitCode::FAILURE
        }
    }
}

/// Connects for a command that runs once: a node that asks to wait is waited for.
fn connect(settings: &Settings) -> Result<Rpc, String> {
    let deadline = Instant::now() + PATIENCE;
    loop {
        match Rpc::connect(&settings.node, NODE_TIMEOUT, PATIENCE) {
            Err(RpcError::Busy(wait)) if Instant::now() + wait <= deadline => {
                info!("{} asks to wait {:.0} s before connecting", settings.node, wait.as_secs_f64());
                std::thread::sleep(wait);
            }
            outcome => return outcome.map_err(|e| format!("cannot reach the node at {}: {e}", settings.node)),
        }
    }
}

/// `once`: one document for one block, with every projection computed from it.
fn once(settings: &Settings, at: Option<&str>, stdout: bool) -> Result<(), String> {
    let started = Instant::now();
    let mut rpc = connect(settings)?;
    let base = match at {
        Some(hash) if hash.starts_with("0x") => rpc.block(hash),
        Some(number) => rpc.block_at(number.parse().map_err(|_| format!("invalid block '{number}'"))?),
        None => rpc.head(settings.finalized),
    }
    .map_err(|e| e.to_string())?;

    let mut plan = load_plan(&settings.out);
    let mut checker = settings.check.then(Checker::default);
    // The longest horizon can take an hour; say when each one is reached.
    let mut reached = |projection: &Projection| {
        info!("block {}: {} projected after {:.0} s", base.number, projection.horizon.label, projection.seconds);
    };
    let (horizons, max_scan_keys) = (&settings.horizons, settings.max_scan_keys);
    let outcome = project::project(&mut rpc, &base, horizons, &mut plan, checker.as_mut(), max_scan_keys, &mut reached);
    if let Some(plan) = &plan {
        save_plan(&settings.out, plan);
    }
    let run = outcome?;
    info!("block {}: {}", base.number, run.summary);
    let seconds = started.elapsed().as_secs_f64();
    let report = Report::new(&base, run.chain_spec_version, &run.now, &run.projections, &settings.horizons, seconds);
    if stdout {
        print!("{}", report.to_json().map_err(|e| format!("cannot encode the document: {e}"))?);
    } else {
        let (path, size) = publish(settings, &report)?;
        info!("block {}: wrote {} ({} KiB) in {seconds:.1} s", base.number, path.display(), size / 1024);
    }
    Ok(())
}

/// `verify`: simulates `span` blocks from each of `blocks` consecutive starting points
/// and compares the result with the chain. Returns whether everything was explained.
fn verify(settings: &Settings, at: Option<u64>, blocks: u32, span: u32) -> Result<bool, String> {
    let mut rpc = connect(settings)?;
    let first = match at {
        Some(block) => block,
        None => {
            let head = rpc.head(true).map_err(|e| e.to_string())?.number;
            head.saturating_sub(u64::from(span) * u64::from(blocks))
        }
    };
    let mut plan = load_plan(&settings.out);
    let mut checker = Checker::default();
    let (mut values, mut exact, mut traded, mut payouts, mut drifted, mut unexplained) = (0, 0, 0, 0, 0, 0);
    for index in 0..u64::from(blocks) {
        let base = rpc.block_at(first + index * u64::from(span)).map_err(|e| e.to_string())?;
        let simulated = project::simulate(&mut rpc, &base, span, &mut plan, settings.max_scan_keys);
        if let Some(plan) = &plan {
            save_plan(&settings.out, plan);
        }
        let simulated = simulated?;
        let comparison = match checker.check(&mut rpc, &base, &simulated, settings.max_scan_keys) {
            Ok(Outcome::Checked(comparison)) => comparison,
            Ok(Outcome::NotYet) => return Err(format!("block {} has not been produced yet", simulated.block)),
            Ok(Outcome::Unavailable(reason)) => return Err(reason),
            Err(error) => return Err(error.to_string()),
        };
        println!(
            "{} -> {}: {}; {} of {} subnets identical",
            base.number,
            simulated.block,
            comparison.summary(),
            comparison.exact_subnets,
            comparison.check.subnets
        );
        for line in &comparison.lines {
            println!("    {line}");
        }
        if !comparison.drift.is_empty() {
            let worst: Vec<String> = comparison.drift.iter().map(|(name, size)| format!("{name} {size:.1e}")).collect();
            println!("    largest relative difference on subnets no extrinsic touched: {}", worst.join(", "));
        }
        values += comparison.check.values;
        exact += comparison.check.exact;
        traded += comparison.check.traded;
        payouts += comparison.check.payouts;
        drifted += comparison.drifted;
        unexplained += comparison.check.unexplained;
    }
    println!(
        "{blocks} comparison(s) of {span} block(s): {values} values, {exact} exact, {traded} on subnets extrinsics \
         touched, {payouts} in burn and recycle accounting, {drifted} drifted, {unexplained} unexplained"
    );
    let waited = rpc.stats().waited;
    if !waited.is_zero() {
        info!("the node asked to wait {:.0} s in all", waited.as_secs_f64());
    }
    Ok(unexplained == 0)
}

/// Writes the document as the newest one and, if per-block files are kept, as its
/// block's. Returns the path of the newest document and its size.
fn publish(settings: &Settings, report: &Report) -> Result<(PathBuf, usize), String> {
    let json = report.to_json().map_err(|e| format!("cannot encode the document: {e}"))?;
    let failed = |path: &Path, e: std::io::Error| format!("cannot write {}: {e}", path.display());
    if settings.keep_blocks > 0 {
        let blocks = settings.out.join(BLOCKS_DIR);
        std::fs::create_dir_all(&blocks).map_err(|e| failed(&blocks, e))?;
        write_atomically(&blocks.join(format!("{}.json", report.block)), json.as_bytes())?;
        prune(&blocks, settings.keep_blocks);
    } else {
        std::fs::create_dir_all(&settings.out).map_err(|e| failed(&settings.out, e))?;
    }
    let latest = settings.out.join(LATEST_FILE);
    write_atomically(&latest, json.as_bytes())?;
    Ok((latest, json.len()))
}

/// Readers never see a half-written file: write beside it, then rename over it.
fn write_atomically(path: &Path, bytes: &[u8]) -> Result<(), String> {
    let mut temporary = path.as_os_str().to_owned();
    temporary.push(".tmp");
    std::fs::write(&temporary, bytes)
        .and_then(|()| std::fs::rename(&temporary, path))
        .map_err(|e| format!("cannot write {}: {e}", path.display()))
}

/// Keeps the `keep` highest-numbered `<block>.json` files of `dir`.
fn prune(dir: &Path, keep: usize) {
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    let mut documents: Vec<(u64, PathBuf)> = entries
        .flatten()
        .filter_map(|entry| {
            let path = entry.path();
            let block = path.file_name()?.to_str()?.strip_suffix(".json")?.parse().ok()?;
            Some((block, path))
        })
        .collect();
    documents.sort_unstable();
    let excess = documents.len().saturating_sub(keep);
    for (_, path) in documents.into_iter().take(excess) {
        let _ = std::fs::remove_file(path);
    }
}

fn load_plan(dir: &Path) -> Option<Plan> {
    let bytes = std::fs::read(dir.join(PLAN_FILE)).ok()?;
    serde_json::from_slice(&bytes).ok().filter(|plan: &Plan| !plan.is_empty())
}

/// The plan only saves round trips, so failing to store it is not an error.
fn save_plan(dir: &Path, plan: &Plan) {
    if let Ok(json) = serde_json::to_vec(plan)
        && std::fs::create_dir_all(dir).is_ok()
    {
        let _ = write_atomically(&dir.join(PLAN_FILE), &json);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_newest_per_block_files_are_kept() {
        let dir = std::env::temp_dir().join(format!("dtaostats-native-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        for name in ["9.json", "10.json", "11.json", "12.json", "notes.txt"] {
            write_atomically(&dir.join(name), b"{}").unwrap();
        }
        prune(&dir, 2);
        let mut left: Vec<String> =
            std::fs::read_dir(&dir).unwrap().map(|entry| entry.unwrap().file_name().into_string().unwrap()).collect();
        left.sort();
        // Numeric order, not alphabetical; other files are left alone, and no temporary file stays.
        assert_eq!(left, ["11.json", "12.json", "notes.txt"]);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
