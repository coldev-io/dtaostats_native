//! dtaostats-native: the dtaostats figures, computed by the subtensor runtime itself.

mod chain;
mod ext;
mod forecast;
mod logger;
mod output;
mod report;
mod rpc;
mod runner;
mod store;
mod takeover;
mod verify;

use std::path::PathBuf;

/// The runtime's pool maths allocates on every big-integer step; jemalloc keeps up with that
/// better than the system allocator.
#[global_allocator]
static ALLOCATOR: tikv_jemallocator::Jemalloc = tikv_jemallocator::Jemalloc;
use std::process::ExitCode;
use std::time::Duration;

const USAGE: &str = "usage: dtaostats-native <command> [options]

commands:
  run        write dtaostats.json and dtaostats.csv for every finalized block, with the
             forecasts renewed in the background (the default for the container)
  once       the files for one block (--block N, default the finalized head)
  verify     start the last --blocks K blocks up to --block N (default the finalized head) from
             their parents' state and compare what the runtime writes with the chain
  forecast   run one forecast from --block N and report how long it took
  health     exit 0 when dtaostats.json in --out is less than 3 minutes old (the healthcheck)

options (environment variable):
  --node URL           (DTAOSTATS_NODE)       subtensor node, http(s):// or ws(s)://
                                              default http://127.0.0.1:9944
  --out DIR            (DTAOSTATS_OUT)        output directory, default ./data
  --days LIST          (DTAOSTATS_DAYS)       forecast horizons in days, default 1,7,28
  --root-selling X     (DTAOSTATS_ROOT_SELLING) share of root's dividends sold as they are
                                              paid, 0 to 1, default 1 (as dtaostats.io)
  --keep N             (DTAOSTATS_KEEP)       also keep the newest N files as blocks/<block>.json
  --no-forecast        (DTAOSTATS_FORECAST=0) current state and next block only
  --block N, --blocks K                       for once, verify and forecast
  --min-interval MS    (DTAOSTATS_MIN_INTERVAL_MS) least time between node requests, default 0;
                                              100-300 for a shared public node
  --log-level LEVEL    (DTAOSTATS_LOG)        error, warn, info, debug; default info";

struct Args {
    command: String,
    node: String,
    out: PathBuf,
    days: Vec<u32>,
    root_selling: f64,
    keep: usize,
    forecasts: bool,
    block: Option<u64>,
    blocks: u64,
    min_interval_ms: u64,
    log_level: String,
}

fn env(name: &str, default: &str) -> String {
    std::env::var(name).ok().filter(|v| !v.is_empty()).unwrap_or_else(|| default.to_string())
}

/// "1,7,28" -> [1, 7, 28]: whole days, ascending, each at least 1.
fn parse_days(text: &str) -> Result<Vec<u32>, String> {
    let mut days: Vec<u32> = text
        .split(',')
        .filter(|p| !p.trim().is_empty())
        .map(|p| p.trim().parse::<u32>().map_err(|_| format!("days are whole numbers, like 1,7,28 (got {text:?})")))
        .collect::<Result<_, _>>()?;
    days.sort_unstable();
    days.dedup();
    if days.is_empty() || days[0] == 0 {
        return Err(format!("days are whole numbers of at least 1, like 1,7,28 (got {text:?})"));
    }
    Ok(days)
}

fn parse_share(text: &str) -> Result<f64, String> {
    match text.parse::<f64>() {
        Ok(x) if (0.0..=1.0).contains(&x) => Ok(x),
        _ => Err(format!("a share is a number from 0 to 1 (got {text:?})")),
    }
}

