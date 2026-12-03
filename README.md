# dtaostats-native

`dtaostats.json` / `dtaostats.csv` computed by the subtensor runtime itself.

The tool links the runtime of the deployed subtensor release (`node-subtensor-runtime`,
tag `v498` = spec version 498, enacted on finney at block 9638795) as a native Rust library, loads the live finney state the
way `try-runtime` does, and then:

* **follows the chain**: every finalized block is imported with
  `Executive::execute_block`, exactly as a node imports it, and the runtime checks that the
  resulting storage root equals the one in the block header. The metrics are recomputed on
  that state after every block (latency: one block, about 5 s after finalization).
* **measures** every subnet with the runtime's own storage items, getters and swap code
  (sales and purchases are executed in a storage transaction and rolled back).
* **forecasts** by letting the runtime produce empty blocks for 28 days ahead: all
  `on_initialize` / `on_finalize` hooks run (coinbase, emission gate, epochs, basket flush,
  moving prices, ...), in three scenarios (nobody sells / root dividends are sold / root
  and miners sell).

The output follows the shared schema of this project (SCHEMA.md of the Python backend,
dtaostats_python): the 15 keys of the original dtaostats.io JSON first, then the additions,
including the takeover columns `TH` .. `underwater` and `meta.choices`. A test pins the
key list, so the same frontend (dtaostats_frontend) can be pointed at either backend. See
[DESIGN.md](DESIGN.md) for the approach, timings and accuracy.

## Quick start (Docker)

Requirements: Docker with compose, and for dtaostats the resources below; ~1 GB of disk
for its state cache (plus ~10 GB if you use the bundled node).

### Next to your own (archive) node

`NODE_URL` points dtaostats at your node; `up -d dtaostats` starts only dtaostats:

```sh
mkdir -p out
export DTAOSTATS_UID=$(id -u) DTAOSTATS_GID=$(id -g)
NODE_URL=ws://host.docker.internal:9944 docker compose up -d dtaostats   # node on this machine
NODE_URL=ws://10.0.0.5:9944 docker compose up -d dtaostats               # node on the LAN
docker compose logs -f dtaostats
```

The node must answer RPC beyond 127.0.0.1 for a container (`--rpc-external`; with
`network_mode: host` on the dtaostats service, `ws://127.0.0.1:9944` works without it),
allow `--rpc-methods=safe` calls and large responses (`--rpc-max-response-size=4096` as
in the bundled node: a full-state page is large), and keep state and bodies for recent
blocks. An archive node does; a pruned node needs at least the last ~1500 blocks for
restarts to catch up instead of refetching.

What dtaostats asks of the node: one full-state fetch at start (3.56 M keys, a 1 GB
state, hex-encoded JSON on the wire; 2.5 min from a local node), then per block its
header, body and spec version: tens of KB every 12 s. On a neighbour machine 1 Gbit is
plenty. On the same machine as an archive node, plan for dtaostats itself (Resources,
below) on top of what the node needs: it uses no node disk, and its CPU load stays
within the cores it is given (`DTAOSTATS_CPUS`).

### With the bundled lite node

Without a node of your own, a plain `up -d` also starts a subtensor lite node (official
image, warp sync):

```sh
mkdir -p out
DTAOSTATS_UID=$(id -u) DTAOSTATS_GID=$(id -g) docker compose up -d   # lite node + dtaostats
docker compose logs -f dtaostats
```

### Resources

Measured on a 32-core box, `serve` with 4 forecast runs in flight (the default on 14+
cores), DESIGN.md "Resources":

| | CPU | memory (resident) |
| --- | --- | --- |
| following the chain, no forecast | < 1 core (one block import every 12 s, ~0.2 s each) | 2.5-3 GiB |
| start-up (full state fetch, one time) | 1-2 cores for ~3 min | peak 5.8 GiB |
| each forecast run (28 days, 3-3.3 h) | 3 cores | +1.2 GiB by its end |
| default: 4 runs at a time | 12.3 cores while all run (11.7 on average) | 5.6 GiB rising to a 7.5 GiB peak |

The compose file limits the container to `DTAOSTATS_MEM_LIMIT` (default 10g) and, if
`DTAOSTATS_CPUS` is set, to that many cores; the number of forecast runs then follows
(`(cores - 2) / 3`, 1 to 4), so `DTAOSTATS_CPUS=8` gives 2 runs, 4-week columns
refreshed every ~1.5 h instead of hourly, in ~5.5 GiB. Next to an archive node on the
same machine, budget these on top of the node, or give dtaostats fewer cores.

