"""Today's 15 per-subnet keys of dtaostats.json and the observed group, from the seed at H.

The order and the formulas are those of the Python program (its writer, its field code, and its
fixed-point and pool price code), ported with the same integer and float steps so that the results
are the same numbers:
  - the modelling choices (config.CHOICES, the Python program's eight settings) pick how the legacy keys
    alpha_out, alpha_held, alpha_burned, root_prop and burnpct are counted, and so every key made from
    them (legacy_inputs); the observed group carries the chain's own numbers whatever they say
    (alpha_out_rao, alpha_out_unburned, alpha_burned_counter, root_prop_stored, burn_share);
  - a ratio whose denominator is 0, the two that divide by alpha_in + alpha_held - alpha_protocol
    when that is not above 0 (low_price, tao_locked), every output that uses alpha_held when it is
    negative, and a ratio of an undefined output, are undefined: 0.0 in today's keys (these keys are
    never null), null in the observed group, and named in `undefined` (output: its first cause);
    root_prop with ROOT_PROP=site and a zero denominator is 0.0 and named the same way;
  - tao_dereg_excess is the integer 0 when alpha_in is not above alpha_held, as the site writes it;
  - trading_price is the chain's own spot price of the pool (U64F64 bits / 2^64): 1.0 on a subnet
    whose mechanism is not 1;
  - liq_price is tao_in / alpha_held for a subnet registered at or before TaoInRefundDeploymentBlock,
    tao_in / (alpha_in + alpha_held) for one registered after it;
  - burnpct is a miner share times MinerBurned: 0.41 (BURN_PCT=site) or the subnet's own miner slot of
    SubnetEmissionWeights as the U96F32 fraction the chain applies (BURN_PCT=slot, observed.burn_share).
yield_4wpct is null here: document.assemble_row fills it from the row's forecast, as the Python program
does (meta.model_pending names it while some row has it null). The observed group has the Python program's keys, in its order. The
ones this port does not compute are null, each with its reason (OBSERVED_NULL_REASONS): the emission
terms of the block-start hook of H+1 and the observed yields made from them. gate and gate_bits are
left out of a row where the Python program leaves them out, a row it has no gate factor for: a subnet
outside the emit set or with a zero demand share (demand_shares, from the state at H).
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
    "eq_price", "low_ratio_pct", "liq_ratio_pct", "alpha_burned_pct",
    "yield_per_day", "yield_per_week", "yield_per_4week", "yield_per_year",
    "alpha_out_unburned", "alpha_burned_counter", "root_prop_stored", "burn_share",
    "tao_in_rao", "alpha_in_rao", "alpha_out_rao", "alpha_held_rao", "alpha_burned_rao", "alpha_protocol_rao",
    "alpha_emission_rao", "alpha_injected_rao", "chain_buy_tao_rao", "tao_emission_rao",
    "tao_reservoir_rao", "alpha_reservoir_rao",
    "trading_price_bits", "root_prop_bits", "moving_price_bits", "balancer_weight_bits",
    "emission_share_bits", "gate_bits",
)
# Today's keys that are null for a stated reason (yield_4wpct: meta.model_pending names it).
NULL_REASONS = {}
_TERMS = ("needs the emission terms of the block-start hook of H+1 (issuance, gate, injection); "
          "not ported yet (the replay gives their result: the row's next counters)")
_YIELD = ("needs the validator alpha that the block-start hook of H+1 adds to PendingValidatorEmission (the "
          "emission terms: issuance, gate, injection and the emission split); not ported yet")
OBSERVED_NULL_REASONS = {
    "tao_emission": _TERMS,
    "emission_share": _TERMS,
    "gate": _TERMS,
    "etao": "needs the emission split of the block-start hook (emission weights, gamma targets); not ported yet",
    "yield_per_day": _YIELD,
    "yield_per_week": _YIELD,
    "yield_per_4week": _YIELD,
    "yield_per_year": _YIELD,
    "tao_emission_rao": _TERMS,
    "emission_share_bits": _TERMS,
    "gate_bits": _TERMS,
}
# The two observed keys the Python program leaves out of a row it has no gate factor for.
GATE_KEYS = ("gate", "gate_bits")

# The legacy inputs the choices pick, as the Python program's fields.py defines them.
# The site's fixed miner share: its burnpct is 0.41 x MinerBurned on every row.
SITE_MINER_SHARE = 0.41
# The site's alpha_out adds a fixed amount by netuid to SubnetAlphaOut, alpha rao: 17,473 alpha on netuids 1 to
# 64, 4,950 on 65 and 2,003 on 66 (ALPHA_OUT=site). The chain carries its own correction since runtime 446.
SITE_ALPHA_OUT_PATCH = {**dict.fromkeys(range(1, 65), 17_473 * 10**9), 65: 4_950 * 10**9, 66: 2_003 * 10**9}
ROOT_ZERO = "root weight + alpha_in + alpha_out = 0"
# SubtensorModule.TaoWeight when its key is absent (the runtime's default).
TAO_WEIGHT_DEFAULT = 971_718_665_099_567_868
# The choices as the Python program defaults them (config.CHOICES holds the settings themselves).
DEFAULT_CHOICES = {"ALPHA_OUT": "chain", "ALPHA_HELD": "site", "ALPHA_BURNED": "site", "ROOT_PROP": "site",
                   "BURN_PCT": "site", "YIELD_BASE": "site", "ROOT_SELL": "all", "MINER_SELL": "all"}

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


def own_miner_share(weights):
    """The subnet's own miner slot of SubnetEmissionWeights as the U96F32 fraction the chain applies to it."""
    return udiv(miner_slot(weights), U64_MAX, 32) / FRAC32


