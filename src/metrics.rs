//! The dtaostats figures of one subnet's pool: arithmetic on amounts in TAO and alpha.
//!
//! These are the definitions of the previous dtaostats site, kept so that every field
//! means what it meant there. The Python backend of this project uses the same ones.

/// What the figures are computed from.
#[derive(Clone, Copy, Debug)]
pub struct Pool {
    /// TAO in the pool.
    pub tao_in: f64,
    /// Alpha in the pool.
    pub alpha_in: f64,
    /// Alpha staked on the subnet (`TotalAlphaStaked`).
    pub staked: f64,
    /// Alpha the chain bought and holds (`SubnetProtocolAlpha`).
    pub protocol: f64,
    /// Weight of the TAO side of the pool, 0.5 for an even pool.
    pub quote_weight: f64,
    /// Whether a dissolution pays the pool's TAO out over pool alpha and held alpha
    /// together, as it does for subnets registered after `TaoInRefundDeploymentBlock`.
    pub pool_shares_refund: bool,
}

impl Pool {
    /// Alpha held outside the pool.
    pub fn held(&self) -> f64 {
        self.staked + self.protocol
    }

    /// TAO per alpha in the pool, weights aside.
    pub fn price(&self) -> f64 {
        ratio(self.tao_in, self.alpha_in)
    }

    /// TAO left in the pool if every staker sold.
    pub fn tao_locked(&self) -> f64 {
        self.tao_in * ratio(self.alpha_in, self.alpha_in + self.staked)
    }

    /// Price if every staker sold.
    pub fn low_price(&self) -> f64 {
        ratio(self.tao_locked(), self.alpha_in + self.staked)
    }

    /// TAO per alpha paid out if the subnet were dissolved.
    pub fn liq_price(&self) -> f64 {
        let sharing = if self.pool_shares_refund { self.held() + self.alpha_in } else { self.held() };
        ratio(self.tao_in, sharing)
    }

    /// Price at which the pool price equals the liquidation price: the pool then holds
    /// half of all alpha that is not burned.
    pub fn eq_price(&self) -> f64 {
        let half = (self.alpha_in + self.held()) / 2.0;
        ratio(self.tao_in * self.alpha_in, half * half)
    }

    /// TAO a buyer gains by buying the pool down to the alpha held and then being paid
    /// out at dissolution. The purchase is costed as a constant-product trade at the
    /// trading price, as the previous site did.
    pub fn dereg_excess(&self) -> f64 {
        let held = self.held();
        if self.alpha_in <= held {
            return 0.0;
        }
        let gap = (self.alpha_in - held) / (self.alpha_in + held);
        let weights = (1.0 - self.quote_weight) / self.quote_weight;
        self.tao_in * (1.0 - (1.0 - gap) * (1.0 + weights * gap))
    }
}

/// `numerator / denominator`, and 0 where that is undefined.
pub fn ratio(numerator: f64, denominator: f64) -> f64 {
    if denominator == 0.0 { 0.0 } else { numerator / denominator }
}

/// A growth factor as a percentage change.
pub fn percent(growth: f64) -> f64 {
    (growth - 1.0) * 100.0
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A relative difference of 1e-12 or less.
    fn same(ours: f64, theirs: f64) -> bool {
        (ours - theirs).abs() <= 1e-12 * theirs.abs()
    }

    /// Three subnets as the previous site published them for block 9,640,282.
    #[test]
    fn figures_match_the_previous_site() {
        // sn86: registered after the refund block, more alpha in the pool than held.
        let pool = Pool {
            tao_in: 209.99569537,
            alpha_in: 273568.597107102,
            staked: 191186.033471558,
            protocol: 0.0,
            quote_weight: 0.4999998434863075,
            pool_shares_refund: true,
        };
        assert!(same(pool.price(), 0.0007676162307758839));
        assert!(same(pool.tao_locked(), 123.60980182031366));
        assert!(same(pool.low_price(), 0.00026596787570767975));
        assert!(same(pool.liq_price(), 0.0004518420722533459));
        assert!(same(pool.eq_price(), 0.001063871502830719));
        assert!(same(ratio(pool.alpha_in, pool.held()), 1.4309026247348748));
        assert!((pool.dereg_excess() - 6.598303447083367).abs() < 1e-9);

        // sn16: less alpha in the pool than held, so nothing to gain from a dissolution.
        let pool = Pool {
            tao_in: 109.114231144,
            alpha_in: 115039.50514582,
            staked: 153444.755328117,
            protocol: 0.0,
            quote_weight: 0.5,
            pool_shares_refund: true,
        };
        assert!(same(pool.tao_locked(), 46.7530094055212));
        assert!(same(pool.low_price(), 0.00017413687239241243));
        assert!(same(pool.liq_price(), 0.00040640829727369516));
        assert!(same(pool.eq_price(), 0.0006965474895696498));
        assert_eq!(pool.dereg_excess(), 0.0);
    }

    #[test]
    fn an_older_subnet_is_paid_out_over_held_alpha_only() {
        let pool = Pool {
            tao_in: 100.0,
            alpha_in: 400.0,
            staked: 90.0,
            protocol: 10.0,
            quote_weight: 0.5,
            pool_shares_refund: false,
        };
        assert_eq!(pool.held(), 100.0);
        assert_eq!(pool.liq_price(), 1.0);
        assert_eq!(Pool { pool_shares_refund: true, ..pool }.liq_price(), 0.2);
        // Protocol alpha is held but cannot be sold: it does not lower the locked TAO.
        assert!(same(pool.tao_locked(), 100.0 * 400.0 / 490.0));
        // An empty pool gives zeros, not NaN.
        let empty = Pool { tao_in: 0.0, alpha_in: 0.0, staked: 0.0, protocol: 0.0, ..pool };
        assert_eq!((empty.price(), empty.low_price(), empty.liq_price(), empty.eq_price()), (0.0, 0.0, 0.0, 0.0));
        assert_eq!(percent(1.25), 25.0);
    }
}