fn parse_args(argv: impl IntoIterator<Item = String>) -> Result<Args, String> {
    let mut args = Args {
        command: String::new(),
        node: env("DTAOSTATS_NODE", "http://127.0.0.1:9944"),
        out: PathBuf::from(env("DTAOSTATS_OUT", "data")),
        days: parse_days(&env("DTAOSTATS_DAYS", "1,7,28"))?,
        root_selling: parse_share(&env("DTAOSTATS_ROOT_SELLING", "1"))?,
        keep: env("DTAOSTATS_KEEP", "0").parse().map_err(|_| "DTAOSTATS_KEEP takes a count")?,
        forecasts: env("DTAOSTATS_FORECAST", "1") != "0",
        block: None,
        blocks: 1,
        min_interval_ms: env("DTAOSTATS_MIN_INTERVAL_MS", "0").parse().map_err(|_| "DTAOSTATS_MIN_INTERVAL_MS takes milliseconds")?,
        log_level: env("DTAOSTATS_LOG", "info"),
    };
    let mut it = argv.into_iter();
    while let Some(arg) = it.next() {
        let mut value = |name: &str| it.next().ok_or(format!("{name} needs a value"));
        match arg.as_str() {
            "--node" => args.node = value("--node")?,
            "--out" => args.out = PathBuf::from(value("--out")?),
            "--days" => args.days = parse_days(&value("--days")?)?,
            "--root-selling" => args.root_selling = parse_share(&value("--root-selling")?)?,
            "--keep" => args.keep = value("--keep")?.parse().map_err(|_| "--keep takes a count")?,
            "--no-forecast" => args.forecasts = false,
            "--block" => args.block = Some(value("--block")?.parse().map_err(|_| "--block takes a block number")?),
            "--blocks" => args.blocks = value("--blocks")?.parse().map_err(|_| "--blocks takes a count")?,
            "--min-interval" => args.min_interval_ms = value("--min-interval")?.parse().map_err(|_| "--min-interval takes milliseconds")?,
            "--log-level" => args.log_level = value("--log-level")?,
            "-h" | "--help" => return Err(String::new()),
            command if args.command.is_empty() && !command.starts_with('-') => args.command = command.to_string(),
            other => return Err(format!("unknown argument {other:?}")),
        }
    }
    if args.command.is_empty() {
        return Err(String::new());
    }
    Ok(args)
}

fn main() -> ExitCode {
    let args = match parse_args(std::env::args().skip(1)) {
        Ok(args) => args,
        Err(message) => {
            if !message.is_empty() {
                eprintln!("{message}\n");
            }
            eprintln!("{USAGE}");
            return ExitCode::from(2);
        }
    };
    if args.command == "health" {
        return if runner::fresh(&args.out, Duration::from_secs(180)) { ExitCode::SUCCESS } else { ExitCode::FAILURE };
    }
    logger::init(&args.log_level);
    let version = node_subtensor_runtime::VERSION;
    log::info!(
        target: "dtaostats",
        "dtaostats-native {}, runtime {} spec {}, node {}",
        env!("CARGO_PKG_VERSION"),
        version.spec_name,
        version.spec_version,
        rpc::display_url(&args.node)
    );
    let settings = runner::Settings {
        node_url: args.node.clone(),
        min_interval: Duration::from_millis(args.min_interval_ms),
        out: args.out.clone(),
        days: args.days.clone(),
        root_selling: args.root_selling,
        keep: args.keep,
        whole_item_limit: 100_000,
        forecasts: args.forecasts,
    };
    if matches!(args.command.as_str(), "run" | "once") {
        runner::drop_root(&settings.out);
    }
    let outcome = match args.command.as_str() {
        "verify" => rpc::Node::new(&args.node).and_then(|mut node| {
            node.min_interval = settings.min_interval;
            verify::run(node, args.block, args.blocks.max(1), settings.whole_item_limit)
        }),
        "once" => runner::once(&settings, args.block).map(|_| true),
        "forecast" => runner::measure(&settings, args.block).map(|_| true),
        "run" => {
            log::info!(
                target: "dtaostats",
                "writing {} every block; forecasts {} days, root sells {:.0}% of its dividends",
                settings.out.display(),
                settings.days.iter().map(u32::to_string).collect::<Vec<_>>().join(", "),
                settings.root_selling * 100.0
            );
            runner::run(settings).map(|_| true)
        }
        other => {
            eprintln!("unknown command {other:?}\n\n{USAGE}");
            return ExitCode::from(2);
        }
    };
    match outcome {
        Ok(true) => ExitCode::SUCCESS,
        Ok(false) => ExitCode::FAILURE,
        Err(e) => {
            log::error!(target: "dtaostats", "{e}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn days_and_shares() {
        assert_eq!(parse_days("28,1,7,7").unwrap(), vec![1, 7, 28]);
        assert!(parse_days("0,1").is_err());
        assert!(parse_days("one").is_err());
        assert_eq!(parse_share("0.82").unwrap(), 0.82);
        assert!(parse_share("1.5").is_err());
    }

    #[test]
    fn command_line() {
        let args = parse_args(["once", "--block", "9645222", "--days", "1,3"].map(String::from)).unwrap();
        assert_eq!((args.command.as_str(), args.block, args.days), ("once", Some(9645222), vec![1, 3]));
        assert!(parse_args(["--bogus"].map(String::from)).is_err());
    }
}
