# dtaostats native backend

dtaostats publishes statistics for the Bittensor subnets. This backend computes them from your own
subtensor node. A Python loop follows the node's finalized blocks and writes one JSON file per
block, with one row for every started subnet (root and subnets that have not started have no row;
`meta.not_started` lists the latter). For each block, a Rust binary that links subtensor's own
runtime (spec 498) replays the next block, and in the background it forecasts 1 day, 1 week and
4 weeks ahead. The file keeps the Python program's keys, in its order, so a page that reads one can
read the other; it adds replay and forecast fields, and leaves null, with a reason, the original
values it does not compute yet, such as `yield_4wpct`.

## At a glance

| Measured | Result | Scope |
|---|---|---|
| First block file | 9.3 s after `docker compose up`, healthy at 11.4 s | Live archive node, image already built, forecast off |
| Node use | 3 posts per block at the default batching (about 2.1 MB); about 0.33 posts/s | Live node, with the loop's 2 s spacing |
| Next block, replayed | all 13 counters equal to the chain's on 46,795 of 46,930 subnet-blocks | 361 consecutive live blocks with a gate block; a build from before the miner burned change |
| Forecast against the Python program | yields bit-equal on 126 of 128 subnets at 1 day, 1 week and 4 weeks | From golden block 2; a build with the miner burned change, before its merge |
| 4-week price drop, nobody trades | within 1 % of the published runtime reference on 104 of 129 subnets, and within 1 % of two other public implementations on 128 of 129 | From block 9,635,978; the Python program's run, which this program matches (see the cross-check) |
| Forecast run time | 1 day after 3.5 min, 1 week after 27.3 min, 4 weeks after 2.2 h | One core of a shared machine, from a recorded block; a build from before the miner burned change; no live run had the forecast on |
| Cold build | 436 s; image 43.7 MiB compressed | A machine with 12 cores and 62 GiB of memory |
| Tests | 252, with the network cut | `tests/run.sh <binary>` |

Not in this version:

- The `root_miner` selling scenario, so `yield_4wpct` is null (the Python program has it).
- A backtest of the forecast over several days against what the chain did.
- A bundled node: the loop reads a full or archive node that you run or can reach.

## What you see, and when

| When | What appears |
|---|---|
| At once | `dtaostats.json` and `blocks/dtaostats-<block>.json` for the newest finalized block: every row's 15 original keys, `observed` and `next`, no `sim` yet. Against a live archive node (prebuilt image, forecast off; measured 12-03): the first block file 9.3 s after `docker compose up`, healthy at 11.4 s, the first meter line at 18.4 s. Against an offline stand-in node the first file was there 1 s after `docker compose up` (image already built), healthy at 5 s. With the forecast on, the block that starts the first forecast first reads its gamma add-on (one more post, when the block has gamma targets), so the first file can come a little later. |
| Every finalized block, about every 12 s | A new file. Everything that describes the current state (the 15 keys, `observed`, `next`, the top-level keys, `meta`) is new in each file. |
| First forecast, after a cold start | The forecast starts at the first block. Each horizon appears in the next block file as soon as the run reaches it. In a run from a recorded block (one core; a build from before the miner burned change), 1 day came after about 3.5 min, 1 week after about 27 min and 4 weeks after about 2.2 h; no live run had the forecast on. From the first one on, rows carry `sim`, and a horizon not reached yet is null with the reason "not reached yet". |
| After that | One forecast runs at a time, from the block where it starts, and all horizons are replaced together when it ends: about every 2.2 h at the default horizons in that run. Until then the files keep the last complete forecast, and `meta.sim_age_blocks` says how old it is. A restart publishes the saved complete forecast at once if it is at most 7,200 blocks old. |

Why it takes minutes: the forecast runs each of the 201,600 blocks of four weeks through subtensor's
own block code, in the runtime's integer and fixed-point arithmetic. The forecast's own corrections
to the miner and root payouts (under Default projection) are integer writes in rao.

## For the owners: refresh, node use, install, logs

**Update frequency.** The current-state fields refresh with every finalized block, and keep doing
so while a forecast runs: block files never wait for a forecast run, only for the one gamma add-on
read of a block that starts one. The forecast refreshes when a run ends.
One run steps each block once for all horizons together, so its length is set by the largest
horizon. In one run from recorded block 9,635,978 (one core of a shared machine, a build from
before the miner burned change, binary sha12 `275012d070e7`, peak memory 158.9 MiB) the horizons
were reached after 3.5 min (1 day), 27.3 min (1 week) and 2.2 h (7,894 s, 4 weeks). No live run
had the forecast on. At a cold start each horizon is published when reached, so 1 day comes first;
after that, all three are replaced together, about every 2.2 h on one core.

