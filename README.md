# dtaostats runtime simulation

Coldev Part 3: a Python-model-independent simulation that executes the **on-chain Subtensor Wasm** on a local fork using [Chopsticks](https://github.com/AcalaNetwork/chopsticks). No upstream runtime patch or Rust build is required. Block hooks, epochs, protocol swaps, gamma conversion, scheduled operations, basket accounting, and runtime integer arithmetic are handled by the actual runtime rather than reimplemented externally.

## Run

Node **24+**:

```bash
npm ci --ignore-scripts
npm test
node src/main.mjs --block 9671240 --blocks 360
```

Docker:

```bash
docker compose run --build --rm simulator
```

Compose creates cache/output volumes with the container user's ownership. If using host bind mounts instead, make those directories writable by container UID 1000 or override the container user to match the host.

Use `--endpoint https://your-archive-rpc` or `SUBTENSOR_ENDPOINT`. The default is the public Finney archive. The default forecast is **360 actual blocks**, not a claimed four-week benchmark. `--blocks 201600` requests 28 days; its complete execution is required before such a forecast is published. There are no height jumps or skipped intervening hooks. Cold full-state execution can be much slower than the Python aggregate model; a nearby owned archive node and a warmed cache are recommended.

For a cold network-wide run, `--warm-neurons` batches neuron ownership and common stake reads before execution. It changes only the read cache, not fork state. It trades a larger initial download for fewer sequential RPC requests during epochs. Keep the same cache for repeated forecasts from that source block. Cache entries are always scoped by source hash; they are never carried to a different block as if unchanged.

Output files:

- `snapshot.json`: initial aggregate state and raw storage at the selected source hash.
- `final-state.json`: aggregate state after the requested number of actual runtime blocks.
- `dtaostats.json`: legacy-compatible metric rows with `_meta` provenance and forecast prices.

`--block` accepts a height or hash; omission chooses the finalized head. `--cache cache/rpc.json` retains source reads and negative lookups across runs. Requests are read-only, state is pinned to source hashes, on-demand reads are coalesced, and multi-key map rows are prefetched in bounded pages. The RPC provider explicitly refuses transaction submission. The runner checks that **every** requested block advances; a library-logged failure cannot be mistaken for success. Partial runs never publish a completed forecast.

## Scenario and accuracy boundary

The fork starts from the actual on-chain code and state. No balances, rewards, authorities, or weights are rewritten. Timestamp inherents are created by Chopsticks. No discretionary transactions, new oracle updates, drand feeds, or queued cross-chain messages are injected; existing on-chain scheduled calls and hooks still execute. Signature mocking is disabled.

Runtimes 497 and 498 import custom BLS host functions that Chopsticks does not implement. The executor permits these imports at instantiation; **calling an unresolved function traps**. It does not substitute a successful BLS result. A state whose execution needs an unsupported host call must fail and requires extending the executor. The runner does not claim that every possible Subtensor state is supported.

The executed Wasm SHA-256, source block/hash, genesis hash, spec version, final block/hash, requested horizon, elapsed time and RPC statistics are included in output. The fork follows the starting runtime and any upgrades already scheduled in its state; no unknown future release is injected.

The aggregate extractor supports audited runtimes **497 and 498** using version-specific schemas in `src/runtime-497.json` and `src/runtime-498.json`. Unknown versions fail before storage decoding. For a new version, review storage names, types/defaults and getter definitions, add a versioned schema and fixtures, and run parity checks. This is a small explicit compatibility surface; there is no long-lived chain fork to merge.

For actual reference-position returns, supply `--positions positions.json`. The file is an array of `{ "netuid": 72, "hotkey": "PUBLIC_SS58_OR_HEX", "coldkey": "PUBLIC_SS58_OR_HEX" }` records, at most one per subnet. The runner invokes `StakeInfoRuntimeApi_get_stake_info_for_hotkey_coldkey_netuid` inside the Wasm at both endpoints. It retains exact stake amounts as base-unit strings, then computes position growth and combined price return. Zero initial stake produces no invented yield. Existing direct owner/miner deposits or scheduled transfers into a selected position are included, so choose an ordinary delegator position to observe passive stake growth.

**Runtime state transitions and analytical display metrics are separate.** Current balances and final price come from executed state. Full-holder liquidation metrics use analytical weighted-pool formulas and omit order, fee, lock and dissolution effects. `tao_dereg_excess` is unavailable. Individual staking yields and combined wallet returns are `null` unless reference positions are supplied; aggregate stake changes alone cannot establish a passive wallet's return. The Python entry supplies a labeled representative-stake estimate.

The output can be opened directly in the Part 1 frontend. For a numerical comparison of Python model versus runtime results, use the Part 2 `tools/compare_runtime.py` command against this runner's two state files.

## Verification and submission

`npm test` checks storage key compatibility, malformed decoding, data units and read-only RPC behavior. Full-runtime smoke tests use a fixed real block and verify block advancement. End-to-end results and measured limits are recorded in `VALIDATION.md`; no four-week speed claim should be inferred from a short smoke run.

The public hotkey is in `coldev.json`. Preserve `LICENSE`, run `python3 tools/preflight.py`, then commit the final files and use the SDK-compatible `submit_work.py` in a compatible SDK environment to commit the exact 40-character hash before block **9680000**. Verify finalization and readback. After the on-chain commitment, publish the code and PR no later than 24 hours after the deadline, then keep the PR unchanged until evaluation. This repository performs no live-chain registration, signing or submission during simulation.

The original submission script is retained in `tools/upstream_submit_work.py`. The compatible `submit_work.py` preserves its UTF-8 Raw40 payload and whitelist, adds an offline `--dry-run`, checks a clean exact-HEAD checkout, waits for finalization and verifies the stored hash and commitment block. Install `requirements-submit.lock` in a separate Python 3.12 environment. The Raw40 call was successfully encoded against live Finney metadata. Live submission is a separate, explicit signing command; the application and tests never submit transactions.
