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
few big items the hooks never read (EVM/contract code and storage, RPC-only history):
3.2 M instead of 3.56 M keys (3 min and 4.8 GB peak resident from a local node, against
2 min 44 s and 4.5 GB before the fix below). `serve` and `verify` fetch
everything, because real blocks may touch any key. A fetched state is cached as a
snapshot file (raw trie nodes, 1.0 GB, loads in ~8 s); only the newest one per kind is
kept.

### Following

For every new finalized block: fetch the body (`chain_getBlock`), drop the author's seal
from the digest (the node does the same before import), `Executive::execute_block`,
commit. After the batch, `metrics::collect` and the output files are rewritten. Blocks
of a runtime other than the embedded one are never executed (Runtime upgrades, below).
On restart, a cached full state at most 1500 blocks old is caught up by importing blocks
(a lite node keeps the last 2000 bodies), else refetched; the output is not rewritten
until the import has passed the block it already shows.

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
  every horizon (`--horizons`, default 1, 7, 28 days; any list of blocks, minutes,
  hours, days or weeks, named as in the Python backend); once all three have passed
  one, its columns are written. The 1-day columns appear ~8 minutes after a run starts, the 1-week columns
  after ~51 minutes, the 4-week ones after ~3 hours. `meta.forecast_from_block` gives, per horizon, the block it was
  simulated from (`null` while pending).
* **Runs overlap.** `serve` starts a new run every `DTAOSTATS_FORECAST_EVERY` minutes
  (60) from the newest imported state, up to `DTAOSTATS_FORECAST_JOBS` at a time (default: as many as the cores allow,
  at most 4). Each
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
| `docker compose build` from scratch (official rust image) | 3 min 44 s compile, 179 MB image; 6 min 26 s on another box with 12 of its 32 cores busy |
| rebuild after a change in this crate | 1 min (thin LTO: 3.5 min) |
| full state fetch from a local lite node (3.56 M keys) | 2 min 20 s - 2 min 39 s |
| snapshot load (full state) | 7-9 s |
| current metrics, 128 subnets | 3-5 s |
| import of one real block incl. root check | 110-330 ms, typ. 200 ms |
| catch-up of 246 blocks from a cached state | 70 s |
| copy of the state for the forecast | 6 s |
| simulated block, trie backend | 110 ms (init 85, finalize 22.5, commit 2.6) |
| simulated block, flat backend | 52.6 ms (init 51.4, finalize 0.2, commit 1.0) |
| forecast, 1 day, 3 scenarios in parallel | 464 s (hold 370 s, root sells 422 s, root+miners 464 s) |
| forecast, 28 days, 3 scenarios in parallel | 3 h 03 min (hold 10,660 s, root sells 10,978 s, root+miners 9,331 s); 1 week after 51 min |

### Speed-up of the forecast

Profile of the simulated blocks (`perf`, 600 blocks from 9631100), by inclusive time:
the balancer's fixed-point power function (`safe_bigmath` `ln1p`/`exp_scaled`, used by
every swap and swap quote) 53 %; the basket flush 46 % (of which its
`try_realizable_tao_for_alpha` quotes 41 %); `run_coinbase` 41 % (its chain buys 16 %);
storage reads 20 % (hashing of keys 7 %); memory allocation 13 %. Nearly all of it is
the runtime's own arithmetic, which has to run for the result to be the chain's. What
was changed, each step measured on the same snapshot and the same machine:

| change | init per simulated block | 1 day, 3 scenarios | 28 days | output |
| --- | --- | --- | --- | --- |
| before (system allocator) | 69.5 ms | 692 s | 3 h 59 min | |
| fat LTO, 1 codegen unit | 62.3 ms | | | |
| mimalloc | 53.3 ms | | | |
| mimalloc + fat LTO | 49.7 ms | 548 s | | JSON and CSV byte-identical to before |
| mimalloc + thin LTO / + x86-64-v3 | 51.4 / 50.8 ms | | | |
| adopted: mimalloc + thin LTO, miners' sales batched | 51.4 ms | 464 s | 3 h 03 min | identical except `est_yield_per_4week` (median 0.003 pp, max 0.15 pp) |