**Why.** Each forecast block runs subtensor's own block code on the runtime's own integer and
fixed-point types, with no closed-form shortcut and no skipped blocks, so four weeks cost 201,600
block steps. That gives the runtime's rounding; the forecast is still a model.

**A faster refresh.** `HORIZONS` (default `7200,50400,201600`, in blocks; `tools/loop/config.py`)
sets the horizons, and the loop runs each forecast to the largest one. `HORIZONS=7200` forecasts
1 day only: 1/28 of the block steps of four weeks; the run above reached 1 day after 3.5 min. The
largest horizon sets the length of a run, so leaving out a smaller horizon saves no time.
`SIM_CMD=off` turns the forecast off.

**Node use.** Only the loop talks to the node; the binary has no network code. Under the default
compose setup (host network) the replay and the forecast run without a network namespace of their
own (see Known limits); run by hand where the kernel allows `unshare -rn`, they get one. Per new block at the
head, with the default batching, the loop sends 3 HTTP posts: the finalized head, the block
information, and the storage values, read at that one block hash (more when a list of keys needs a
second page, or with a lower `BATCH_REQUESTS`). Against a stand-in
node serving recorded main-network storage that was 34 JSON-RPC requests and about 2.03 MB per
block. On a live node, measured over 5 minutes: 3.92 node calls per block (3 per block plus empty
head polls), 0.33 calls/s, with the loop's own 2 s spacing for public hosts; over one tempo, 0.324
posts/s, every answer HTTP 200, and at least 1.999 s between posts. A block that starts a
forecast adds one post with one request when it has gamma targets (the gamma add-on), and a poll
that finds no new block is one post.
There is no node lock in the code: one loop process sends one post at a time, spaced by `REQUEST_SPACING`, at most
`MAX_CALLS_PER_BLOCK` per block and `MAX_CALLS` per run, and nothing stops a second loop from
reading the same node.

**Install.** `docker compose up` builds one image from the `Dockerfile`, in two stages from two base
images pinned by digest: `rust` (`rust@sha256:948f9b08a66e...`, the build) and `python:3.12-slim`
(`python:3.12-slim@sha256:5e2bdb1b0d54...`, the image that runs). Compose gives the image no
registry name, so it never pulls it. The binary's dependencies are those of subtensor: `Cargo.toml`
pins subtensor's commit and the polkadot-sdk fork and revision that subtensor pins, and
`Cargo.lock` holds 741 packages. `cargo fetch --locked` is the build's only download step; the
build itself runs offline. The loop and its health check use only the Python standard library:
there is no pip step and no requirements file.

**Logging.** One `INFO` line per block, for example
`block=<H> rows=<subnets> calls=<posts> MB=<sent + received> s=<seconds> read_s=<reading the node>
compute_s=<the rest> sim_age=<blocks since the forecast's start block> meter=<equal>/<compared>
flags=<gap, catch_up, sim_started, sim_finished, sim_updated, stale>` (`-` where there is no value).
At start there is one `start` line with the settings in force, the binary's runtime spec and its
sha12, then one `first file written ... s after start (block ...)` line. `WARN` and `ERROR` lines
say what happened, and some also name the setting or the command that fixes it; `LOG_LEVEL=DEBUG`
adds the stage timings.

## Run it

On the machine that runs your subtensor node, from a checkout of this repository:

```sh
docker compose up
```

The first run builds the image, and the build needs the network. One cold build, on a machine with
12 cores and 62 GiB of memory, took 7.3 min (436 s) and received about 881 MiB over the network
(the two base images and the locked Rust crates); the image is 43.7 MiB compressed (45,862,879
bytes).
After that the loop talks only to your node: by default its RPC port 9944 on 127.0.0.1 (set
`NODE_URL` for another node).
Without a node on this machine, set `NODE_URL` to any full or archive node you can reach: the live
runs in this README used a remote archive node, with the loop's 2 s spacing (about 2.1 MB per block).

