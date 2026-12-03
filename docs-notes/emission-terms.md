# Emission terms of block H+1

## What the step gives

The step mode writes `s3-terms-<label>.json` (write-once) beside its candidate. The loop's reader, `tools/loop/terms.py`, puts eleven keys into each row's `observed` group, in the Python program's form:

- `tao_emission` and `tao_emission_rao`: the subnet's TAO emission in the block-start hook of H+1.
- `etao`: the split of the subnet's alpha_out in that hook. The parts are `burn`, `recycle`, `owner`, `validator` (the whole slot, before root's part), `miner` and `gamma`. Each is in alpha, then again in rao as `<part>_rao`.
- `yield_per_day`, `yield_per_week`, `yield_per_4week` and `yield_per_year`: the observed yields, in percent. They go after `alpha_burned_pct`, where the Python program puts them.
- `emission_share` and `emission_share_bits`: the subnet's share of the block emission, after the gate and the enable switch. The first is the U64F64 bits / 2^64; the second is the bits as a decimal string.
- `gate` and `gate_bits`: the subnet's Hill gate factor in the same form. A row the Python program writes without them (the hook gates nothing there) has neither key, as in the Python program; the terms file itself has a null gate there, with the reason.

A subnet outside the emit set gets nothing from the hook, so every one of its values is 0, and so are its yields and its share. It has no gate factor.

## How the values are made

The values come only from the runtime's own public functions, run on the seed state at block H+1. The block is set up by `System::initialize`, as the step does it. Everything runs inside a storage transaction that is rolled back before the step, with the runtime log off, so the step, its log and its candidate do not change.

- **TAO emission.** The block emission comes from `get_block_emission`, the emit set from `get_subnets_to_emit_to`, and the emissions map from `get_subnet_block_emissions`. Each subnet's entry is floored to rao.
- **Alpha split.** `alpha_out` comes from `get_subnet_terms`. It is multiplied by `emission_weight_to_fixed` of each slot of the subnet's emission weights (the slot getters), and of its `SubnetGammaEmission` shares summed. Each result is floored to rao.
- **The yields.** Each is `100 x 7200 x a x days / S0`, with days 1, 7, 28 and 365.25. This is the formula the Python program's README gives (its Data section). Each yield is computed from `a` and `S0` on its own, with Python integers, so the day, week and 4-week values are the exact quotient rounded once. Taking the week as 7 times the day's float gives another last bit on some rows.
  - `a` (`validator_pending_rao` in the file) is the validator alpha that the hook adds to `PendingValidatorEmission`: the validator slot less root's part, floored. The step gets it by running the hook's own public `emit_to_subnets` on the same state, after the values above, in the same rolled-back transaction. It passes the block's credit and `get_network_root_sell_flag`, then reads `PendingValidatorEmission` after it less before it.
  - `S0` (`stake_base_rao`) is the staked alpha base at H, read from the seed state: `SubnetAlphaOut` less `SubnetProtocolAlpha`, `AlphaAssets.AlphaBurned`, the five pending amounts (`PendingOwnerCut`, `PendingServerEmission`, `PendingGammaEmission`, `PendingValidatorEmission`, `PendingRootAlphaDivs`), and the gamma the subnet has allotted to other subnets and not yet converted (its `UnconvertedGammaEmission`, summed over the targets).
  - On a row where `S0` is 0 or below, the four yields are null, and the reason names the rows.
  - The Python program's `YIELD_BASE` setting picks only which yields today's CSV columns carry. Its observed yields are these four at any setting.

## Checks

After the step, the step compares its values with the hook it replays. A value whose guard fails is never written as a number: it is null in the file, with its reason, and the loop copies that reason to `meta.native_null_reasons.observed`. No value is taken from a log line; the lines are only compared. Not every value has a guard of its own: the burn, recycle and gamma parts of `etao` have no hook line, so they are checked only through their base, `alpha_out`.

When a failure nulls a key (no file, a bad file, a failed guard, a panic), the loop logs one WARN line naming the keys, the first block and the reason. It logs it again only when the failing keys change, and one INFO line when the terms are whole again. A null that comes from the data (a row the hook does not gate, an S0 not above 0) logs nothing.

