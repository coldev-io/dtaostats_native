//! One line per message on stderr: UTC time, level, text. Our own messages from INFO up;
//! the runtime's own logging (pallets, frame) only from WARN up, unless LOG_LEVEL says more.

use log::{Level, LevelFilter, Log, Metadata, Record};
use std::time::{SystemTime, UNIX_EPOCH};

struct Logger {
    runtime_level: Level,
}

/// Civil date from days since 1970-01-01 (Howard Hinnant's algorithm).
fn civil(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (yoe + era * 400 + i64::from(m <= 2), m, d)
}

pub fn timestamp() -> String {
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default();
    let secs = now.as_secs() as i64;
    let (y, mo, d) = civil(secs.div_euclid(86_400));
    let s = secs.rem_euclid(86_400);
    format!("{y:04}-{mo:02}-{d:02} {:02}:{:02}:{:02}.{:03}Z", s / 3600, s / 60 % 60, s % 60, now.subsec_millis())
}

impl Log for Logger {
    fn enabled(&self, m: &Metadata) -> bool {
        if m.target().starts_with("dtaostats") { m.level() <= Level::Info } else { m.level() <= self.runtime_level }
    }
    fn log(&self, r: &Record) {
        if self.enabled(r.metadata()) {
            let who = if r.target().starts_with("dtaostats") { String::new() } else { format!("[{}] ", r.target()) };
            eprintln!("{} {:5} {who}{}", timestamp(), r.level(), r.args());
        }
    }
    fn flush(&self) {}
}

pub fn init() {
    let runtime_level = match std::env::var("LOG_LEVEL").as_deref() {
        Ok("debug") => Level::Debug,
        Ok("info") => Level::Info,
        Ok("error") => Level::Error,
        _ => Level::Warn,
    };
    let _ = log::set_boxed_logger(Box::new(Logger { runtime_level }));
    // The pallets' many debug lines cost nothing unless asked for.
    log::set_max_level(if runtime_level == Level::Debug { LevelFilter::Debug } else { LevelFilter::Info });
    // A panic (a failed node read inside the runtime, say) becomes one log line; the caller
    // catches it and carries on.
    std::panic::set_hook(Box::new(|info| {
        let msg = info
            .payload()
            .downcast_ref::<String>()
            .cloned()
            .or_else(|| info.payload().downcast_ref::<&str>().map(|s| s.to_string()))
            .unwrap_or_default();
        let at = info.location().map(|l| format!(" ({}:{})", l.file(), l.line())).unwrap_or_default();
        log::error!(target: "dtaostats", "panic: {msg}{at}");
    }));
}

#[cfg(test)]
mod tests {
    #[test]
    fn civil_dates() {
        assert_eq!(super::civil(0), (1970, 1, 1));
        assert_eq!(super::civil(20_789), (2026, 12, 2));
        assert_eq!(super::civil(11_016), (2000, 2, 29));
    }
}
