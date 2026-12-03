//! Command line and environment. Every setting is an environment variable and most
//! have an option; the option wins. Names and defaults are those of the Python backend
//! of this project where both have the setting.

use std::path::PathBuf;

use log::LevelFilter;

pub const USAGE: &str = "\
dtaostats-native: dtaostats figures and projections computed by the subtensor runtime itself

USAGE:
    dtaostats-native run    [OPTIONS]                          follow the chain: one document per block
    dtaostats-native once   [--at <block>] [--stdout] [OPTIONS]  one document, then exit
    dtaostats-native verify [--blocks <n>] [--at <block>] [--span <k>] [OPTIONS]
                                                               compare simulated blocks with the chain

OPTIONS (environment variable in brackets):
    --node <url>             subtensor node, ws(s):// or http(s)://    [NODE_URL, ws://127.0.0.1:9944]
    --out <dir>              where the documents are written           [OUT_DIR, out]
    --horizons <list>        projections as label=blocks, or none      [HORIZONS, 1d=7200,1w=50400,4w=201600]
    --head <best|finalized>  which heads to follow                     [HEAD, best]
    --workers <n>            run: projections computed at once         [WORKERS, one per horizon,
                                                                        at most the CPUs less one]
    --keep-blocks <n>        per-block files kept, 0 writes none       [KEEP_BLOCKS, 50]
    --log-every <n>          run: blocks between two summary lines     [LOG_EVERY, 25]
    --log-level <level>      DEBUG, INFO, WARNING or ERROR             [LOG_LEVEL, INFO]
    --runtime-log-level <l>  level for the runtime's own messages      [RUNTIME_LOG_LEVEL, ERROR]
    --no-check               do not compare each projection's first    [CHECK=0]
                             block with the chain
    --max-scan-keys <n>      refuse to iterate maps larger than n      [MAX_SCAN_KEYS, 20000]
    -h, --help               show this text

once:   --at is a block number or hash (default: the head). --stdout prints the document
        and writes no file but the list of keys to read next time.
verify: simulates --span blocks (default 1) from each of --blocks consecutive starting
        points (default 20, the first being --at or the most recent that fit) and compares
        with the chain. Exits with status 1 if a value differs without an explanation.
";

/// One projection length.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Horizon {
    /// Name in the document, such as `1d`.
    pub label: String,
    /// Blocks simulated.
    pub blocks: u32,
}

