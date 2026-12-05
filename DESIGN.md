# Part 3 (native) design

**Premise (owner):** "a solution based on try-runtime or similar that transforms Part 2's external
logic into an approach (almost) embedded into the runtime, to reduce latency and ensure the exact
chain logic is followed." Judged on accuracy, update frequency, and **ease of merging subtensor
upgrades**.

**Approach:** run the *actual* subtensor v498 runtime over the node's state, not a re-port.
- Our crate is a **member of the subtensor workspace** (inherits its patched polkadot-sdk fork
  @ `cacb4310f20c7cac83eb3ccd8ed5a5ad4212608a`, substrate-fixed, safe-bigmath), so it links the real
  pallets and the real `node-subtensor-runtime::Runtime` Config.
- **State** comes from the live node through a small **lazy `Externalities`** (the same role
  `frame-remote-externalities` plays for `try-runtime`, hand-rolled here so the tool needs no
  `sp-state-machine` / remote-externalities tooling - just `ureq` + the runtime). It implements
  `sp_externalities::Externalities` directly against the archive node's JSON-RPC at a fixed block
  hash: `storage` / `next_storage_key` / `clear_prefix` resolve on access
  (`state_getStorage`, `state_getKeysPaged`, batched `state_queryStorageAt`), writes land in an
  in-memory overlay, and a prefetched seed can be loaded up-front. In practice the per-block coinbase
  touches only the per-subnet emission maps, the Swap pool and the registration-price family, so a
  tiny (~5k-key) seed makes `block_step` run with no per-key fetches during execution.
- **Execution:** inside those externalities we set the block number and call the runtime's own
  `pallet_subtensor::Pallet::<Runtime>::block_step()` (which runs `run_coinbase`, the gate, chain
  buys, eTAO, gamma, the balancer injection, moving-price EMA). No logic is written a second time, so
  a subtensor upgrade is a version bump of the dependency, not a re-port - directly the "ease of
  merging upgrades" the owner scores.
- **Verify:** after `block_step` from end-of-(N-1) state, read `SubnetTaoInEmission` /
  `SubnetAlphaInEmission` / `SubnetAlphaOutEmission` / `SubnetExcessTao` / `SubnetMovingPrice` and
  compare with what the chain recorded at N. Being the runtime's own code, this is exact by
  construction (0 rao), the native counterpart to Part 2's `verify`.
- **Output:** the same schema as Part 2 (SCHEMA.md), one JSON/CSV per block.
- **Forecast:** iterate `block_step` forward over the snapshot with trading excluded and the actors
  kept live (oracle held, validator weights held, root selling per the chain rule, registrations
  off) - the same actors model as Part 2 (docs/ACTORS.md), here enforced by replaying the runtime.

**Build:** native only (`SKIP_WASM_BUILD=1`), as a member of the subtensor workspace so it reuses
the workspace's dependency build; the full cold build of the runtime is the usual multi-minute
substrate compile, after which a change to this crate relinks in well under a minute. Verified on
the build host against the live chain's recorded state (see README). It connects only to the RPC
URL passed on the command line (the node at `:9944` in production); nothing else leaves the host.

## Status (what is built vs. designed)

- **Built and verified:** the workspace-member crate, the lazy `Externalities`, and the per-block
  `block_step` + emission read-back. Verified **0 rao on all 132 subnets** at block 9,647,941 for
  all five recorded fields (see README). This is the exact, runtime-driven core.
- **Built:** the full current-block Part-2 document - spot `price` (via the swap pallet's own
  `current_price()`), `moving_price`, pool state, the four emission fields, `mechanism`,
  `eligible` - computed from the post-`block_step` state. Emission verified 0 rao (above); the price
  and state are the runtime's own values.
- **Built, but demonstrable only on a full node:** the forward forecast
  (`... <N> <seed> "7200,50400,201600"` iterates `block_step` forward and reports
  `yield_1d/1w/4w` + `price_1d/1w/4w` from the runtime's own evolution, no trading). Over long
  horizons `block_step` reads each subnet's epoch state (weights/bonds/stake) and advances through
  many epoch boundaries - trivial against a full/archive node at `:9944`, but impractical against a
  rate-limited *public* archive with a partial lazy seed, which is why the shipped verification runs
  one block. The multi-week projection is intended to run in production against the node, where the
  state is complete and unthrottled. (A float projection like Part 2's `simulate_fast` remains an
  option for a cheap approximate horizon without a full replay.)
