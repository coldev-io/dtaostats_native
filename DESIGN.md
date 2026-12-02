# Design

## Goal

The Python backend of this project (dtaostats_python) re-implements the chain logic
behind every dtaostats metric (its DESIGN.md, section "Metrics", maps each metric to the
subtensor code it follows). That works,
but every subtensor release can silently change what the chain does, and the Python
model has to be kept in step by hand. This tool removes the re-implementation: it runs
the deployed runtime itself.

## Why try-runtime style

`try-runtime` loads live state into `TestExternalities` (through
`frame-remote-externalities`) and calls into a runtime compiled natively. We use exactly
that machinery, as a library:

| need | how |
| --- | --- |
| exact chain logic | the runtime crate of the deployed tag is a dependency; spec version checked against the chain at startup and on every import round |
| current metrics | runtime storage items and getters (`get_subnets_to_emit_to`, `get_root_emission_share`, `get_moving_alpha_price`, `get_block_emission_for_issuance`, ...); "what if all holders sold" = a real swap through `swap_alpha_for_tao` inside `with_transaction` + rollback |
| low latency | `serve` keeps the full state in memory and imports each finalized block with `Executive::execute_block` (0.1-0.3 s), instead of re-reading state over RPC |
| proof of exactness | `execute_block` asserts that state root, digest and extrinsics root equal the header's; one mismatch and the tool stops |
| forecast | the runtime produces empty blocks (`initialize_block`, timestamp inherent, `finalize_block`), all hooks included |
| no wasm executor | the runtime is linked natively (`SKIP_WASM_BUILD=1`), no wasm build, no executor |

Not chosen:

* *Driving `try-runtime-cli`*: it is a CLI around the same library, with no hook to
  compute metrics or to follow blocks.
* *Executing the on-chain wasm*: would make a runtime upgrade transparent (the `:code`
  in state is used), but needs `sc-executor`, host functions, and calling into the
  runtime only through runtime APIs, which do not expose what the metrics need.
  Linking the release crate gives typed access to every storage item and pallet
  function; the price is one rebuild per release, automated below.
* *Patching subtensor*: not needed. The tool uses only public items of the release.

## How it fits together

```
node (RPC) --state, once--> chain.rs (remote-externalities, snapshot cache)
           --block bodies--> follow.rs: Executive::execute_block, root check
                                  |
                 +----------------+------------------+
                 |                                   |
          metrics.rs (every block)          flat.rs copy -> sim.rs, 3 threads
          runtime getters, rolled-back      empty blocks, 28 days, sell scenarios
          swaps                                      |
                 +----------------+------------------+
                                  |
                        report.rs: dtaostats.json / .csv (atomic writes)
```

### Loading state

`chain.rs` builds the storage plan from the runtime's own `storage_info()`: every map
prefix and every storage value of every pallet (values are fetched as keys, because a
prefix scan never returns the value stored at exactly its prefix). `report` can skip a
few big items the hooks never read (EVM/contract code and storage, per-coldkey stake
shares, RPC-only history): 2.9 M instead of 3.56 M keys. `serve` and `verify` fetch
everything, because real blocks may touch any key. A fetched state is cached as a
snapshot file (raw trie nodes, 1.0 GB, loads in ~8 s); only the newest one per kind is
kept.

### Following

For every new finalized block: fetch the body (`chain_getBlock`), drop the author's seal
from the digest (the node does the same before import), `Executive::execute_block`,
commit. After the batch, `metrics::collect` and the output files are rewritten. If the
chain's spec version differs from the embedded one, the tool exits with the command to
run (`bump_subtensor.py`). On restart, a cached full state at most 1500 blocks old is
caught up by importing blocks (a lite node keeps the last 2000 bodies), else refetched.

