//! Fast exact path for `SafeInt::pow_ratio_scaled`.
//!
//! The arbitrary-precision path computes floor(scale · (n/d)^(a/b)) with ~2^-250
//! relative error, i.e. the exact floor unless the value is within ~2^-190 of an
//! integer. This computes the same value in double-double arithmetic (~2^-104 per
//! operation, under 1e-25 relative overall) and returns it only when it is farther
//! than `MARGIN` from an integer, where the floor is certain. Otherwise it returns
//! `None` and the caller runs the arbitrary-precision path, so results are
//! bit-identical either way.

use core::sync::atomic::{AtomicBool, Ordering};

static ENABLED: AtomicBool = AtomicBool::new(true);

/// Turn the fast path on or off (off: every call takes the arbitrary-precision path).
pub fn set_enabled(enabled: bool) {
    ENABLED.store(enabled, Ordering::Relaxed);
}

/// Whether the fast path is in use.
pub fn enabled() -> bool {
    ENABLED.load(Ordering::Relaxed)
}

/// Distance from an integer below which the result is left to the exact path.
const MARGIN: f64 = 1e-6;
/// Inputs must stay well inside what a double-double represents exactly enough.
const INPUT_LIMIT: u128 = 1 << 120;
/// Largest |exponent · ln(base)| handled here; e^±40 keeps every result within range.
const MAX_LOG: f64 = 40.0;

#[derive(Clone, Copy, Debug)]
struct Dd {
    hi: f64,
    lo: f64,
}

fn two_sum(a: f64, b: f64) -> (f64, f64) {
    let s = a + b;
    let bb = s - a;
    (s, (a - (s - bb)) + (b - bb))
}

fn quick_two_sum(a: f64, b: f64) -> (f64, f64) {
    let s = a + b;
    (s, b - (s - a))
}

fn two_prod(a: f64, b: f64) -> (f64, f64) {
    let p = a * b;
    (p, a.mul_add(b, -p))
}

const ONE: Dd = Dd { hi: 1.0, lo: 0.0 };
const LN2: Dd = Dd { hi: 6.931_471_805_599_452_862e-1, lo: 2.319_046_813_846_299_558e-17 };

impl Dd {
    fn from_u128(n: u128) -> Self {
        let hi = n as f64;
        let rest = n as i128 - hi as u128 as i128;
        let (hi, lo) = quick_two_sum(hi, rest as f64);
        Dd { hi, lo }
    }

    fn add(self, o: Dd) -> Dd {
        let (s1, s2) = two_sum(self.hi, o.hi);
        let (t1, t2) = two_sum(self.lo, o.lo);
        let (s1, s2) = quick_two_sum(s1, s2 + t1);
        let (hi, lo) = quick_two_sum(s1, s2 + t2);
        Dd { hi, lo }
    }

    fn neg(self) -> Dd {
        Dd { hi: -self.hi, lo: -self.lo }
    }

    fn sub(self, o: Dd) -> Dd {
        self.add(o.neg())
    }

    fn mul(self, o: Dd) -> Dd {
        let (p1, p2) = two_prod(self.hi, o.hi);
        let (hi, lo) = quick_two_sum(p1, p2 + (self.hi * o.lo + self.lo * o.hi));
        Dd { hi, lo }
    }

    fn mul_f64(self, b: f64) -> Dd {
        let (p1, p2) = two_prod(self.hi, b);
        let (hi, lo) = quick_two_sum(p1, p2 + self.lo * b);
        Dd { hi, lo }
    }

    fn div(self, b: Dd) -> Dd {
        let q1 = self.hi / b.hi;
        let r = self.sub(b.mul_f64(q1));
        let q2 = r.hi / b.hi;
        let r = r.sub(b.mul_f64(q2));
        let q3 = r.hi / b.hi;
        let (q1, q2) = quick_two_sum(q1, q2);
        Dd { hi: q1, lo: q2 }.add(Dd { hi: q3, lo: 0.0 })
    }

    fn div_f64(self, b: f64) -> Dd {
        self.div(Dd { hi: b, lo: 0.0 })
    }

    /// Exact scaling by 2^k.
    fn ldexp(self, k: i32) -> Dd {
        let f = 2f64.powi(k);
        Dd { hi: self.hi * f, lo: self.lo * f }
    }
}

/// Natural log of `x > 0`: x = m·2^k with m near 1, ln m = 2·atanh((m-1)/(m+1)).
fn ln(x: Dd) -> Dd {
    let k = x.hi.log2().round() as i32;
    let m = x.ldexp(-k);
    let s = m.sub(ONE).div(m.add(ONE));
    let s2 = s.mul(s);
    let (mut term, mut sum) = (s, s);
    for n in 1..80 {
        term = term.mul(s2);
        let t = term.div_f64(f64::from(2 * n + 1));
        sum = sum.add(t);
        if t.hi.abs() <= 1e-36 * sum.hi.abs() {
            break;
        }
    }
    LN2.mul_f64(f64::from(k)).add(sum.mul_f64(2.0))
}

/// e^y: y = k·ln2 + r, e^r = (e^(r/1024))^1024 with a Taylor series for the small part.
fn exp(y: Dd) -> Dd {
    let k = (y.hi / LN2.hi).round();
    let r = y.sub(LN2.mul_f64(k)).ldexp(-10);
    let (mut term, mut sum) = (r, ONE.add(r));
    for n in 2..40 {
        term = term.mul(r).div_f64(f64::from(n));
        sum = sum.add(term);
        if term.hi.abs() <= 1e-36 {
            break;
        }
    }
    for _ in 0..10 {
        sum = sum.mul(sum);
    }
    sum.ldexp(k as i32)
}

/// floor(scale · (num/den)^(exp_num/exp_den)) when certain, else `None`.
pub fn pow_ratio_scaled(num: u128, den: u128, exp_num: u128, exp_den: u128, scale: u128) -> Option<u128> {
    if num == 0 || den == 0 || exp_den == 0 {
        return None;
    }
    if [num, den, exp_num, exp_den, scale].iter().any(|v| *v >= INPUT_LIMIT) {
        return None;
    }
    let ratio = Dd::from_u128(num).div(Dd::from_u128(den));
    let exponent = Dd::from_u128(exp_num).div(Dd::from_u128(exp_den));
    let y = ln(ratio).mul(exponent);
    // The arbitrary-precision path itself is only exact for moderate exponents: far out
    // (|y| ≳ 100) it returns large or no values where the true result floors to 0.
    // Results must match it bit for bit, so those regions are left to it.
    if !y.hi.is_finite() || y.hi.abs() > MAX_LOG {
        return None;
    }
    let v = exp(y).mul(Dd::from_u128(scale));
    if !(v.hi >= 0.0 && v.hi < 1.8e19) {
        return None;
    }
    // Above 2^53 `hi` is a whole number and the fraction lives in `lo` (|lo| ≤ ulp/2),
    // so floor both words: value = hi_whole + lo_whole + frac, frac in [0, 1).
    let hi_whole = v.hi.floor();
    let rest = (v.hi - hi_whole) + v.lo;
    let lo_whole = rest.floor();
    let frac = rest - lo_whole;
    let whole = hi_whole as i128 + lo_whole as i128;
    if whole < 1 || frac < MARGIN || frac > 1.0 - MARGIN {
        return None;
    }
    u128::try_from(whole).ok()
}