The log then shows the `start` line, the `first file written` line and one line per new finalized
block. From a live run with the forecast off (the node's address replaced by `<node>`):

```text
2026-12-03T00:50:28Z INFO start version=0.1.0 node=<node> spacing_s=2 spec_version=497 bin_sha12=275012d070e7 out_dir=/data retention_blocks=7200 horizons=7200,50400,201600 sim=off choices=ALPHA_OUT=chain,ALPHA_HELD=site,ALPHA_BURNED=site,ROOT_PROP=site,BURN_PCT=site,YIELD_BASE=site,ROOT_SELL=all,MINER_SELL=all
2026-12-03T00:50:36Z INFO first file written 8.367 s after start (block 9637910)
2026-12-03T00:50:36Z INFO block=9637910 rows=130 calls=3 MB=2.115 s=8.224 read_s=7.810 compute_s=0.413 sim_age=- meter=- flags=-
2026-12-03T00:50:45Z INFO block=9637911 rows=130 calls=3 MB=2.115 s=7.349 read_s=6.864 compute_s=0.485 sim_age=- meter=130/130 flags=-
2026-12-03T00:50:49Z INFO block=9637912 rows=130 calls=3 MB=2.115 s=3.252 read_s=2.669 compute_s=0.584 sim_age=- meter=129/130 flags=-
```

The last line was read while the loop was stopping, so its read time is short.

`docker compose ps` shows the service `healthy` after the first file is written.

The files are in the Docker volume `coldev-p3_data`, mounted at `/data` in the container.
`dtaostats.json` is the latest block, and `blocks/` keeps the newest 7,200 block files
(`dtaostats-<block>.json`); a block the loop skipped has no file. Each file is written whole under a
temporary name, then renamed into place. `docker volume inspect coldev-p3_data` shows the volume's
`Mountpoint` on the Docker host.

## How we check it against the chain

- **The next block.** `next` comes from running subtensor's own block-start code on the finalized
  state of H. On two recorded block pairs from the main network, the replay reproduced the chain's
  13 counters (emissions, pending payouts, the emission gate bar, moving price and root proportion)
  bit for bit, on all 128 subnets that receive emissions. The check compares raw bytes and skips a
  value that is absent or zero on both sides. `tests/run.sh <binary>` checks both pairs.
  Both are ordinary blocks: no epoch payout and no gate refresh. The replay uses
  the parent's stored price feed and a fixed stand-in block author.
- **Every live block.** For consecutive blocks the loop processes, the meter compares the 13
  counters predicted at the earlier block with the values the finalized child holds, which can
  include later writes in that block. There is no comparison for the first block processed, after a
  gap, or when the parent hash differs. The result is in `meta.native_meter`, running totals in
  `meta.native_meter_total`, and the log line shows `meter=<subnets equal>/<subnets compared>`.
  In a 5-minute live run the next-block meter matched all 13 counters (its 12 own and the shared
  gate bar) on 3,112 of 3,120 subnet-blocks (37,456 of 37,464 distinct values: 12 per subnet and the
  gate bar once per block); the 8 unequal values were all `RootProp` on the subnet
  whose epoch ran in that block, where the epoch payout needs neuron state the light seed does not
  hold (at most 1.25e-4 relative). Over one tempo, 361 consecutive live blocks (9,638,259 to
  9,638,619, including the gate block 9,638,280; built before the miner burned change, forecast
  off), the meter matched all 13 counters on 46,795 of 46,930 subnet-blocks. All 135 unequal values
  were `RootProp`: 131 on the subnet whose epoch ran in that block (at most 1.37e-4 relative) and 4
  on subnets without an epoch in that block (at most 3.7e-7 relative, cause not established). The
  window held an epoch for 127 of the 130 subnets.

The forecast (`sim`) is a model, not a measurement, and no backtest has checked it yet; the
cross-check below compares it with the Python program's forecast of the same case.
[docs/design.md](docs/design.md) says what it assumes, what "exact" covers and how restarts work.

## Cross-check with the Python program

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

This shows where the two programs agree and why they differ; whether the model is right is for
the backtest (see Next steps).

### Against a published runtime reference

Against a published runtime reference at block 9,635,978, with both put on the same all-staked
yield base. The 1-day and 1-week counts are the same for both programs; the 4-week figures are from
the Python program's run, which this program matches except on subnets 74 and 90 (below).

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
| `yield_4wpct` | Always null: it needs the `root_miner` selling scenario, which is not built (`meta.model_pending` names it) |
| `burnpct` | A miner share x `MinerBurned` (setting `BURN_PCT`) |
| `observed` | The pool and subnet at block H: raw rao amounts and fixed-point bits as decimal strings (`*_rao`, `*_bits`), values made from them, and the emission terms of H+1 listed below the table. A value the build does not compute or could not check is null, with its reason in `meta.native_null_reasons.observed`. |
| `drain_note` | On every subnet whose epoch consensus is Null, the warning that a drain goes to miners, not validators, if no UID holds stake; null on the others |
| `next` | The 12 per-subnet counters after the next block's start hook, including any epoch payout in it, as decimal strings |
| `sim.none.<h>` | The forecast's `alpha_yield_pct` and `price_drop_pct` at horizon `<h>` (a block count as text: `7200`, `50400`, `201600` by default), null with a `reason` until reached; absent until the first forecast result exists |
| top level | `emission_gate_bar` (and `_bits`), `emission_bar_rank`, `block_emission` (and `_rao`), `dereg_next` and `totals`, as in the Python program's file; `next` holds the gate bar of H+1; `meta` says how the file was made, with the forecast's start block (`sim_block`), its age (`sim_age_blocks`), the settings in force (`choices`) and the stale fields |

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
- **Which miners sell.** None: no discretionary sales. `MINER_SELL` is recorded only.
- **Root-sell timing.** Under `none` root dividend alpha is held (under `root-basket`, paid into
  baskets). Optional scenario `root` (off by default; `simulate` with `--scenario root`) sells the
  root dividend bucket at each drain through the runtime's own fee-free root-claim sale, as the
  Python program's root mode does; no hotkey's root stake changes. Over 1 day from block
  9,635,978 its price drop, alpha yield and net yield agree with the Python program's root mode
  within 1 % on all 129 subnets (median ratio 1.0), and the root sales take in 0.1187 TAO per
  block in both. The loop has no root-sell setting; `ROOT_SELL` is recorded only.
- **Shares frozen or moving.** Moving: the runtime runs every block, so moving prices, emission
  shares and the root proportion are recomputed by its own code each block.
- **The recycle rule.** The runtime's own: while the moving prices of the subnets that receive
  emissions sum to more than 1, root alpha accrues as pending root dividends; at 1 or less it is
  recycled.
- **The basket queue.** The loop runs only `none`, whose corrections hold each root dividend at
  the drain, before it reaches a basket (13 below). Optional scenario `root-basket` (off by
  default; run the binary's `simulate` with `--scenario root-basket`, on a seed that holds the
  basket items listed in docs/design.md; the loop and compose never run it): root dividends are
  paid by the runtime's own payout code. Each validator's take is staked, the rest is queued, and
  the chain's own per-block flush (one validator per block; credits worth under 0.0005 TAO at the
  fast price stay queued) moves them into the validator's basket with no pool trade. The one
  assumption is the split between validators, taken from the start block's record. In a
  7,200-block run from block 9,631,888 it paid 2,563 root drains into baskets and the queue went
  from 5,480 to 3,279 credits; yields moved by at most 0.0000045 percentage points against `none`
  on the same inputs. With the scenario off, every yield, price drop and all 7,869 drains are
  bit-identical over 7,200 blocks to the build before it was added.
