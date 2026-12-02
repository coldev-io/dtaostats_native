"""Today's 15 per-subnet keys of dtaostats.json and the observed group, from the seed at H.

The order and the formulas are those of the Python program (its writer, its field code, and its
fixed-point and pool price code), ported with the same integer and float steps so that the results
are the same numbers:
  - a ratio whose denominator is 0, the two that divide by alpha_in + alpha_held - alpha_protocol
    when that is not above 0 (low_price, tao_locked), every output that uses alpha_held when it is
    negative, and a ratio of an undefined output, are undefined: 0.0 in today's keys (these keys are
    never null), null in the observed group, and named in `undefined` (output: its first cause);
  - tao_dereg_excess is the integer 0 when alpha_in is not above alpha_held, as the site writes it;
  - trading_price is the chain's own spot price of the pool (U64F64 bits / 2^64): 1.0 on a subnet
    whose mechanism is not 1;
  - liq_price is tao_in / alpha_held for a subnet registered at or before TaoInRefundDeploymentBlock,
    tao_in / (alpha_in + alpha_held) for one registered after it;
  - burnpct is the subnet's own miner slot of SubnetEmissionWeights (as the U96F32 fraction the chain
    applies) times MinerBurned.
yield_4wpct is null: it comes from a simulation scenario this program does not run yet
(meta.model_pending names it). The observed group has the Python program's keys, in its order. The
ones this port does not compute are null, each with its reason (OBSERVED_NULL_REASONS); gate and
gate_bits are among them (the Python program leaves those two out for a subnet with no gate factor).
"""
RAO = 10**9
FRAC32 = 1 << 32  # U96F32 and I96F32 fraction bits
FRAC64 = 1 << 64  # U64F64 fraction bits
U64_MAX = FRAC64 - 1
U128_MAX = (1 << 128) - 1
PERQUINTILL = 10**18  # Swap.SwapBalancer: the quote weight in parts of 10^18

# Today's 15 keys, in today's order.
LEGACY_KEYS = (
    "price", "trading_price", "low_price", "tao_in", "alpha_in", "alpha_out", "alpha_held",
    "alpha_burned", "alpha_ratio", "tao_locked", "tao_dereg_excess", "liq_price", "root_prop",
    "yield_4wpct", "burnpct",
)
# The observed group, in the Python program's order.
OBSERVED_KEYS = (
    "moving_price", "registered_at", "alpha_protocol", "balancer_weight", "fee_rate", "emission_enabled",
    "alpha_emission", "alpha_injected", "chain_buy_tao", "tao_emission", "emission_share", "gate", "etao",
    "eq_price", "low_ratio_pct", "liq_ratio_pct", "alpha_burned_pct", "tao_in_rao", "alpha_in_rao",
    "alpha_out_rao", "alpha_held_rao", "alpha_burned_rao", "alpha_protocol_rao", "alpha_emission_rao",
    "alpha_injected_rao", "chain_buy_tao_rao", "tao_emission_rao", "tao_reservoir_rao", "alpha_reservoir_rao",
    "trading_price_bits", "root_prop_bits", "moving_price_bits", "balancer_weight_bits", "emission_share_bits",
    "gate_bits",
)
# Today's keys that are null for a stated reason (yield_4wpct: meta.model_pending names it).
NULL_REASONS = {}
_TERMS = ("needs the emission terms of the block-start hook of H+1 (issuance, gate, injection); "
          "not ported yet (the replay gives their result: the row's next counters)")
OBSERVED_NULL_REASONS = {
    "tao_emission": _TERMS,
    "emission_share": _TERMS,
    "gate": _TERMS,
    "etao": "needs the emission split of the block-start hook (emission weights, gamma targets); not ported yet",
    "tao_emission_rao": _TERMS,
    "emission_share_bits": _TERMS,
    "gate_bits": _TERMS,
}

DUMP = "alpha_in + alpha_held - alpha_protocol <= 0"
HELD = "alpha_held < 0"
# alpha_held itself and every output that uses it
USES_HELD = ("alpha_held", "low_price", "tao_locked", "eq_price", "alpha_ratio", "tao_dereg_excess", "liq_price",
             "low_ratio_pct", "liq_ratio_pct")


# ---- fixed point, as the chain computes it ------------------------------------------------------

def umul(a, b, frac):
    """The saturating unsigned fixed-point product (128 bits)."""
    return min((a * b) >> frac, U128_MAX)


def udiv(a, b, frac):
    """The checked unsigned fixed-point quotient: 0 when b is 0 or the result does not fit 128 bits."""
    if b == 0:
        return 0
    result = (a << frac) // b
    return result if result <= U128_MAX else 0