#[derive(Debug)]
pub struct Settings {
    pub node: String,
    pub out: PathBuf,
    /// Shortest first. Empty: current figures only.
    pub horizons: Vec<Horizon>,
    /// Follow finalized heads, not the best ones.
    pub finalized: bool,
    pub workers: usize,
    pub keep_blocks: usize,
    pub log_every: u32,
    pub log_level: LevelFilter,
    pub runtime_log_level: LevelFilter,
    /// Compare the first block of each projection with the chain.
    pub check: bool,
    pub max_scan_keys: usize,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Command {
    Run,
    Once { at: Option<String>, stdout: bool },
    Verify { at: Option<u64>, blocks: u32, span: u32 },
    Help,
}

/// Reads the command line (without the program name) over the environment.
pub fn parse(
    args: impl IntoIterator<Item = String>,
    env: impl Fn(&str) -> Option<String>,
    cpus: usize,
) -> Result<(Command, Settings), String> {
    let env = |name: &str| env(name).filter(|value| !value.trim().is_empty());
    let mut args = args.into_iter();
    let command = args.next().unwrap_or_default();

    let mut node = env("NODE_URL").unwrap_or_else(|| "ws://127.0.0.1:9944".into());
    let mut out = env("OUT_DIR").unwrap_or_else(|| "out".into());
    let mut horizons = env("HORIZONS").unwrap_or_else(|| "1d=7200,1w=50400,4w=201600".into());
    let mut head = env("HEAD").unwrap_or_else(|| "best".into());
    let mut workers = env("WORKERS");
    let mut keep_blocks = env("KEEP_BLOCKS").unwrap_or_else(|| "50".into());
    let mut log_every = env("LOG_EVERY").unwrap_or_else(|| "25".into());
    let mut log_level = env("LOG_LEVEL").unwrap_or_else(|| "INFO".into());
    let mut runtime_log_level = env("RUNTIME_LOG_LEVEL").unwrap_or_else(|| "ERROR".into());
    let mut check = env("CHECK").is_none_or(|value| value.trim() != "0");
    let mut max_scan_keys = env("MAX_SCAN_KEYS").unwrap_or_else(|| "20000".into());
    let (mut at, mut stdout, mut blocks, mut span) = (None, false, "20".to_string(), "1".to_string());
    let mut help = command.is_empty();
    while let Some(flag) = args.next() {
        let mut value = || args.next().ok_or_else(|| format!("{flag} needs a value"));
        match (flag.as_str(), command.as_str()) {
            ("--node", _) => node = value()?,
            ("--out", _) => out = value()?,
            ("--horizons", _) => horizons = value()?,
            ("--head", _) => head = value()?,
            ("--workers", _) => workers = Some(value()?),
            ("--keep-blocks", _) => keep_blocks = value()?,
            ("--log-every", _) => log_every = value()?,
            ("--log-level", _) => log_level = value()?,
            ("--runtime-log-level", _) => runtime_log_level = value()?,
            ("--no-check", _) => check = false,
            ("--max-scan-keys", _) => max_scan_keys = value()?,
            ("--at", "once" | "verify") => at = Some(value()?),
            ("--stdout", "once") => stdout = true,
            ("--blocks", "verify") => blocks = value()?,
            ("--span", "verify") => span = value()?,
            ("-h" | "--help", _) => help = true,
            (other, _) => return Err(format!("unknown option {other}")),
        }
    }

    let horizons = parse_horizons(&horizons)?;
    let settings = Settings {
        node,
        out: PathBuf::from(out),
        finalized: match head.trim().to_ascii_lowercase().as_str() {
            "best" => false,
            "finalized" => true,
            other => return Err(format!("HEAD is best or finalized, not '{other}'")),
        },
        workers: match workers {
            Some(workers) => number::<usize>("number of workers", &workers)?.max(1),
            None => horizons.len().min(cpus.saturating_sub(1)).max(1),
        },
        horizons,
        keep_blocks: number("number of blocks to keep", &keep_blocks)?,
        log_every: number::<u32>("LOG_EVERY", &log_every)?.max(1),
        log_level: level(&log_level)?,
        runtime_log_level: level(&runtime_log_level)?,
        check,
        max_scan_keys: number("MAX_SCAN_KEYS", &max_scan_keys)?,
    };
    let command = match command.as_str() {
        _ if help => Command::Help,
        "-h" | "--help" | "help" => Command::Help,
        "run" => Command::Run,
        "once" => Command::Once { at, stdout },
        "verify" => Command::Verify {
            at: at.map(|block| number("block", &block)).transpose()?,
            blocks: number::<u32>("number of blocks", &blocks)?.max(1),
            span: number::<u32>("span", &span)?.max(1),
        },
        other => return Err(format!("unknown command '{other}'")),
    };
    Ok((command, settings))
}

fn number<T: std::str::FromStr>(what: &str, text: &str) -> Result<T, String> {
    text.trim().parse().map_err(|_| format!("invalid {what} '{text}'"))
}

/// `DEBUG`, `INFO`, `WARNING` (or `WARN`), `ERROR`, in any case.
fn level(text: &str) -> Result<LevelFilter, String> {
    match text.trim().to_ascii_lowercase().as_str() {
        "warning" => Ok(LevelFilter::Warn),
        other => other.parse().map_err(|_| format!("invalid log level '{text}'")),
    }
}

/// `1d=7200,1w=50400` as horizons, shortest first; `none` as no horizon. A bare number
/// of blocks is its own label.
fn parse_horizons(text: &str) -> Result<Vec<Horizon>, String> {
    if text.trim().eq_ignore_ascii_case("none") {
        return Ok(Vec::new());
    }
    let mut horizons = Vec::new();
    for part in text.split(',') {
        let (label, blocks) = part.split_once('=').unwrap_or((part, part));
        let horizon = Horizon { label: label.trim().to_string(), blocks: number("horizon", blocks)? };
        if horizon.blocks == 0 || horizon.label.is_empty() {
            return Err(format!("invalid horizon '{part}': write label=blocks with at least one block"));
        }
        if horizons.iter().any(|known: &Horizon| known.label == horizon.label || known.blocks == horizon.blocks) {
            return Err(format!("horizon '{part}' repeats a label or a number of blocks"));
        }
        horizons.push(horizon);
    }
    horizons.sort_by_key(|horizon| horizon.blocks);
    Ok(horizons)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parsed(args: &[&str], env: &[(&str, &str)]) -> Result<(Command, Settings), String> {
        let lookup = |name: &str| env.iter().find(|(known, _)| *known == name).map(|(_, value)| value.to_string());
        parse(args.iter().map(|arg| arg.to_string()), lookup, 4)
    }

    #[test]
    fn defaults_are_those_of_the_python_backend() {
        let (command, settings) = parsed(&["run"], &[]).unwrap();
        assert_eq!(command, Command::Run);
        assert_eq!(settings.node, "ws://127.0.0.1:9944");
        assert_eq!(settings.out, PathBuf::from("out"));
        let horizons: Vec<(&str, u32)> = settings.horizons.iter().map(|h| (h.label.as_str(), h.blocks)).collect();
        assert_eq!(horizons, [("1d", 7200), ("1w", 50_400), ("4w", 201_600)]);
        assert!(!settings.finalized && settings.check);
        assert_eq!((settings.keep_blocks, settings.log_every, settings.workers), (50, 25, 3));
        assert_eq!((settings.log_level, settings.runtime_log_level), (LevelFilter::Info, LevelFilter::Error));
    }

    #[test]
    fn options_win_over_the_environment() {
        let env = [
            ("NODE_URL", "wss://example.org:443"),
            ("HORIZONS", "4w=201600,1d=7200"),
            ("HEAD", "finalized"),
            ("KEEP_BLOCKS", "0"),
            ("LOG_LEVEL", "WARNING"),
            ("CHECK", "0"),
            ("WORKERS", ""),
        ];
        let (_, settings) = parsed(&["run"], &env).unwrap();
        assert_eq!(settings.node, "wss://example.org:443");
        assert_eq!(settings.horizons[0], Horizon { label: "1d".into(), blocks: 7200 });
        assert!(settings.finalized && !settings.check);
        assert_eq!((settings.keep_blocks, settings.log_level), (0, LevelFilter::Warn));
        // An empty variable counts as unset: two horizons, so two workers.
        assert_eq!(settings.workers, 2);

        let args = ["run", "--node", "ws://node:9944", "--head", "best", "--log-level", "debug", "--workers", "1"];
        let (_, settings) = parsed(&args, &env).unwrap();
        assert_eq!(settings.node, "ws://node:9944");
        assert!(!settings.finalized);
        assert_eq!((settings.log_level, settings.workers), (LevelFilter::Debug, 1));
    }

    #[test]
    fn commands_take_their_own_options() {
        let (command, _) = parsed(&["once", "--at", "9640282", "--stdout"], &[]).unwrap();
        assert_eq!(command, Command::Once { at: Some("9640282".into()), stdout: true });
        let (command, _) = parsed(&["verify", "--blocks", "30", "--at", "9640700", "--span", "5"], &[]).unwrap();
        assert_eq!(command, Command::Verify { at: Some(9_640_700), blocks: 30, span: 5 });
        let (command, _) = parsed(&["verify"], &[]).unwrap();
        assert_eq!(command, Command::Verify { at: None, blocks: 20, span: 1 });

        assert_eq!(parsed(&[], &[]).unwrap().0, Command::Help);
        assert_eq!(parsed(&["run", "--help"], &[]).unwrap().0, Command::Help);
        assert!(parsed(&["run", "--stdout"], &[]).unwrap_err().contains("unknown option"));
        assert!(parsed(&["follow"], &[]).unwrap_err().contains("unknown command"));
        assert!(parsed(&["run", "--node"], &[]).unwrap_err().contains("needs a value"));
        assert!(parsed(&["run", "--head", "newest"], &[]).is_err());
        assert!(parsed(&["verify", "--at", "0xabc"], &[]).is_err());
    }

    #[test]
    fn horizons_are_label_and_blocks() {
        assert_eq!(parse_horizons("none").unwrap(), []);
        assert_eq!(parse_horizons(" 300 ").unwrap(), [Horizon { label: "300".into(), blocks: 300 }]);
        let sorted = parse_horizons("long=900, short=30").unwrap();
        assert_eq!(sorted.iter().map(|h| h.label.as_str()).collect::<Vec<_>>(), ["short", "long"]);
        for wrong in ["", "1d=", "1d=0", "=7200", "1d=7200,1d=50400", "a=7200,b=7200", "1d=day"] {
            assert!(parse_horizons(wrong).is_err(), "{wrong}");
        }
    }
}
