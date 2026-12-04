//! The takeover scenario columns of the original dtaostats.csv (`TH` to `underwater`).
//!
//! They describe a 3,000 TAO entry into the subnet's pool and match dtaostats.io to 13
//! digits on every subnet. `F` and the gain columns follow no formula that could be
//! derived from the published numbers, so they are written empty.

use serde_json::{Map, Value, json};

use crate::report::Subnet;

pub const COLUMNS: [&str; 19] = [
    "TH", "TH0f", "w2", "X1", "X2", "stakef", "phi", "adebt", "abought", "underwater", "F", "gain", "gain100", "gain300",
    "gain1000", "gain3000", "gain10000", "gain30000", "gain140000",
];

const TAKEOVER_TAO: f64 = 3000.0;
const POOL_SHARE: f64 = 0.05;

pub fn columns(s: &Subnet) -> Value {
    let w = s.quote_weight;
    if s.tao_in <= 0.0 || !(w > 0.0 && w < 1.0) {
        return Value::Object(Map::new());
    }
    let size = TAKEOVER_TAO / s.tao_in;
    let stake = (size - POOL_SHARE).max(0.0);
    let phi = size - stake;
    let exponent = w / (1.0 - w);
    let a = (1.0 - phi).powf(1.0 / w);
    let x1 = a / (a + stake);
    let x2 = (1.0 + stake) / (a + stake);
    let debt = phi * s.alpha_in;
    let bought = s.alpha_in * x1.powf(exponent) * (1.0 - x2.powf(-exponent));
    json!({
        "TH": TAKEOVER_TAO as u64, "TH0f": size, "w2": w, "X1": x1, "X2": x2, "stakef": stake, "phi": phi,
        "adebt": debt, "abought": bought, "underwater": bought < debt,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matches_dtaostats_io() {
        // subnet 72 on dtaostats.io at block 9,645,082
        let s = Subnet { tao_in: 5281.244299493, alpha_in: 3405750.050751706, quote_weight: 0.5, ..Default::default() };
        let c = columns(&s);
        let close = |k: &str, v: f64| assert!((c[k].as_f64().unwrap() / v - 1.0).abs() < 1e-12, "{k}: {} vs {v}", c[k]);
        close("TH0f", 0.5680479504210779);
        close("X1", 0.6353182233183199);
        close("X2", 1.0686354867296801);
        close("adebt", 170287.50253758545);
        close("abought", 138970.68889964445);
        assert_eq!(c["underwater"], json!(true));
    }
}
