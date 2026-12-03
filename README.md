# dtaostats native backend

dtaostats publishes statistics for every Bittensor subnet. This backend computes them from your own
subtensor node. A Python loop follows the node's finalized blocks and writes one JSON file per
block. For each block, a Rust binary that links subtensor's own runtime (spec 497) replays the next
block, and in the background it forecasts the coming weeks. The file has the same keys as the
Python program's file, so a page that reads one can read the other.

## Run it

On the machine that runs your subtensor node, from a checkout of this repository:

```sh
docker compose up
```

The first run builds the image, and the build needs the network: @COLD_BUILD_JUDGE_MIN@ min on a
clean machine, @DOWNLOAD_MB@ downloaded (the two base images and the locked Rust crates), for an
image of @IMAGE_SIZE_MB@. After that the loop talks only to your node: by default its RPC port 9944
on 127.0.0.1 (set `NODE_URL` for another node).

In the first two minutes you see:

- one `start` line with the settings in force and the runtime spec of the binary;
- `first file written ... s after start (block ...)`. Against a stand-in node the first file was
  there 1 s after `docker compose up` (image already built); against a live node: @FIRST_OUTPUT_S@ s;
- then one line per new finalized block, about every 12 s:

```text
@LOG_LINES@
```

- `docker compose ps` shows the service `healthy` (5 s after the start in the stand-in run);
- the forecast cells stay null ("not reached yet") until the forecast gets there: about 3.5 min for
  one day ahead, 32 min for one week and 2.4 h for four weeks (see Resources).

The files are in the Docker volume `coldev-p3_data`, mounted at `/data` in the container.
`dtaostats.json` is the latest block, and `blocks/dtaostats-<block>.json` keeps the last 7,200
blocks. Each file is written whole under a temporary name, then renamed into place.
`docker volume inspect coldev-p3_data` shows the volume's `Mountpoint` on the host.
@HOST_PATH_CONFIRMED@

## How we know it is exact

- **The next block.** `next` comes from running subtensor's own block-start code on the finalized
  state. On two recorded block pairs from the main network, the replay reproduced the chain's 13
  counters (emissions, pending payouts, the emission gate bar, moving price and root proportion)
  bit for bit, on all 128 subnets that receive emissions. `tests/run.sh <binary>` checks both pairs.
  Both are ordinary blocks with no epoch payout; the live meter covers the rest.
- **Every live block.** The loop compares what it predicted at block H with what the chain recorded
  at H+1. The result is in `meta.native_meter`, running totals in `meta.native_meter_total`, and
  the log line shows `meter=<subnets equal>/<subnets>`. @METER_RESULT@
- **The original keys.** At the shared default settings, the file was compared with the Python
  program's file at the same block: @PARITY_DEFAULTS@.

The forecast (`sim`) is a model, not a measurement, and no backtest has checked it yet; the
cross-check below compares it with the Python program's forecast of the same model.
[docs/design.md](docs/design.md) says what it assumes, what "exact" covers and how restarts work.

## Cross-check with the Python program

The Python program forecasts the same case, nobody sells, with its own code. Both forecasts ran
four weeks from golden block 2 (the recorded fixture, block 9,631,888), scenario `none`, and were
compared subnet by subnet at each horizon. Integers must be equal; `alpha_yield_pct` must agree to
a relative 1e-13, and `price_drop_pct`, which can be close to 0, to 1e-13 percentage points plus a
relative 1e-13.

The start values, held alpha and the start price bits, are equal on all 128 subnets. Each cell
below gives the subnets equal within the tolerance, of 128 (bit-equal in brackets), then the
largest difference: relative for the yield, as a fraction of the end price for the price drop.

| Horizon | Yield | Price drop |
|---|---|---|
| 1 day | 119 (119), max rel 1.8e-4 | 81 (27), max 7.0e-11 of the end price |
| 1 week | 90 (85), max 1.3e-3 | 78 (25), max 2.8e-9 |
| 4 weeks | 73 (70), max 4.5e-3 | 71 (24), max 3.9e-8 |

The differences fall in two classes:

1. Subnets 74 and 90. The Python program does not read the subnet's recycle-or-burn setting
   (`RecycleOrBurn`), so it burns where the chain recycles (`coinbase/run_coinbase.rs` lines
   840-847, `coinbase/alpha.rs` lines 39-49); this program follows the chain. Without these two
   subnets, the largest yield difference is a relative 3.4e-11 at one day, 4.5e-10 at one week and
   1.8e-9 at four weeks.
