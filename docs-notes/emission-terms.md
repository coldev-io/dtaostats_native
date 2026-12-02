# Emission terms of block H+1

## What the step gives

The step mode writes `s3-terms-<label>.json` (write-once) beside its candidate. The loop's reader, `tools/loop/terms.py`, puts three keys into each row's `observed` group, in the Python program's form:

- `tao_emission` and `tao_emission_rao`: the subnet's TAO emission in the block-start hook of H+1.
- `etao`: the split of the subnet's alpha_out in that hook. The parts are `burn`, `recycle`, `owner`, `validator` (the whole slot, before root's part), `miner` and `gamma`. Each is in alpha, then again in rao as `<part>_rao`.

A subnet outside the emit set gets nothing from the hook, so every one of its values is 0.

## How the values are made

The values come only from the runtime's own public functions, run on the seed state at block H+1. The block is set up by `System::initialize`, as the step does it. Everything runs inside a storage transaction that is rolled back before the step, with the runtime log off, so the step, its log and its candidate do not change.

- **TAO emission.** The block emission comes from `get_block_emission`, the emit set from `get_subnets_to_emit_to`, and the emissions map from `get_subnet_block_emissions`. Each subnet's entry is floored to rao.
- **Alpha split.** `alpha_out` comes from `get_subnet_terms`. It is multiplied by `emission_weight_to_fixed` of each slot of the subnet's emission weights (the slot getters), and of its `SubnetGammaEmission` shares summed. Each result is floored to rao.

## Checks

After the step, the step compares its values with the hook it replays. A value it cannot check is never written as a number: it is null in the file, with its reason, and the loop copies that reason to `meta.native_null_reasons.observed`.

- **The hook's debug lines.** Three of them must equal the same lines made from these values:
  - "Running coinbase for block ... with block emission ...";
  - "Subnets to emit to";
  - "Subnet emissions".
  If any line fails, every value in the file is null.
- **alpha_out.** Each emit-set subnet's floored `alpha_out` must equal `SubnetAlphaOutEmission` after the step. If one fails, that subnet's `etao` is null.

## Cost

Measured with the step on the golden-2 seed, 3 runs, by the step's own clock: the terms take 0.007 to 0.014 s before the step, and 0.010 to 0.015 s to check and write after it, so about 0.02 to 0.03 s a block. The whole step took 0.19 to 0.24 s, against 0.21 to 0.22 s for the binary without the terms: the difference is within run-to-run noise.

## The four keys that stay null

`emission_share`, `emission_share_bits`, `gate` and `gate_bits` stay null, each with its reason.

- **Why no public function gives them.**
  - The share the hook uses is a U64F64 made by `get_shares`, and the gate factor is made inside `apply_emission_gate` (with `safe_pow` and the bar refresh). All of these are private to the subtensor crate (`pub(crate)` or private).
  - The gate factor is never stored, and never logged per subnet.
  - `get_subnet_block_emissions` returns only the emission: the block emission times the share, cut to 32 fraction bits. The 64-bit share cannot be recovered exactly from it.
  - The share after the disabled-subnet redistribution is a local value of that function.
- **What giving them would take.** Copying that private code into this repo, with checks that catch it drifting at a runtime bump. That copy is not made here.
