//! dtaostats.csv and dtaostats.json in Part 2's formats, written as a pair.
//!
//! Numbers are printed the way Part 2 (Python) prints them, so the files can be compared
//! byte for byte: floats as Python's `repr`, four-decimal columns as `{:.4f}`, a float zero
//! as `0`, booleans as `True` and `False`.

use crate::metrics::{self, Cell, Row, Totals, drop_column};
use std::fmt::Write as _;
use std::path::Path;

const CSV_COLUMNS: [&str; 48] = [
    "sn", "registered_at", "price", "low_price", "low_price/price%", "eq_price", "tao_in", "alpha_in",
    "alpha_out", "alpha_held", "alpha_protocol", "alpha_burned", "alpha_in/alpha_held", "alpha_burned%",
    "tao_locked", "tao_dereg_excess", "liq_price", "liq_price/price%", "root_prop", "yield_per_day%",
    "yield_per_week%", "yield_per_4week%", "yield_per_year%", "price_drop_one_day%",
    "price_drop_one_week%", "price_drop_four_weeks%", "net_yield_per_4week%", "miner_burn",
    "est_yield_per_4week%", "TH", "TH0f", "w2", "X1", "X2", "stakef", "phi", "adebt", "abought",
    "underwater", "F", "gain", "gain100", "gain300", "gain1000", "gain3000", "gain10000", "gain30000",
    "gain140000",
];
const DROP_COLUMNS: [&str; 3] = ["price_drop_one_day%", "price_drop_one_week%", "price_drop_four_weeks%"];
/// Columns the old script prints with exactly four decimals.
const FOUR_DP: [&str; 13] = [
    "low_price/price%", "alpha_burned%", "liq_price/price%", "yield_per_day%", "yield_per_week%",
    "yield_per_4week%", "yield_per_year%", "price_drop_one_day%", "price_drop_one_week%",
    "price_drop_four_weeks%", "net_yield_per_4week%", "miner_burn", "est_yield_per_4week%",
];

/// A float as Python's `repr` prints it (shortest digits that read back the same).
pub fn py_float(x: f64) -> String {
    if x.is_nan() {
        return "NaN".into();
    }
    if x.is_infinite() {
        return if x > 0.0 { "Infinity".into() } else { "-Infinity".into() };
    }
    let s = format!("{x:e}"); // shortest round-trip digits, e.g. "-1.2345e-5"
    let (mant, exp) = s.split_once('e').expect("{:e} always has an exponent");
    let exp: i32 = exp.parse().expect("{:e} exponent");
    let (sign, mant) = match mant.strip_prefix('-') {
        Some(m) => ("-", m),
        None => ("", mant),
    };
    let digits = mant.replace('.', "");
    if (-4..16).contains(&exp) {
        if exp >= 0 {
            let e = exp as usize;
            if digits.len() <= e + 1 {
                format!("{sign}{digits}{}.0", "0".repeat(e + 1 - digits.len()))
            } else {
                format!("{sign}{}.{}", &digits[..=e], &digits[e + 1..])
            }
        } else {
            format!("{sign}0.{}{digits}", "0".repeat((-exp - 1) as usize))
        }
    } else {
        let m = if digits.len() == 1 { digits } else { format!("{}.{}", &digits[..1], &digits[1..]) };
        format!("{sign}{m}e{}{:02}", if exp < 0 { '-' } else { '+' }, exp.abs())
    }
}

/// CSV columns with one price-drop column per horizon where the default three stand.
pub fn csv_columns(horizon_days: &[u32]) -> Vec<String> {
    let at = CSV_COLUMNS.iter().position(|c| *c == DROP_COLUMNS[0]).expect("known column");
    let rest: Vec<String> = CSV_COLUMNS.iter().filter(|c| !DROP_COLUMNS.contains(c)).map(|c| c.to_string()).collect();
    let mut out = rest[..at].to_vec();
    out.extend(horizon_days.iter().map(|d| drop_column(*d)));
    out.extend_from_slice(&rest[at..]);
    out
}

fn csv_cell(column: &str, c: Cell) -> String {
    match c {
        Cell::Empty => String::new(),
        Cell::Bool(b) => if b { "True" } else { "False" }.into(),
        Cell::Int(i) if FOUR_DP.contains(&column) || column.starts_with("price_drop_") => format!("{:.4}", i as f64),
        Cell::Int(i) => i.to_string(),
        Cell::Float(f) if FOUR_DP.contains(&column) || column.starts_with("price_drop_") => format!("{f:.4}"),
        Cell::Float(f) if f == 0.0 => "0".into(),
        Cell::Float(f) => py_float(f),
    }
}