- **The activity cutoff** (validators go inactive when nobody sets weights). The seed carries no
  neuron state (no keys, weights or last-update blocks) and nothing in this program writes any. Its
  yield counts the validator share that the runtime drains each epoch; it does not model validators
  going inactive. If nobody set weights after the start block B, every validator would be inactive
  by B + 361 at the earliest, by B + 5,001 on 119 of 131 subnets, and by B + 72,001 at the latest.

Legacy columns. At the Python program's default settings (`ROOT_SELL=all`, `MINER_SELL=all`) the
price-drop columns and the net yield use the `root` scenario, and `yield_4wpct` and the estimated
yield use `root_miner`; those two settings change the scenarios there. The loop runs only the
`none` scenario (the optional `root-basket` sells nothing either), so it matches none of those
columns: `yield_4wpct` is null and named in `meta.model_pending` (`meta.sell_scenario` records
that the shared format computes it with `root_miner`), and the root-scenario price drops, the net
yield and the estimated yield are not in this file (there is no forecast CSV). Its own forecast
cells are `sim.none.<h>`.

## Default projection

The loop's forecast scenario, `none` (the binary's default; `root-basket` is optional and off by
default), runs subtensor's own block code on the selected starting
storage with no discretionary sales: nobody stakes, unstakes, swaps or calls `claim_root`. The loop
runs it with the start block's price feed kept up and with the epoch corrections below. The chain's
own trades still run: the protocol's buy with any excess TAO each block (`coinbase/run_coinbase.rs`
lines 117-141), gamma conversion at an epoch, which sells and buys through the pools and pays their
fee (`subnets/gamma.rs` lines 280-315), and queued clean-up work already in storage.