The "before" and "after" 28-day runs ran at the same time on the same machine, so
they shared its memory bandwidth (and, for part of the "after" run, a test `serve` and a
build); the 1-day runs also ran next to a 28-day run. Before the change the 28-day time
had been extrapolated to 4.9 h. The two 28-day outputs are identical (to the 7
significant digits of the JSON) except `est_yield_per_4week`, the only column the
batched miner sales touch; the root sells scenario sold 15,439.9 τ in both. Thin LTO
was kept over fat LTO (3 % slower, half the build time) and over `x86-64-v3` (the image
should run on any x86-64). Tried and dropped: a hash map for the flat backend's point
reads (no gain: 68.3 vs 69.5 ms); sharing the scenarios' common prefix (they diverge
after 10 blocks, see above); per-subnet parallelism (subnets share the coinbase, the
TAO issuance and the root network inside one block, so they cannot be split). Skipping
hooks or blocks between epochs was not done: every block moves pool prices, moving
averages and the basket queue, so a skipped block would no longer be the chain's
result.

So a 28-day run stays a matter of hours, and freshness comes from publishing each
horizon as soon as it is reached and from overlapping runs (Forecasting, above): with
the defaults (a run every 60 minutes, at most 4 at a time) every horizon, the 4-week one
included, is replaced every hour. That needs 12 cores for the forecasts (Resources,
below).

Update frequency is therefore: current metrics every block (one block of latency); the
1-day columns ~8 minutes after a run starts, 1-week after ~51 minutes, 4-week after
~3 hours; a new run every hour, so each horizon is at most about an hour older than
that.

### Resources

One set of figures, used by README.md and the compose limits. Measured 2026-12-02 on the
32 vCPU box above, `serve --forecast-every 1 --forecast-jobs 4` against a local lite
node, so that 4 runs of 28 days started within 5 minutes and ran side by side to the
end (the worst case: with the default hourly starts the runs are at different stages).
Resident memory and CPU time sampled every minute (`ps`):

| time (runs started 07:27-07:30) | resident memory | CPU, cores |
| --- | --- | --- |
| 07:30, fourth run starting | 5.6 GiB | 10.3 |
| 07:52 | 5.8 GiB | 12.3 |
| 08:22 | 6.1 GiB | 12.3 |
| 09:22 | 6.5 GiB | 12.3 |
| 10:16, before the miner-sales scenarios finish | 7.0 GiB | 12.3 |
| 10:22 | 6.7 GiB | 8.3 |
| 10:42 | **7.5 GiB (peak)** | 8.3 |
| 10:45-10:50, runs done (11,931-12,035 s each), new runs starting | 6.6-7.0 GiB | 5-10 |

Over the 3 h 18 min from 07:29 to 10:47 the process used 11.7 cores on average, and
12.3 while all twelve scenario threads ran. It kept importing every block (1045 blocks, no lag warning). The
runs took 9 % longer than a single run (3 h 03 min) with the four of them, two backtests
and some builds sharing the machine's memory bandwidth. Following the chain alone
takes 2.5-3 GiB, so each 28-day run adds about 1.2 GiB by its end (its three scenarios'
changes to the shared state).

Other points:

* **Full-state fetch.** At start-up, when no cached state is less than 1500 blocks old,
  the fetch peaks at 5.8 GiB while the fetched pairs become a trie (container memory,
  `docker stats`). It then drops to about 3 GiB.
* **One 28-day `report`** peaks at 3.0 GB.
* **Compose limit.** The default `mem_limit: 10g` covers the 4-run peak (7.5 GiB) and the
  fetch peak, which never meets runs in flight. State is loaded only when the process
  starts (or resumes after a runtime upgrade); on RPC errors it reconnects and keeps the
  state it has. CPU follows
the runs: each scenario is one thread, so a run uses 3 cores and following the chain
less than one; `DTAOSTATS_FORECAST_JOBS=0` sizes the runs to the cores the container
gets (`available_parallelism`, which honours a `cpus` limit).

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