def root_weight(root_tao, tao_weight):
    """R w of the site's root_prop, in TAO: root's SubnetTAO / 10^9 x TaoWeight / (2^64 - 1)."""
    return root_tao / 10**9 * (tao_weight / U64_MAX)


def effective_moving(netuid, mechanism, moving_price_bits):
    """The moving price the emission shares use, U64F64: 1.0 on root or a mechanism-0 subnet, else the
    stored I96F32 price cast with saturation (a negative one counts as 0)."""
    return FRAC64 if netuid == 0 or mechanism == 0 else min(U128_MAX, max(moving_price_bits, 0) << 32)


def demand_shares(subnets):
    """{netuid: demand share, U64F64 bits} of the emit set, as the Python program's chain code computes
    them from the state at H (the input of the block-start hook of H+1). subnets = {netuid: {
    "networks_added", "first_emission" (None = unset), "subtoken_enabled", "registration_allowed",
    "mechanism", "moving_price_bits", "miner_burned_bits"}}. The emit set: the non-root subnets added,
    with a first emission block, the subtoken enabled and registration allowed. A share is the subnet's
    effective moving price over their sum, then reweighted by 1 - MinerBurned. That program has a gate
    factor exactly for the subnets whose share is above 0."""
    prices = {n: effective_moving(n, s["mechanism"], s["moving_price_bits"]) for n, s in subnets.items()
              if n and s["networks_added"] and s["first_emission"] is not None and s["subtoken_enabled"]
              and s["registration_allowed"]}
    total = sum(prices.values())
    shares = {n: udiv(p, min(total, U128_MAX), 64) for n, p in prices.items()}
    products = {n: umul(share, FRAC64 - min(FRAC64, subnets[n]["miner_burned_bits"] << 32), 64)
                for n, share in shares.items()}
    mass = min(sum(products.values()), U128_MAX)
    if mass:
        shares = {n: udiv(product, mass, 64) for n, product in products.items()}
    return shares


def legacy_inputs(netuid, raw, chosen, weighted_root):
    """The legacy inputs of one subnet as the choices pick them: alpha_out, alpha_held and alpha_burned in
    alpha rao, root_prop (a share; None when its denominator is 0) and the miner share (a fraction).
      alpha_out: chain = SubnetAlphaOut; site = SubnetAlphaOut + SITE_ALPHA_OUT_PATCH.
      alpha_held: site = TotalAlphaStaked + SubnetProtocolAlpha; unburned = SubnetAlphaOut - AlphaBurned.
      alpha_burned: site = the legacy alpha_out - the site's alpha_held; counter = AlphaBurned.
      root_prop: site = R w / (R w + alpha_in + alpha_out) with the legacy alpha_out, in TAO and alpha;
        stored = RootProp / 2^32.
      miner share: site = 0.41; slot = the subnet's own miner slot (own_miner_share)."""
    alpha_out = raw["alpha_out"] + (SITE_ALPHA_OUT_PATCH.get(netuid, 0) if chosen["ALPHA_OUT"] == "site" else 0)
    site_held = raw["alpha_staked"] + raw["alpha_protocol"]
    denominator = weighted_root + raw["alpha_in"] / 10**9 + alpha_out / 10**9
    site_root = weighted_root / denominator if denominator else None
    return {
        "alpha_out": alpha_out,
        "alpha_held": site_held if chosen["ALPHA_HELD"] == "site" else raw["alpha_out"] - raw["alpha_burned"],
        "alpha_burned": alpha_out - site_held if chosen["ALPHA_BURNED"] == "site" else raw["alpha_burned"],
        "root_prop": site_root if chosen["ROOT_PROP"] == "site" else raw["root_prop_bits"] / FRAC32,
        "miner_share": (SITE_MINER_SHARE if chosen["BURN_PCT"] == "site"
                        else own_miner_share(raw["emission_weights"])),
    }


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


