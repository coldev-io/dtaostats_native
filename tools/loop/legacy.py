"""Today's 15 per-subnet keys of dtaostats.json and the observed group, from the seed at H.

The order and the formulas are those of the Python program (its writer and field code), ported with
the same integer and float steps so that the results are the same numbers:
  - a ratio whose denominator is 0, the two that divide by alpha_in + alpha_held - alpha_protocol
    when that is not above 0 (low_price, tao_locked), every output that uses alpha_held when it is
    negative, and a ratio of an undefined output, are undefined: 0.0 in today's keys (these keys are
    never null), null in the observed group, and named in `undefined` (output: its first cause);
  - tao_dereg_excess is the integer 0 when alpha_in is not above alpha_held, as the site writes it.

Four of today's keys are null, each with its reason (NULL_REASONS; the file names them in meta):
  yield_4wpct    it comes from a simulation scenario this program does not run;
  trading_price  the swap pool spot price: its inputs are in the seed, its formula is not in the
                 field code this port follows;
  liq_price      needs TaoInRefundDeploymentBlock, which the seed does not hold;
  burnpct        the miner slot of SubnetEmissionWeights as a fixed-point fraction: its division and
                 default vector are not in the field code this port follows.
The observed group has the Python program's keys, in its order. The ones this port does not compute
are null, each with its reason (OBSERVED_NULL_REASONS); gate and gate_bits are among them (the Python
program leaves those two out for a subnet with no gate factor).
"""
RAO = 10**9
FRAC32 = 1 << 32  # U96F32 and I96F32 fraction bits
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
NULL_REASONS = {
    "trading_price": "the swap pool spot price formula is not ported yet (its inputs are in the seed)",
    "liq_price": "needs SubtensorModule.TaoInRefundDeploymentBlock, which the seed does not read",
    "burnpct": "the miner slot fraction of SubnetEmissionWeights is not ported yet (its inputs are in the seed)",
}
# yield_4wpct is null for the reason meta.model_pending gives.
_TERMS = ("needs the emission terms of the block-start hook of H+1 (issuance, gate, injection); "
          "not ported yet (the replay gives their result: the row's next counters)")
OBSERVED_NULL_REASONS = {
    "tao_emission": _TERMS,
    "emission_share": _TERMS,
    "gate": _TERMS,
    "etao": "needs the emission split of the block-start hook (emission weights, gamma targets); not ported yet",
    "liq_ratio_pct": "needs liq_price, which " + NULL_REASONS["liq_price"],
    "tao_emission_rao": _TERMS,
    "trading_price_bits": NULL_REASONS["trading_price"],
    "emission_share_bits": _TERMS,
    "gate_bits": _TERMS,
}

DUMP = "alpha_in + alpha_held - alpha_protocol <= 0"
HELD = "alpha_held < 0"
# alpha_held itself and every output that uses it
USES_HELD = ("alpha_held", "low_price", "tao_locked", "eq_price", "alpha_ratio", "tao_dereg_excess", "liq_price",
             "low_ratio_pct", "liq_ratio_pct")


def site_metrics(*, tao_in, alpha_in, alpha_out, alpha_held, alpha_burned, alpha_protocol, unit=1):
    """The derived outputs this program writes, for one row, amounts in one unit (rao, or TAO / alpha);
    `unit` is that unit per TAO. T = tao_in, A = alpha_in, Hd = alpha_held, P = alpha_protocol."""
    T, A, Hd, P = tao_in, alpha_in, alpha_held, alpha_protocol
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
    # T - Hd x eq_price when A > Hd, else 0; = T (A - Hd)^2 / (A + Hd)^2 without the float cancellation
    excess = T * (A - Hd) ** 2 if A > Hd else 0
    return {
        "price": price,
        "low_price": low_price,
        "eq_price": eq_price,
        "alpha_ratio": ratio("alpha_ratio", A, Hd, "alpha_held"),
        "tao_locked": tao_locked,
        "tao_dereg_excess": (ratio("tao_dereg_excess", excess, (A + Hd) ** 2 * unit, "alpha_in + alpha_held")
                             if excess else 0),
        "low_ratio_pct": ratio("low_ratio_pct", 100 * low_price, price, "price", of=("low_price", "price")),
        "alpha_burned_pct": ratio("alpha_burned_pct", 100 * alpha_burned, alpha_out, "alpha_out"),
        "undefined": undefined,
    }