- A subnet's root alpha accrues as pending root dividends while the total moving price of the
  subnets that receive emissions is above 1, and is recycled otherwise (`coinbase/run_coinbase.rs`
  lines 398-406; the price test is at lines 581-590). At an epoch the chain queues a root dividend
  for the validator's basket, and the flush credits it as it is, with no swap, no fee and no sell
  pressure (`staking/basket_flush.rs` lines 408-419).
- A basket is redeemed when a staker calls `claim_root` (`coinbase/block_step.rs` line 34); that
  call sells, and the sale is recorded in `SubnetRootSellTao` (`staking/claim_root.rs` lines
  908-911). The chain's own clean-up can also sell a dividend owed on a dissolved subnet
  (`staking/basket_flush.rs` lines 296-313).

The paths are under `pallets/subtensor/src/` at the subtensor commit pinned in `Cargo.toml`. In the
forecast nobody calls `claim_root`, and under `none` the corrections hold the root share before it
reaches a basket (13 below).

Each forecast lists what it assumes, in the program's words, in `meta.assumptions` of the file that
`simulate` writes (the loop publishes only the numbers from it). In plain words, with the feed kept
up and the corrections on, as the loop runs it:

1. Every value names its phase: start prices are read on the starting state before any block runs,
   a horizon's prices after that block's subtensor start hook and the forecast's own writes.
2. No discretionary sales: miners and validators keep their alpha, and root dividends stay unsold.
3. A fixed stand-in block author receives the pool fees.
4. No user transactions, and no governance, sudo or owner call; queued scheduler and encrypted
   calls are logged, never run. Work the chain's own code starts by itself still runs.
5. The chain's own epoch schedule runs as in the starting storage, with its per-block cap and
   deferral.
6. Gamma conversion runs as chain code inside the block, on the starting inputs.
7. The runtime code is fixed at the compiled spec version; no upgrade inside the horizon.
8. The TAO/USD price feed is sent again after every block's subtensor start hook, with the start
   block's value. (Run by hand, `simulate --oracle frozen` keeps the start record instead, so it
   ages out.)

The rest are the epoch corrections. The starting state holds no neuron state, so on it the chain's
own epoch would pay server alpha to nobody, recycle the whole root share and set the miner burned
ratio to 0. The forecast corrects the subnet totals with named writes, each counted in
`meta.corrections` of its file (run by hand, `simulate --corrections off` runs the chain's epoch as
it is):

9. Every block, after the hook, each subnet's server and root pending emission moves from the
   chain's pending counters into the forecast's own buckets; its alpha stays in `SubnetAlphaOut`.
10. At a drain, the server and root amounts that the block's epoch took go to the buckets too (they
    can include that block's accrual and, in the first block, the pending held at the start), and
    the chain's recycle of the root amount is undone exactly. A run that cannot find that recycle
    as one exact write fails its checks.
11. Of the server bucket, the miner burned ratio's share (rounded down) is recycled or burned as
    the subnet's `RecycleOrBurn` says (unset means burn), with the chain's own functions; the rest
    is alpha held. The ratio used is the one before this drain: its start-block value until the
    subnet's first drain.
12. The miner burned ratio is then written as the chain's drain writes it: the withheld share over
    the server bucket, rounded down (0 for an empty bucket).
13. The root bucket is alpha held, unsold.
14. After a drain correction, the stored root proportion is recomputed from the corrected alpha
    outstanding.
15. Validator alpha that the epoch with no neuron state credits to nobody stays outstanding, as real
    stake would.

### The eight model settings

They are the Python program's eight settings, with its names, values and defaults (the site's
meaning, except `ALPHA_OUT`, which defaults to the chain's `SubnetAlphaOut`). Each is an
environment variable and a command-line option of the loop, and the file records the values in
force in `meta.choices`. None of them changes `next` or the forecast. The first five pick how the
original keys are counted, and with them five `observed` keys, as in the Python program:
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
| `ROOT_SELL` | `all` | No value: it is recorded in `meta.choices` only, and the forecast is always the case where nobody sells | `none` records the case the forecast runs |
| `MINER_SELL` | `all` | No value, as `ROOT_SELL` | `none`, as `ROOT_SELL`. `ROOT_SELL=none` with `MINER_SELL=all` is refused at start. |