* The bundled node (official subtensor image, see below) warp-syncs in about 3-5
  minutes; dtaostats waits for it (with your own node it starts at once), fetches the full state once (3.5 M keys, ~2.5 min), then
  imports block after block and rewrites `./out/dtaostats.json` and
  `./out/dtaostats.csv` after each one. Measured: first output 9 minutes after `up`, then
  one update per block.
* Forecast columns fill in as the simulation reaches each horizon: 1 day after about
  8 minutes, 1 week after about 50 minutes, 4 weeks after about 3 hours (DESIGN.md,
  Timings). Until then they are `null`, and `meta.forecast_from_block` shows the horizon
  as `null` (pending); afterwards it gives the block each horizon was simulated from.
  A new forecast run starts every hour (`DTAOSTATS_FORECAST_EVERY`), overlapping the
  previous ones, so every horizon is refreshed hourly.
* Restarts: the forecast is saved in the `cache` volume and reloaded if less than a day
  old; the cached state is caught up by importing the missed blocks if it is less than
  1500 blocks old (else fetched again), and current metrics are written right after it
  is loaded (measured: 14 s after the restart, with the saved forecast). Node errors are
  retried with backoff and never stop the service or the forecast runs in progress
  (tested by stopping the node for 45 s).
* JSON keys follow the shared schema of this project (SCHEMA.md of dtaostats_python):
  the 37 core keys per subnet by default, all 70 with `DTAOSTATS_JSON_EXTRAS=1`; the CSV
  always has every key.
* `docker compose --profile web up -d` also serves `./out` with nginx on
  <http://localhost:8083>.
* `docker compose run --rm test` runs the test suite (image: the Dockerfile's build
  stage, i.e. the official Rust image plus clang and protoc).

### One JSON per block

`DTAOSTATS_PER_BLOCK=1` also writes `./out/blocks/<block>.json` (the same document as
`dtaostats.json`) for every block, keeping the last `DTAOSTATS_ARCHIVE_KEEP` blocks
(7200 = one day, about 1 GB with the core keys; 0 = keep all). Outside Docker:
`serve --archive-dir DIR --archive-keep N`.

### Forecast horizons

`DTAOSTATS_HORIZONS` (default `1d,7d,28d`, units `b`locks, `m`, `h`, `d`, `w`) sets the
simulated horizons, with the key names of the Python backend's `--horizons` (SCHEMA.md
there): 1d, 7d and 28d keep the original keys (`yield_per_day`, `price_drop_one_week`,
`net_yield_per_4week`, ...); other horizons are named by their label (`yield_per_3d`,
`price_drop_12h`). The longest horizon also gets `net_yield_per_<h>`,
`est_yield_per_<h>`, `price_drop_<h>_no_root_sell` and `net_yield_per_<h>_no_root_sell`;
`yield_4wpct` exists when 28d is a horizon. `meta.horizons` lists them, and
`meta.forecast_from_block` gives the start block of each. `none` turns the forecast off.
A run lasts as long as its longest horizon needs (6.5-8 minutes per simulated day).

### Actors in the forecast

The forecast excludes trading, but it does not run the chain in a void. Two actors that
reach the chain through extrinsics keep acting inside every simulated block, through the
pallet's own call code:
* the TAO/USD oracle feeds its last price every 25 blocks, as on finney. Without it,
  gamma emission stops converting 300 blocks in;
* each active validator keeps its weights and stays active. Once per epoch it commits
  (on commit-reveal subnets, where the commit is what counts as activity) or re-sets
  its last weights. Without that, every validator would fall out of consensus after the
  activity cutoff.

How much they matter: a 6-day backtest from block 9589500, once per actor set, against
the real chain (weighted error after 6 days; DESIGN.md has the full table):

| quantity | no actors | oracle | oracle + weights (default) | + registrations | earlier version |
| --- | --- | --- | --- | --- | --- |
| `tao_emission` (the split) | 18.6 % | 18.6 % | 16.4 % | 16.4 % | 16.4 % |
| `alpha_protocol` | 30.2 % | 30.2 % | 5.8 % | 5.9 % | 5.8 % |
| `miner_burn` | 98.3 % | 98.3 % | 29.5 % | 29.9 % | 29.5 % |
| alpha burned, all subnets | 86.8 % | 86.6 % | 8.6 % | 8.4 % | 8.9 % |
| `price` | 9.15 % | 9.17 % | 9.27 % | 10.42 % | 9.25 % |
| gamma sources' unconverted alpha (real 1.42 kα) | 14.2 kα | 0.86 kα | 0.86 kα | 0.86 kα | |

