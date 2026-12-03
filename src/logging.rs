//! A logger small enough to read in one go: `LEVEL time message` lines on stderr.
//!
//! The runtime's own `log` output goes through the same sink, so its warnings show up
//! too; its debug chatter is filtered unless asked for with `RUNTIME_LOG_LEVEL`.

use std::time::{SystemTime, UNIX_EPOCH};

use log::{Level, LevelFilter, Log, Metadata, Record};

struct Logger {
    /// Level for this crate.
    own: LevelFilter,
    /// Level for everything else (the runtime and its pallets).
    runtime: LevelFilter,
}

impl Log for Logger {
    fn enabled(&self, metadata: &Metadata) -> bool {
        let limit = if metadata.target().starts_with("dtaostats") { self.own } else { self.runtime };
        metadata.level() <= limit
    }

    fn log(&self, record: &Record) {
        if !self.enabled(record.metadata()) {
            return;
        }
        let level = match record.level() {
            Level::Error => "ERROR",
            Level::Warn => "WARN ",
            Level::Info => "INFO ",
            Level::Debug => "DEBUG",
            Level::Trace => "TRACE",
        };
        if record.target().starts_with("dtaostats") {
            eprintln!("{} {level} {}", utc_now(), record.args());
        } else {
            eprintln!("{} {level} [{}] {}", utc_now(), record.target(), record.args());
        }
    }

    fn flush(&self) {}
}

pub fn init(own: LevelFilter, runtime: LevelFilter) {
    log::set_max_level(own.max(runtime));
    // Fails only if a logger is already installed, which cannot happen at startup.
    let _ = log::set_boxed_logger(Box::new(Logger { own, runtime }));
}

/// `YYYY-MM-DD HH:MM:SS` in UTC, without pulling in a date library.
fn utc_now() -> String {
    let secs = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |elapsed| elapsed.as_secs());
    let (days, rest) = (secs / 86_400, secs % 86_400);
    // Civil-from-days (Howard Hinnant's algorithm), valid for the whole u64 range we care about.
    let z = days as i64 + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!("{year:04}-{month:02}-{day:02} {:02}:{:02}:{:02}", rest / 3600, rest % 3600 / 60, rest % 60)
}

#[cfg(test)]
mod tests {
    #[test]
    fn timestamp_has_expected_shape() {
        let now = super::utc_now();
        assert_eq!(now.len(), 19);
        assert_eq!(&now[4..5], "-");
        assert_eq!(&now[13..14], ":");
    }
}