2. The rest. One fixed-point step, @CROSSCHECK_STEP@, truncates by 1 rao differently in the
   first 128 blocks, and the difference then grows. This program runs the chain's own code for
   that step.

To reproduce, run both forecasts from golden block 2, then compare the cells `sim.none.<h>` per
subnet at each horizon, with the tolerances above:

```sh
# This program:
dtaostats-native-s3 simulate <seed.json> <decls.txt> <out_dir> --label golden2 --blocks 201600 \
  --horizons 7200,50400,201600 --scenario none --oracle maintained --corrections on
# The Python program:
@CROSSCHECK_CMD@
```

This shows where the two programs agree and why they differ; whether the model is right is for
the backtest (see Next steps).

## What is in the file

Each subnet is one row, `sn<netuid>`: first the 15 original keys, in the order of today's file;
then `observed`, the pool and subnet at block H (raw rao amounts and fixed-point bits as decimal
strings); `next`, the counters after the next block's start, including any epoch payout in it;
`sim.none.<horizon>`, the forecast's `alpha_yield_pct` and `price_drop_pct` at each horizon (a block
count written as text: `7200`, `50400`, `201600` by default), null with a `reason` until reached;
and `drain_note` where it applies. `meta` gives the forecast's base block (`sim_block`), its age
(`sim_age_blocks`) and the stale fields.

## Default projection

The forecast's one scenario, `none`, is the chain's own rules with no trade added:

- At a drain the chain makes no trade. A subnet's root alpha accrues as pending root dividends
  while the total moving price of the subnets that receive emissions is above 1, and is recycled
  otherwise (`coinbase/run_coinbase.rs` lines 398-406; the price test is at lines 581-590). A root
  dividend is credited into the validator's basket as it is, with no swap, no fee and no sell
  pressure (`staking/basket_flush.rs` lines 408-419).
- A basket is redeemed only when a staker calls `claim_root`; nothing swaps it by itself
  (`coinbase/block_step.rs` line 34). That call is where the sale happens, and it is recorded in
  `SubnetRootSellTao` (`staking/claim_root.rs` lines 908-911).

The paths are under `pallets/subtensor/src/` at the subtensor commit pinned in `Cargo.toml`. In the
forecast nobody calls `claim_root`, unstakes or trades.

Each forecast lists what it assumes, in the program's words, in `meta.assumptions` of the file that
`simulate` writes (the loop publishes only the numbers from it). The loop always runs it with the
start block's price feed kept up and the epoch corrections on, and then the list is:

1. Every value names its phase: start prices are read on the starting state before any block runs,
   later prices after the block's subtensor start hook and the forecast's own writes.
2. No discretionary sales: miners and validators keep their alpha, and root dividends stay unsold.
3. A fixed stand-in block author receives the pool fees.
4. No user transactions; governance and owner parameters stay as at the start block; queued
   scheduler and encrypted calls are logged, never run.
5. The chain's own epoch schedule runs as recorded, with its per-block cap and deferral; every
   epoch slot is taken as consistent.
6. Gamma conversion runs as chain code inside the block, on the recorded inputs.
7. The runtime code is fixed at the compiled spec version; no upgrade inside the horizon.
8. The TAO/USD price feed is sent again after every block's subtensor start hook, with the start
   block's value. (Run by hand, `simulate --oracle frozen` keeps the start record instead, so it
   ages out.)

