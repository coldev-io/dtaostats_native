# dtaostats-native (Part 3)

A native replacement for Part 2's emission logic: instead of re-implementing the coinbase, this
tool runs the **actual subtensor runtime** over the node's state and reads what it produces. It is a
member of the subtensor workspace, so it links the real `node-subtensor-runtime::Runtime` and calls
the pallet's own `block_step()`. See [DESIGN.md](DESIGN.md) for the full rationale.

## What it does

Given an archive RPC endpoint and a block height `N`, it:

1. Backs a lightweight **lazy `Externalities`** with the node's storage at the end of block `N-1`
   (fetch-on-access over JSON-RPC; an optional prefetched seed avoids per-key round-trips).
2. Sets the block number to `N` and calls
   `pallet_subtensor::Pallet::<Runtime>::block_step()` - the real coinbase (emission gate, chain
   buys, eTAO split, gamma, balancer injection, moving-price EMA).
3. Reads back `SubnetTaoInEmission` / `SubnetAlphaInEmission` / `SubnetAlphaOutEmission` /
   `SubnetExcessTao` / `SubnetMovingPrice` per subnet and emits them as JSON.

Because the engine *is* the chain's code, the result is exact by construction.

## Verification (0 rao)

Run from end-of-`9647940` state, `block_step` for `9647941` reproduces the chain-recorded emissions
**exactly on all 132 subnets**:

| field | match |
|---|---|
| `SubnetTaoInEmission`    | 132 / 132 (0 rao) |
| `SubnetAlphaInEmission`  | 132 / 132 (0 rao) |
| `SubnetAlphaOutEmission` | 132 / 132 (0 rao) |
| `SubnetExcessTao`        | 132 / 132 (0 rao) |
| `SubnetMovingPrice`      | 132 / 132 (0 rao) |

(Part 2's hand-port matched 4 of these to 0 rao with a <=1-ULP residual on `alpha_in`; the native
path closes that gap - it has no separate arithmetic to drift.)

## Build

This crate is a workspace member of the subtensor fork. From the subtensor checkout:

```bash
# place this crate at subtensor/dtaostats-native and add it to the workspace `members`
SKIP_WASM_BUILD=1 cargo build -p dtaostats-native --release
```

`SKIP_WASM_BUILD=1` builds the native runtime only (no wasm artifact is needed to call `block_step`).

## Run

```bash
# against a full/archive node (no rate limits -> no seed needed)
dtaostats-native <rpc_url> <hash_of_N-1> <N>

# against a public archive, with a prefetched seed of the coinbase-relevant storage
dtaostats-native <rpc_url> <hash_of_N-1> <N> seed.tsv
```

Output is a JSON array of `{nu, tao_in, alpha_in, alpha_out, excess, moving}`.

## How it maps to the scoring criteria

- **Accuracy** - exact (0 rao above); it runs the chain's own code, not a model of it.
- **Update frequency** - one `block_step` per block; against the node's own endpoint the
  coinbase-relevant state is small, so a document is produced in well under a block time.
- **Ease of merging subtensor upgrades** - the coinbase logic lives in the pallet dependency. A
  runtime upgrade is a version bump of `node-subtensor-runtime` / `pallet-subtensor`; there is no
  second implementation to re-derive.
