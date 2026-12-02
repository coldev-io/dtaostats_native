# dtaostats-native

`dtaostats.json` / `dtaostats.csv` computed by the subtensor runtime itself.

The tool links the runtime of the deployed subtensor release (`node-subtensor-runtime`,
tag `v497` = spec version 497) as a native Rust library, loads the live finney state the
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

Requirements: Docker with compose; for dtaostats ~4 GB RAM and, for the default hourly
4-week refresh, 12 free cores (fewer cores: lower `DTAOSTATS_FORECAST_JOBS`); ~11 GB of
disk for the node and the state cache (see below).

```sh
mkdir -p out
docker compose up -d          # subtensor lite node + dtaostats
docker compose logs -f dtaostats
```

* The node (official subtensor image, see below) warp-syncs in about 3-5 minutes;
  dtaostats waits for it, fetches the full state once (3.5 M keys, ~2.5 min), then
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
| `DTAOSTATS_RPC` | `ws://node:9944` | node to follow; must keep state and block bodies for recent blocks |
| `DTAOSTATS_DAYS` | `28` | forecast horizon in days, `0` = no forecast |
| `DTAOSTATS_FORECAST_EVERY` | `60` | minutes between forecast starts (runs overlap) |
| `DTAOSTATS_FORECAST_JOBS` | `4` | forecast runs at a time; each needs 3 cores |
| `DTAOSTATS_JSON_EXTRAS` | `0` | `1`: every per-subnet key in the JSON, not only the core set |
| `DTAOSTATS_OUT_DIR` | `./out` | where the JSON/CSV are written on the host |
| `DTAOSTATS_PORT` | `8083` | nginx port (profile `web`) |
| `SUBTENSOR_TAG` | `v497` | node image tag; keep it equal to the runtime this tool is built against |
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
dtaostats-native serve   [--days 28] [--out out]            # follow the chain (Docker default)
dtaostats-native report  [--at N] [--days 0] [--out out]    # one block, then exit (--days 28: hours)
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
extrinsics (2.9 M keys, see `src/chain.rs`). `report --snapshot FILE` needs no node at all.

Please point the tool at your own node: a full-state fetch is millions of requests.

## Building without Docker

```sh
apt install clang libclang-dev protobuf-compiler   # rustup picks the toolchain from rust-toolchain.toml
SKIP_WASM_BUILD=1 cargo build --release
SKIP_WASM_BUILD=1 cargo test --release
```

## Moving to a new subtensor release

```sh
python3 scripts/bump_subtensor.py v498
```

It rewrites the `tag`/`rev` pins in `Cargo.toml`, regenerates the `[patch]` tables in
`.cargo/config.toml` and seeds `Cargo.lock` from the release's own files, builds, writes
the new runtime metadata hash, rebuilds and runs the tests. Then rebuild the image and set
`SUBTENSOR_TAG`. A running `serve` stops with a clear message when the chain's spec version
no longer matches the embedded runtime. Details in DESIGN.md.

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
```

## License

MIT-0, see [LICENSE](LICENSE).
