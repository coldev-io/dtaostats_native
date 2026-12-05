//! dtaostats-native: dtaostats.io statistics computed by subtensor's own runtime code, run
//! natively on a node's state. See README.md.

mod backend;
mod config;
mod forecast;
mod metahash;
mod names;
mod pyfmt;
mod rpc;
mod run;
mod sim;
mod state;
mod stats;
mod verify;

use backend::Store;
use sim::Chain;

const USAGE: &str = "\
dtaostats-native [COMMAND]

  follow                 (default) follow finalized blocks; write dtaostats.json / .csv and
                         blocks/dtaostats-<block>.json for each one; forecasts in the background
  once [BLOCK]           one block's files (default: the finalized head), with forecasts unless
                         FORECAST=off
  verify BLOCK|A..B ...  re-execute real blocks natively from their parent state and compare every
                         written key, every event and the state root with the chain; exit 1 on
                         any difference
  forecast [BLOCKS [FROM]] time a forecast of BLOCKS blocks from the finalized head (or FROM)
  dump [BLOCK]           raw per-subnet chain values as JSON
  health [SECONDS]       exit 0 if OUT_DIR/dtaostats.json is younger than SECONDS (default 120)
  metadata-hash          print the runtime's RFC-78 metadata hash (used by scripts/build.sh)
  version                runtime spec and build information

Settings are environment variables (see README): NODE_URL, OUT_DIR, HORIZON_DAYS, ALPHA_OUT,
FORECAST, KEEP_BLOCKS, CATCHUP_MAX, POLL_MS, RPC_MAX_BATCH, LOG_LEVEL.";

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let cfg = match config::Config::from_env() {
        Ok(c) => c,
        Err(e) => {
            eprintln!("configuration error: {e}");
            std::process::exit(2);
        }
    };
    let cmd = args.get(1).map(|s| s.as_str()).unwrap_or("follow");
    rpc::start_recording();
    sim::install_panic_hook();
    let code = match cmd {
        "follow" => run::follow(&cfg),
        "once" => run::once(&cfg, args.get(2).and_then(|b| b.parse().ok())),
        "verify" => verify_cmd(&cfg, &args[2..]),
        "forecast" => run::forecast_timing(
            &cfg,
            args.get(2).and_then(|b| b.parse().ok()).unwrap_or(7200),
            args.get(3).and_then(|b| b.parse().ok()),
        ),
        "bench" => run::bench(&cfg, args.get(2).and_then(|b| b.parse().ok()).unwrap_or(0)),
        "dump" => dump(&cfg, args.get(2).and_then(|b| b.parse().ok())),
        "health" => run::health(&cfg, args.get(2).and_then(|b| b.parse().ok()).unwrap_or(120)),
        "metadata-hash" => match metahash::compute() {
            Ok(h) => {
                println!("0x{}", hex::encode(h));
                0
            }
            Err(e) => {
                eprintln!("{e}");
                1
            }
        },
        "version" => {
            let v = node_subtensor_runtime::VERSION;
            println!(
                "dtaostats-native {} | runtime {} spec {} | subtensor {} | metadata hash {}",
                env!("CARGO_PKG_VERSION"),
                v.spec_name,
                v.spec_version,
                include_str!("../SUBTENSOR_TAG").trim(),
                metahash::compiled().unwrap_or("not compiled in")
            );
            0
        }
        "-h" | "--help" | "help" => {
            println!("{USAGE}");
            0
        }
        other => {
            eprintln!("unknown command {other}\n\n{USAGE}");
            2
        }
    };
    rpc::save_recording();
    std::process::exit(code);
}

fn dump(cfg: &config::Config, block: Option<u64>) -> i32 {
    let rpc = cfg.rpc();
    let hash = match block {
        Some(n) => match rpc.block_hash(n) {
            Ok(Some(h)) => h,
            other => {
                eprintln!("block {n}: {other:?}");
                return 1;
            }
        },
        None => match rpc.finalized_head() {
            Ok(h) => h,
            Err(e) => {
                eprintln!("{e}");
                return 1;
            }
        },
    };
    let mut chain = Chain::new(Store::new(Some(rpc.clone()), hash));
    match chain.run_batched(crate::sim::SPEC_ROUNDS, state::chain) {
        Ok(raw) => {
            println!("{}", serde_json::to_string_pretty(&raw).unwrap_or_default());
            0
        }
        Err(e) => {
            eprintln!("{e}");
            1
        }
    }
}

fn verify_cmd(cfg: &config::Config, args: &[String]) -> i32 {
    let rpc = cfg.rpc();
    if metahash::compiled().is_none() {
        log::warn!("built without RUNTIME_METADATA_HASH (use scripts/build.sh): signed transactions that commit to the metadata hash will be rejected");
    }
    let mut blocks: Vec<u32> = Vec::new();
    for a in args {
        if let Some((x, y)) = a.split_once("..") {
            match (x.parse::<u32>(), y.parse::<u32>()) {
                (Ok(x), Ok(y)) if x <= y => blocks.extend(x..=y),
                _ => {
                    eprintln!("bad range {a}");
                    return 2;
                }
            }
        } else if let Ok(b) = a.parse() {
            blocks.push(b);
        } else if a == "head" {
            match rpc.finalized_head().and_then(|h| rpc.header(h)) {
                Ok(h) => blocks.push(h.number),
                Err(e) => {
                    eprintln!("{e}");
                    return 1;
                }
            }
        } else {
            eprintln!("bad block {a}");
            return 2;
        }
    }
    if blocks.is_empty() {
        eprintln!("verify needs blocks, e.g. `verify 9651661` or `verify 9651600..9651610` or `verify head`");
        return 2;
    }
    let names = names::Names::new();
    let mut warm: Option<Store> = None;
    let mut prev: Option<u32> = None;
    let (mut pass, mut fail) = (0, 0);
    for b in blocks {
        let w = if prev.map(|p| p + 1) == Some(b) { warm.as_ref() } else { None };
        match verify::verify_block(&rpc, b, &names, cfg.verify_root, w) {
            Ok((r, st)) => {
                println!("{}", serde_json::to_string(&r).unwrap_or_default());
                eprintln!(
                    "block {} {}: {} keys written ({} by hooks), {} equal; {} events ({} from hooks) {}; state root {}; exec {:.0} ms, node {:.1} s, {} posts",
                    r.block,
                    if r.pass { "PASS" } else { "FAIL" },
                    r.keys_written,
                    r.keys_written_by_hooks,
                    r.keys_equal,
                    r.events,
                    r.hook_events,
                    if r.events_equal { "equal" } else { "DIFFERENT" },
                    match r.state_root_equal {
                        Some(true) => "equal".to_string(),
                        Some(false) => "DIFFERENT".to_string(),
                        None => format!("not checked ({})", r.state_root_note.clone().unwrap_or_default()),
                    },
                    r.exec_s * 1e3,
                    r.read_s,
                    r.node_posts
                );
                if r.pass {
                    pass += 1
                } else {
                    fail += 1
                }
                warm = Some(st);
            }
            Err(e) => {
                println!("{}", serde_json::json!({"block": b, "error": e}));
                eprintln!("block {b} ERROR: {e}");
                fail += 1;
                warm = None;
            }
        }
        prev = Some(b);
    }
    eprintln!("verify: {pass} passed, {fail} failed");
    if fail == 0 {
        0
    } else {
        1
    }
}