def subnet_row(raw, netuid=0, chosen=None, weighted_root=0.0, gated=True):
    """(today's 15 keys, the observed group, the undefined outputs) of one subnet from its raw chain
    values at H, as integers (rao, fixed-point bits, parts):
      tao_in, alpha_in, alpha_out (SubnetTAO, SubnetAlphaIn, SubnetAlphaOut), alpha_burned
      (AlphaAssets.AlphaBurned), alpha_protocol (SubnetProtocolAlpha), alpha_staked (TotalAlphaStaked),
      root_prop_bits (RootProp, U96F32), moving_price_bits (SubnetMovingPrice, I96F32), registered_at
      (NetworkRegisteredAt), quote (Swap.SwapBalancer, parts of 10^18), fee_rate (Swap.FeeRate, parts of
      65535), emission_enabled (SubnetEmissionEnabled), participant_alpha (SubnetAlphaOutEmission),
      pool_alpha (SubnetAlphaInEmission), chain_buy_tao (SubnetExcessTao), tao_reservoir and alpha_reservoir
      (Swap.BalancerTaoReservoir, Swap.BalancerAlphaReservoir), mechanism (SubnetMechanism), miner_burned
      (MinerBurned, U96F32), emission_weights (SubnetEmissionWeights, a tuple, or None when absent) and
      refund_block (TaoInRefundDeploymentBlock, a global value).
    netuid picks the site's alpha_out patch; chosen = the run's choices ({setting: value}; the defaults
    when None); weighted_root = R w of the site's root_prop (root_weight); gated = whether the Python
    program has a gate factor for this subnet (demand_shares): without one, gate and gate_bits are left
    out of the observed group."""
    chosen = DEFAULT_CHOICES if chosen is None else chosen
    tao, a_in, a_out, burned = raw["tao_in"], raw["alpha_in"], raw["alpha_out"], raw["alpha_burned"]
    protocol, quote = raw["alpha_protocol"], raw["quote"]
    inputs = legacy_inputs(netuid, raw, chosen, weighted_root)
    held = inputs["alpha_held"]
    site = site_metrics(tao_in=tao, alpha_in=a_in, alpha_out=inputs["alpha_out"], alpha_held=held,
                        alpha_burned=inputs["alpha_burned"], alpha_protocol=protocol, weight=(quote, PERQUINTILL),
                        registered_at=raw["registered_at"], refund_block=raw["refund_block"],
                        miner_burned=raw["miner_burned"] / FRAC32, miner_slot=inputs["miner_share"], unit=RAO)
    if inputs["root_prop"] is None:
        site["undefined"]["root_prop"] = ROOT_ZERO
    spot_bits = spot(raw["mechanism"], tao, a_in, quote)

    def defined(key):
        return None if key in site["undefined"] else site[key]

    legacy = {
        "price": site["price"],
        "trading_price": spot_bits / FRAC64,
        "low_price": site["low_price"],
        "tao_in": tao / RAO,
        "alpha_in": a_in / RAO,
        "alpha_out": inputs["alpha_out"] / RAO,
        "alpha_held": 0.0 if "alpha_held" in site["undefined"] else held / RAO,
        "alpha_burned": inputs["alpha_burned"] / RAO,
        "alpha_ratio": site["alpha_ratio"],
        "tao_locked": site["tao_locked"],
        "tao_dereg_excess": site["tao_dereg_excess"],
        "liq_price": site["liq_price"],
        "root_prop": 0.0 if inputs["root_prop"] is None else inputs["root_prop"],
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
        "alpha_out_unburned": (a_out - burned) / RAO,
        "alpha_burned_counter": burned / RAO,
        "root_prop_stored": raw["root_prop_bits"] / FRAC32,
        "burn_share": own_miner_share(raw["emission_weights"]) * (raw["miner_burned"] / FRAC32),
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
    return ({k: legacy[k] for k in LEGACY_KEYS},
            {k: observed.get(k) for k in OBSERVED_KEYS if gated or k not in GATE_KEYS}, site["undefined"])