The rest are the epoch corrections. A starting state holds no neuron state, so on it the chain's
own epoch would pay server alpha to nobody, recycle the whole root share and set the miner burned
ratio to 0. The forecast corrects for that with named writes, each counted in `meta.corrections`
of its file (run by hand, `simulate --corrections off` runs the chain's epoch as it is):

9. Server and root pending emission are set aside every block, so the epoch with no neurons pays
   and recycles none of them.
10. At a drain, the drain block's own server and root amounts are set aside and the root recycle
    is undone.
11. The miner burned ratio is held at its start-block value.
12. At a drain, the withheld miner share of the set-aside server alpha is recycled or burned as the
    subnet's recycle-or-burn setting says (unset means burn); the rest is alpha held.
13. Root dividends are alpha held, unsold.
14. After a drain correction, the stored root proportion is recomputed from the corrected alpha
    outstanding.
15. Validator alpha that the epoch with no neurons credits to nobody stays outstanding, as real
    stake would.

### The eight model settings

They are the Python program's eight settings, with its names, values and defaults (the site's
meaning, except `ALPHA_OUT`, which defaults to the chain's `SubnetAlphaOut`). Each is an
environment variable and a command-line option of the loop, and the file records the values in
force in `meta.choices`. None of them changes `observed`, `next` or the forecast, which always use
the chain's own numbers.

| Setting | Default | What it changes | How to turn it off |
|---|---|---|---|
| `ALPHA_OUT` | `chain`: the chain's `SubnetAlphaOut` | The original key `alpha_out` and every original key made from it | Nothing to turn off. `site` (opt-in) adds the site's fixed patch by netuid; the chain carries its own correction since runtime 446, so the patch would count it twice. |
| `ALPHA_HELD` | `site`: `TotalAlphaStaked` + `SubnetProtocolAlpha` | `alpha_held` and the original keys made from it | `unburned`: `SubnetAlphaOut` minus `AlphaBurned` |
| `ALPHA_BURNED` | `site`: the site's alpha_out less the site's alpha_held | `alpha_burned` and the original keys made from it | `counter`: the chain's `AlphaBurned` |
| `ROOT_PROP` | `site`: R*w / (R*w + alpha_in + alpha_out), with the site's alpha_out | `root_prop` and the original keys made from it | `stored`: the chain's `RootProp` / 2^32 |
| `BURN_PCT` | `site`: 0.41 x `MinerBurned` | `burnpct` | `slot`: the subnet's own miner slot of `SubnetEmissionWeights` x `MinerBurned` |
| `YIELD_BASE` | `site` | No key of this file (it is the base of the Python program's CSV yield columns) | Nothing to turn off |
| `ROOT_SELL` | `all` | No value: it is recorded in `meta.choices` only, and the forecast is always the case where nobody sells | `none` records the case the forecast runs |
| `MINER_SELL` | `all` | No value, as `ROOT_SELL` | `none`, as `ROOT_SELL`. `ROOT_SELL=none` with `MINER_SELL=all` is refused at start. |

So every choice beyond the chain's rules is opt-in (`ALPHA_OUT=site`) or named: the site's
formulas in `meta.choices`, and the forecast's assumptions and corrections in its own file.

## Settings

The loop reads these environment variables at start. Compose passes each one from the shell, or
from an `.env` file next to `docker-compose.yml`, when it is set; an unset one takes the default
below; so does one set to an empty value or to spaces only. A value the loop cannot use stops it at start with one line,
`ERROR STOP BAD_SETTING: <the setting> ...`, and exit code 2. Compose's restart policy then starts
it again, waiting up to one minute between tries, so `docker compose ps` shows it restarting and the
same line repeats until the value is fixed.

| Variable | Default | Meaning |
|---|---|---|
| `NODE_URL` | the node on 127.0.0.1, port 9944 | The node's HTTP or HTTPS RPC address. Compose uses the host network, so 127.0.0.1 is the host's node. |
| `REQUEST_SPACING` | `0` | Minimum seconds between two HTTP posts. Against the main network's public entrypoint or archive host, a lower value is raised to 2 s, with one `WARN` line. |
| `RETENTION_BLOCKS` | `7200` | Keep this many block files; older ones are removed. |
| `HORIZONS` | `7200,50400,201600` | Forecast horizons in blocks (1 day, 1 week, 4 weeks), positive and strictly increasing. |
| `OUT_DIR` | `/data` | Where every file goes, temporary files included. |
| `BIN` | `/usr/local/bin/dtaostats-native-s3` | The native binary. The image sets `/app/bin/dtaostats-native-s3`. |
| `SIM_CMD` | empty | Empty runs `<BIN> simulate`. `off` runs no forecast and no read for it. |
| `SIM_MAX_SECONDS` | `21600` | A forecast run still going after this many seconds is stopped and counts as failed. |
| `POLL_SECONDS` | `3` | Seconds between two reads of the finalized head. |
| `MAX_CALLS_PER_BLOCK` | `10` | HTTP posts allowed for one block; reaching it skips the block. |
| `CATCHUP_MAX_BLOCKS` | `100` | Missed blocks up to this distance are read in order, each at its own hash; further behind, the loop jumps to the head with one `WARN`. 0 and 1 always jump. |
| `BATCH_REQUESTS` | `32` | JSON-RPC requests in one HTTP post at most. |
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

Measured with a stand-in node serving recorded main-network storage. A post is one HTTP round trip
and can carry several JSON-RPC requests.

| What | Measured | How |
|---|---|---|
| One block at the head | 3 posts, 34 requests; 895,754 B sent, 1,131,265 B received (about 2.03 MB) | One block after the loop reached the head |
| First block, or the head after a jump | 3 posts, 33 requests | Reading a new head |
| A missed block within the catch-up limit | 2 posts, 32-33 requests | Each block read at its own hash |
| A block that starts a forecast | 4 posts, 34 requests; 4,599 B more sent, 4,747 B more received | Against the steady block |
| A poll with no new block | 1 post; 70 B sent, 102 B received | The same finalized head polled again |
| Time per block | median 0.349 s, maximum 0.411 s | The loop following the stand-in; the node's own response time not included |
| Block files | 242,804-242,855 B each; about 1.75 GB for 7,200 files | File sizes times the default retention |
| Loop memory | 35.9 MiB | Following blocks with the forecast off |
| Rebuild with the crates cached | 8 s | Offline, the dependency layer reused |
| Forecast time to each horizon | 1 day: 3.5 min; 1 week: 31.8 min; 4 weeks: 146.2 min | One run from a recorded block, one core of a shared machine (load average about 8-11), an earlier build of the same forecast |
| Forecast memory | peak 158.6 MiB | The same run |

Compose limits the service to 4 CPUs and `2g` of memory; the in-memory `/tmp` can use `256m` of
it. The container runs as a non-root user, with a read-only root filesystem, no capabilities and
no new privileges; the loop writes only to `/data`.

## Why our numbers differ

For the 15 original keys at the default settings, the Python program's README section "Why our
numbers differ" applies. For the native keys:

| Key | How to read the native value |
|---|---|
| `next` | Balances after the next block's start hook, including any epoch payout. A pending balance can shrink on a block that also accrues new emissions. |
| `sim.none.<horizon>.alpha_yield_pct` | Validator alpha drained during the horizon, as a percentage of the opening staked alpha base. The site's four-week alpha yield is 28 times its opening day rate; the native four-week value follows the simulated epochs. |
| `sim.none.<horizon>.price_drop_pct` | The fall of the pool's spot price, in percent. The site's price drops and its net four-week yield assume that all newly credited root alpha is sold at each epoch, an upper bound on sales. The native forecast assumes nobody sells, so expect a smaller drop. Protocol buys and gamma conversions can still move the price. |
| `drain_note` | Marks the subnets where, under null consensus with no UID holding stake, the drain goes to miners. This matters when a drained balance is read as validator yield. |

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

## Moving to a new subtensor release

```sh
tools/bump.sh <subtensor commit> [--src <local subtensor clone>] [--offline]
```

It runs cargo in the pinned Rust image, so it needs Docker. With `--src` it reads that commit from
your clone; without it, it fetches that one commit, which needs the network. `--offline` (with
`--src`) uses no network at all and needs the crates in your cargo cache.

1. It reads subtensor's manifests and storage declarations at that commit and checks every storage
   item we read against them (kind, hasher, key type) before changing any file. System, Balances
   and Scheduler items come from polkadot-sdk and are listed as unchecked.
2. It rewrites `Cargo.toml` to follow subtensor's pins and patches, rebuilds `Cargo.lock` from
   subtensor's own lock file, builds the binary, and stops if its runtime spec is not the one in the
   runtime source.
3. It runs the unit tests and `tests/run.sh`. When the spec changed, the recorded pairs no longer
   apply: it skips them and prints the one command that records a new pair on your own node. It
   ends with a summary of what changed and what is left to do.

Then rebuild and restart the service: `docker compose up --build` (@REBUILD_CMD_CONFIRMED@). A plain
`docker compose up` keeps the image with the old binary. The rebuild needs the network even after an
`--offline` bump: a new `Cargo.lock` makes Docker fetch the crates again.

The first problem stops it with one line, `BUMP STOP at step <x>: <what to check>`, and exit code 1.
Every stop, Ctrl-C and TERM included, first puts `Cargo.toml` and `Cargo.lock` back byte for byte,
so a failed bump leaves the repository as it was. Run at the current pin, it changed nothing: both
Cargo files, the 6 declaration files and the binary came out byte-equal (64 s with a warm cache).
Started with `&` from a script (a shell that is not interactive), it inherits SIGINT ignored, so an
interrupt does not stop it; TERM and HUP do.

## Logs, and when something goes wrong

`docker compose logs -f native` shows the loop's lines. Per block: `block=<H> rows=<subnets>
calls=<posts> MB=<sent + received> s=<seconds> read_s=... compute_s=... sim_age=<blocks since the
forecast's base block> meter=<equal>/<subnets> flags=...`. `DEBUG` adds the stage timings.

The latest file is marked stale (`meta.stale`, with `stale_reason`, `stale_since` and `stale_fix`)
in three cases. The health check then fails, the process stays up, and no new block file is written.

| Cause | What the loop does |
|---|---|
| The node refuses with HTTP 403 or 429 | One `ERROR`; it sends no more requests. Fix the node's rate limit, then `docker compose restart native`. |
| The node runs another runtime spec | One `ERROR` naming `tools/bump.sh`; it checks again at each new finalized head and resumes by itself, with one `INFO` line, once the node runs spec 497 again. |
| The binary gives no usable `version` answer | One `ERROR`; it asks again at every poll and logs one `INFO` line when the binary answers. |

In a rehearsal on a stand-in node that switched to spec 498 and back, the file was marked stale
after 11 s and the service turned unhealthy at 84 s; after the switch back, output resumed in 12 s
and the service was healthy in 30 s, with no restart. Blocks finalized while the file is stale are
never filled in afterwards.

A node that does not answer gives `WARN` lines and retries, waiting up to 60 s; a block that fails
3 times is skipped. Requests go straight to `NODE_URL`: no proxy from the environment, no redirect.
A forecast run that fails logs one `WARN`; the next one waits 60 s, doubling after each further
failure up to 1 h.

## Tests

```sh
tests/run.sh [<binary>]
```

It runs every offline suite with the network cut (`unshare -rn`), and with a binary also the two
recorded pairs: 9 suites, 245 tests in all. `tools/drill/version-change.sh` rehearses a runtime version change
end to end with Docker against a stand-in node on 127.0.0.1 (its header says how to build the image
for it). The stand-in never renews the TAO/USD price feed, so on it a forecast refuses to start
after about 300 blocks; the drill stays shorter than that.

## Dependencies

The binary links subtensor (no patches inside it) and the polkadot-sdk fork and revision that
subtensor pins, with subtensor's `[patch]` tables; `Cargo.lock` holds 741 packages. The Dockerfile
fetches the locked crates in its only download step, builds offline and copies the binary into a
Python image. Both base images are pinned by digest. The loop and its health check use only the
Python standard library; the image adds to the Python base image only a system user, the binary
and the loop's own files.

## Known limits

- With `network_mode: host` the container shares the host's whole network (that is how it reaches
  the node on 127.0.0.1). Inside it `unshare -rn` is not permitted, so the native step and the
  forecast run without a network namespace of their own (the binary has no network code); one
  `INFO` line at start says so. The test suites run with the network cut on the host.
- Only the `none` scenario (nobody sells) is forecast. Yields count aggregate drains: individual
  validator payouts, changes in activity and user trades can make a realized return differ.
- Root dividends recycle when a subnet has no eligible root earner. How the forecast spots a
  recycle, and how it treats later drains without an earner, are assumptions still to be proven.
  The basket recycle check could reject a correct block whose starting state holds basket entries;
  no starting state holds any today.
- A horizon not reached yet has null cells. A restart publishes the last complete forecast it saved
  if it is at most 7,200 blocks old; rows stop showing a forecast more than 21,600 blocks old, even
  while new runs keep failing.

## Next steps

- The `root` and `root_miner` selling scenarios, run as three forecast processes in parallel.
- A backtest: forecasts from past blocks compared with what the chain did next.
- A rehearsal of moving down one subtensor release.
- Faster cold starts: prefix reads on the owner's own node, and a seed of the full state.
- The payee side (who receives each payout) and the forecast CSV.
- @NULL_EMISSION_KEYS@