pub fn to_csv(rows: &[Row], horizon_days: &[u32]) -> String {
    let columns = csv_columns(horizon_days);
    let mut out = columns.join(",");
    out.push('\n');
    for r in rows {
        let cells: Vec<String> = columns.iter().map(|c| csv_cell(c, r.get(c))).collect();
        out.push_str(&cells.join(","));
        out.push('\n');
    }
    out
}

fn json_cell(c: Cell) -> String {
    match c {
        Cell::Empty => "null".into(),
        Cell::Bool(b) => if b { "true" } else { "false" }.into(),
        Cell::Int(i) => i.to_string(),
        Cell::Float(f) => py_float(f),
    }
}

fn json_str(s: &str) -> String {
    serde_json::Value::String(s.to_string()).to_string()
}

/// One horizon run, as recorded in the JSON.
pub struct HorizonInfo {
    pub name: String,
    pub days: u32,
    pub miners_sell: bool,
    /// Block the run started from (its state), and how long it took. None: not run yet.
    pub from_block: Option<u32>,
    pub run_s: Option<f64>,
}

pub struct Doc<'a> {
    pub time: f64,
    pub block: u32,
    pub block_time: f64,
    pub spec_version: u32,
    pub horizon_days: &'a [u32],
    pub root_selling: &'a str,
    pub rows: &'a [Row],
    pub totals: &'a Totals,
    pub horizons: &'a [HorizonInfo],
}

/// Part 2's JSON (same keys, same order, same separators), then the keys Part 3 adds.
pub fn to_json(d: &Doc) -> String {
    let mut o = String::new();
    let _ = write!(o, "{{\"time\": {}, \"block\": {}", py_float(d.time), d.block);
    for r in d.rows {
        let _ = write!(o, ", \"sn{}\": {{", r.sn);
        let fields: Vec<String> = metrics::json_fields(r).into_iter().map(|(k, c)| format!("\"{k}\": {}", json_cell(c))).collect();
        o.push_str(&fields.join(", "));
        let _ = write!(o, ", \"dereg\": {}}}", json_str(if r.dereg { "now" } else { "" }));
    }
    let days: Vec<String> = d.horizon_days.iter().map(|x| x.to_string()).collect();
    let _ = write!(o, ", \"block_time\": {}", py_float(d.block_time));
    let _ = write!(o, ", \"settings\": {{\"horizon_days\": [{}], \"root_selling\": {}}}", days.join(", "), json_str(d.root_selling));
    let _ = write!(
        o,
        ", \"totals\": {{\"emission\": {}, \"root_selling\": {}, \"burned_as_alpha\": {}}}",
        py_float(d.totals.emission),
        py_float(d.totals.root_selling),
        py_float(d.totals.burned_as_alpha)
    );
    // Added by Part 3: the runtime release, and the block each horizon was worked out from.
    let _ = write!(o, ", \"spec_version\": {}, \"horizons\": {{", d.spec_version);
    let hs: Vec<String> = d
        .horizons
        .iter()
        .map(|h| {
            format!(
                "{}: {{\"days\": {}, \"miners_sell\": {}, \"from_block\": {}, \"run_s\": {}}}",
                json_str(&h.name),
                h.days,
                h.miners_sell,
                h.from_block.map_or("null".into(), |b| b.to_string()),
                h.run_s.map_or("null".into(), |s| py_float((s * 10.0).round() / 10.0))
            )
        })
        .collect();
    o.push_str(&hs.join(", "));
    o.push_str("}}");
    o
}

/// Write every file to a temp name in `dir`, then rename them back to back. Each rename is
/// atomic, so a reader never sees half a file, and a CSV and JSON from different blocks can
/// only be paired for the moment between the two renames.
pub fn write_files(dir: &Path, files: &[(&str, &str)]) -> std::io::Result<()> {
    let mut temps = Vec::new();
    let result = (|| {
        for (name, text) in files {
            let tmp = dir.join(format!(".{name}.{}.tmp", std::process::id()));
            temps.push((tmp.clone(), dir.join(name)));
            std::fs::write(&tmp, text)?;
        }
        for (tmp, target) in &temps {
            std::fs::rename(tmp, target)?;
        }
        Ok(())
    })();
    for (tmp, _) in &temps {
        let _ = std::fs::remove_file(tmp);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::py_float;

    #[test]
    fn floats_print_as_python_repr() {
        for (x, want) in [
            (1.0, "1.0"),
            (0.1, "0.1"),
            (1e-5, "1e-05"),
            (0.0001, "0.0001"),
            (123456.789, "123456.789"),
            (1e16, "1e+16"),
            (1234567890123456.0, "1234567890123456.0"),
            (-2.5e-7, "-2.5e-07"),
            (1.5e22, "1.5e+22"),
            (0.30000000000000004, "0.30000000000000004"),
            (100.0, "100.0"),
        ] {
            assert_eq!(py_float(x), want, "{x}");
        }
    }
}