So every choice beyond the chain's rules is opt-in (`ALPHA_OUT=site`) or named: the site's
formulas in `meta.choices`, and the forecast's assumptions and corrections in its own file.

## Settings

The loop reads these environment variables at start. Compose passes each one from the shell, or
from an `.env` file next to `docker-compose.yml`, when it is set; an unset one takes the default
below; so does one set to an empty value or to spaces only. A value the loop cannot use stops it at
start with one line, `ERROR STOP BAD_SETTING: <the setting> ...`, and exit code 2 (a `NODE_URL`
that does not parse as a URL at all, such as one with a broken port, stops it with a Python error
instead). Compose's restart policy (`unless-stopped`) then starts it again, so `docker compose ps`
shows it restarting and the line repeats until the value is fixed.

| Variable | Default | Meaning |
|---|---|---|
| `NODE_URL` | the node on 127.0.0.1, port 9944 | The node's HTTP or HTTPS RPC address. Compose uses the host network, so 127.0.0.1 is the host's node. |
| `REQUEST_SPACING` | `0` | Minimum seconds between two HTTP posts. Against the main network's public entrypoint or archive host, a lower value is raised to 2 s, with one `WARN` line. |
| `RETENTION_BLOCKS` | `7200` | Keep this many block files, the newest; older ones are removed. |
| `HORIZONS` | `7200,50400,201600` | Forecast horizons in blocks (1 day, 1 week, 4 weeks), positive and strictly increasing. The forecast runs to the largest one, and takes each as a 32-bit block count: the start block plus the largest horizon must stay below 2^32. |
| `OUT_DIR` | `/data` | Where every file goes, temporary files included. Under Compose keep `/data` or a folder in it: the root filesystem is read-only and only `/data` is kept. The health check reads `OUT_DIR` as given, so do not set it to spaces only. |
| `BIN` | `/usr/local/bin/dtaostats-native-s3` | The native binary. The image sets `/app/bin/dtaostats-native-s3`. |
| `SIM_CMD` | empty | Empty runs `<BIN> simulate`. `off` runs no forecast and no read for it. |
| `SIM_MAX_SECONDS` | `21600` | A forecast run found still going after this many seconds is stopped and counts as failed. |
| `POLL_SECONDS` | `3` | Seconds to wait before reading the finalized head again when there was no new block; after a written block the loop reads again at once. |
| `MAX_CALLS_PER_BLOCK` | `10` | HTTP posts allowed for one block; a block that needs more is skipped. If only the gamma add-on read hits the cap, the block file is still written and the forecast starts without the add-on. |
| `CATCHUP_MAX_BLOCKS` | `100` | Missed blocks up to this distance are read in order, each at its own hash; further behind, the loop jumps to the head with one `WARN`. 0 and 1 always jump. |
| `BATCH_REQUESTS` | `32` | At most this many JSON-RPC requests in one storage post or key-page post. The block-information post is always one post (8 or 9 requests with today's item list). |
| `LOG_LEVEL` | `INFO` | `DEBUG`, `INFO`, `WARN` or `ERROR`. |
| `MAX_BLOCKS` | `0` | Stop after this many block files; 0 = no limit. |
| `MAX_CALLS` | `0` | A cap on the HTTP posts of the whole run; the loop stops before passing it. 0 = no limit. |

Run by hand (`python3 tools/loop/loop.py`), `--max-blocks`, `--max-calls` and `--no-sim` win over
the environment. `CARGO_JOBS`, set in the shell, limits the parallel compile jobs of the build.

The loop also reads the eight model settings `ALPHA_OUT`, `ALPHA_HELD`, `ALPHA_BURNED`,
`ROOT_PROP`, `BURN_PCT`, `YIELD_BASE`, `ROOT_SELL` and `MINER_SELL`, described under Default
projection. Compose passes them the same way. Run by hand, the options `--alpha-out` to
`--miner-sell` win over the environment.

## Resources and node use

Measured with a stand-in node serving recorded main-network storage, unless the row says otherwise.
A post is one HTTP round trip and can carry several JSON-RPC requests.

| What | Measured | How |
|---|---|---|
| One block at the head | 3 posts, 34 requests; 895,754 B sent, 1,131,265 B received (about 2.03 MB) | One block after the loop reached the head |
| The first block after a start or after a frozen period | 3 posts, 33 requests | From the code: the same reads without the request for a block hash |
| A missed block within the catch-up limit | 2 posts, 32-33 requests | From the code: each block read at its own hash, with no head read |
| A block that starts a forecast | one more post with one request | From the code: the gamma add-on, when the start state has gamma targets |
| A poll with no new block | 1 post | From the code: the finalized head read again |
| Forecast time to each horizon | 1 day: 3.5 min; 1 week: 27.3 min; 4 weeks: 2.2 h (7,894 s) | One run from recorded block 9,635,978, one core of a shared machine, a build from before the miner burned change (binary sha12 `275012d070e7`) |
| Forecast memory | peak 158.9 MiB | The same run |

Compose limits the service to 4 CPUs and `2g` of memory; the in-memory `/tmp` can use `256m` of
it. The container runs as a non-root user, with a read-only root filesystem, no capabilities and
no new privileges; the loop writes only to `/data` (and the in-memory `/tmp`).

## Why our numbers differ

For the 15 original keys at the default settings, this program ports the Python program's formulas;
`yield_4wpct` is null here. For the native keys:

| Key | How to read the native value |
|---|---|
| `next` | Balances after the next block's start hook, including any epoch payout. A pending balance can shrink on a block that also accrues new emissions. |
| `sim.none.<horizon>.alpha_yield_pct` | Validator alpha drained during the horizon, as a percentage of the opening staked alpha base. The site's four-week alpha yield is 28 times its opening day rate; the native four-week value follows the simulated epochs. |
| `sim.none.<horizon>.price_drop_pct` | The fall of the pool's spot price, in percent. The site's price drops and its net four-week yield assume that all newly credited root alpha is sold at each epoch, an upper bound on sales. The native forecast assumes nobody sells, so under comparable conditions expect a smaller drop. Protocol buys and gamma conversions can still move the price. |
| `drain_note` | Set on every subnet with Null epoch consensus: there, if no UID holds stake, the drain goes to miners. The note does not check the stake itself. This matters when a drained balance is read as validator yield. |

A worked example, from a saved 720-block forecast that starts at block 9,631,888, for subnet 17:

- `alpha_yield_pct`: the opening staked base is 2,323,145,544,962,832 rao (`SubnetAlphaOut`
  2,956,684,214,504,077 less protocol alpha, burned alpha and the five pending amounts; this
  subnet owes no unconverted gamma). Two
  validator drains in the 720 blocks total 256,177,146,779 rao, and 100 x 256,177,146,779 /
  2,323,145,544,962,832 = 0.011027 %, the value in `sim.none.720.alpha_yield_pct`.
- `price_drop_pct`: the pool's spot price (its TAO and alpha reserves, weighted by the pool's weight,
  close to 0.5) goes from 0.0057136275 to 0.0057143148 TAO per alpha, so 100 x (1 - 0.0057143148 /
  0.0057136275) = -0.0120 %, the value in `sim.none.720.price_drop_pct`. A negative drop is a rise.

