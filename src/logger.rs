//! One line per event, with a UTC timestamp and a level, on stderr.

use std::io::Write;
use std::time::{SystemTime, UNIX_EPOCH};

struct Logger {
    level: log::LevelFilter,
}

/// `2026-12-04T14:30:05Z` for a unix time in seconds.
pub fn utc(seconds: u64) -> String {
    let days = (seconds / 86_400) as i64;
    let rem = seconds % 86_400;
    // civil date from days since 1970-01-01 (Howard Hinnant's algorithm)
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!("{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}Z", rem / 3600, rem % 3600 / 60, rem % 60)
}

impl log::Log for Logger {
    fn enabled(&self, metadata: &log::Metadata) -> bool {
        // the runtime logs a lot at debug level; only its warnings and errors are shown
        let ours = metadata.target().starts_with("dtaostats");
        // the runtime logs a lot at debug level: its debug lines only with DTAOSTATS_LOG=trace
        metadata.level() <= self.level && (ours || metadata.level() <= log::Level::Warn || self.level == log::LevelFilter::Trace)
    }

    fn log(&self, record: &log::Record) {
        if self.enabled(record.metadata()) {
            let now = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
            let source = if record.target().starts_with("dtaostats") { String::new() } else { format!("[{}] ", record.target()) };
            let _ = writeln!(std::io::stderr(), "{} {} {source}{}", utc(now), record.level(), record.args());
        }
    }

    fn flush(&self) {}
}

pub fn init(level: &str) {
    let level = level.parse().unwrap_or(log::LevelFilter::Info);
    if log::set_boxed_logger(Box::new(Logger { level })).is_ok() {
        log::set_max_level(level);
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn utc_dates() {
        assert_eq!(super::utc(0), "1970-01-01T00:00:00Z");
        assert_eq!(super::utc(1_796_400_000), "2026-12-04T18:40:00Z");
        assert_eq!(super::utc(951_782_400), "2000-02-29T00:00:00Z");
    }
}
