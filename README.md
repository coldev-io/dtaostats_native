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

The output has the same keys and order as the Python backend of this project (the 15 keys
of the original dtaostats.io JSON first, then the additions), so the same frontend can be
pointed at either. See [DESIGN.md](DESIGN.md) for the approach, timings and accuracy.

## Quick start (Docker)

Requirements: Docker with compose, ~4 GB RAM for dtaostats, disk for the node (see below).

```sh
mkdir -p out
docker compose up -d          # subtensor lite node + dtaostats
docker compose logs -f dtaostats
```

* The node (official `ghcr.io/raofoundation/subtensor` image) warp-syncs in about 5
  minutes; dtaostats waits for it, fetches the full state once (3.5 M keys, ~2.5 min),
  then imports block after block and rewrites `./out/dtaostats.json` and
  `./out/dtaostats.csv` after each one. Measured: first output 9 minutes after `up`,
  then one update per block.
* The first forecast is available after the first 28-day simulation (see the timings in
  DESIGN.md); until then the forecast columns are `null`. A new forecast starts as soon as
  the previous one is done; `meta.simulation_from_block` says which block it started from.
* On restart, the cached state (volume `cache`) is caught up by importing the missed
  blocks if it is less than 1500 blocks old, otherwise the state is fetched again.
* `docker compose --profile web up -d` also serves `./out` with nginx on
  <http://localhost:8081>. The frontend of this project can use the files directly (point
  its data directory at `./out`).
* `docker compose run --rm test` runs the test suite in the official Rust image.

Building the image compiles the runtime natively (no wasm build): 3 min 44 s from scratch
on 32 cores, expect 30+ minutes on 4. The image is 179 MB (debian-slim + one binary).

Settings (environment or `.env`):

| variable | default | meaning |
| --- | --- | --- |
| `DTAOSTATS_RPC` | `ws://node:9944` | node to follow; must keep state and block bodies for recent blocks |
| `DTAOSTATS_DAYS` | `28` | forecast horizon in days, `0` = no forecast |
| `DTAOSTATS_OUT_DIR` | `./out` | where the JSON/CSV are written on the host |
| `DTAOSTATS_PORT` | `8081` | nginx port (profile `web`) |
| `SUBTENSOR_TAG` | `v497` | node image tag; keep it equal to the runtime this tool is built against |
| `RUST_LOG` | `info,...` | log filter (`debug` for the runtime's own logs) |

Node disk: the lite node keeps 2000 blocks of state, but it also downloads the block
history in the background; budget 100+ GB for its volume.

## Commands

```sh
dtaostats-native serve   [--days 28] [--out out]            # follow the chain (Docker default)
dtaostats-native report  [--at N] [--days 28] [--out out]   # one block, then exit
dtaostats-native verify  [--at N] --blocks 50               # re-execute real blocks, check roots
dtaostats-native snapshot [--at N] [--full]                 # fetch a state into the cache
dtaostats-native stats   --snapshot FILE                    # keys / bytes per storage item
dtaostats-native bench   --snapshot FILE [--trie]           # time simulated block phases
dtaostats-native metadata-hash                              # runtime metadata hash
```

State options for every command: `--rpc URL` (env `DTAOSTATS_RPC`, default
`ws://127.0.0.1:9944`), `--at BLOCK`, `--snapshot FILE`, `--full`, `--cache-dir DIR`
(env `DTAOSTATS_CACHE`, default `data`). `report` without `--full` fetches only the
storage the runtime needs for blocks without extrinsics (2.9 M keys, see `src/chain.rs`).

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