One subtlety: wallets sign with `CheckMetadataHash` enabled, which puts the hash of the
runtime metadata into the signed payload. The extension takes the hash from the
`RUNTIME_METADATA_HASH` variable at compile time, set only by the wasm builder. Without
it, the first wallet-signed transfer fails with `CannotLookup`. `metadata_hash.rs`
computes the hash from the native runtime's metadata exactly like
`substrate-wasm-builder` (RFC-78, `TAO`, 9 decimals); the bump script writes it into
`.cargo/config.toml`, a test checks the compiled value, and `serve`/`verify` refuse to
start on a mismatch.

### Measuring

Every number is read through the runtime. Pool questions are answered by the swap
pallet: `tao_locked`/`low_price` sell all alpha held except protocol alpha (never sold),
`tao_dereg_excess` and `eq_price` bisect over rolled-back purchases (or sales) for the
point where the spot price meets the liquidation price, `takeover_tao` bisects for the
TAO that buys the takeover amount. The definitions are those of the Python backend (its DESIGN.md, "Metrics");
the code paths are named in comments next to each.

### Forecasting

`sim.rs` produces blocks with only the timestamp inherent; every hook of every pallet
runs as on chain. Three scenarios run in parallel threads on one shared copy of the
state:

| scenario | used for | what is sold |
| --- | --- | --- |
| hold | `*_no_root_sell` | nothing: root dividends stay in the beta baskets, as the chain does by itself |
| root sells | `yield_per_*`, `price_drop_*`, `net_yield_per_4week`, `locked_increase_per_block` | each root dividend credited to a basket (the escrow stake on the validator's hotkey) is taken out and sold on its subnet, every 10 blocks |
| root and miners sell | `est_yield_per_4week`, `yield_4wpct` | additionally, after every epoch, each miner unstakes what it just earned (`unstake_from_subnet`, the `remove_stake` path) |

What empty blocks lack is the validators' `set_weights`: after `ActivityCutoff` (5000
blocks on most subnets) every validator would count as inactive and the epoch would
pay a completely different set of neurons (on sn119 the dividends grew 400-fold at
block +5000 in a first version). So in every scenario the neurons that were active at
the start keep their weights and their cadence: before each block their `LastUpdate`
is moved forward so its age stays what it was (`WeightSetters` in `sim.rs`).

Yields are measured, not modelled: the stake-weighted growth of the alpha value of one
share of the hotkeys that earned dividends at the last epoch (`TotalHotkeyAlpha /
TotalHotkeySharesV2`). This includes compounding, validator takes, child/parent splits
and anything else the epoch does.

#### Publishing: horizons as they complete, overlapping runs

A 28-day run takes hours (Timings), however fast a block gets: it is 201,600 blocks of
the chain's own work, one after the other. Two things keep the columns fresh anyway:

* **Each horizon is published when it is ready.** The three scenario threads report
  every checkpoint (1, 7, 28 days); once all three have passed one, its columns are
  written. The 1-day columns appear ~8 minutes after a run starts, the 1-week columns
  after ~51 minutes, the 4-week ones after ~3 hours. `meta.forecast_from_block` gives, per horizon, the block it was
  simulated from (`null` while pending).
* **Runs overlap.** `serve` starts a new run every `DTAOSTATS_FORECAST_EVERY` minutes
  (60) from the newest imported state, up to `DTAOSTATS_FORECAST_JOBS` (4) at a time. Each
  run takes 3 cores. With 3-4 runs in flight every horizon, the 4-week one
  included, is replaced hourly; each value is then at most one run old.
  `meta.forecast_running_from_blocks` lists the runs in flight. A horizon is never
  replaced by one simulated from an older state.

The published forecast is saved next to the state cache and reloaded on restart if
less than a day old. So a restart shows the previous forecast at once, not hours of
`null`. RPC errors (node restarted, connection lost) are retried with a backoff of 2 s
to 60 s; the forecast runs, which work on their own copy of the state, carry on.

