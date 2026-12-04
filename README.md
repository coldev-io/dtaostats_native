# dtaostats native backend

dtaostats publishes statistics for the Bittensor subnets. This backend computes them from your own
subtensor node. A Python loop follows the node's finalized blocks and writes one JSON file per
block, with a CSV beside it: one row for every started subnet. A Rust binary that links subtensor's
own runtime (spec 498) replays the next block and forecasts 1 day, 1 week and 4 weeks ahead under
two selling scenarios. The file keeps the Python program's keys, in its order, so a page that reads
one can read the other.

## Start here

| | |
|---|---|
| Node | Expected on this host at port 9944 (127.0.0.1:9944; the service uses the host's network). To change it, edit one place: the `NODE_URL` line of `docker-compose.yml` (that line also takes `NODE_URL` from your shell or from an `.env` file beside it, when set). |
| Needs | A Linux host with Docker and Compose v2 (the service uses the host's network: `network_mode: host`). |
| Run | `docker compose up -d` |
| Files | In the volume `coldev-p3_data`, mounted at `/data`: `dtaostats.json`, `dtaostats.csv` and `blocks/`. Copy one out with `docker compose cp native:/data/dtaostats.csv .` |
| Build downloads | The build looks up only these six names: github.com, index.crates.io, static.crates.io, registry-1.docker.io, production.cloudfront.docker.com, and auth.docker.io (the Docker Hub token, which the build client fetches: `docker` on your host). Measured on a cold build with a fresh BuildKit builder and no cache, the builder and the build client both resolving through a DNS log: nothing else was looked up. |
| After the build | The loop sends requests only to `NODE_URL`. The binary has no network code. A node that does not answer gives one `WARN` line naming `NODE_URL`, then retries with a backoff of at most 60 s. |
| Forecast | The fast engine at `FORECAST_STEP=360` blocks per step, both scenarios. The first file waits for the first complete forecast. |
| Verify | `FORECAST_STEP=1 docker compose up -d` runs the exact engine instead: every block through the runtime's whole block hook. `SKIP_WASM_BUILD=1 cargo test --release --locked --test simulate_fast` checks the fast engine at step 1 against the exact engine over 720 blocks, for both scenarios: price drop within 0.05 percentage points, alpha yield within 0.001 % relative. This pins a tolerance, not bytes. |

| Measured | Result |
|---|---|
| Cold build, fresh BuildKit builder, no cache | about 4 minutes (220 s) on 12 cores |
| One forecast update (both scenarios, to 4 weeks, step 360) | about 49 s on one core (48.7 to 49.0 s over 3 runs, the service pinned to one core) |
| `docker compose up -d` to the first complete file | 54 to 60 s over 3 runs (the forecast 52 to 58 s of it); 50 to 51 s over 3 runs with the service pinned to one core. Image built; a stand-in node on the host at 9944 serving a recorded spec-498 block; a test machine shared with other jobs. |
| Exact engine (`FORECAST_STEP=1`), one scenario to 4 weeks | 1 h 46 min (6,375 s; block 9,631,888, the golden-2 fixture, `miners_hold`, on a shared test machine beside three other runs; `miners_sell` was not timed) |
| Fast against exact, 4 weeks, worst cell | price drop 0.239 percentage points (block 9,650,300, `miners_sell`, 4 weeks, SN57); yield 4.70 % relative (est_yield_pct, block 9,631,888 (golden-2), `miners_sell`, 4 weeks, SN83; 90th percentile 0.491 %) (table under [Fast and exact](#fast-and-exact)) |

## At a glance

More measurements, each with the build and the setup it came from.

| Measured | Result | Scope |
|---|---|---|
| First block file, forecast off | 9.3 s after `docker compose up`, healthy at 11.4 s | Live archive node, image already built; a spec-497 build before the move to 498 |
| Node use, forecast off | 3 posts per block at the default batching (about 2.1 MB); about 0.33 posts/s | Live node, with the loop's 2 s spacing; the same build |
| Next block, replayed | all 13 counters equal to the chain's on 46,795 of 46,930 subnet-blocks | 361 consecutive live blocks with a gate block, on the spec-497 chain; a build from before the miner burned change |
| Recorded block pairs | 3 of 3 bit-equal on the 13 counters, all pins held | This version: two spec-497 pairs replayed on the 498 runtime, one spec-498 pair |
| Exact engine against the Python program, nobody sells | yields bit-equal on 126 of 128 subnets at 1 day, 1 week and 4 weeks | Scenario `none`, which the loop no longer runs; golden block 2; an earlier build (see the cross-check) |
| Tests | 268 in 9 suites with the network cut; 59 Rust tests | `tests/run.sh <binary>`; `cargo test` |

Not in this version:

- A backtest of the forecast over several days against what the chain did.
- A comparison of the fast forecast with the Python program's forecast.
- A bundled node: the loop reads a full or archive node that you run or can reach.

## What you see, and when

| When | What appears |
|---|---|
| At start | The loop reads the newest finalized block, then runs the first forecast from it before it writes any file, so the first file is complete: every row carries both scenarios at every horizon. The log says `block <H>: computing the forecast before the file (FORECAST_STEP=<k>)`, then `block <H>: the forecast finished in <s> s`. Measured: 54 to 60 s from `docker compose up -d` (3 runs). If that run fails or passes `SIM_MAX_SECONDS`, the file is written without `sim` (`meta.model_pending` lists `sim`), with one `WARN` line, and the next block that starts a forecast waits for it the same way. |
| Every finalized block, about every 12 s | A new `blocks/dtaostats-<block>.json`, `dtaostats.json` and `dtaostats.csv`. Everything that describes the current state (the 15 keys, `observed`, `next`, the top-level keys, `meta`) is new in each file. |
| After the first complete forecast | A new forecast starts at the first block after the previous one ends, from that block's state, in the background. Block files never wait for it again, only for the one gamma add-on read of a block that starts one. Rows keep the last complete forecast until the next one is complete; `meta.sim_age_blocks` says how old it is. |
| After a restart | The saved complete forecast is published at once if it was made at the same `FORECAST_STEP` and is at most 7,200 blocks old, and the first file does not wait. A saved forecast of another step (for example a fast one when you start the verify mode, `FORECAST_STEP=1`, on the same volume) is not carried: the first file waits for a new forecast, with one `INFO` line. |
| With `FORECAST_STEP=1` | The same, with the exact engine. The first file waits for both exact scenarios to 4 weeks, one after the other (one scenario, `miners_hold`, took 1 h 46 min on our test machine; `miners_sell` was not timed). On a new volume the health check fails until that file is written. On a volume with files from an earlier run, the old `dtaostats.json` and `dtaostats.csv` stay the latest files until then, unmarked, and the health check passes until the old `dtaostats.json` is 300 s old. If both together need more than 6 h on your machine, raise `SIM_MAX_SECONDS`. |

## The forecast

With `SIM_CMD` empty (the default) the loop's forecast is `tools/loop/forecast.py`. It runs the
binary's `simulate` twice, from the same block and the same seed, one scenario after the other:

| In the file | `simulate` scenario | Sales at each epoch drain |
|---|---|---|
| `sim.miners_hold` | `--scenario root` | Root sells its whole root dividend bucket into the subnet's pool, fee-free, as the root claim sells. Validators and miners keep their alpha. |
| `sim.miners_sell` | `--scenario root-miner` | Root sells as above. Then the miners' held alpha is sold as `remove_stake` sells it: one swap with the swap fee, per subnet and drain. Validators keep their alpha. |

- **Engine.** Both runs use the fast engine at `FORECAST_STEP` blocks per step (default
  360). `FORECAST_STEP=1` runs the exact engine: the verify mode.
- **Complete or nothing.** Each run must exit 0 with a complete final file. Only then is one merged
  result written, and only a merged result is published. So every row carries every column, for
  both scenarios, at every horizon (a cell is null only with a `reason`).
- **`meta.forecast`.** `run_id` = `<base block>-<step>-<the first 12 hex of sha256 of the scenario
  names joined by commas>` (the same in every row, file and CSV line of one run), `base_block`
  (= `meta.sim_block`), `step_k`, `mode` (`fast` or `exact`), `seconds` (wall time of the run,
  both scenarios), `scenarios` and `horizons`.
- **Yield after the price change.** The last horizon of each scenario adds one key:
  `net_yield_pct` in `miners_hold`, `est_yield_pct` in `miners_sell`, each
  `(100 + observed.yield_per_4week) x (1 - price_drop_pct / 100) - 100`. The observed 4-week yield
  is the row's own, at this file's block; the price drop is the scenario's.
- **`yield_4wpct`.** Filled from the 4-week (201,600-block) cell, as the Python program picks it:
  `ROOT_SELL=all` and `MINER_SELL=all` (the defaults) give `sim.miners_sell.201600.est_yield_pct`;
  `MINER_SELL=none` gives `sim.miners_hold.201600.net_yield_pct`; `ROOT_SELL=none` (with
  `MINER_SELL=none`) gives null, because no scenario without a sale is run. It is also null when the
  row has no such value: no forecast carried, 201600 not the last horizon, or a null observed 4-week
  yield. `meta.model_pending` lists `yield_4wpct` while some row has it null.
- **The CSV.** `dtaostats.csv`, beside `dtaostats.json`, holds the same rows in the same order:
  `netuid`, the 15 original keys, the shared forecast columns, then `block` and `sim.run_id`. The
  forecast columns are named by their JSON path: scenario (`miners_hold`, `miners_sell`) x horizon
  x (`price_drop_pct`, `alpha_yield_pct`), then the last horizon's `net_yield_pct` and
  `est_yield_pct`; 14 columns for three horizons. One column spec serves both files
  (`csv_header` and `sim_columns` in `tools/loop/document.py`). A null is an empty cell.

## Fast and exact

The binary has two forecast engines (`simulate --engine exact|fast`).

- **Exact** (`FORECAST_STEP=1`): every block runs through the runtime's whole block hook
  (System::initialize, SubtensorModule's `on_initialize`, `on_idle`, the end of the block), with
  the named forecast writes under [Default projection](#default-projection). Four weeks are 201,600
  block steps per scenario.
- **Fast** (`src/ff.rs`, the default): the same chain state, stepped k blocks at a time. A step
  ends at every horizon. Per step:
  1. The per-block terms, once, by the chain's own functions: the block emission, its split across
     subnets (the moving-price shares) and each subnet's TAO in, alpha in, alpha out and excess TAO.
     Each is scaled by the blocks it covers. The terms are read at the first block of the step that
     lies on the emission gate bar's grid (a multiple of 360), or at the step's first block when it
     holds none, so the shares refresh the gate bar as the chain does. `meta.fast.gate_bar_reads`
     counts those steps (`meta.fast` is in the file `simulate` writes, not in `dtaostats.json`).
  2. Per subnet, the accrual of those blocks: the chain's own injection and chain buy, then the
     alpha-out split into burn, recycle, owner, validator, miner, root and gamma.
  3. The epoch, once per step per subnet: a subnet whose epoch blocks fall in the step
     is drained once, at the last of them, on all that is pending up to it. The drain is the exact
     engine's drain, with its corrections and sales.
  4. The moving prices in closed form for the step's blocks, at the step-start spot price; then the
     root proportion and the oracle feed, once.

What the fast engine leaves out, listed in `meta.fast.left_out`: the per-block cap on epochs (an
epoch the chain defers is drained at its scheduled block); in the gamma conversion, the sale floor,
the purchase ceiling and the author fee settlement; and the hook's other per-block work
(registration prices, the basket flush, the root maps), which moves no forecast value.

One more difference, not in `meta.fast.left_out`: the fast engine starts no block, so it has no
block author. The block author's share of the miner sale's alpha fee is burned there, as the chain
burns it for a block with no author; the exact engine pays it to its stand-in author. The tables
below include this difference.

It also has no branch on the epoch consensus: a subnet whose `SubnetEpochConsensus` is Null is
drained by the same rule as a Yuma subnet, so the chain's non-Yuma epoch rules are not modelled
(`meta.fast.left_out` says so too). The Null rows below are the measured cost of that rule. Both
blocks have the same 7 Null-consensus subnets (24, 37, 42, 57, 58, 116, 120); at block 9,631,888
subnet 57 had not started and has no row, so 6 are compared there.

**The step-1 pin.** `tests/simulate_fast.rs` runs both scenarios from the recorded golden-2 block
for 720 blocks with both engines, the fast one at step 1, and requires every cell at 360 and 720
blocks to agree within 0.05 percentage points of price drop and 0.001 % relative alpha yield. This
is a tolerance, not a byte match.

**The default step.** The step is chosen by a fixed bar on the 4-week forecast, both scenarios,
from both blocks below: price drop within 0.5 percentage points at the 90th percentile and 2
percentage points at most, and yields within 1 % relative at the 90th percentile. The default is
360: it passes the bar in all four cells (two blocks, two scenarios). 1800 and 7200 fail it (the
second table).

The table compares the fast forecast with the exact engine, subnet by subnet, at 1 day, 1 week and
4 weeks, from two recorded blocks: golden-2 = block 9,631,888 (recorded at spec 497, run on this
build's spec-498 runtime) and block 9,650,300 (recorded at spec 498). Each cell is over every
subnet with a forecast (none was left out): max is the largest and p90 the 90th percentile
(nearest rank) of |fast - exact|; "% rel." is |fast - exact| / |exact| x 100. The 4-week yield is
the scenario's own column: `net_yield_pct` for `miners_hold`, `est_yield_pct` for `miners_sell`.

| Block | Scenario | Horizon | Subnets | Price drop, pp: p90 / max (subnet) | Alpha yield, % rel.: p90 / max | 4-week net or est yield, % rel.: p90 / max (subnet) |
|---|---|---|---|---|---|---|
| 9,631,888 (golden-2) | `miners_hold` | 1 day | 128 | 0.000838 / 0.00863 (SN35) | 0.0499 / 1.26 |  |
| 9,631,888 (golden-2) | `miners_hold` | 1 week | 128 | 0.00315 / 0.0529 (SN35) | 0.0471 / 0.377 |  |
| 9,631,888 (golden-2) | `miners_hold` | 4 weeks | 128 | 0.00907 / 0.0888 (SN113) | 0.0349 / 0.17 | 0.071 / 0.385 (SN58) |
| 9,631,888 (golden-2) | `miners_sell` | 1 day | 128 | 0.00136 / 0.00603 (SN35) | 0.0499 / 1.26 |  |
| 9,631,888 (golden-2) | `miners_sell` | 1 week | 128 | 0.00592 / 0.137 (SN35) | 0.0493 / 0.377 |  |
| 9,631,888 (golden-2) | `miners_sell` | 4 weeks | 128 | 0.0346 / 0.148 (SN84) | 0.0624 / 0.282 | 0.491 / 4.70 (SN83) |
| 9,650,300 | `miners_hold` | 1 day | 132 | 0.00114 / 0.00338 (SN78) | 0.0827 / 0.531 |  |
| 9,650,300 | `miners_hold` | 1 week | 132 | 0.00551 / 0.0444 (SN84) | 0.0773 / 0.304 |  |
| 9,650,300 | `miners_hold` | 4 weeks | 132 | 0.00909 / 0.0918 (SN84) | 0.0489 / 0.194 | 0.0823 / 0.441 (SN31) |
| 9,650,300 | `miners_sell` | 1 day | 132 | 0.00219 / 0.00658 (SN132) | 0.0815 / 0.531 |  |
| 9,650,300 | `miners_sell` | 1 week | 132 | 0.00785 / 0.113 (SN35) | 0.0709 / 0.304 |  |
| 9,650,300 | `miners_sell` | 4 weeks | 132 | 0.0348 / 0.239 (SN57) | 0.118 / 0.373 | 0.547 / 4.27 (SN80) |

At 4 weeks, the other steps, worst of the measured cells (the bar fails at both):

| Step | Price drop p90 / max, pp | Worst yield p90, % rel. |
|---|---|---|
| 1800 | 0.169 / 0.922 | 3.35 (est_yield_pct, 9,631,888 (golden-2), `miners_sell`) |
| 7200 | 0.789 / 3.43 | 14.12 (est_yield_pct, 9,631,888 (golden-2), `miners_sell`) |

Worst cell: price drop 0.239 percentage points (block 9,650,300, `miners_sell`, 4 weeks, SN57); yield 4.70 % relative (est_yield_pct, block 9,631,888 (golden-2), `miners_sell`, 4 weeks, SN83; 90th percentile 0.491 %).

The bar limits the 90th percentile of the yield error, not its maximum, so k=360 is not within 1 %
on every subnet: the largest 4-week yield errors are 4.70 % relative on subnet 83 (block
9,631,888, `miners_sell`) and 4.27 % on subnet 80 (block 9,650,300, `miners_sell`).

The Null-consensus subnets, on their own rows:

| Block | Scenario | Null subnets compared | Price drop max, pp: 1 day / 1 week / 4 weeks | Alpha yield max, % rel., 4 weeks | 4-week net or est yield max, % rel. |
|---|---|---|---|---|---|
| 9,631,888 (golden-2) | `miners_hold` | 6 | 0.00236 / 0.0132 / 0.0413 | 0.0109 | 0.385 (SN58) |
| 9,631,888 (golden-2) | `miners_sell` | 6 | 0.0019 / 0.0393 / 0.0279 | 0.0165 | 0.0788 (SN58) |
| 9,650,300 | `miners_hold` | 7 | 0.00231 / 0.0119 / 0.0345 | 0.0778 | 0.177 (SN58) |
| 9,650,300 | `miners_sell` | 7 | 0.00219 / 0.033 / 0.239 | 0.192 | 0.559 (SN57) |

These rows compare the fast engine with the exact one, which runs the chain's own epoch rules, so
they hold the step and the epoch rule together: the two are not measured apart. At the default
step the largest price-drop gap of any subnet, block, scenario and horizon is on a Null subnet
(57, block 9,650,300, `miners_sell`, 4 weeks: 0.239 percentage points), within the bar.

Why the grid read matters: read at each step's first block instead, a forecast from a block off
the grid (golden-2's next block is 89 past a multiple of 360) kept the start value of the gate bar
for the whole run, while the chain moves it every 360 blocks. The 4-week price drop of
`miners_hold` from golden-2 was then up to 0.90 percentage points off the exact engine (90th
percentile 0.19) at both k=360 and k=1800, measured with the build before this fix.

## For the owners: refresh, node use, install, logs

**Update frequency.** The current-state fields refresh with every finalized block. The forecast
refreshes when a run ends; the next run starts at the first block after that. One run takes both
scenarios to the largest horizon: about 49 s on one core with the fast engine at the default step; with
`FORECAST_STEP=1`, the two scenarios one after the other (`miners_hold` took 1 h 46 min on our test machine).

**A faster or slower refresh.** `FORECAST_STEP` trades time for accuracy: a larger step is faster
and further from the exact engine (see the bar above). `HORIZONS` (default `7200,50400,201600`, in
blocks) sets the horizons; a run goes to the largest one, so leaving out a smaller one saves no
time. `yield_4wpct`, `net_yield_pct` and `est_yield_pct` need 201600 as the last horizon.
`SIM_CMD=off` turns the forecast off.

**Node use.** Only the loop talks to the node; the binary has no network code. Per new block at
the head, with the default batching, the loop sends 3 HTTP posts: the finalized head, the block
information, and the storage values, read at that one block hash (more when a list of keys needs a
second page, or with a lower `BATCH_REQUESTS`). Against a stand-in node serving recorded
main-network storage that was 34 JSON-RPC requests and about 2.03 MB per block (an earlier build,
spec 497). On a live node with
the forecast off, measured over 5 minutes: 3.92 node calls per block (3 per block plus empty head
polls), 0.33 calls/s, with the loop's own 2 s spacing for public hosts; over one tempo, 0.324
posts/s, every answer HTTP 200, and at least 1.999 s between posts. A block that starts a forecast
adds one post with one request when it has gamma targets (the gamma add-on). A block starts one
whenever none is running, so when a forecast takes less than a block, every block adds that post.
A poll that finds no new block is one post.
There is no node lock in the code: one loop process sends one post at a time, spaced by
`REQUEST_SPACING`, at most `MAX_CALLS_PER_BLOCK` per block and `MAX_CALLS` per run, and nothing
stops a second loop from reading the same node.

**Install.** `docker compose up -d` builds one image from the `Dockerfile`, in two stages from two
base images pinned by digest: `rust` (`rust@sha256:948f9b08a66e...`, the build) and
`python:3.12-slim` (`python:3.12-slim@sha256:5e2bdb1b0d54...`, the image that runs). Compose gives
the image no registry name, so it never pulls it. `Cargo.toml` pins subtensor's commit and the
polkadot-sdk fork and revision that subtensor pins; `Cargo.lock` pins every package.
`cargo fetch --locked` is the build's only download step after the base images; the build itself
runs offline. The loop and its health check use only the Python standard library: there is no pip
step and no requirements file.

**Logging.** One `INFO` line per block, for example
`block=<H> rows=<subnets> calls=<posts> MB=<sent + received> s=<seconds> read_s=<reading the node>
compute_s=<the rest> sim_age=<blocks since the forecast's start block> meter=<equal>/<compared>
flags=<gap, catch_up, sim_started, sim_finished, sim_updated, spec_mismatch>` (`-` where there is no value).
At start there is one `start` line with the node, the request spacing, the output folder, the
retention, the horizons, whether the forecast is on and the eight modelling choices, with the
loop's version, the binary's runtime spec and its sha12 (the forecast's step is in the `computing
the forecast before the file` line when the first file waits for a forecast, and in `meta.step` of
every file that carries a forecast); with the forecast on, the two lines of the first forecast; then one
`first file written ... s after start (block ...)` line. `WARN` and `ERROR` lines say what
happened, and some also name the setting or the command that fixes it; `LOG_LEVEL=DEBUG` adds the
stage timings.

## Run it

On the machine that runs your subtensor node, from a checkout of this repository:

```sh
docker compose up -d
docker compose logs -f native
```

The first run builds the image, and the build needs the network (the domains under Start here).
After that the loop talks only to your node: by default its RPC port 9944 on 127.0.0.1. Without a
node on this machine, set `NODE_URL` to any full or archive node you can reach. The rows marked as
live runs in this README used a remote archive node, with the loop's 2 s spacing (about 2.1 MB per
block); the start-up times on the first screen used a stand-in node on the host.

The log then shows the `start` line, the first forecast's two lines, the `first file written` line
and one line per new finalized block. From a live run of an earlier build (runtime spec 497,
before the move to 498) with the forecast off, the node's address replaced by `<node>`:

```text
2026-12-03T00:50:28Z INFO start version=0.1.0 node=<node> spacing_s=2 spec_version=497 bin_sha12=275012d070e7 out_dir=/data retention_blocks=7200 horizons=7200,50400,201600 sim=off choices=ALPHA_OUT=chain,ALPHA_HELD=site,ALPHA_BURNED=site,ROOT_PROP=site,BURN_PCT=site,YIELD_BASE=site,ROOT_SELL=all,MINER_SELL=all
2026-12-03T00:50:36Z INFO first file written 8.367 s after start (block 9637910)
2026-12-03T00:50:36Z INFO block=9637910 rows=130 calls=3 MB=2.115 s=8.224 read_s=7.810 compute_s=0.413 sim_age=- meter=- flags=-
2026-12-03T00:50:45Z INFO block=9637911 rows=130 calls=3 MB=2.115 s=7.349 read_s=6.864 compute_s=0.485 sim_age=- meter=130/130 flags=-
2026-12-03T00:50:49Z INFO block=9637912 rows=130 calls=3 MB=2.115 s=3.252 read_s=2.669 compute_s=0.584 sim_age=- meter=129/130 flags=-
```

The last line was read while the loop was stopping, so its read time is short. This version's
`start` line shows `spec_version=498`.

`docker compose ps` shows the service `healthy` after the first file is written.

The files are in the Docker volume `coldev-p3_data`, mounted at `/data` in the container.
`dtaostats.json` and `dtaostats.csv` are the latest block, and `blocks/` keeps the newest 7,200
block files (`dtaostats-<block>.json`); a block the loop skipped has no file. Each file is written
whole under a temporary name, then renamed into place. `docker volume inspect coldev-p3_data` shows
the volume's `Mountpoint` on the Docker host.

## How we check it against the chain

- **The next block.** `next` comes from running subtensor's own block-start code on the finalized
  state of H. Three recorded block pairs from the main network, each a block and its child, are
  replayed by `tests/run.sh <binary>`, comparing raw bytes of the 13 counters (emissions, pending
  payouts, the emission gate bar, moving price and root proportion) and skipping a value that is
  absent or zero on both sides:
  - golden1 (block 9,632,036) and golden2 (block 9,631,888), recorded at spec 497: this build
    replays them with `NATIVE_NODE_SPEC=497`, so its spec-498 runtime runs on their state; all 128
    subnets that receive emissions are bit-equal, and every pin holds (the candidate's bytes, the
    emission terms and the runtime log);
  - golden498 (block 9,650,300), recorded at spec 498: 132 of 132 subnets bit-equal.

  No epoch drained in any of the three child blocks (drained 0), so the pairs do not test the
  drain rules. `tools/verify/verify.py` prints one `WARN` line for golden498: its emit and drain
  rules were written from the spec-497 source, and a person compares them with the 498 source.
  The golden498 fixture records the node it was read from as `archive-node-redacted`. The replay
  uses the parent's stored price feed and a fixed stand-in block author.
- **Every live block.** For consecutive blocks the loop processes, the meter compares the 13
  counters predicted at the earlier block with the values the finalized child holds, which can
  include later writes in that block. There is no comparison for the first block processed, after a
  gap, or when the parent hash differs. The result is in `meta.native_meter`, running totals in
  `meta.native_meter_total`, and the log line shows `meter=<subnets equal>/<subnets compared>`.
  On the spec-497 chain, with a spec-497 build and the forecast off: in a 5-minute live run the
  meter matched all 13 counters (its 12 own and the shared gate bar) on 3,112 of 3,120
  subnet-blocks (37,456 of 37,464 distinct values: 12 per subnet and the gate bar once per block);
  the 8 unequal values were all `RootProp` on the subnet whose epoch ran in that block, where the
  epoch payout needs neuron state the light seed does not hold (at most 1.25e-4 relative). Over
  one tempo, 361 consecutive live blocks (9,638,259 to 9,638,619, including the gate block
  9,638,280; built before the miner burned change), the meter matched all 13 counters on 46,795 of
  46,930 subnet-blocks. All 135 unequal values were `RootProp`: 131 on the subnet whose epoch ran
  in that block (at most 1.37e-4 relative) and 4 on subnets without an epoch in that block (at
  most 3.7e-7 relative, cause not established). The window held an epoch for 127 of the 130
  subnets. No live meter run has been made on the spec-498 chain yet.

The forecast (`sim`) is a model, not a measurement, and no backtest has checked it yet.
[docs/design.md](docs/design.md) says what it assumes, what "exact" covers and how restarts work.

## Cross-check with the Python program

This cross-check is of the exact engine, scenario `none` (nobody sells), on an earlier build. The
loop no longer runs `none`. The fast forecast has not been compared with the Python program's
forecast; of the two selling scenarios, only `miners_hold` was, over 1 day, on an earlier build
(at the end of this section).

The Python program forecasts the same case, nobody sells, with its own code. Both forecasts ran
four weeks from golden block 2 (the recorded fixture, block 9,631,888), scenario `none`, and were
compared subnet by subnet at each horizon. Integers must be equal; `alpha_yield_pct` must agree to
a relative 1e-13, and `price_drop_pct`, which can be close to 0, to 1e-13 percentage points plus a
relative 1e-13.

The start values, the opening staked alpha base and the start price bits, are equal on all 128
subnets. Each cell below gives the subnets equal within the tolerance, of 128, with the bit-equal
ones in brackets, then the largest difference: relative for the yield, as a fraction of the end
price for the price drop.

| Horizon | Yield | Price drop |
|---|---|---|
| 1 day | 126 (126), max rel 1.8e-4 | 128 (28), max 1.9e-16 of the end price |
| 1 week | 126 (126), max rel 1.3e-3 | 128 (32), max 2.1e-16 |
| 4 weeks | 126 (126), max rel 4.5e-3 | 128 (33), max 2.0e-16 |

On every subnet but 74 and 90 the yields are bit-equal at all three horizons, and so is the drained
validator alpha A. The largest price-drop difference is 1.7e-14 percentage points. Subnets 74 and
90 differ by up to 0.45 % in the 4-week yield (below). This program's yield is 100 x A / S0, where
A is the validator alpha that the pinned runtime's own block code drains over 201,600 blocks with no
transactions, under the assumptions below, and S0 is the same start-block formula in both programs.
So the agreement tests the drained amounts, not the yield formula, and it does not cover
`yield_4wpct` or the per-block share, gate and `yield_per_*` fields.

The one difference is on subnets 74 and 90. They are the only subnets in the start state that
recycle the withheld miner share (`RecycleOrBurn` set to recycle) and have a positive miner burned
ratio. This program recycles that share as the chain does (`coinbase/run_coinbase.rs` lines
840-847, `coinbase/alpha.rs` lines 39-49); the compare found that the Python program burns it.

To reproduce, run both forecasts from golden block 2, then compare the cells `sim.none.<h>` per
subnet at each horizon, with the tolerances above:

```sh
# This program:
dtaostats-native-s3 simulate <seed.json> <decls.txt> <out_dir> --label golden2 --blocks 201600 \
  --horizons 7200,50400,201600 --scenario none --oracle maintained --corrections on
# The Python program, from its own checkout (it reads golden block 2 from its recorded node):
python tools/cross_check.py --out <out_dir> --horizons 7200,50400,201600
```

The figures above came from a build with the miner burned change, made before its merge into this
version (binary sha12 `1f4b60ea7453`); they were not re-run on the build of this version.
Its seed was `tests/fixtures/golden2/seed-9631888.json` with the `kv` of
`tests/fixtures/gamma/golden2-gamma-9631888-arch.json` merged in, as the loop merges the add-on
(`tools/loop/gamma.py`, `merged`; our file had sha12 `7daa48f67ff7`), and its decls were
`tests/fixtures/golden2/decls.txt`. `<out_dir>` must exist.

One selling scenario was also compared, on an earlier build: over 1 day from block 9,635,978, the
exact engine's `root` scenario (the loop's `miners_hold`) agreed with the Python program's root
mode within 1 % on all 129 subnets in price drop, alpha yield and net yield (median ratio 1.0),
and the root sales took in 0.1187 TAO per block in both.

This shows where the two programs agree and why they differ; whether the model is right is for
the backtest (see Next steps).

### Against a published runtime reference

From the build this repository had before the move to runtime 498 (spec 497); not re-run on this
version. Against a published runtime reference at block 9,635,978, scenario `none`, with both put on the
same all-staked yield base. The 1-day and 1-week counts are the same for both programs; the 4-week
figures are from the Python program's run, which this program's exact engine matches except on
subnets 74 and 90 (below).

- 1 day: median ratio 1.002; both programs are within 1 % on 118 of 129 subnets. 6 of the 11
  subnets outside 1 % are outside it for every other implementation in that comparison too.
- 1 week: this program's yield has median ratio 1.004 and 88 of 129 subnets within 1 %. The gap
  grows with how fast a subnet's stake grows, up to +46 % on young subnets (78, 130 and 7), because
  this program's yield divides by the stake at the start block and the reference by the growing
  stake.
- 4 weeks (201,600 blocks): the yield is within 5 % of the reference on 99 of 129 subnets and within
  1 % on 42, median ratio 1.013. Most of the excess is stake growth after the start block, which the
  fixed start-block divisor does not follow. With nobody trading, the 4-week price drop is within
  1 % on 104 of 129 subnets, median ratio 1.007, and within 1 % of two other public
  implementations on 128 of 129.

In that comparison the two programs' 4-week yields differ by 3.10e-2 percentage points on subnet 90
(4.7e-3 relative) and by 2.78e-3 percentage points on subnet 74; every other subnet is within 2.3e-9
relative.

## What is in the file

Each subnet is one row, `sn<netuid>`, in ascending `price`. Amounts in the 15 original keys are in
TAO or alpha (rao / 10^9); a ratio that is undefined on a row is 0.0 there, as in today's file, and
the loop names it in one `WARN` line and in `meta.native_null_reasons`.

| Key | Meaning in this file |
|---|---|
| `price` | `tao_in / alpha_in` |
| `trading_price` | The pool's spot price as the chain computes it: (1 - w) / w x TAO reserve / alpha reserve, w = the pool's quote weight; 1.0 on a subnet whose mechanism is not 1 |
| `low_price` | `tao_in x alpha_in / (alpha_in + alpha_held - alpha_protocol)^2`: a constant-product estimate of the price once every holder but the protocol has sold (real swaps also follow the pool's weights and fees) |
| `tao_in`, `alpha_in` | The pool's reserves, `SubnetTAO` and `SubnetAlphaIn` |
| `alpha_out` | `SubnetAlphaOut` (setting `ALPHA_OUT`) |
| `alpha_held`, `alpha_burned` | As the settings `ALPHA_HELD` and `ALPHA_BURNED` say |
| `alpha_ratio` | `alpha_in / alpha_held` |
| `tao_locked` | `tao_in x alpha_in / (alpha_in + alpha_held - alpha_protocol)` |
| `tao_dereg_excess` | `tao_in x (alpha_in - alpha_held)^2 / (alpha_in + alpha_held)^2` when `alpha_in` is above `alpha_held`, else 0 |
| `liq_price` | `tao_in / alpha_held` for a subnet registered at or before `TaoInRefundDeploymentBlock`, else `tao_in / (alpha_in + alpha_held)` |
| `root_prop` | As the setting `ROOT_PROP` says |
| `yield_4wpct` | The forecast's 4-week yield after the price change, picked by `ROOT_SELL` and `MINER_SELL` (see [The forecast](#the-forecast)); null with `ROOT_SELL=none` |
| `burnpct` | A miner share x `MinerBurned` (setting `BURN_PCT`) |
| `observed` | The pool and subnet at block H: raw rao amounts and fixed-point bits as decimal strings (`*_rao`, `*_bits`), values made from them, and the emission terms of H+1 listed below the table. A value the build does not compute or could not check is null, with its reason in `meta.native_null_reasons.observed`. |
| `drain_note` | On every subnet whose epoch consensus is Null, the warning that a drain goes to miners, not validators, if no UID holds stake; null on the others |
| `next` | The 12 per-subnet counters after the next block's start hook, including any epoch payout in it, as decimal strings |
| `sim.miners_hold.<h>`, `sim.miners_sell.<h>` | The forecast's `price_drop_pct` and `alpha_yield_pct` at horizon `<h>` (a block count as text: `7200`, `50400`, `201600` by default); the last horizon adds `net_yield_pct` (`miners_hold`) or `est_yield_pct` (`miners_sell`). A null value has a `reason`. Absent until the first forecast result exists. |
| top level | `emission_gate_bar` (and `_bits`), `emission_bar_rank`, `block_emission` (and `_rao`), `dereg_next` and `totals`, as in the Python program's file; `next` holds the gate bar of H+1; `meta` says how the file was made, with the forecast's start block (`sim_block`), its age (`sim_age_blocks`), `forecast` (above), the settings in force (`choices`) and the stale fields |

`meta.model_pending` names what this program does not model: `sell_scenario` always (the shared
schema's fixed object, written as the Python program writes it), `totals.root_sell_tao_per_block`
(null), `yield_4wpct` while some row has it null, and `sim` while no forecast is carried.

The emission terms of H+1 in `observed`, and how each one is checked:

- `tao_emission` and `tao_emission_rao`: the subnet's TAO emission of H+1, output of the runtime's
  public functions on the state at H, checked against the emission lines of the block-start hook
  the step replays.
- `etao`: the split of the subnet's `alpha_out` of H+1 into burn, recycle, owner, validator, miner
  and gamma, in alpha and as `<part>_rao`, from the same functions. The owner, validator and miner
  parts are checked against the hook's own lines; burn, recycle and gamma only through the subnet's
  total alpha emission.
- `yield_per_day`, `yield_per_week`, `yield_per_4week` and `yield_per_year`, placed after
  `alpha_burned_pct`: 100 x 7200 x a x days / S0 for 1, 7, 28 and 365.25 days. a is the validator
  alpha that the hook of H+1 adds to `PendingValidatorEmission` (runtime public-function output,
  checked against the hook's lines), and S0 is the staked alpha base at H.
- `emission_share` and `emission_share_bits`: the subnet's share of the block emission of H+1, after
  the gate and the enable switch. A line-for-line port of the runtime's private share code
  (`subnet_emissions.rs`), checked against the hook's own shares line.
- `gate` and `gate_bits`: the subnet's gate factor in H+1, from the same port, checked only
  indirectly, through the gated shares.

When a check or guard fails, the field is null and `meta.native_null_reasons.observed` gives the
reason; the yields are also null on a row whose S0 is not above 0. A row with a zero demand share
has no gate keys, as in the Python program's file; in a block whose gate bar is 0 the gate keys are
null, with that reason.

Definitions that differ between teams, and this program's choice:

- **Yield base.** `alpha_yield_pct` divides by the opening staked alpha base: `SubnetAlphaOut` less
  protocol alpha, burned alpha, the five pending amounts and the unconverted gamma the subnet owes,
  at the start block. `YIELD_BASE` is recorded only; it sets the base of the Python program's CSV
  yield columns, which this file does not have.
- **Which miners sell.** `miners_hold`: none. `miners_sell`: all of them, at each drain: the
  miners' alpha held after the withheld share, as one unstake per subnet and drain (one swap with
  the swap fee). There is no split between individual miners.
- **Root-sell timing.** In both scenarios the root dividend bucket is sold at each drain, whole,
  through the runtime's own fee-free root-claim sale, as the Python program's root mode does; no
  hotkey's root stake changes. The binary's other scenarios hold it (`none`) or pay it into baskets
  (`root-basket`); the loop runs neither.
- **Shares frozen or moving.** Moving: the exact engine runs the runtime every block, and the fast
  engine recomputes moving prices, emission shares and the root proportion once per step by the
  chain's own code and its closed form.
- **The recycle rule.** The runtime's own: while the moving prices of the subnets that receive
  emissions sum to more than 1, root alpha accrues as pending root dividends; at 1 or less it is
  recycled.
- **The basket queue.** The loop's scenarios sell each root dividend at the drain, before it reaches
  a basket. Optional scenario `root-basket` (exact engine only; run the binary's `simulate` with
  `--scenario root-basket`, on a seed that holds the basket items listed in docs/design.md; the
  loop and compose never run it): root dividends are paid by the runtime's own payout code. Each
  validator's take is staked, the rest is queued, and the chain's own per-block flush (one
  validator per block; credits worth under 0.0005 TAO at the fast price stay queued) moves them
  into the validator's basket with no pool trade. The one assumption is the split between
  validators, taken from the start block's record. On an earlier build, in a 7,200-block run from block 9,631,888 it
  paid 2,563 root drains into baskets and the queue went from 5,480 to 3,279 credits; yields moved
  by at most 0.0000045 percentage points against `none` on the same inputs.
- **The activity cutoff** (validators go inactive when nobody sets weights). The seed carries no
  neuron state (no keys, weights or last-update blocks) and nothing in this program writes any. Its
  yield counts the validator share that the runtime drains each epoch; it does not model validators
  going inactive.

Legacy columns. At the Python program's default settings (`ROOT_SELL=all`, `MINER_SELL=all`) its
price-drop columns and its net yield use its `root` scenario, and `yield_4wpct` and its estimated
yield use `root_miner`. Here the same quantities, as the shared format defines them, are
`sim.miners_hold.<h>.price_drop_pct`, `sim.miners_hold.201600.net_yield_pct` and
`sim.miners_sell.201600.est_yield_pct`, and `yield_4wpct` follows the two settings as above.

## Default projection

Both forecast scenarios run subtensor's own code on the selected starting storage. Nobody stakes,
unstakes, swaps or calls `claim_root`; the only sales are the scenario's (above). The loop runs
them with the start block's price feed kept up and with the epoch corrections below. The chain's
own trades still run: the protocol's buy with any excess TAO each block
(`coinbase/run_coinbase.rs` lines 117-141), and gamma conversion at an epoch, which sells and buys
through the pools (`subnets/gamma.rs` lines 280-315). The exact engine also runs queued clean-up
work already in storage.

- A subnet's root alpha accrues as pending root dividends while the total moving price of the
  subnets that receive emissions is above 1, and is recycled otherwise (`coinbase/run_coinbase.rs`
  lines 398-406; the price test is at lines 581-590).
- On the chain, a root dividend goes to the validator's basket and is sold when a staker calls
  `claim_root`; the sale is recorded in `SubnetRootSellTao` (`staking/claim_root.rs` lines
  908-911). The forecast sells the whole root bucket at each drain instead, as that claim sells: an
  upper bound on root sales.

The paths are under `pallets/subtensor/src/` at the subtensor commit pinned in `Cargo.toml`.

Run by hand, the exact engine lists what it assumes in `meta.assumptions` of the file `simulate`
writes (in `root-miner`, that list's line on the block author's share of the alpha fee, "burned",
holds for the fast engine only; the exact engine pays that share to its stand-in author, as item 3
below says), and its corrections in `meta.corrections`; the fast engine lists what it leaves out in
`meta.fast.left_out`. The loop publishes only the numbers. In plain words, with the feed kept up
and the corrections on, as the loop runs it:

1. Every value names its phase: start prices are read on the starting state before any block runs,
   a horizon's prices after that block's (or step's) chain code and the forecast's own writes.
2. The only sales are the scenario's: root's bucket at each drain, and under `miners_sell` the
   miners' held alpha after it. Validators keep their alpha.
3. The exact engine names a fixed stand-in block author (one Aura authority, a public key with no
   secret), which receives the block author's fees, the author's share of the miner sale's alpha
   fee included (sold for TAO). The fast engine starts no block, so it has no author: that share is
   burned there, as the chain burns it for a block with no author.
4. No user transactions, and no governance, sudo or owner call; queued scheduler and encrypted
   calls are logged, never run. Work the chain's own code starts by itself still runs.
5. The exact engine runs the chain's own epoch schedule as in the starting storage, with its
   per-block cap and deferral. The fast engine drains each subnet once per step, at the last of
   its epoch blocks in the step (see [Fast and exact](#fast-and-exact)).
6. Gamma conversion runs as chain code, on the starting inputs (in the fast engine without the
   sale floor, the purchase ceiling and the author fee settlement).
7. The runtime code is fixed at the compiled spec version; no upgrade inside the horizon.
8. The TAO/USD price feed is sent again with the start block's value: after every block's start
   hook in the exact engine, once per step in the fast engine. (Run by hand,
   `simulate --oracle frozen` keeps the start record instead, so it ages out.)

The rest are the epoch corrections, the same in both engines. The starting state holds no neuron
state, so on it the chain's own epoch would pay server alpha to nobody, recycle the whole root
share and set the miner burned ratio to 0. The forecast corrects the subnet totals with named
writes (run by hand, the exact engine's `simulate --corrections off` runs the chain's epoch as it
is):

9. Every block, after the hook, each subnet's server and root pending emission moves from the
   chain's pending counters into the forecast's own buckets; its alpha stays in `SubnetAlphaOut`.
10. At a drain, the server and root amounts that the block's epoch took go to the buckets too (they
    can include that block's accrual and, in the first block, the pending held at the start), and
    the chain's recycle of the root amount is undone exactly. A run that cannot find that recycle
    as one exact write fails its checks.
11. Of the server bucket, the miner burned ratio's share (rounded down) is recycled or burned as
    the subnet's `RecycleOrBurn` says (unset means burn), with the chain's own functions; the rest
    is the miners' alpha (sold under `miners_sell`, held under `miners_hold`). The ratio used is the
    one before this drain: its start-block value until the subnet's first drain.
12. The miner burned ratio is then written as the chain's drain writes it: the withheld share over
    the server bucket, rounded down (0 for an empty bucket).
13. The root bucket is sold into the subnet's pool, fee-free, at the swap's minimum price, in
    chunks of at most 1000 x the pool's alpha reserve on a dynamic subnet; the TAO goes to the root subnet's reserves.
    A `ReservesTooLow` failure writes the lot off (burned); any other failure carries it to the next
    drain.
14. After a drain correction, the stored root proportion is recomputed from the corrected alpha
    outstanding.
15. Validator alpha that the epoch with no neuron state credits to nobody stays outstanding, as real
    stake would.

### The eight model settings

They are the Python program's eight settings, with its names, values and defaults (the site's
meaning, except `ALPHA_OUT`, which defaults to the chain's `SubnetAlphaOut`). Each is an
environment variable and a command-line option of the loop, and the file records the values in
force in `meta.choices`. None of them changes `next` or the forecast runs. The first five pick how
the original keys are counted, and with them five `observed` keys, as in the Python program:
`alpha_held_rao`, `eq_price`, `low_ratio_pct`, `liq_ratio_pct` and `alpha_burned_pct`. Every other
`observed` key is the same whatever the settings say.

| Setting | Default | What it changes | How to turn it off |
|---|---|---|---|
| `ALPHA_OUT` | `chain`: the chain's `SubnetAlphaOut` | The original key `alpha_out` and every original key made from it | Nothing to turn off. `site` (opt-in) adds the site's fixed patch by netuid; the chain carries its own correction since runtime 446, so the patch would count it twice. |
| `ALPHA_HELD` | `site`: `TotalAlphaStaked` + `SubnetProtocolAlpha` | `alpha_held` and the keys made from it | `unburned`: `SubnetAlphaOut` minus `AlphaBurned` |
| `ALPHA_BURNED` | `site`: the selected `alpha_out` less (`TotalAlphaStaked` + `SubnetProtocolAlpha`), whatever `ALPHA_HELD` says | `alpha_burned` and the keys made from it | `counter`: the chain's `AlphaBurned` |
| `ROOT_PROP` | `site`: R w / (R w + alpha_in + alpha_out), with the selected `alpha_out`; R = root's `SubnetTAO` in TAO, w = `TaoWeight` / (2^64 - 1) | `root_prop` | `stored`: the chain's `RootProp` / 2^32 |
| `BURN_PCT` | `site`: 0.41 x `MinerBurned` | `burnpct` | `slot`: the subnet's own miner slot of `SubnetEmissionWeights` x `MinerBurned` |
| `YIELD_BASE` | `site` | No key of this file (it is the base of the Python program's CSV yield columns) | Nothing to turn off |
| `ROOT_SELL` | `all` | Which forecast cell fills `yield_4wpct` (with `MINER_SELL`) | `none` (only with `MINER_SELL=none`): `yield_4wpct` is null |
| `MINER_SELL` | `all` | `all`: `sim.miners_sell.201600.est_yield_pct` fills `yield_4wpct`; `none`: `sim.miners_hold.201600.net_yield_pct` | `none`. `ROOT_SELL=none` with `MINER_SELL=all` is refused at start, as in the Python program. |

The forecast always runs both scenarios, whatever `ROOT_SELL` and `MINER_SELL` say. So every
choice beyond the chain's rules is opt-in (`ALPHA_OUT=site`) or named: the site's formulas in
`meta.choices`, and the forecast's assumptions above.

## Settings

The loop reads these environment variables at start. Compose passes each one from the shell, or
from an `.env` file next to `docker-compose.yml`, when it is set; an unset one takes the default
below; so does one set to an empty value or to spaces only. A value the loop cannot use stops it at
start with one line, `ERROR STOP BAD_SETTING: <the setting> ...`, and exit code 2. Compose's restart policy (`unless-stopped`) then starts it again, so `docker compose ps`
shows it restarting and the line repeats until the value is fixed.

| Variable | Default | Meaning |
|---|---|---|
| `NODE_URL` | the node on 127.0.0.1, port 9944 | The node's RPC address: `host:port`, or an http, https, ws or wss address (ws is read as http on the same port). Compose uses the host network, so 127.0.0.1 is the host's node. The `NODE_URL` line of `docker-compose.yml` is the one place to change it. |
| `REQUEST_SPACING` | `0` | Minimum seconds between two HTTP posts. Against the main network's public entrypoint or archive host, a lower value is raised to 2 s, with one `WARN` line. |
| `RETENTION_BLOCKS` | `7200` | Keep this many block files, the newest; older ones are removed. |
| `HORIZONS` | `7200,50400,201600` | Forecast horizons in blocks (1 day, 1 week, 4 weeks), positive and strictly increasing. The forecast runs to the largest one, and takes each as a 32-bit block count: the start block plus the largest horizon must stay below 2^32. `yield_4wpct` needs 201600 as the last one. |
| `OUT_DIR` | `/data` | Where every file goes, temporary files included. Under Compose keep `/data` or a folder in it: the root filesystem is read-only and only `/data` is kept. The health check reads `OUT_DIR` as given, so do not set it to spaces only. |
| `BIN` | `/usr/local/bin/dtaostats-native-s3` | The native binary. The image and compose set `/app/bin/dtaostats-native-s3`. |
| `SIM_CMD` | empty | Empty: the forecast, both scenarios (`tools/loop/forecast.py`). `off`: no forecast and no read for it. Any other value: that command prefix is run instead, with the arguments of one `simulate` run and `--scenario none` (for tests and checks; no `meta.forecast`). |
| `FORECAST_STEP` | `360` | The forecast's step in blocks: the fast engine at that step. `1` = the exact engine, the verify mode. |
| `SIM_MAX_SECONDS` | `21600` | A forecast run (both scenarios) found still going after this many seconds is stopped and counts as failed. |
| `POLL_SECONDS` | `3` | Seconds to wait before reading the finalized head again when there was no new block; after a written block the loop reads again at once. |
| `MAX_CALLS_PER_BLOCK` | `10` | HTTP posts allowed for one block; a block that needs more is skipped. If only the gamma add-on read hits the cap, the block file is still written and the forecast starts without the add-on. |
| `CATCHUP_MAX_BLOCKS` | `100` | Missed blocks up to this distance are read in order, each at its own hash; further behind, the loop jumps to the head with one `WARN`. 0 and 1 always jump. |
| `BATCH_REQUESTS` | `32` | At most this many JSON-RPC requests in one storage post or key-page post. The block-information post is always one post (8 or 9 requests with today's item list). |
| `LOG_LEVEL` | `INFO` | `DEBUG`, `INFO`, `WARN` or `ERROR`. |
| `MAX_BLOCKS` | `0` | Stop after this many block files; 0 = no limit. Under Compose the restart policy starts the loop again, so this is for runs by hand. |
| `MAX_CALLS` | `0` | A cap on the HTTP posts of the whole run; the loop stops before passing it (exit code 4). 0 = no limit. Under Compose the restart policy starts the loop again, so this is for runs by hand. |

Run by hand (`python3 tools/loop/loop.py`), `--max-blocks`, `--max-calls` and `--no-sim` win over
the environment. `CARGO_JOBS`, set in the shell, limits the parallel compile jobs of the build.

The loop also reads the eight model settings `ALPHA_OUT`, `ALPHA_HELD`, `ALPHA_BURNED`,
`ROOT_PROP`, `BURN_PCT`, `YIELD_BASE`, `ROOT_SELL` and `MINER_SELL`, described above. Compose
passes them the same way. Run by hand, the options `--alpha-out` to `--miner-sell` win over the
environment.

## Resources and node use

Measured with a stand-in node serving recorded main-network storage, unless the row says otherwise.
A post is one HTTP round trip and can carry several JSON-RPC requests.

| What | Measured | How |
|---|---|---|
| One block at the head | 3 posts, 34 requests; 895,754 B sent, 1,131,265 B received (about 2.03 MB) | One block after the loop reached the head; an earlier build (spec 497) |
| The first block after a start or after a frozen period | 3 posts, 33 requests | From the code: the same reads without the request for a block hash |
| A missed block within the catch-up limit | 2 posts, 32-33 requests | From the code: each block read at its own hash, with no head read |
| A block that starts a forecast | one more post with one request | From the code: the gamma add-on, when the start state has gamma targets |
| A poll with no new block | 1 post | From the code: the finalized head read again |
| One forecast, fast engine, default step | about 49 s (48.7 to 49.0 s over 3 runs) | Both scenarios to 4 weeks, the service pinned to one core |
| One forecast, exact engine | 1 h 46 min for `miners_hold` (6,375 s); `miners_sell` not timed | `FORECAST_STEP=1`, golden-2 `miners_hold` to 4 weeks, a shared test machine |
| Exact engine, scenario `none`, to each horizon | 1 day: 3.5 min; 1 week: 27.3 min; 4 weeks: 2.2 h (7,894 s); peak memory 158.9 MiB | One run from recorded block 9,635,978, one core of a shared machine, a build from before the miner burned change (binary sha12 `275012d070e7`) |

Compose limits the service's memory to `2g`; the in-memory `/tmp` can use `256m` of it. The
container runs as a non-root user, with a read-only root filesystem, no capabilities and no new
privileges; the loop writes only to `/data` (and the in-memory `/tmp`).

## Why our numbers differ

For the 15 original keys at the default settings, this program ports the Python program's
formulas, and `yield_4wpct` comes from this program's own forecast. For the native keys:

| Key | How to read the native value |
|---|---|
| `next` | Balances after the next block's start hook, including any epoch payout. A pending balance can shrink on a block that also accrues new emissions. |
| `sim.<scenario>.<horizon>.alpha_yield_pct` | Validator alpha drained during the horizon, as a percentage of the opening staked alpha base. The site's four-week alpha yield is 28 times its opening day rate; the native four-week value follows the simulated epochs. |
| `sim.<scenario>.<horizon>.price_drop_pct` | The fall of the pool's spot price, in percent; a negative drop is a rise. Both scenarios sell all root alpha credited at each drain, an upper bound on root sales; `miners_sell` adds every miner's sale. Protocol buys and gamma conversions also move the price. |
| `drain_note` | Set on every subnet with Null epoch consensus: there, if no UID holds stake, the drain goes to miners. The note does not check the stake itself. This matters when a drained balance is read as validator yield. |

A worked example, from a saved 720-block exact forecast, scenario `none`, that starts at block
9,631,888, for subnet 17:

- `alpha_yield_pct`: the opening staked base is 2,323,145,544,962,832 rao (`SubnetAlphaOut`
  2,956,684,214,504,077 less protocol alpha, burned alpha and the five pending amounts; this
  subnet owes no unconverted gamma). Two
  validator drains in the 720 blocks total 256,177,146,779 rao, and 100 x 256,177,146,779 /
  2,323,145,544,962,832 = 0.011027 %, the value in `sim.none.720.alpha_yield_pct`.
- `price_drop_pct`: the pool's spot price (its TAO and alpha reserves, weighted by the pool's weight,
  close to 0.5) goes from 0.0057136275 to 0.0057143148 TAO per alpha, so 100 x (1 - 0.0057143148 /
  0.0057136275) = -0.0120 %, the value in `sim.none.720.price_drop_pct`.

This checks the arithmetic of the published numbers, not the model behind them. The two forecast
scenarios use the same read-out.

## Update for new chain logic

**Where the chain logic is.** The binary links subtensor's own runtime crates at the commit pinned
in `Cargo.toml` and calls the runtime's code; it does not patch subtensor. Our code around it is
in one module per job. Where a piece of runtime code is private to its crate, we rebuild it, and
those rebuilds are what to review against the new source:

| Module | What it runs | Rebuilt runtime code to review |
|---|---|---|
| `src/main.rs` (`step`) | The next-block replay: the runtime's block-start hook on the seed | none |
| `src/drain.rs` | The drain observer: reads each epoch's drained pending emission from the runtime's own writes | the write order of `run_coinbase` and `drain_pending` it relies on (`coinbase/run_coinbase.rs`), which the exact engine's drain corrections use |
| `tools/verify/verify.py` | The offline check of a replayed block against the chain's record, on the 13 counters | the emit-set and drained-set rules (`coinbase/subnet_emissions.rs`, `coinbase/run_coinbase.rs`), written from the spec-497 source; `tools/bump.sh` lists the lines that name the spec |
| `src/terms.rs` | The emission terms of H+1, from the runtime's public functions | `mod port`: a line-for-line port of the private share and gate code (`coinbase/subnet_emissions.rs`) |
| `src/sim.rs` | The exact engine: the whole block hook every block, the forecast corrections and the root and miner sales | the miner sale's author fee settlement (`settle_alpha_fee_to_author`); the root sale's credit of the root reserves (`SubnetRootSellTao`, root's `SubnetTAO` and `SubnetAlphaOut`, `TotalStake`); the drain corrections: the undo of the root recycle and the `MinerBurned` write |
| `src/ff.rs` | The fast engine: the chain's coinbase pieces once per step | the alpha-out split of `emit_to_subnets` (`coinbase/run_coinbase.rs` lines 289-410); the epoch bookkeeping writes (`LastEpochBlock`, `LastMechansimStepBlock`, `PendingEpochAt`, `BlocksSinceLastStep`); the root sale's credit of the root reserves (the same writes as in `src/sim.rs`); the gamma conversion (`subnets/gamma.rs`); the gate bar's grid read; the closed-form moving price (`staking/stake_utils.rs`) |

**The bump.** `tools/bump.sh` moves this crate to a new subtensor release, and
`tools/drill/version-change.sh` rehearses what the service does when the node moves first.

```sh
tools/bump.sh <subtensor commit, 40 hex>                      # fetches that one commit: needs the network
tools/bump.sh <subtensor commit> --src <local subtensor clone>  # reads your clone, never fetches into it
tools/bump.sh <subtensor commit> --src <clone> --offline      # containers with no network, cargo offline
docker compose up -d --build                                  # then rebuild and restart the service
```

`tools/bump.sh` runs cargo in the pinned Rust image, so it needs Docker. `--offline` needs the
pinned Rust image and the crates already on this machine (Docker would otherwise try to pull the
image). Its steps, each printed as one `STEP <x> ok` line:

- a. It reads subtensor's `Cargo.toml`, `Cargo.lock`, the manifests of its vendored patch crates
  and the runtime and pallet sources at that commit, and the new runtime's spec version.
- b. It re-derives, from those sources, the storage declarations of every item listed in the golden
  fixtures' decls files and the recorder's item lists (these include every item of the loop's own
  decls files), and stops if an item changed its kind, hasher or key type, or is gone. This runs
  before any file of ours changes. System, Balances and Scheduler items and lines marked SKIP are
  listed as unchecked; the gamma add-on's keys, which the loop builds in code, are not checked.
- c. It rewrites `Cargo.toml`: every subtensor revision becomes the new commit, the polkadot-sdk
  fork and revision follow subtensor's, and the `[patch]` tables are regenerated from subtensor's.
- d. It rebuilds `Cargo.lock` from subtensor's own lock file, pruned by cargo to our graph, and
  stops if unused patch entries remain.
- e. It builds the binary and stops if `version` reports another spec version than the runtime
  source. An older binary with no `version` command passes, and the bump prints that this check was
  skipped.
- f. It runs the Rust tests (`cargo test --release --locked`, which include the step-1 pin of the
  fast engine) and `tests/run.sh` with the new binary. The newest spec a golden pair was recorded
  at decides: when the new runtime is that spec, the pairs run, and a pair of an older spec is
  replayed with `NATIVE_NODE_SPEC=<its spec>`; when it is not, the pairs no longer apply and
  `tests/run.sh` runs without the binary, so they are skipped.
- g. When the spec changed, it lists the source lines that name the old spec, for review, and
  prints the one command that records a new pair on your own node (`tools/bump/record-golden.sh`);
  it never runs it.
- h. It ends with `BUMP_SUMMARY` and what changed and what is left to do.

**The pins that must pass after a bump.**

- `tests/run.sh <binary>`: each golden pair's candidate bytes and its emission-terms and runtime-log
  pins (`tests/golden.sh`), and the terms suite's pins (`tests/test_terms.py`).
- `SKIP_WASM_BUILD=1 cargo test --release --locked`: the fast engine at step 1 within tolerance of
  the exact engine, both scenarios, 720 blocks from golden-2, and its gate bar reads
  (`tests/simulate_fast.rs`); the scenario and refusal tests.
- When the spec changed: record a new pair at a block of the new spec with
  `tools/bump/record-golden.sh` on your own node, then run both again.

The pins reach only as far as the recorded blocks and the 720-block comparison: no recorded pair
has an epoch drain. Review the rebuilt code in the table above against the new source.

Then rebuild and restart the service: `docker compose up -d --build`. A plain `docker compose up -d`
keeps the image with the old binary. The rebuild needs the network even after an `--offline` bump,
unless Docker already holds a layer built from the same `Cargo.lock`: a new lock file makes Docker
fetch the crates again.

The first problem stops the bump with one line, `BUMP STOP at step <x>: <what to check>`, and exit
code 1; a wrong command line exits 2 before anything changes. Once a step has changed `Cargo.toml`
and `Cargo.lock`, a stop, Ctrl-C, TERM, HUP or a reader of its output that quits first tries to put
them back byte for byte, and says whether it could; the copies stay in
`target/bump/<sha12>/before/` (a KILL cannot be caught: restore from there, or with
`git checkout -- Cargo.toml Cargo.lock`). Run at the pin it already had, on an earlier version, it
changed nothing: both Cargo files, the declaration files and the binary came out byte-equal (64 s
with a warm cache). Started with `&` from a script (a shell that is not interactive), it inherits
SIGINT ignored, so an interrupt does not stop it; TERM and HUP do.

The drill needs Docker and an image named `coldev-p3-drill-native`:

```sh
docker build -t coldev-p3-drill-native .   # the base images and crates need the network unless Docker has them cached
tools/drill/version-change.sh
```

It starts a stand-in node on 127.0.0.1 that serves the golden-2 fixture as a chain, one block every
12 s, reporting this build's runtime spec (the fixture was recorded at spec 497), and the compose
service against it with no build and no pull. It waits for the first file and
a healthy service, then makes the node report the next runtime spec (this build's + 1), as after an
upgrade: it checks that new block files keep coming, each flagged with `meta.native_spec_mismatch`,
that the service stays healthy and that it is not restarted. Then the node reports this build's
spec again, and it checks that the flag clears, still with no restart. It removes the service and
its volume at the end, and exits 0 when every check passed.

## Logs, and when something goes wrong

`docker compose logs -f native` shows the loop's lines (the per-block line is under "For the
owners" above).

In two cases the loop marks the latest file stale (`meta.stale`, with `stale_reason`,
`stale_since` and `stale_fix`); the health check then fails, the process stays up, and no new block
file is written. With no readable latest file there is nothing to mark: the loop logs one `WARN`,
and the health check fails on the missing file. A runtime upgrade of the chain is not one of them:
see the last row.

| Cause | What the loop does |
|---|---|
| The node refuses with HTTP 403 or 429 | One `ERROR`; it sends no more requests. Fix the node's rate limit, then `docker compose restart native`. |
| The binary gives no usable `version` answer | One `ERROR`; it asks again at every poll and logs one `INFO` line when the binary answers. |
| The node runs another runtime spec (the chain upgraded) | Not stale: the files keep coming. One `WARN` naming `tools/bump.sh`; every block file carries `meta.native_spec_mismatch` (the node's spec, this build's, the block since when) and the flag `spec_mismatch` in the log line. This build's runtime replays the newer state, and `meta.native_meter` shows, block by block, whether its next values still equal the chain's. The health check stays healthy and names both specs. One `INFO` line when the node runs this build's spec again. If the new runtime dropped a runtime API the loop reads, those blocks are skipped with a `WARN` each, and the health check fails on the file's age. |

Blocks finalized while the file is stale are never filled in afterwards.

A node that does not answer gives one `WARN` line per outage, naming `NODE_URL`, and retries with a
backoff that doubles up to 60 s; a block that fails 3 times is skipped. Requests go straight to
`NODE_URL`: no proxy from the environment, no redirect. A forecast run that fails logs one `WARN`;
the next one waits 60 s, doubling after each further failure up to 1 h.

## Tests

```sh
tests/run.sh [<binary>]
SKIP_WASM_BUILD=1 cargo test --release --locked
```

`tests/run.sh` runs the offline Python and shell suites with the network cut (`unshare -rn`, or
inside a namespace that has only loopback; where neither is possible it runs nothing and exits 2),
and with a binary also the three recorded pairs: 9 suites and 268 tests. The binary can be the
image's (`/app/bin/dtaostats-native-s3`) copied out, or one built on the host. Without a binary the recorded pairs and the tests that run the
binary are skipped. The terms suite's comparison with the Python program's golden-2 file runs only
when `P2_GOLDEN2_JSON` names that file. The Rust tests run separately: 59 with `cargo test` (44 unit
tests; in `tests/`, 3 for the fast engine, 9 refusals, 2 for the root scenarios and 1 for the
basket scenario); they need the Rust toolchain of the pinned build image and the network for the
crates. `SKIP_WASM_BUILD=1` skips the runtime's WebAssembly blob, which the binary does
not use, as the Dockerfile and `tools/bump.sh` do. The drill above runs against a prebuilt image.
The stand-in never renews the TAO/USD price feed, so on it a forecast refuses to start once the
recorded feed is older than the chain's limit of 300 blocks; the drill stays shorter than that.

## Dependencies

The binary links subtensor (no patches inside it) and the polkadot-sdk fork and revision that
subtensor pins, with subtensor's `[patch]` tables; `Cargo.lock` pins every package. Beyond
subtensor's crates and those polkadot-sdk crates, `Cargo.toml` names 6 crates: `parity-scale-codec`,
`scale-info`, `substrate-fixed`, `serde_json`, `hex` and `log`. The loop adds 0 packages. The
Dockerfile fetches the locked crates in its only download step, builds offline and copies the
binary into a Python image. Both base images are pinned by digest. The loop and its health check use
only the Python standard library; the image adds to the Python base image only a system user, the
binary and the loop's own files.

## Known limits

- With `network_mode: host` the container shares the host's whole network (that is how it reaches
  the node on 127.0.0.1). Inside it `unshare -rn` is not permitted, so the replay and the forecast
  run without a network namespace of their own; the binary has no network code, and one `INFO`
  line at start says so. The test suites run with the network cut on the host.
- The fast engine has no consensus branch and no per-block epoch cap (see
  [Fast and exact](#fast-and-exact)); the Null-consensus rows show the cost. Its gamma conversion
  leaves out the sale floor, the purchase ceiling and the author fee settlement.
- The step-1 pin is a tolerance (0.05 percentage points, 0.001 % relative), not a byte match.
- No recorded pair has an epoch drain, so the pairs do not test the drain rules; at spec 498
  `tools/verify/verify.py` warns that its drain rules were written for spec 497.
- Yields count aggregate drains: individual validator payouts, changes in activity and user trades
  can make a realized return differ. The miners' sale is one lot per subnet and drain, not one per
  miner.
- Every positive root drain in the forecast goes to the root bucket (correction 10 undoes the
  chain's recycle), and is then sold. The chain recycles a subnet's root share when no root earner
  qualifies (`coinbase/run_coinbase.rs` lines 1075-1085); the forecast has no rule for a subnet that
  really has none. That is future work.
- The loop's seed does not read the basket queue, so a forecast starts with it empty; the basket
  recycle check could reject a correct block if a starting state held basket entries.
- A restart publishes the last complete forecast it saved if it was made at the same
  `FORECAST_STEP` and is at most 7,200 blocks old; rows
  stop showing a forecast more than 21,600 blocks old, even while new runs keep failing.

## Next steps

- A backtest: forecasts from past blocks compared with what the chain did next.
- A comparison of the fast forecast with the Python program's forecast.
- A consensus branch in the fast engine (the chain's non-Yuma epoch rules) and the per-block epoch
  cap.
- A recorded pair with an epoch drain, at spec 498.
- A rehearsal of moving down one subtensor release.
- Faster cold starts: prefix reads on the owner's own node, and a seed of the full state.
- The payee side (who receives each payout).
- A rule for subnets with no eligible root earner in the forecast.