Dry run on a clean clone: `bump_subtensor.py v496 --no-build` rewrote the pins,
`.cargo/config.toml`, `Cargo.lock` and the compose node tag; `bump_subtensor.py v497` then
went back, built twice (metadata hash in between) and passed the tests, 6.5 minutes in
all with a warm cargo cache. The tree came back identical except one crate in
`Cargo.lock` (`scale-decode` 0.16.0, the release's version, instead of 0.16.2).

### Runtime upgrades

The chain can enact a new runtime before this tool is rebuilt. Block N runs on the
runtime stored in the state after N−1, so the block holding `set_code` is the last one
the old runtime executes. `serve` checks the spec version of every block before it
imports it and stops importing at the first block with another version. It then:

* keeps the last good output and marks it stale: `meta.stale = true`,
  `meta.stale_reason` ("chain runs spec_version 498, this build embeds 497"),
  `meta.stale_command` (`python3 scripts/bump_subtensor.py v498`, then
  `docker compose up -d --build`), `meta.stale_since` (unix time). Only the JSON is
  rewritten; numbers and the CSV stay as they were;
* stays up instead of exiting, so compose does not restart it in a loop. It checks
  the node's version every minute and repeats the error with the command every 10
  minutes. If the node goes back to the embedded version, it resumes;
* fails the health check: `dtaostats-native health` (the compose healthcheck) exits 1
  when the output is marked stale, or when its block is more than `--max-behind` blocks
  (default 50, 10 minutes) older than the clock, whatever the cause.

A restart on an upgraded chain checks the version first and loads no state. Before this
change, the process exited, compose restarted it, it reloaded the cached old state and
rewrote the JSON with an older block, and the healthcheck stayed green.

Drill (`scripts/upgrade_drill.py`: a proxy in front of the node that reports spec
version 498 from a given time on), on a 32 vCPU box against its lite node, 2026-12-02:

| step | observed |
| --- | --- |
| proxy switches to 498 at 07:25:51 | last import `#9632688` at 07:25:50 |
| 07:26:03 | `ERROR chain runs spec_version 498, this build embeds 497: output frozen at #9632688 and marked stale; run python3 scripts/bump_subtensor.py v498, then rebuild (docker compose up -d --build)` |
| `health --out out` | exit 1: `output frozen at #9632688: chain runs spec_version 498, this build embeds 497` |
| process | still running; JSON block 9632688, `stale: true`, CSV unchanged |
| restart `serve` against the 498 proxy | same error within 1 s, no state loaded, output still 9632688 and stale, health exit 1 |
| proxy back to 497 (07:28:08) | 07:31:10 `the node runs spec_version 497 again: resuming`; cached state #9632638 loaded; `output already at #9632688: next written once caught up past it`; first write #9632715 with `stale: false`; health ok |

No block older than the frozen one was written at any point.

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

### Forecast against the Python backend (28 days from block 9631100)

One end-to-end run of `report --days 28` from the full state at block 9631100 (3 h 03 min,
3.0 GB peak resident), against the Python backend at the same block (version 0c19b22,
`--json-extras`, 20-block steps, root dividends through the epoch and the basket flush).
128 subnets; ratio = native / Python, quantiles over subnets; "close" = within 5 % or
0.1 percentage points (pp); all keys in percent:

| key | median ratio (p10-p90) | close | within 1 pp | p90 abs. difference | largest differences (native vs Python) |
| --- | --- | --- | --- | --- | --- |
| `yield_per_day` | 1.000 (0.993-1.000) | | | | sn58 0.52 vs 0.17, sn120 0.22 vs 0.09 |
| `yield_per_week` | 0.998 (0.959-1.000) | | | | sn130 7.1 vs 9.7, sn58 3.6 vs 1.2 |
| `yield_per_4week` | 0.990 (0.862-1.000) | 102 | 109 | 2.2 pp | sn130 28.4 vs 65.2, sn78 12.6 vs 41.4, sn7 13.1 vs 29.0 |
| `net_yield_per_4week` | 1.004 (0.920-1.084) | 98 | 111 | 1.1 pp | sn76 -36.9 vs -49.0, sn58 14.3 vs 3.2 |
| `est_yield_per_4week` (= `yield_4wpct`) | 1.008 (0.693-1.393) | 44 | 91 | 5.5 pp | sn58 36.0 vs -33.0, sn122 -5.2 vs -38.5 |
| `price_drop_one_day` | 0.842 (0.798-1.053) | 105 | 119 | 0.56 pp | sn78 21.2 vs 17.9, sn130 10.3 vs 12.7 |
| `price_drop_one_week` | 0.991 (0.970-1.005) | 120 | 125 | 0.28 pp | sn76 15.4 vs 20.5, sn78 83.7 vs 81.5 |
| `price_drop_four_weeks` | 0.948 (0.923-1.015) | 95 | 105 | 1.6 pp | sn76 42.3 vs 53.7, sn97 -0.04 vs 3.8 |
| `price_drop_four_weeks_no_root_sell` | 0.999 (0.974-0.999) | 120 | 122 | 0.07 pp | sn76 0.05 vs 21.1, sn97 -2.9 vs 0.9 |
| `net_yield_per_4week_no_root_sell` | 0.991 (0.742-0.999) | 93 | 102 | 4.9 pp | sn130 16.5 vs 65.2, sn78 7.4 vs 41.4 |
| `locked_increase_per_block` | -0.0282 vs -0.0272 τ | | | | |

Reading it:

* **The two backends agree on most subnets.** One executes every block of the runtime;
  the other integrates the same chain logic in Python with 20-block steps. Price drops
  over 1 and 4 weeks agree within 1 pp on 125 and 105 of 128 subnets; the root-sell-free
  drop on 122.
* **1-day price drop: 0.84×.** The native run puts less root alpha on the market on the
  first day. [docs/root-dividend-timing.md](docs/root-dividend-timing.md) traces it per
  block: within a day the basket flush credits ~70 % of the accrued root dividends and
  the queue grows. The Python backend adopted the epoch and flush pipeline after the first
  comparison (which moved its 1-day drop by 0.925×; the ratio was 0.758 before). The gap
  closes by the week (0.991).
* **Largest differences are on a few young or thin subnets** (sn130, sn78, sn76, sn58,
  sn7): their 4-week yields and drops depend on how the epoch result, the emission share
  and the pool depth evolve over the month, which compounds the step differences.
* **`est_yield_per_4week` differs most** (only 44 subnets within 5 %): it is a
  difference of two large terms (dividend yield minus the price drop with miners
  selling), and the miner-sale scenario is modelled differently: here each miner's
  incentive is taken out of its stake and sold right after each epoch pays it, the
  Python backend sells the miners' share of each step's alpha emission as it is emitted.

Native output and the Python backend output used for this table are reproducible with
`dtaostats-native report --snapshot data/finney-9631100-full.snap --days 28
--json-extras` and `python -m dtaostats --block 9631100 --json-extras`.

### Forecast against the real chain: 6-day backtest from block 9589500

The forecast was run from a past block and compared with what the chain actually did.

* **Start:** finney block 9589500 (2026-11-26 07:27 UTC, 2455 blocks after v497 was
  enacted at 9587045), fetched from the public archive node with `scripts/fetch_state.py`: 2.82 M
  keys, 336 MiB, 60 minutes at about one request per second, with HTTP 429 back-offs.
* **Forecast:** `backtest --pairs finney-9589500.pairs --days 6`, the hold scenario
  (empty blocks, validators keep their weights) for 43,200 blocks, in 38 minutes. Two
  runs gave byte-identical outputs.
* **End:** block 9632700 (2026-12-02 07:27 UTC), read from a lite node.
* **Daily points:** the Python backend at archive blocks +7200·d. Its current metrics
  agree with this tool to 1e-6 on every non-forecast key at both 9589500 and 9632700
  (`scripts/compare.py`).
* **Excluded:** sn78, sn129 and sn130 were registered or replaced in the window; 125
  subnets are compared.
* **Counters:** AlphaAssets::{TotalAlphaIssuance, AlphaRecycled}, written by the
  backtest next to each output and read over RPC for the daily points.

`scripts/backtest_compare.py START PREDICTED ACTUAL` produced the table below.
"Weighted" is Σ|predicted − real| / Σ|real| over the subnets, so large subnets count
by size. Groups:

* **emission:** set by the emission schedule.
* **split:** the subnets' shares of the block emission. They follow the moving
  prices through the emission gate.
* **users:** extrinsics the forecast does not run.
* **trades:** pool reserves and stakes.

| key (6 days) | compared | group | median error | p90 | within 1 % | within 5 % | weighted | Σ predicted / Σ real |
| --- | --- | --- | --- | --- | --- | --- | --- | --- |
| alpha minted (TotalAlphaIssuance + AlphaRecycled) | change | emission | 0.04 % | 1.10 % | 110/125 | 119/125 | 1.34 % | 0.9941 |
| `alpha_emission` | per block at the end | emission | 0 | 0 | 125/125 | 125/125 | 0 | 1.0000 |
| `root_prop` | end value | emission | 0.55 % | 0.58 % | 122/125 | 125/125 | 0.46 % | 0.9970 |
| `alpha_in` + `alpha_out` | change | users, trades | 0.37 % | 11.3 % | 90/125 | 107/125 | 3.0 % | 1.0099 |
| `tao_emission` (`tao_in_emission` + `chain_buy_tao`) | end value | split | 23.9 % | 100 % | 2/104 | 17/104 | 16.4 % | 1.0000 |
| `tao_in_emission` | end value | split | 18.5 % | 100 % | 5/104 | 25/104 | 26.9 % | 0.9521 |
| `chain_buy_tao` | end value | split | 13.4 % | > 1000 % | 1/52 | 15/52 | 10.8 % | 1.0254 |
| `alpha_protocol` (alpha the chain buys bought) | change | split | 3.2 % | 100 % | 16/55 | 30/55 | 5.8 % | 0.9889 |
| `alpha_burned_counter` | change | users | 100 % | 100 % | 30/108 | 35/108 | 21.9 % | 0.9473 |
| `miner_burn` | end value | users | 0.41 % | > 1000 % | 32/63 | 36/63 | 29.5 % | 1.1487 |
| `moving_price` | end value | trades | 6.2 % | 19.0 % | 5/125 | 55/125 | 8.0 % | 1.0521 |
| `price` | end value | trades | 6.3 % | 21.3 % | 6/125 | 52/125 | 9.3 % | 1.0678 |
| `tao_in` | end value | trades | 3.1 % | 10.8 % | 20/125 | 87/125 | 2.6 % | 1.0193 |

| totals (6 days) | predicted | real | error |
| --- | --- | --- | --- |
| TAO issuance growth | 21,600 τ | 21,486 τ | 0.53 % |
| emission per block | 0.5 τ | 0.5 τ | 0 |
| TAO injected / chain buys per block at the end | 0.1648 / 0.3352 τ | 0.1731 / 0.3269 τ | 4.8 % / 2.5 % |

How the errors grow (median over subnets, weighted in brackets; daily points against
the Python backend at the archive):

| day | alpha minted | `root_prop` | `tao_emission` | `moving_price` | `price` | `tao_in` | TAO issuance growth |
| --- | --- | --- | --- | --- | --- | --- | --- |
| 1 | 0.00 % (0.34 %) | 0.02 % (0.02 %) | 2.9 % (4.9 %) | 0.46 % (1.1 %) | 0.90 % (1.8 %) | 0.45 % (0.49 %) | 0.59 % |
| 2 | 0.00 % (0.48 %) | 0.16 % (0.11 %) | 10.5 % (7.8 %) | 1.6 % (3.0 %) | 2.6 % (5.3 %) | 1.3 % (1.5 %) | 0.58 % |
| 3 | 0.01 % (0.71 %) | 0.24 % (0.18 %) | 9.5 % (11.1 %) | 2.6 % (5.1 %) | 3.1 % (5.9 %) | 1.6 % (1.7 %) | 0.55 % |
| 4 | 0.02 % (0.89 %) | 0.29 % (0.24 %) | 11.8 % (11.5 %) | 3.1 % (6.2 %) | 3.6 % (6.9 %) | 1.8 % (1.9 %) | 0.53 % |
| 5 | 0.03 % (1.11 %) | 0.55 % (0.43 %) | 21.5 % (12.8 %) | 5.1 % (7.2 %) | 6.0 % (8.0 %) | 3.0 % (2.4 %) | 0.53 % |
| 6 | 0.04 % (1.34 %) | 0.55 % (0.46 %) | 23.9 % (16.4 %) | 6.2 % (8.0 %) | 6.3 % (9.3 %) | 3.1 % (2.6 %) | 0.53 % |

The emission-driven columns stay within a fraction of a percent. The trade-driven ones
grow roughly in step with the drift of the moving prices, which is what trades cause.
Reproduce with:

```sh
python3 scripts/fetch_state.py --block 9589500 --out data/finney-9589500.pairs
dtaostats-native backtest --pairs data/finney-9589500.pairs --days 6 --out pred
dtaostats-native backtest --at 9632700 --days 0 --out real   # a node that still has the state
python3 scripts/backtest_compare.py pred/day0/dtaostats.json pred/day6/dtaostats.json real/day0/dtaostats.json
```

**Emission-driven quantities follow the chain.**

* **Alpha minted per subnet.** The chain's own counter (issuance plus recycled) shows
  how much alpha the coinbase created. After one day the median error is 0.001 % and
  120 of 125 subnets are within 1 %; after six days the median is 0.04 % and 110 are
  within 1 %. The outliers are subnets whose owner changed the miner burn in the window
  (sn92: 55 % → 9 %, sn97: 80 % → 25 %). Miner burn scales the subnet's emission share,
  and with it the alpha injected into the pool.
* **Alpha emission per block, the 0.5 τ block emission and TAO issuance from emission**
  are exact.
* **`root_prop`** is within 0.6 % on every subnet. It moves with the alpha issuance,
  which the forecast gets right, and with root stake, which trades move a little.

**Where the forecast differs, the chain was moved by things the forecast leaves out by
design (it simulates the chain with no transactions).**

* **Trades.**
  * Prices drift: the median subnet is 0.9 % off after a day and 6.3 % after six. With
    no trades, the simulated pools only take emission, chain buys and the scenario's
    sales, while the real pools also take every stake and unstake.
  * Moving prices follow (6.2 %).
  * Through the emission gate, a steep sigmoid around the gate bar, the moving prices set
    each subnet's share of the 0.5 τ.
  * Small subnets near the bar swing between gated and emitting. Hence per-subnet
    `tao_emission` errors of 24 % median, while the total is exact (Σ ratio 1.0000) and
    the weighted error is 16 %.
  * `alpha_in` + `alpha_out` departs from the counter-based figure (median 0.37 %, but
    weighted 3.0 %) because alpha also leaves `alpha_out` in ways that are neither
    swaps nor recycling: stake taken out through the staking interface of other pallets
    (`decrease_stake` in `lib.rs`) and collateral burns (`subnets/collateral.rs`), up
    to 4,200 α in one day on sn31. The mint counter does not move with these.
* **User extrinsics.**
  * The real TAO issuance grew 114 τ less than emitted: registrations and other burns
    recycle TAO.
  * `alpha_burned_counter` moves with `burn_alpha` calls (the forecast only has the
    coinbase's own burns: within 1 % on the 30 subnets without user burns).
  * `miner_burn` changes when owners set new weights (3 subnets above); the forecast
    keeps the weights of the start.
* **Through the split.** `alpha_protocol` grows by what the chain buys purchase, so it
  inherits the errors of the split and of the prices (weighted 5.8 % after six days).

A forecast can only be compared with the real chain on these quantities. The yield and
price-drop columns are, by construction, the outcome of a world without trades.
Validating them against the chain would mean predicting the trades.

### Against the chain

Every block imported by `serve`/`verify` is checked bit for bit against the chain's state
root; 60 consecutive finney blocks (9630370-9630429, 6-35 extrinsics each) and the
blocks of a 15-minute `serve` run all reproduced.

### Fixed: root sells on the lean state (found by a cross-benchmark at block 9635978)

Until commit e57dd07 the lean state (`report` without `--full`, `backtest`,
`trace-root`, `scripts/fetch_state.py`) skipped the per-coldkey stake shares
(`SubtensorModule::AlphaV2`). The per-block basket flush
(`flush_pending_basket_deposits_block`) values and credits each queued root dividend
through the basket escrow coldkey's stake; without those rows the pallet re-queued every
credit (with a debug log only), no root dividend reached a basket, and the root-sells
scenario sold nothing: its price drops equalled the hold scenario. `serve` and `verify`
fetch the full state and were not affected, nor were the hold columns, the yields, the
current metrics and the 6-day backtest (hold scenario).

It showed up when the forecasts of all public implementations were compared at one
block: our one-shot `report` had zero 1-day root-sell drop on every subnet. `trace-root`
over 700 blocks from block 9635978 credited 0 α on the old lean state and 8,522 α (8,474 α
sold, 65.5 τ) on the full state; on the fixed lean state the trace is identical to the
full one, row for row. The scrape now keeps `AlphaV2` (+338 k keys, +17 s, +0.3 GB, see
Loading state), and each run counts the basket flushes that found queued root dividends
and those that credited any: 200 flushes without a credit log a warning, so a state
missing storage the flush reads cannot hide again.

## Known gaps

* One 28-day run takes ~3 hours of the runtime's own per-block work (Timings). Hourly
  freshness comes from overlapping runs, which costs 12 cores; on a smaller machine set
  `DTAOSTATS_FORECAST_JOBS` lower and the 4-week columns refresh less often.
* `est_yield_per_4week` differs most from the Python backend (Accuracy): the two model
  miners' sales differently.
* The takeover-simulation columns `TH` .. `underwater` use the Python backend's
  reconstruction of the original page's stylised model (arithmetic on the pool, not chain
  logic); the original's `F` and `gain*` columns are not reproduced by either backend.
* The root-sells scenario sells basket credits every 10 blocks rather than at each
  claim; real claims are user actions the chain does not schedule.