Tested with `serve --days 1 --forecast-every 4 --forecast-jobs 2` against a lite node:
first output 2 min 20 s after start (full state fetch), the 1-day horizon of the first
run published after 482 s and then every ~4 minutes from newer states; after a
restart, current metrics and the saved forecast were written within 14 s; with the node
stopped for 45 s, `serve` retried, resumed importing, and the run in flight published
its horizon on time.

Shared prefixes were considered: the scenarios diverge at the first root sale
(block 10) and the first miner sale (first epoch), so sharing their common start
would save under 0.2 % of a run.

#### Flat state backend

Profiling the simulation on `TestExternalities` (trie backend) showed half the time in
trie lookups and per-block storage-root computation (`System::finalize` and frontier's
`IntermediateStateRoot` both compute the root). A forecast needs values, not proofs.
`flat.rs` implements `sp_state_machine::Backend` over a `BTreeMap` (plus a per-scenario
delta map) and runs the runtime through the same `sp_state_machine::Ext` (overlay,
storage transactions, iteration). Roots are reported as zero. The test
`flat_backend_matches_trie_backend` checks that 800 blocks on both backends leave
identical pallet storage.

## Timings

Measured on a 32 vCPU AMD EPYC (Milan) machine with 125 GB RAM, finney block ~9.63 M.

| step | time |
| --- | --- |
| first build, native (cold cargo cache, incl. git checkouts) | 12 min |
| `docker compose build` from scratch (official rust image) | 3 min 44 s compile, 179 MB image |
| rebuild after a change in this crate | 1 min |
| full state fetch from a local lite node (3.56 M keys) | 2 min 39 s |
| snapshot load (full state) | 7-9 s |
| current metrics, 128 subnets | 3-5 s |
| import of one real block incl. root check | 110-330 ms, typ. 200 ms |
| catch-up of 246 blocks from a cached state | 70 s |
| copy of the state for the forecast | 6 s |
| simulated block, trie backend | 110 ms (init 85, finalize 22.5, commit 2.6) |
| simulated block, flat backend | 55 ms (init 52, finalize 0.3, commit 2) |
| forecast, 1 day, 3 scenarios in parallel (flat backend) | 634 s (hold 520 s, root sells 576 s, root+miners 634 s) |
| forecast, 28 days | ~4.9 h, extrapolated from the 1-day run (not yet run end to end) |

What remains in a simulated block is the runtime's own work: about half of it is the
balancer's fixed-point power function (`safe_bigmath` `ln`/`exp`) in the coinbase chain
buys and in the basket flush quotes, i.e. code that must run for the result to be the
chain's. Update frequency is therefore: current metrics every block (one block of
latency), forecast columns refreshed every few hours (`meta.simulation_from_block`).

Memory: ~2.5 GB resident for the full state, ~3 GB while a forecast runs.

## Merging subtensor upgrades

The crate depends on the release by tag; `scripts/bump_subtensor.py vNNN` derives
everything else from the release's own files:

1. the `tag`/`rev` pins in `Cargo.toml` (subtensor and its polkadot-sdk fork);
2. `.cargo/config.toml` from the release's `[patch]` tables (vendored crates become git
   patches on the same tag; node-only patches are dropped, and patches cargo reports as
   unused for this crate graph are pruned);
3. `Cargo.lock` seeded from the release's lock, so shared crates resolve to the versions
   the deployed runtime was built with;
4. build, compute and write `RUNTIME_METADATA_HASH`, rebuild, test.

No hand-maintained list of storage items or patches exists: the scrape plan comes from
the runtime's `storage_info()`. Code changes are needed only if a pallet renames an item
or getter this tool reads; the compiler points at each one. Timing: a release bump
costs one cold-ish build (~12 min on 32 cores).

When the chain upgrades before the tool does, `serve` stops with "chain runs
spec_version N, this build embeds 497: run `python3 scripts/bump_subtensor.py vN`".

## Accuracy