- **The hook's debug lines.** Three of them must equal the same lines made from these values:
  - "Running coinbase for block ... with block emission ...";
  - "Subnets to emit to";
  - "Subnet emissions".
  If any line fails, every value in the file is null.
- **alpha_out.** Each emit-set subnet's floored `alpha_out` must equal `SubnetAlphaOutEmission` after the step. If one fails, that subnet's `etao` is null.
- **The owner, validator and miner parts.** The hook logs `owner_cut_i`, `total_validator_alpha` and `pending_server_alpha` for each emit-set subnet, in the order of the emit set. Each must equal the same line made from our unfloored part.
  - If the number of lines is wrong, every `etao` is null.
  - If one subnet's lines differ, that subnet's `etao` is null.
- **a.** The hook logs `pending_validator_alpha: <U96F32>` once for each emit-set subnet, in the order of the emit set. The whole part of each line must equal that subnet's `a`.
  - If the number of lines is wrong, every `a` is null.
  - If one line differs, that subnet's `a` is null.
  - Either way, the yields on those rows are null with the same reason.
- **Golden blocks.** On both golden blocks every guard holds: 128 of 128 `alpha_out`, part and `a` lines are equal, and the only nulls are the gate's. The candidate pins do not move.
- **Pins.** `tests/golden.sh` pins the sha12 of the terms file on both golden blocks, so the values are checked with no outside file. It also pins the step's runtime log, which the terms leave as it was because they run with the log off.
- **The Python program's golden-2 file** (read in place, never copied). The four yields are equal on all 128 rows, along with the three keys above. The share and the gate are covered in the last section.

## Cost

Measured with the step on the golden-2 seed, 3 runs, by the step's own clock: the terms take 0.007 to 0.014 s before the step, and 0.010 to 0.015 s to check and write after it, so about 0.02 to 0.03 s a block. The whole step took 0.19 to 0.24 s, against 0.21 to 0.22 s for the binary without the terms: the difference is within run-to-run noise.

With `a` and `S0` added, one run on each golden seed took 0.039 to 0.043 s before the step and 0.010 to 0.012 s after it. The whole step took 0.185 to 0.188 s.

## The share and the gate: a port

No public runtime function gives the share or the gate factor:
- The share comes from `get_shares` (`pub(crate)`).
- The gate factor is made inside `apply_emission_gate` (`pub(crate)`), with `safe_pow` and the bar refresh. It is never stored or logged per subnet.
- `get_subnet_block_emissions` returns only the emission, cut to 32 fraction bits, so the 64-bit share cannot be recovered from it.

So `src/terms.rs` holds a line-for-line port of that code, `mod port`. It was ported from the pinned runtime source only, `pallets/subtensor/src/coinbase/subnet_emissions.rs`, and its doc comments give each function's lines there:
- `get_shares`;
- `get_shares_price_ema`;
- `scale_price_shares_by_miner_burn`;
- `maybe_update_emission_gate_bar`;
- `apply_emission_gate`;
- `safe_pow`;
- the enable switch of `get_subnet_block_emissions`;
- `FixedExt::safe_div` of `primitives/safe-math`.

The port reads storage only:
- It does not store the bar that `maybe_update_emission_gate_bar` would store. It returns it, and the gate takes it from there.
- The gate returns each subnet's factor as it gates the share.
- The port runs on the state at H+1 before `get_subnet_block_emissions`, which may store a new bar, inside the same rolled-back transaction.

Its guards:
- **The hook's shares line.** The hook logs `Subnet emission shares = {shares:?}` once per block: the gated shares, before the enable switch. The step captures it, and it must equal the same line made from the port's shares.
- **The emissions.** The block emission times each final share must give `get_subnet_block_emissions`' entry exactly, as the hook computes it.
- **Failures.** If either guard fails, or the port panics, both keys are null on every row, with the reason.

Because the gate is checked only through the gated shares, a factor wrong by the same ratio on every row would pass the line guard. The comparison with the Python program's file below is what pins the factor itself.

On the Python program's golden-2 file (read in place, never copied), the share is equal on all 128 rows and the gate on its 108 gated rows. On the other 20 rows neither program writes a gate key. A runtime bump that changes this code fails the line guard: the keys then go null with that reason until the port is redone.