def spot(mechanism, tao, alpha, quote_parts):
    """The pool's spot price, U64F64 TAO per alpha, as the chain computes it: 1.0 for a mechanism
    other than 1; else (1 - w) / w times tao / alpha, w = the quote weight in parts of 10^18."""
    if mechanism != 1:
        return FRAC64
    weight_ratio = udiv(PERQUINTILL - quote_parts, quote_parts, 64)
    return umul(weight_ratio, udiv(tao, alpha, 64), 64)


def canonical_weights():
    """The default SubnetEmissionWeights: five slots in parts of u64::MAX (burn, recycle, owner,
    validator, miner), with the owner cut of 11,796 parts of 65,535."""
    owner = 11_796 * U64_MAX // 65_535
    validator = (U64_MAX - owner) // 2
    return 0, 0, owner, validator, U64_MAX - owner - validator


def miner_slot(weights):
    """The miner slot (the fifth) of SubnetEmissionWeights: the default vector when absent, a short
    vector padded with zeros."""
    return (canonical_weights() if weights is None else (tuple(weights) + (0,) * 5)[:5])[4]


# ---- the row ----------------------------------------------------------------------------------------

def site_metrics(*, tao_in, alpha_in, alpha_out, alpha_held, alpha_burned, alpha_protocol, weight,
                 registered_at, refund_block, miner_burned, miner_slot, unit=1):
    """The derived outputs this program writes, for one row, amounts in one unit (rao, or TAO / alpha);
    `unit` is that unit per TAO. T = tao_in, A = alpha_in, Hd = alpha_held, P = alpha_protocol.
    weight = (quote, scale): the pool's quote weight is quote / scale; miner_burned and miner_slot are
    fractions 0..1."""
    T, A, Hd, P = tao_in, alpha_in, alpha_held, alpha_protocol
    quote, scale = weight
    undefined = {}
    if Hd < 0:
        undefined.update(dict.fromkeys(USES_HELD, HELD))

    def ratio(output, numerator, denominator, name, of=()):
        """numerator / denominator; 0.0, named in `undefined`, for an output named already, a ratio of an
        undefined input, or a zero denominator."""
        why = undefined.get(output) or next((undefined[key] for key in of if key in undefined), None)
        if why is None and not denominator:
            why = f"{name} = 0"
        if why is not None:
            undefined[output] = why
            return 0.0
        return numerator / denominator

    dump = A + Hd - P  # the pool alpha once every holder but the protocol has sold
    if dump > 0:
        low_price = ratio("low_price", T * A, dump**2, DUMP)
        tao_locked = ratio("tao_locked", T * A, dump * unit, DUMP)
    else:
        for output in ("low_price", "tao_locked"):
            undefined.setdefault(output, DUMP)
        low_price = tao_locked = 0.0
    price = ratio("price", T, A, "alpha_in")
    eq_price = ratio("eq_price", 4 * T * A, (A + Hd) ** 2, "alpha_in + alpha_held")
    # the dissolve split: a subnet registered after TaoInRefundDeploymentBlock shares the pot with the pool alpha
    regime_b = registered_at > refund_block
    liq_price = (ratio("liq_price", T, A + Hd, "alpha_in + alpha_held") if regime_b
                 else ratio("liq_price", T, Hd, "alpha_held"))
    # T - Hd x eq_price when A > Hd, else 0; = T (A - Hd)^2 / (A + Hd)^2 without the float cancellation
    excess = T * (A - Hd) ** 2 if A > Hd else 0
    return {
        "price": price,
        "w2": quote / scale,
        "low_price": low_price,
        "eq_price": eq_price,
        "alpha_ratio": ratio("alpha_ratio", A, Hd, "alpha_held"),
        "tao_locked": tao_locked,
        "tao_dereg_excess": (ratio("tao_dereg_excess", excess, (A + Hd) ** 2 * unit, "alpha_in + alpha_held")
                             if excess else 0),
        "liq_price": liq_price,
        "dissolve_regime_b": regime_b,
        "burnpct": miner_slot * miner_burned,
        "low_ratio_pct": ratio("low_ratio_pct", 100 * low_price, price, "price", of=("low_price", "price")),
        "liq_ratio_pct": ratio("liq_ratio_pct", 100 * liq_price, price, "price", of=("liq_price", "price")),
        "alpha_burned_pct": ratio("alpha_burned_pct", 100 * alpha_burned, alpha_out, "alpha_out"),
        "undefined": undefined,
    }


