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
* **forecasts** by letting the runtime produce blocks for 28 days ahead: all
  `on_initialize` / `on_finalize` hooks run (coinbase, emission gate, epochs, basket flush,
  moving prices, ...), in three scenarios (root dividends are sold: the main columns /
  nobody sells: `*_no_root_sell` / root and miners sell: `est_yield_*`). By default one
  simulated block stands for 30 chain blocks (every epoch and every basket flush still
  runs; DESIGN.md "Time steps", with its measured error); `DTAOSTATS_FORECAST_STEPS=1`
  produces every block, exactly as the chain would, at about 2-3× the time.

The output follows the shared schema of this project (SCHEMA.md of the Python backend,
dtaostats_python): the 15 keys of the original dtaostats.io JSON first, then the additions,
including the takeover columns `TH` .. `underwater` and `meta.choices`. A test pins the
key list, so the same frontend (dtaostats_frontend) can be pointed at either backend. See
[DESIGN.md](DESIGN.md) for the approach, timings and accuracy.

## Quick start (Docker)

Requirements: Docker with compose, a finney node with RPC on port 9944 of the same
machine (an archive node is ideal), and the resources below; ~1 GB of disk for the state
cache.

```sh
docker compose up -d                  # follows ws://host.docker.internal:9944 (the host's port 9944)
docker compose logs -f dtaostats
```

That is all it needs. By default the container runs as root, so `./out` (which docker
creates, owned by root) is writable, and the output files belong to root. To run it
unprivileged, with the files owned by you:

```sh
mkdir -p out
DTAOSTATS_UID=$(id -u) DTAOSTATS_GID=$(id -g) docker compose up -d
```

(After a run as root, `./out` belongs to root: `sudo chown -R $(id -u):$(id -g) out`
first. Until then the log says that the directory is not writable, every block; once it
is, the files are written again without a restart.)

Other places for the node:

```sh
NODE_URL=ws://10.0.0.5:9944 docker compose up -d                 # a node on the LAN
NODE_URL=ws://node:9944 docker compose --profile node up -d      # bundled lite node (below)
```

The node must accept RPC from the docker bridge: `--rpc-external` (or listening on
0.0.0.0). A node that listens on 127.0.0.1 only: uncomment `network_mode: host` in
docker-compose.yml, delete the `extra_hosts` lines below it, and set
`NODE_URL=ws://127.0.0.1:9944`. It must also allow `--rpc-methods=safe` calls and large
responses (`--rpc-max-response-size=4096`, as in the bundled node: a full-state page is
large), and keep state and bodies for recent blocks. An archive node does; a pruned node
needs at least the last ~1500 blocks for restarts to catch up instead of refetching.

What dtaostats asks of the node: one full-state fetch at start (3.56 M keys, a 1 GB
state, hex-encoded JSON on the wire; 2.5 min from a local node), then per block its
header, body and spec version: tens of KB every 12 s. On the same machine as an archive
node, plan for dtaostats itself (Resources, below) on top of what the node needs: it uses
no node disk, and its CPU load stays within the cores it is given (`DTAOSTATS_CPUS`).

### Network

* **Run time:** the dtaostats container opens one connection, to `NODE_URL`. Nothing
  else: no state service, no metadata download, no price feed, no telemetry. It runs
  with all other outbound traffic blocked (DESIGN.md, "Locked-down run").
* **Build time** (`docker compose build`), the domains to allow:

  | what | domains |
  | --- | --- |
  | base images `rust:1.89-bookworm`, `debian:bookworm-slim` (and `nginx:stable-alpine` for profile `web`) | `registry-1.docker.io`, `auth.docker.io`, `production.cloudflare.docker.com` |
  | Debian packages (clang, libclang-dev, protobuf-compiler, ca-certificates) | `deb.debian.org` |
  | Rust crates | `index.crates.io`, `static.crates.io` |
  | git dependencies: subtensor, its polkadot-sdk fork, substrate-fixed, safe-bigmath, timelock, zstd-sys/-safe (`Cargo.lock` pins every commit) | `github.com` (and `api.github.com`, which cargo asks first and can do without) |
  | bundled node image (profile `node` only) | `ghcr.io`, `pkg-containers.githubusercontent.com` |

  The Rust toolchain comes with the base image (`rust-toolchain.toml` names the same
  1.89), so `static.rust-lang.org` is not needed. To build where even these are closed:
  `cargo fetch --locked` on a machine with access fills `~/.cargo/registry` and
  `~/.cargo/git` (about 1.5 GB, every source the lock file names); `cargo vendor` turns
  them into a directory that `cargo build --offline` uses; run `scripts/vendor_patched.sh`
  there as well and bring `vendor/` along (the patched release and safe-bigmath, from
  `github.com`). The repository does not carry that tree (it is the whole Substrate source).
