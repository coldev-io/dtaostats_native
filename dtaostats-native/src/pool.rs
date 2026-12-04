//! What-if questions about one subnet's Balancer pool, answered on the chain's
//! curve: x alpha and y TAO reserves, TAO-side weight w, spot p = (1-w)/w · y/x.
//! Selling Δ alpha leaves y·(x/(x+Δ))^((1-w)/w) TAO in the pool (no fees).

/// Pool reserves (in α and τ) and the TAO-side Balancer weight.
#[derive(Clone, Copy, Debug)]
pub struct Pool {
    pub alpha: f64,
    pub tao: f64,
    pub w_quote: f64,
}

/// Result of a trade towards price = liquidation price.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Equilibrium {
    /// α sold into the pool (negative: bought out of it).
    pub alpha: f64,
    /// τ received (negative: paid).
    pub tao: f64,
    /// Spot price after the trade.
    pub price: f64,
}

impl Pool {
    /// Exponent (1-w)/w of the swap curve.
    fn r(&self) -> f64 {
        (1.0 - self.w_quote) / self.w_quote
    }

    #[cfg(test)]
    pub fn price(&self) -> f64 {
        if self.alpha <= 0.0 { 0.0 } else { self.r() * self.tao / self.alpha }
    }

    /// τ left in the pool after selling `alpha` into it.
    pub fn tao_after_sell(&self, alpha: f64) -> f64 {
        self.tao * (self.alpha / (self.alpha + alpha)).powf(self.r())
    }

    /// α paid out for `tao` paid in.
    pub fn alpha_for_tao(&self, tao: f64) -> f64 {
        self.alpha * (1.0 - (self.tao / (self.tao + tao)).powf(1.0 / self.r()))
    }

    /// τ that stays in the pool when every held α is sold.
    pub fn tao_locked(&self, held: f64) -> f64 {
        self.tao_after_sell(held)
    }

    /// Spot price once every held α is sold.
    pub fn low_price(&self, held: f64) -> f64 {
        let x = self.alpha + held;
        if x <= 0.0 { 0.0 } else { self.r() * self.tao_after_sell(held) / x }
    }

    /// The trade after which spot price equals the dissolution payout per α.
    /// `claims` is the α the pot is shared over; under the newer rule the pool's
    /// own α also has a claim (`pool_alpha_claims`), so sold α keeps diluting it.
    pub fn equilibrium(&self, claims: f64, pool_alpha_claims: bool) -> Option<Equilibrium> {
        let r = self.r();
        let alpha = if pool_alpha_claims { r * claims - self.alpha } else { (r * claims - self.alpha) / (1.0 + r) };
        let x = self.alpha + alpha;
        if x <= 0.0 || !alpha.is_finite() {
            return None;
        }
        let y = self.tao_after_sell(alpha);
        Some(Equilibrium { alpha, tao: self.tao - y, price: r * y / x })
    }

    /// Best profit (τ) from buying α now and being paid out when the subnet is
    /// dissolved under the older rule (pool α has no claim). 0 when no purchase pays.
    pub fn dereg_excess(&self, claims: f64) -> f64 {
        let profit = |spend: f64| {
            let bought = self.alpha_for_tao(spend);
            let pot = self.tao + spend;
            pot * bought / (claims + bought) - spend
        };
        // Profit is concave in the spend: ternary search on [0, 4·pool τ].
        let (mut lo, mut hi) = (0.0, 4.0 * self.tao.max(1e-9));
        for _ in 0..200 {
            let a = lo + (hi - lo) / 3.0;
            let b = hi - (hi - lo) / 3.0;
            if profit(a) < profit(b) { lo = a } else { hi = b }
        }
        profit((lo + hi) / 2.0).max(0.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const EQUAL: Pool = Pool { alpha: 1_000.0, tao: 10.0, w_quote: 0.5 };

    #[test]
    fn equal_weights_reduce_to_constant_product() {
        assert!((EQUAL.price() - 0.01).abs() < 1e-15);
        assert!((EQUAL.tao_locked(1_000.0) - 5.0).abs() < 1e-12);
        assert!((EQUAL.low_price(1_000.0) - 5.0 / 2_000.0).abs() < 1e-15);
    }

    #[test]
    fn equilibrium_meets_liquidation_price_under_old_rule() {
        let held = 3_000.0;
        let eq = EQUAL.equilibrium(held, false).unwrap();
        assert!((eq.alpha - 1_000.0).abs() < 1e-9);
        let liq_after = (EQUAL.tao - eq.tao) / (held - eq.alpha);
        assert!((eq.price - liq_after).abs() < 1e-12);
    }

    #[test]
    fn dereg_excess_matches_constant_product_closed_form() {
        // With equal weights the optimum is T·((A−H)/(A+H))² when A > H.
        let pool = Pool { alpha: 4_000.0, tao: 10_000.0, w_quote: 0.5 };
        let held = 1_000.0;
        let expected = 10_000.0 * ((4_000.0_f64 - held) / (4_000.0 + held)).powi(2);
        assert!((pool.dereg_excess(held) - expected).abs() < 1e-6);
        assert_eq!(EQUAL.dereg_excess(3_000.0), 0.0);
    }
}
