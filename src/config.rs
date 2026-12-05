//! Settings, all from environment variables (a bad value stops the program with its name).

use crate::stats::AlphaOutMode;
use std::path::PathBuf;

#[derive(Clone, Debug)]
pub struct Config {
    pub node_url: String,
    pub out_dir: PathBuf,
    pub horizon_days: Vec<u32>,
    pub alpha_out: AlphaOutMode,
    pub forecast: bool,
    pub keep_blocks: u64,
    pub catchup_max: u32,
    pub poll_ms: u64,
    pub verify_root: bool,
    /// Forecast scenarios, in order (all run in parallel).
    pub scenarios: Vec<crate::forecast::Scenario>,
    /// Write a CSV per block next to the per-block JSON.
    pub archive_csv: bool,
    /// Run block N+1's hooks for the next-block flows.
    pub next_block: bool,
}

/// `hold`, `root`, `root+miners`, `root+miners+validators+owner`, ...: who sells; how much of
/// what they accrue comes from ROOT_SELL / MINER_SELL / VALIDATOR_SELL / OWNER_SELL.
fn parse_scenarios(spec: &str, f: [f64; 4], keep_active: bool) -> Result<Vec<crate::forecast::Scenario>, String> {
    let mut out = Vec::new();
    for label in spec.split(',').map(|x| x.trim()).filter(|x| !x.is_empty()) {
        let mut sc = crate::forecast::Scenario {
            label: label.to_string(),
            root: 0.0,
            miners: 0.0,
            validators: 0.0,
            owner: 0.0,
            keep_active,
        };
        if label != "hold" {
            for part in label.split('+') {
                match part {
                    "root" => sc.root = f[0],
                    "miners" => sc.miners = f[1],
                    "validators" => sc.validators = f[2],
                    "owner" => sc.owner = f[3],
                    o => return Err(format!("SCENARIOS={spec}: unknown seller {o} (root, miners, validators, owner, or hold)")),
                }
            }
        }
        out.push(sc);
    }
    if out.is_empty() {
        return Err(format!("SCENARIOS={spec}: no scenario"));
    }
    Ok(out)
}

fn env(name: &str) -> Option<String> {
    std::env::var(name).ok().map(|v| v.trim().to_string()).filter(|v| !v.is_empty())
}

impl Config {
    pub fn from_env() -> Result<Self, String> {
        let level = env("LOG_LEVEL").unwrap_or_else(|| "info".into());
        let lf = level.parse::<log::LevelFilter>().map_err(|_| format!("LOG_LEVEL={level}: use error, warn, info or debug"))?;
        init_log(lf);
        let horizon_days = match env("HORIZON_DAYS") {
            None => vec![1, 7, 28],
            Some(v) => {
                let mut d = Vec::new();
                for x in v.split(',') {
                    let n: u32 = x.trim().parse().map_err(|_| format!("HORIZON_DAYS={v}: comma-separated whole days"))?;
                    if n == 0 || n > 365 {
                        return Err(format!("HORIZON_DAYS={v}: days must be 1..=365"));
                    }
                    d.push(n);
                }
                d.sort();
                d.dedup();
                d
            }
        };
        let alpha_out = match env("ALPHA_OUT").as_deref() {
            None | Some("site") => AlphaOutMode::Site,
            Some("chain") => AlphaOutMode::Chain,
            Some(o) => return Err(format!("ALPHA_OUT={o}: use site or chain")),
        };
        let forecast = match env("FORECAST").as_deref() {
            None | Some("on") | Some("1") | Some("true") => true,
            Some("off") | Some("0") | Some("false") => false,
            Some(o) => return Err(format!("FORECAST={o}: use on or off")),
        };
        let num = |name: &str, default: u64| -> Result<u64, String> {
            match env(name) {
                None => Ok(default),
                Some(v) => v.parse().map_err(|_| format!("{name}={v}: not a whole number")),
            }
        };
        let frac = |name: &str| -> Result<f64, String> {
            match env(name) {
                None => Ok(1.0),
                Some(v) => match v.parse::<f64>() {
                    Ok(x) if (0.0..=1.0).contains(&x) => Ok(x),
                    _ => Err(format!("{name}={v}: a fraction from 0 to 1")),
                },
            }
        };
        let fr = [frac("ROOT_SELL")?, frac("MINER_SELL")?, frac("VALIDATOR_SELL")?, frac("OWNER_SELL")?];
        let keep_active = env("KEEP_ACTIVE").as_deref() != Some("off");
        let scenarios =
            parse_scenarios(&env("SCENARIOS").unwrap_or_else(|| "hold,root,root+miners".into()), fr, keep_active)?;
        Ok(Config {
            scenarios,
            archive_csv: env("ARCHIVE_CSV").as_deref() != Some("off"),
            node_url: env("NODE_URL").unwrap_or_else(|| "ws://127.0.0.1:9944".into()),
            out_dir: PathBuf::from(env("OUT_DIR").unwrap_or_else(|| "./data".into())),
            horizon_days,
            alpha_out,
            forecast,
            keep_blocks: num("KEEP_BLOCKS", 0)?,
            catchup_max: num("CATCHUP_MAX", 50)? as u32,
            poll_ms: num("POLL_MS", 1000)?,
            verify_root: env("VERIFY_ROOT").as_deref() != Some("off"),
            next_block: env("NEXT_BLOCK").as_deref() != Some("off"),
        })
    }

    pub fn rpc(&self) -> crate::rpc::Rpc {
        crate::rpc::Rpc::new(&self.node_url)
    }

    pub fn settings(&self) -> crate::stats::Settings {
        crate::stats::Settings { alpha_out: self.alpha_out, horizon_days: self.horizon_days.clone() }
    }
}

struct Logger(log::LevelFilter);

impl log::Log for Logger {
    fn enabled(&self, m: &log::Metadata) -> bool {
        // The runtime logs a lot at debug level; show only our own crate's debug lines.
        // The runtime's own info/debug lines (every apply_extrinsic, ...) are noise here.
        if crate::sim::speculating() {
            return false;
        }
        let ours = m.target().starts_with("dtaostats");
        m.level() <= self.0 && (ours || m.level() <= log::Level::Warn)
    }
    fn log(&self, r: &log::Record) {
        if self.enabled(r.metadata()) {
            let t = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default();
            let secs = t.as_secs();
            let (h, m, s) = ((secs / 3600) % 24, (secs / 60) % 60, secs % 60);
            eprintln!("{h:02}:{m:02}:{s:02} {:<5} {}", r.level(), r.args());
        }
    }
    fn flush(&self) {}
}

fn init_log(level: log::LevelFilter) {
    let _ = log::set_boxed_logger(Box::new(Logger(level)));
    log::set_max_level(level);
}