A third actor is available but not on by default: registrations (`--actors all`). New
neurons register at each subnet's recent rate and recent price, as real
`burned_register` calls. It reproduces the chain's registration burns (day 1: 174 τ
against 188 τ), but on the chain those burns come with trades that take TAO back out.
The forecast must exclude trading, so it can model only the buy side, and prices come
out biased up (weighted error 9.3 % → 10.4 %, no subnet better).

Everything else that comes from users is left out, each for a stated reason, with its
measured effect:
* trades and root claims are trading;
* owner, take and childkey changes are decisions nobody can foresee.

`DTAOSTATS_ACTORS` (default `oracle,weights`; `all` adds registrations, `none` is hooks
only) and `DTAOSTATS_TAO_USD` change this. The table of behaviours, choices,
alternatives and measured effects is in DESIGN.md, "Actors in the forecast".

### Full stack with the frontend

Full stack with the frontend (dtaostats_frontend), from the directory holding both:

```sh
(cd dtaostats_native && docker compose up -d)
(cd dtaostats_frontend && DTAOSTATS_DATA_DIR=../dtaostats_native/out docker compose up -d)
# -> http://localhost:8080
```

Building the image compiles the runtime natively (no wasm build): 3 min 44 s from scratch
on 32 cores, expect 30+ minutes on 4. The image is 179 MB (debian-slim + one binary).

Settings (environment or `.env`):

| variable | default | meaning |
| --- | --- | --- |
| `NODE_URL` | `ws://node:9944` (bundled node) | node to follow; must keep state and block bodies for recent blocks |
| `DTAOSTATS_HORIZONS` | `1d,7d,28d` | forecast horizons, `none` = no forecast |
| `DTAOSTATS_FORECAST_EVERY` | `60` | minutes between forecast starts (runs overlap) |
| `DTAOSTATS_FORECAST_JOBS` | `0` | forecast runs at a time, 3 cores each; `0` = (cores − 2) / 3, 1 to 4 |
| `DTAOSTATS_PER_BLOCK` | unset | `1`: also `./out/blocks/<block>.json` for every block |
| `DTAOSTATS_ARCHIVE_KEEP` | `7200` | blocks kept in `./out/blocks` (`0` = all) |
| `DTAOSTATS_JSON_EXTRAS` | `0` | `1`: every per-subnet key in the JSON, not only the core set |
| `DTAOSTATS_ACTORS` | `oracle,weights` | non-trading actors that keep acting in the forecast (Actors in the forecast); `all` adds registrations, `none` = runtime hooks only |
| `DTAOSTATS_TAO_USD` | empty (last feed) | TAO/USD price the simulated oracle feeds, in US dollars |
| `DTAOSTATS_OUT_DIR` | `./out` | where the JSON/CSV are written on the host |
| `DTAOSTATS_UID` / `DTAOSTATS_GID` | `1000` | user the container runs as; the output files belong to it |
| `DTAOSTATS_CPUS` | `0` (no limit) | cores the container may use |
| `DTAOSTATS_MEM_LIMIT` | `10g` | memory limit of the container (Resources) |
| `DTAOSTATS_PORT` | `8083` | nginx port (profile `web`) |
| `SUBTENSOR_TAG` | `v498` | node image tag; keep it equal to the runtime this tool is built against |
| `RUST_LOG` | `info,...` | log filter (`debug` for the runtime's own logs) |

The node image `ghcr.io/raofoundation/subtensor` is the one subtensor's own CI
publishes: github.com/opentensor/subtensor redirects to github.com/RaoFoundation/subtensor,
whose `.github/workflows/docker.yml` with `.github/scripts/resolve-node-image.sh` pushes
`ghcr.io/raofoundation/subtensor:vNNN` (and `:latest`) for every mainnet release, and whose
own `docker-compose.yml` runs it (checked at tag v497). The image labels say vendor "Rao
Foundation", authors operations@bittensor.com.

Node disk: the node keeps 2000 blocks of state and bodies and, with
`--history-backfill=skip`, downloads no older blocks. Measured: 1.5 GB 20 minutes
after start, 2.0 GB after 3 hours, 2.3 GB after 4.5 hours (the 2000-block window fills
in ~7 hours), plus the 0.3 GB image. Budget 10 GB for the node volume and ~1 GB for the dtaostats cache volume (one
full-state snapshot).

## Commands

```sh
dtaostats-native serve   [--horizons 1d,7d,28d] [--out out] # follow the chain (Docker default)
dtaostats-native report  [--at N] [--horizons 1d] [--out out] # one block, then exit (28d: hours)
dtaostats-native report  --pairs FILE --horizons 1d,7d,28d  # a past block fetched by scripts/fetch_state.py
                         [--actors all|none|oracle,weights,...] [--tao-usd 400]   # (also serve, backtest, trace-root)
dtaostats-native health  [--out out] [--max-behind 50]      # exit 1 if the output is stale or old
dtaostats-native backtest --pairs FILE --days 6             # simulate from a past block (DESIGN.md)
dtaostats-native verify  [--at N] --blocks 50               # re-execute real blocks, check roots
dtaostats-native snapshot [--at N] [--full]                 # fetch a state into the cache
dtaostats-native trace-root --snapshot FILE [--netuid N]    # per-block root dividend pipeline (CSV)
dtaostats-native stats   --snapshot FILE                    # keys / bytes per storage item
dtaostats-native bench   --snapshot FILE [--trie]           # time simulated block phases
dtaostats-native metadata-hash                              # runtime metadata hash
```

State options for every command: `--rpc URL` (env `DTAOSTATS_RPC`, default
`ws://127.0.0.1:9944`), `--at BLOCK`, `--snapshot FILE`, `--full`, `--cache-dir DIR`
(env `DTAOSTATS_CACHE`, default `data`); `report` and `serve` take `--json-extras`.
`report` without `--full` fetches only the storage the runtime needs for blocks without
extrinsics (3.2 M keys, see `src/chain.rs`). `report --snapshot FILE` needs no node at all,
except for the opt-in registrations actor's counters 1800 blocks before the state (two RPC
calls to `--rpc`; for a past block that must be an archive node). Without them it
falls back to the burn price at the start and says so.

