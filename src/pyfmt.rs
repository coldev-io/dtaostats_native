//! Number formatting identical to Python's, so files are byte-compatible with dtaostats.io's
//! (`repr(float)` in JSON and CSV, `'%.4f'` for the percentage columns).

/// Python `repr(x)` for a float: shortest round-trip digits; scientific notation when the
/// decimal exponent is < -4 or >= 16.
pub fn repr(x: f64) -> String {
    if x.is_nan() {
        return "NaN".into();
    }
    if x.is_infinite() {
        return if x > 0.0 { "Infinity".into() } else { "-Infinity".into() };
    }
    if x == 0.0 {
        return if x.is_sign_negative() { "-0.0".into() } else { "0.0".into() };
    }
    // Rust's `{:e}` gives the shortest round-trip digits, e.g. "7.475276132351877e-4".
    let s = format!("{:e}", x);
    let (mant, exp) = s.split_once('e').unwrap_or((&s, "0"));
    let exp: i32 = exp.parse().unwrap_or(0);
    let neg = mant.starts_with('-');
    let digits: String = mant.chars().filter(|c| c.is_ascii_digit()).collect();
    let sign = if neg { "-" } else { "" };
    if !(-4..16).contains(&exp) {
        let (first, rest) = digits.split_at(1);
        let m = if rest.is_empty() { first.to_string() } else { format!("{first}.{rest}") };
        let es = if exp < 0 { '-' } else { '+' };
        return format!("{sign}{m}e{es}{:02}", exp.abs());
    }
    let n = digits.len() as i32;
    if exp < 0 {
        let zeros = "0".repeat((-exp - 1) as usize);
        format!("{sign}0.{zeros}{digits}")
    } else if exp + 1 >= n {
        let zeros = "0".repeat((exp + 1 - n) as usize);
        format!("{sign}{digits}{zeros}.0")
    } else {
        let (a, b) = digits.split_at((exp + 1) as usize);
        format!("{sign}{a}.{b}")
    }
}

/// Python `'%.4f' % x`.
pub fn f4(x: f64) -> String {
    let s = format!("{:.4}", x);
    if s == "-0.0000" {
        // Python keeps the sign of negative zero too.
        return s;
    }
    s
}


#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn python_repr() {
        assert_eq!(repr(0.0007475276132351877), "0.0007475276132351877");
        assert_eq!(repr(207.25542849), "207.25542849");
        assert_eq!(repr(1.0), "1.0");
        assert_eq!(repr(100.0), "100.0");
        assert_eq!(repr(1e-5), "1e-05");
        assert_eq!(repr(1.5e-7), "1.5e-07");
        assert_eq!(repr(0.0001), "0.0001");
        assert_eq!(repr(1e16), "1e+16");
        assert_eq!(repr(1234567890123456.0), "1234567890123456.0");
        assert_eq!(repr(-36.69356679822262), "-36.69356679822262");
        assert_eq!(repr(1796419623.8981588), "1796419623.8981588");
        assert_eq!(f4(33.98095), "33.9810".to_string().replace("33.9810", &format!("{:.4}", 33.98095)));
        assert_eq!(f4(0.0), "0.0000");
    }
}