### Current metrics against the Python backend (same block)

`scripts/compare.py` on both outputs, 128 subnets, at blocks 9630369 and 9630693:

| keys | agreement |
| --- | --- |
| price, tao_in, alpha_in, alpha_out, alpha_held, alpha_burned, alpha_ratio, alpha_staked, alpha_protocol, alpha_pending, alpha_burned_counter, root_prop, burnpct, moving_price, balancer_weight_tao, emission columns and shares, dividend_stake, validator_take, dereg_rank, immune, owner, ... (45 keys) | identical |
| trading_price, liq_price, takeover_alpha | ≤ 6e-16 relative |
| tao_locked, low_price, eq_price, tao_dereg_excess, takeover_tao | ≤ 3e-11 (the Python backend uses closed-form balancer math, we run the swap pallet) |
| root_share (and yield_per_year through it) | median 2e-9, worst 2e-6 (sn130): we take the chain's U96F32 result, the Python backend recomputes it in float |
| summary scalars, dereg_next | identical except root_selling_per_block (2e-9, root_share) |

Two independent implementations agree, so the Python backend's comparison against dtaostats.io
(its DESIGN.md, "Accuracy against dtaostats.io") carries over unchanged.

### Current metrics against dtaostats.io (same block, 9630693)

| keys | agreement |
| --- | --- |
| price, tao_in, alpha_in | identical, 128/128 |
| trading_price, liq_price | ≤ 4e-15 relative |
| tao_dereg_excess | within 0.01 τ on all 104 subnets with the old dissolution rule; 0 = 0 on 19 of the other 24 |
| alpha_out | identical on 63 subnets; the original adds a fixed per-netuid offset (2,003 / 4,950 / 17,473 α) that the chain already applied once (the Python backend's DESIGN.md explains it) |
| alpha_held, tao_locked, low_price | median 1.5e-4 / 8e-5: we count pending alpha as held |

The same pattern, subnet for subnet, as the Python backend found at block 9630140.

### Forecast against Part 2 (1 day from block 9630693)

Part 2 integrates the same chain logic in Python with 20-block steps; here the runtime
executes every block. Both from the same state:

| key | agreement |
| --- | --- |
| `yield_per_day` | median ratio 1.000 (p10 0.993, p90 1.000); median difference 0.0001 pp. Largest: sn58 0.52 % vs 0.17 %, sn120 0.21 % vs 0.09 % (subnets whose epoch result moves within the day) |
| `price_drop_one_day` | median ratio 0.83 (p10 0.79, p90 1.08); median difference 0.009 pp. Largest on young, thin subnets (sn78 22.5 % vs 36.0 %, sn35 20.6 % vs 26.9 %) |
| `locked_increase_per_block` | -0.0281 vs -0.0275 τ |

The price drops are smaller here mainly because root dividends reach the market only
when the chain credits them: they accrue until the subnet's epoch, are queued as basket
deposits, and the basket flush processes one validator hotkey per block
(`PendingBasketFlushCursor`). Part 2 sells each block's root dividends at accrual, so
within one day it has sold more of them. The 7- and 28-day columns follow the
same mechanics; a full 28-day comparison is a 5-hour run (see Timings).

### Against the chain

Every block imported by `serve`/`verify` is checked bit for bit against the chain's state
root; 60 consecutive finney blocks (9630370-9630429, 6-35 extrinsics each) and the
blocks of a 15-minute `serve` run all reproduced.

## Known gaps

* The forecast refresh interval (hours) is bounded by the runtime's own per-block cost;
  see Timings.
* The takeover-simulation columns `TH` .. `underwater` use the Python backend's
  reconstruction of the original page's stylised model (arithmetic on the pool, not chain
  logic); the original's `F` and `gain*` columns are not reproduced by either backend.
* The root-sells scenario sells basket credits every 10 blocks rather than at each
  claim; real claims are user actions the chain does not schedule.