def _site(tao_in, alpha_in, alpha_out, alpha_burned, alpha_protocol):
    return site_metrics(tao_in=tao_in, alpha_in=alpha_in, alpha_out=alpha_out, alpha_held=alpha_out - alpha_burned,
                        alpha_burned=alpha_burned, alpha_protocol=alpha_protocol, unit=RAO)


def _legacy(site, tao_in, alpha_in, alpha_out, alpha_burned, root_prop_bits):
    held = alpha_out - alpha_burned
    values = {
        "price": site["price"],
        "trading_price": None,
        "low_price": site["low_price"],
        "tao_in": tao_in / RAO,
        "alpha_in": alpha_in / RAO,
        "alpha_out": alpha_out / RAO,
        "alpha_held": 0.0 if "alpha_held" in site["undefined"] else held / RAO,
        "alpha_burned": alpha_burned / RAO,
        "alpha_ratio": site["alpha_ratio"],
        "tao_locked": site["tao_locked"],
        "tao_dereg_excess": site["tao_dereg_excess"],
        "liq_price": None,
        "root_prop": root_prop_bits / FRAC32,
        "yield_4wpct": None,
        "burnpct": None,
    }
    return {k: values[k] for k in LEGACY_KEYS}


def legacy_row(*, tao_in, alpha_in, alpha_out, alpha_burned, alpha_protocol, root_prop_bits):
    """(the 15 keys of one row in today's order, its undefined outputs) from raw chain integers (rao,
    U96F32 bits). alpha_held = SubnetAlphaOut - AlphaAssets.AlphaBurned."""
    site = _site(tao_in, alpha_in, alpha_out, alpha_burned, alpha_protocol)
    return _legacy(site, tao_in, alpha_in, alpha_out, alpha_burned, root_prop_bits), site["undefined"]


def subnet_row(raw):
    """(today's 15 keys, the observed group, the undefined outputs) of one subnet from its raw chain
    values at H, as integers (rao, fixed-point bits, parts):
      tao_in, alpha_in, alpha_out (SubnetTAO, SubnetAlphaIn, SubnetAlphaOut), alpha_burned
      (AlphaAssets.AlphaBurned), alpha_protocol (SubnetProtocolAlpha), root_prop_bits (RootProp, U96F32),
      moving_price_bits (SubnetMovingPrice, I96F32), registered_at (NetworkRegisteredAt), quote
      (Swap.SwapBalancer, parts of 10^18), fee_rate (Swap.FeeRate, parts of 65535), emission_enabled
      (SubnetEmissionEnabled), participant_alpha (SubnetAlphaOutEmission), pool_alpha (SubnetAlphaInEmission),
      chain_buy_tao (SubnetExcessTao), tao_reservoir and alpha_reservoir (Swap.BalancerTaoReservoir,
      Swap.BalancerAlphaReservoir)."""
    tao, a_in, a_out, burned = raw["tao_in"], raw["alpha_in"], raw["alpha_out"], raw["alpha_burned"]
    protocol, quote = raw["alpha_protocol"], raw["quote"]
    site = _site(tao, a_in, a_out, burned, protocol)
    held = a_out - burned

    def defined(key):
        return None if key in site["undefined"] else site[key]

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
        "root_prop_bits": str(raw["root_prop_bits"]),
        "moving_price_bits": str(raw["moving_price_bits"]),
        "balancer_weight_bits": str(quote),
    }
    observed = {k: observed.get(k) for k in OBSERVED_KEYS}
    legacy = _legacy(site, tao, a_in, a_out, burned, raw["root_prop_bits"])
    return legacy, observed, site["undefined"]