This checks the arithmetic of the published numbers, not the model behind them.

## Merging a subtensor upgrade

Two tools: `tools/bump.sh` moves this crate to a new subtensor release, and
`tools/drill/version-change.sh` rehearses what the service does when the node moves first.

```sh
tools/bump.sh <subtensor commit, 40 hex>                      # fetches that one commit: needs the network
tools/bump.sh <subtensor commit> --src <local subtensor clone>  # reads your clone, never fetches into it
tools/bump.sh <subtensor commit> --src <clone> --offline      # containers with no network, cargo offline
docker compose up --build                                     # then rebuild and restart the service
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
- f. It runs the Rust tests (`cargo test`) and `tests/run.sh` with the new binary. When the spec
  changed, the recorded pairs no longer apply: it runs `tests/run.sh` without the binary, so they
  are skipped.
- g. When the spec changed, it lists the source lines that name the old spec, for review, and
  prints the one command that records a new pair on your own node (`tools/bump/record-golden.sh`);
  it never runs it.
- h. It ends with `BUMP_SUMMARY` and what changed and what is left to do.

Then rebuild and restart the service: `docker compose up --build`. A plain
`docker compose up` keeps the image with the old binary. The rebuild needs the network even after an
`--offline` bump, unless Docker already holds a layer built from the same `Cargo.lock`: a new lock
file makes Docker fetch the crates again.

The first problem stops the bump with one line, `BUMP STOP at step <x>: <what to check>`, and exit
code 1; a wrong command line exits 2 before anything changes. Once a step has changed `Cargo.toml`
and `Cargo.lock`, a stop, Ctrl-C, TERM, HUP or a reader of its output that quits first tries to put
them back byte for byte, and says whether it could; the copies stay in
`target/bump/<sha12>/before/` (a KILL cannot be caught: restore from there, or with
`git checkout -- Cargo.toml Cargo.lock`). Run at the current pin, it
changed nothing: both Cargo files, the 6 declaration files and the binary came out byte-equal (64 s
with a warm cache). Started with `&` from a script (a shell that is not interactive), it inherits
SIGINT ignored, so an interrupt does not stop it; TERM and HUP do.

The drill needs Docker and an image named `coldev-p3-drill-native`:

```sh
docker build -t coldev-p3-drill-native .   # the crate download needs the network unless Docker has it cached
tools/drill/version-change.sh
```

It starts a stand-in node on 127.0.0.1 that serves the golden-2 fixture as a chain, one block every
12 s, and the compose service against it with no build and no pull. It waits for the first file and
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

A node that does not answer gives `WARN` lines and retries, waiting up to 60 s; a block that fails
3 times is skipped. Requests go straight to `NODE_URL`: no proxy from the environment, no redirect.
A forecast run that fails logs one `WARN`; the next one waits 60 s, doubling after each further
failure up to 1 h.

## Tests

```sh
tests/run.sh [<binary>]
cargo test --release --locked
```

`tests/run.sh` runs the offline Python and shell suites with the network cut (`unshare -rn`, or
inside a namespace that has only loopback), and with a binary also the two recorded pairs: 9
suites and 252 tests, 250 in the eight suites (11 + 14 + 32 + 36 + 13 + 121 + 11 + 12) and the 2
recorded pairs. Without a binary the recorded pairs and the tests that run the binary are
skipped. The terms suite's comparison with the Python program's golden-2 file runs only when
`P2_GOLDEN2_JSON` names that file. The Rust tests run separately, with `cargo test`. The drill
above runs against a prebuilt image. The stand-in never renews the TAO/USD price feed, so on it a
forecast refuses to start once the recorded feed is older than the chain's limit of 300 blocks; the
drill stays shorter than that.

## Dependencies

The binary links subtensor (no patches inside it) and the polkadot-sdk fork and revision that
subtensor pins, with subtensor's `[patch]` tables; `Cargo.lock` holds 741 packages. Beyond
subtensor's crates and those polkadot-sdk crates, `Cargo.toml` names 6 crates: `parity-scale-codec`,
`scale-info`, `substrate-fixed`, `serde_json`, `hex` and `log`. The loop adds 0 packages. The Dockerfile
fetches the locked crates in its only download step, builds offline and copies the binary into a
Python image. Both base images are pinned by digest. The loop and its health check use only the
Python standard library; the image adds to the Python base image only a system user, the binary
and the loop's own files.

## Known limits

- With `network_mode: host` the container shares the host's whole network (that is how it reaches
  the node on 127.0.0.1). Inside it `unshare -rn` is not permitted, so the native step and the
  forecast run without a network namespace of their own (the binary has no network code); one
  `INFO` line at start says so. The test suites run with the network cut on the host.
- The loop forecasts only the `none` scenario (nobody sells); `root-basket`, also with no sales,
  is an optional binary scenario, off by default. Yields count aggregate drains: individual
  validator payouts, changes in activity and user trades can make a realized return differ.
- Every positive root drain in the forecast is held (correction 10 undoes the chain's recycle). The
  chain recycles a subnet's root share when no root earner qualifies (`coinbase/run_coinbase.rs`
  lines 1075-1085); the forecast has no rule for a subnet that really has none. That is future work.
- The loop's seed does not read the basket queue, so a forecast starts with it empty; the basket recycle
  check could reject a correct block if a starting state held basket entries.
- Before the first forecast result, rows have no `sim`; a horizon not reached yet has null cells.
  A restart publishes the last complete forecast it saved if it is at most 7,200 blocks old; rows
  stop showing a forecast more than 21,600 blocks old, even while new runs keep failing.

## Next steps

- The `root_miner` selling scenario, and the loop running `none`, `root` and `root_miner` as three forecast processes in parallel.
- A backtest: forecasts from past blocks compared with what the chain did next.
- A rehearsal of moving down one subtensor release.
- Faster cold starts: prefix reads on the owner's own node, and a seed of the full state.
- The payee side (who receives each payout) and the forecast CSV.
- A rule for subnets with no eligible root earner in the forecast.