* `docker compose run --rm test` compiles the tests in a container at run time, so it
  needs the build domains too.

### With the bundled lite node (needs internet)

Without a node of your own, the `node` profile starts a subtensor lite node (official
image, warp sync over p2p) next to dtaostats:

```sh
NODE_URL=ws://node:9944 docker compose --profile node up -d
docker compose logs -f dtaostats
```

### Resources

Measured on a 32-core box, `docker compose up -d` with the defaults (4 forecast runs in
flight on 14+ cores, 30-block steps), DESIGN.md "Resources":

| | CPU | memory (resident) |
| --- | --- | --- |
| following the chain, no forecast | < 1 core (one block import every 12 s, ~0.2 s each) | 2.5-3 GiB |
| start-up (full state fetch, one time) | 1-2 cores for ~3 min | peak 5.8 GiB |
| each forecast run (28 days, 72-74 min) | 3 cores | ~+1.2 GiB by its end |
| default: 4 runs at a time | 11-12 cores | 7.3-7.5 GiB, 8.6 GiB peak |

The compose file limits the container to `DTAOSTATS_MEM_LIMIT` (default 10g) and, if
`DTAOSTATS_CPUS` is set, to that many cores; the number of forecast runs then follows
(`(cores - 2) / 3`, 1 to 4), so `DTAOSTATS_CPUS=8` gives 2 runs, a complete forecast
every ~37 minutes instead of ~20, in ~5.5 GiB. Next to an archive node on the same
machine, budget these on top of the node, or give dtaostats fewer cores.