Please point the tool at your own node: a full-state fetch is millions of requests.

## Building without Docker

```sh
apt install clang libclang-dev protobuf-compiler   # rustup picks the toolchain from rust-toolchain.toml
SKIP_WASM_BUILD=1 cargo build --release
SKIP_WASM_BUILD=1 cargo test --release
```

## Moving to a new subtensor release

```sh
python3 scripts/bump_subtensor.py v499
```

It rewrites the `tag`/`rev` pins in `Cargo.toml`, regenerates the `[patch]` tables in
`.cargo/config.toml` and seeds `Cargo.lock` from the release's own files, builds, writes
the new runtime metadata hash, rebuilds and runs the tests. Then rebuild the image and set
`SUBTENSOR_TAG`. When the chain's spec version no longer matches the embedded runtime, a
running `serve` stops importing, keeps the last output marked stale (`meta.stale`,
`meta.stale_reason`, `meta.stale_command` with the command above) and turns the
container unhealthy, without restarting in a loop. Details in DESIGN.md, "Runtime
upgrades". Finney moved from 497 to 498 at block 9638795 (2026-12-03): the previous build
refused the new runtime as described, and `bump_subtensor.py v498` took 3 min 26 s (two
builds and the tests, warm cache) with no code change.

## Layout

```
src/chain.rs          state loading (frame-remote-externalities), snapshot cache
src/follow.rs         serve / verify: block import, background forecast
src/metrics.rs        per-subnet measurements through runtime code
src/sim.rs            simulated blocks, sell scenarios, forecast columns
src/flat.rs           flat key-value state backend for the simulation
src/report.rs         dtaostats.json / .csv
src/metadata_hash.rs  RUNTIME_METADATA_HASH for CheckMetadataHash
src/tests.rs          tests on a genesis chain with one subnet
scripts/bump_subtensor.py   release upgrade
scripts/compare.py          key-by-key diff of two dtaostats.json files
scripts/fetch_state.py      past state from an archive node, one request at a time
scripts/backtest_compare.py backtest against the real chain (DESIGN.md, Accuracy)
scripts/upgrade_drill.py    proxy that fakes a runtime upgrade (DESIGN.md)
```

## License

MIT-0, see [LICENSE](LICENSE).