def subnet_row(raw):
    """(today's 15 keys, the observed group, the undefined outputs) of one subnet from its raw chain
    values at H, as integers (rao, fixed-point bits, parts):
      tao_in, alpha_in, alpha_out (SubnetTAO, SubnetAlphaIn, SubnetAlphaOut), alpha_burned
      (AlphaAssets.AlphaBurned), alpha_protocol (SubnetProtocolAlpha), root_prop_bits (RootProp, U96F32),
      moving_price_bits (SubnetMovingPrice, I96F32), registered_at (NetworkRegisteredAt), quote
      (Swap.SwapBalancer, parts of 10^18), fee_rate (Swap.FeeRate, parts of 65535), emission_enabled
      (SubnetEmissionEnabled), participant_alpha (SubnetAlphaOutEmission), pool_alpha (SubnetAlphaInEmission),
      chain_buy_tao (SubnetExcessTao), tao_reservoir and alpha_reservoir (Swap.BalancerTaoReservoir,
      Swap.BalancerAlphaReservoir), mechanism (SubnetMechanism), miner_burned (MinerBurned, U96F32),
      emission_weights (SubnetEmissionWeights, a tuple, or None when absent) and refund_block
      (TaoInRefundDeploymentBlock, a global value)."""
    tao, a_in, a_out, burned = raw["tao_in"], raw["alpha_in"], raw["alpha_out"], raw["alpha_burned"]
    protocol, quote = raw["alpha_protocol"], raw["quote"]
    held = a_out - burned
    site = site_metrics(tao_in=tao, alpha_in=a_in, alpha_out=a_out, alpha_held=held, alpha_burned=burned,
                        alpha_protocol=protocol, weight=(quote, PERQUINTILL), registered_at=raw["registered_at"],
                        refund_block=raw["refund_block"], miner_burned=raw["miner_burned"] / FRAC32,
                        miner_slot=udiv(miner_slot(raw["emission_weights"]), U64_MAX, 32) / FRAC32, unit=RAO)
    spot_bits = spot(raw["mechanism"], tao, a_in, quote)

    def defined(key):
        return None if key in site["undefined"] else site[key]

    legacy = {
        "price": site["price"],
        "trading_price": spot_bits / FRAC64,
        "low_price": site["low_price"],
        "tao_in": tao / RAO,
        "alpha_in": a_in / RAO,
        "alpha_out": a_out / RAO,
        "alpha_held": 0.0 if "alpha_held" in site["undefined"] else held / RAO,
        "alpha_burned": burned / RAO,
        "alpha_ratio": site["alpha_ratio"],
        "tao_locked": site["tao_locked"],
        "tao_dereg_excess": site["tao_dereg_excess"],
        "liq_price": site["liq_price"],
        "root_prop": raw["root_prop_bits"] / FRAC32,
        "yield_4wpct": None,
        "burnpct": site["burnpct"],
    }
    observed = {
        "moving_price": raw["moving_price_bits"] / FRAC32,
        "registered_at": raw["registered_at"],
        "alpha_protocol": protocol / RAO,
        "balancer_weight": quote / PERQUINTILL,
        "fee_rate": raw["fee_rate"],
        "emission_enabled": raw["emission_enabled"],
        "alpha_emission": raw["participant_alpha"] / RAO,
        "alpha_injected": raw["pool_alpha"] / RAO,
        "chain_buy_tao": raw["chain_buy_tao"] / RAO,
        "eq_price": defined("eq_price"),
        "low_ratio_pct": defined("low_ratio_pct"),
        "liq_ratio_pct": defined("liq_ratio_pct"),
        "alpha_burned_pct": defined("alpha_burned_pct"),
        "tao_in_rao": str(tao),
        "alpha_in_rao": str(a_in),
        "alpha_out_rao": str(a_out),
        "alpha_held_rao": None if "alpha_held" in site["undefined"] else str(held),
        "alpha_burned_rao": str(burned),
        "alpha_protocol_rao": str(protocol),
        "alpha_emission_rao": str(raw["participant_alpha"]),
        "alpha_injected_rao": str(raw["pool_alpha"]),
        "chain_buy_tao_rao": str(raw["chain_buy_tao"]),
        "tao_reservoir_rao": str(raw["tao_reservoir"]),
        "alpha_reservoir_rao": str(raw["alpha_reservoir"]),
        "trading_price_bits": str(spot_bits),
        "root_prop_bits": str(raw["root_prop_bits"]),
        "moving_price_bits": str(raw["moving_price_bits"]),
        "balancer_weight_bits": str(quote),
    }
    return ({k: legacy[k] for k in LEGACY_KEYS}, {k: observed.get(k) for k in OBSERVED_KEYS},
            site["undefined"])
