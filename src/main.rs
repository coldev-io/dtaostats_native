//! dtaostats-native: the dtaostats figures, computed by the subtensor runtime itself.

mod chain;
mod ext;
mod logger;
mod rpc;
mod store;
mod verify;

use std::process::ExitCode;
use std::time::Duration;

const USAGE: &str = "usage: dtaostats-native verify [options]

  verify   start the last --blocks K blocks up to --block N (default the finalized head) from
           their parents' state and compare what the runtime writes with the chain

options (environment variable):
  --node URL           (DTAOSTATS_NODE)       subtensor node, http(s):// or ws(s)://
                                              default http://127.0.0.1:9944
  --block N, --blocks K
  --min-interval MS    (DTAOSTATS_MIN_INTERVAL_MS) least time between node requests, default 0;
                                              100-300 for a shared public node
  --log-level LEVEL    (DTAOSTATS_LOG)        error, warn, info, debug; default info";

fn env(name: &str, default: &str) -> String {
    std::env::var(name).ok().filter(|v| !v.is_empty()).unwrap_or_else(|| default.to_string())
}

fn main() -> ExitCode {
    let mut node_url = env("DTAOSTATS_NODE", "http://127.0.0.1:9944");
    let mut log_level = env("DTAOSTATS_LOG", "info");
    let mut min_interval: u64 = env("DTAOSTATS_MIN_INTERVAL_MS", "0").parse().unwrap_or(0);
    let (mut command, mut block, mut blocks) = (String::new(), None, 1u64);
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut i = 0;
    while i < args.len() {
        let value = args.get(i + 1).cloned();
        let used = match args[i].as_str() {
            "--node" => value.map(|v| node_url = v).map(|_| 2),
            "--log-level" => value.map(|v| log_level = v).map(|_| 2),
            "--block" => value.and_then(|v| v.parse().ok()).map(|v| block = Some(v)).map(|_| 2),
            "--blocks" => value.and_then(|v| v.parse().ok()).map(|v| blocks = v).map(|_| 2),
            "--min-interval" => value.and_then(|v| v.parse().ok()).map(|v| min_interval = v).map(|_| 2),
            "verify" => {
                command = "verify".into();
                Some(1)
            }
            _ => None,
        };
        match used {
            Some(n) => i += n,
            None => {
                eprintln!("{USAGE}");
                return ExitCode::from(2);
            }
        }
    }
    if command != "verify" {
        eprintln!("{USAGE}");
        return ExitCode::from(2);
    }
    logger::init(&log_level);
    let version = node_subtensor_runtime::VERSION;
    log::info!(target: "dtaostats", "dtaostats-native {}, runtime {} spec {}, node {}", env!("CARGO_PKG_VERSION"), version.spec_name, version.spec_version, rpc::display_url(&node_url));
    let outcome = rpc::Node::new(&node_url).and_then(|mut node| {
        node.min_interval = Duration::from_millis(min_interval);
        verify::run(node, block, blocks.max(1), 100_000)
    });
    match outcome {
        Ok(true) => ExitCode::SUCCESS,
        Ok(false) => ExitCode::FAILURE,
        Err(e) => {
            log::error!(target: "dtaostats", "{e}");
            ExitCode::FAILURE
        }
    }
}