**Timings** (measured, locked-down run with the host's node, DESIGN.md "Timings"):

| after `docker compose up -d` (image built) | |
| --- | --- |
| first `./out/dtaostats.json` / `.csv`: current metrics, forecast columns `null` | 3 min (full state fetch, 3.5 M keys) |
| 1-day forecast columns | 6 min |
| 1-week columns | 22 min |
| all columns (`meta.forecast_complete: true`) | 75 min |
| current metrics | rewritten after every block (12 s) |
| complete forecast | replaced every 17-21 min by a newer one (4 runs staggered) |

Why it takes this long: the forecast runs the real runtime, so 28 days are ~200,000
blocks' worth of its hooks (coinbase, ~2,650 epochs a day, basket flushes, swaps) in
three scenarios. With the default 30-block steps one simulated block stands for 30
(every epoch and basket flush still runs), 3× faster than block by block; set
`DTAOSTATS_FORECAST_STEPS=1` for the exact per-block forecast (1 day ~6 min, all columns
~3.6 h).

* Until the first run is complete, the document is marked: `meta.forecast_complete` is
  `false`, `meta.forecast_status` gives each horizon as `done` / `running` (with
  `eta_seconds`) / `waiting`, and its columns are `null` until `done`. From then on every
  document holds one complete forecast, all horizons from the run that started at
  `meta.forecast_block` (`forecast_steps`, `forecast_age_blocks` alongside); it is
  replaced only by the next complete one, so no column goes back to `null`.
  `meta.forecast_next` and the log give the run in flight and its ETA
  (`forecast from #N: 3.00 of 28 days simulated after 9.1 min, done in ~52 min`).
* The bundled node (official subtensor image, see below) warp-syncs in about 3-5
  minutes first; with your own node dtaostats starts at once.
* Restarts: the last complete forecast is saved in the `cache` volume and shown again
  at once if it started at most 1800 blocks (6 h) before the loaded state; the cached state is caught up by importing the missed blocks if it is less than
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
`meta.forecast_status` gives the state of each. `none` turns the forecast off.
A run lasts as long as its longest horizon needs (about 2.5-3 minutes per simulated day
with the default 30-block steps, 6 per block).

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
| `NODE_URL` | `ws://host.docker.internal:9944` (port 9944 of this machine) | node to follow; must keep state and block bodies for recent blocks; `ws://node:9944` with `--profile node` |
| `DTAOSTATS_HORIZONS` | `1d,7d,28d` | forecast horizons, `none` = no forecast |
| `DTAOSTATS_FORECAST_STEPS` | empty = `30` | forecast time steps: chain blocks per simulated block (a divisor of 360), or a schedule like `1@1d,30`; `1` = every block, exactly as the chain (about 3× slower) |
| `DTAOSTATS_FORECAST_EVERY` | `0` | minutes between forecast starts (runs overlap); `0` = back to back, staggered over the jobs |
| `DTAOSTATS_FORECAST_JOBS` | `0` | forecast runs at a time, 3 cores each; `0` = (cores − 2) / 3, 1 to 4 |
| `DTAOSTATS_PER_BLOCK` | unset | `1`: also `./out/blocks/<block>.json` for every block |
| `DTAOSTATS_ARCHIVE_KEEP` | `7200` | blocks kept in `./out/blocks` (`0` = all) |
| `DTAOSTATS_JSON_EXTRAS` | `0` | `1`: every per-subnet key in the JSON, not only the core set |
| `DTAOSTATS_ACTORS` | `oracle,weights` | non-trading actors that keep acting in the forecast (Actors in the forecast); `all` adds registrations, `none` = runtime hooks only |
| `DTAOSTATS_TAO_USD` | empty (last feed) | TAO/USD price the simulated oracle feeds, in US dollars |
| `DTAOSTATS_OUT_DIR` | `./out` | where the JSON/CSV are written on the host |
| `DTAOSTATS_UID` / `DTAOSTATS_GID` | `0` (root) | user the container runs as; the output files belong to it. Set both (`id -u`, `id -g`) to run unprivileged, after `mkdir -p out` |
| `DTAOSTATS_CPUS` | `0` (no limit) | cores the container may use |
| `DTAOSTATS_MEM_LIMIT` | `10g` | memory limit of the container (Resources) |
| `DTAOSTATS_PORT` | `8083` | nginx port (profile `web`) |
| `SUBTENSOR_TAG` | `v498` | bundled node image tag (profile `node`); keep it equal to the runtime this tool is built against |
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
apt install clang libclang-dev protobuf-compiler git   # rustup picks the toolchain from rust-toolchain.toml
scripts/vendor_patched.sh                              # subtensor + safe-bigmath at their pins, patched (DESIGN.md)
SKIP_WASM_BUILD=1 cargo build --release
SKIP_WASM_BUILD=1 cargo test --release
```

## Changes in chain logic

Every number here comes from the runtime that finney runs, linked as a library: the
coinbase, epochs, emission split, swaps, basket flush and every hook are subtensor's own
code at the release tag, not a re-implementation. A change in chain logic therefore needs
no change here: point the build at the new release and every metric and the forecast
follow it. Measured for 497 → 498: `bump_subtensor.py v498` took 3 min 26 s with no
code change, and the new build re-executed live v498 blocks with matching state roots.
Code here changes only if a release renames a storage item or function this tool reads,
and then the compiler names each place. (Handling a runtime upgrade while running is a
separate matter: Runtime upgrades in DESIGN.md.)

Two small patches are applied to the release at build time (`patches/`, DESIGN.md
"Patched dependencies"): the forecast's time step (block emission, price moving
averages and epoch cap of a block that stands for several), and a cache in the swap's
power function. With step 1 the patched runtime is the release bit for bit: the patched
build re-executes live finney blocks with every state root matching, and its 1-day
forecast at `--steps 1` is byte-identical to the unpatched build's. `bump_subtensor.py`
re-applies the patch to each new release and stops if it no longer applies.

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
scripts/vendor_patched.sh   pinned subtensor + safe-bigmath checkouts with patches/ applied
scripts/forecast_diff.py    forecast columns of two dtaostats.json, per subnet (accuracy tables)
patches/                    the two dependency patches (DESIGN.md, Patched dependencies)
```

## License

MIT-0, see [LICENSE](LICENSE).
