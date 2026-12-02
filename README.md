# dtaostats native

Computes the dtaostats numbers with **the subtensor runtime's own code**,
compiled natively: the chain state the runtime needs is loaded from a node,
then `pallet_subtensor`'s `block_step` - what every block runs in
`on_initialize` - is executed block by block, four weeks ahead, in two
scenarios. The result is `dtaostats.json` in the schema the
[dtaostats frontend](https://github.com/coldev-io/dtaostats_frontend) reads.

- **Exact by construction**: emission shares, the emission gate, injection,
  chain buys, epochs, gamma, burns and moving prices are the runtime's code,
  not a model of it. `--verify` predicts the next block and compares it with
  the chain value for value: all equal.
- **Easy to follow subtensor**: nothing in subtensor is modified. The crate
  is dropped into a subtensor checkout (`support/`, already a workspace
  member); `subtensor.version` names the release. A runtime upgrade is a
  one-line change and a rebuild ([Upgrading subtensor](#upgrading-subtensor)).
- **Light on the node**: only the entries the runtime reads are loaded (~27k
  per block, ~450k once per projection run)
  - not the full state - in batched calls that respect public nodes' scan
  budgets and rate limits.
- **Self-healing state**: what to load is learned by running the runtime
  and recording what it touches; the list is kept between runs and grows by
  itself when a runtime upgrade reads something new.
- **Fresh current state, honest projections**: the current columns are
  rewritten on every block; the runtime needs minutes per simulated day, so
  projections are published horizon by horizon as they are reached, each
  labelled with the block it starts from ([Timing](#timing)).

How it works, and why: [docs/design.md](docs/design.md).

## Quick start

```sh
docker compose up -d --build      # first build: 30-60 min (see Building)
docker compose logs -f
```

`./data/dtaostats.json` appears within a minute with the current state and
is rewritten (atomically) for every new finalized block (at most every
`--interval` seconds) and whenever a projection lands. The container runs as
uid 1000; if `./data` belongs to another user, `chown 1000 data` or set
`DTAOSTATS_UID=$(id -u)`.

To serve it with the frontend, point it at the frontend's data directory:

```sh
DTAOSTATS_DATA_DIR=../dtaostats_frontend/data docker compose up -d
```

A node of your own is best (`DTAOSTATS_NODE=ws://host.docker.internal:9944`
for a node on the same host); the public endpoint works, more slowly.

## Building

The image compiles the subtensor runtime crate natively (no wasm). Compile
jobs default to one per core and can take 1-3 GB each; on a machine with
little memory, limit them: `docker compose build --build-arg CARGO_BUILD_JOBS=4`.

Without Docker: Rust per subtensor's `rust-toolchain.toml` (1.89) and a
C/C++ compiler:

```sh
scripts/build.sh                  # clones subtensor into build/, builds
target/release/dtaostats-native --out data           # one update
target/release/dtaostats-native --out data --loop    # keep updating
```

## Options

| option | env | default | |
|---|---|---|---|
| `--node` | `DTAOSTATS_NODE` | `wss://entrypoint-finney.opentensor.ai:443` | RPC endpoint (`ws`, `wss`, `http`, `https`) |
| `--out` | `DTAOSTATS_OUT` | `data` | output directory |
| `--plan` | `DTAOSTATS_PLAN` | `data/state-plan.json` | learned list of state to load (long runs add `projection-plan.json` next to it) |
| `--loop` | `DTAOSTATS_LOOP=1` | off | keep updating; without it, exit once all projections are done |
| `--interval` | `DTAOSTATS_INTERVAL` | `60` | minimum seconds between state updates |
| `--root-sell-share` | | `1.0` | share of root dividends sold in the sell-pressure scenario |
| `--block` | | finalized head | snapshot at an older block (needs an archive node) |
| `--verify N` | | | check N one-block predictions against the chain and exit |

Logging uses `RUST_LOG` (default `info`: one line per state update and per
projection reached; `RUST_LOG=dtaostats_native=debug` adds what is loaded,
by storage item, and the simulation's daily progress with its time split
between epochs and other blocks).

## Output

`dtaostats.json` follows schema 2
([format](https://github.com/coldev-io/dtaostats_frontend/blob/main/docs/schema.md)),
the same document the Python backend writes, so the frontend shows either.
Projections come from two runs of the runtime:

- `no_trade`: nobody trades; gives the price drops and nominator yields.
- `sell_pressure`: after every block the miners' liquid incentive and the
  root dividends are sold through the runtime's own swap; gives `4w est`.

`simulation.projections` says which block each scenario's horizons were
projected from; drops are relative to the price at that block. Until a
horizon is first reached its columns are `null` (the page shows a dash).

## Timing

On mainnet (131 subnets) the runtime needs roughly 100-250 ms per block,
mostly epochs (~2,600 a day), the swap pallet's arbitrary-precision math and
the root-dividend basket flush
([details](docs/design.md#cost-and-why-the-projections-lag)). Measured on a
busy 16-core machine, public endpoint:

| | time |
|---|---|
| state update (load ~27k entries, run the next block) | a few seconds |
| `--verify`, per block (the whole block, epochs included) | 40-90 s |
| first run only: learn and load what long runs need (~300k entries) | a few minutes of probes, sometimes one repeated first day |
| one simulated day, per scenario | 20-30 min |
| four weeks | about half a day at that pace |

The two scenarios run in parallel on two cores; the current state does not
wait for them, and each horizon is published as soon as it is reached.

## Accuracy

```sh
target/release/dtaostats-native --verify 2
```

```
verify 9632092->9632093  TAO injected    131 subnets, 0 differ
verify 9632092->9632093  alpha injected  131 subnets, 0 differ
verify 9632092->9632093  chain buy TAO   131 subnets, 0 differ
verify 9632092->9632093  alpha emitted   131 subnets, 0 differ
verify 9632092->9632093  moving price    131 subnets, 0 differ
verify 9632092->9632093  gate bar        equal
```

Every value is compared exactly (rao, and the raw bits of the fixed-point
moving price): what the runtime computed here for block N+1 from the state
of block N, against what the chain stored in block N+1.

The current-state columns also agree with the independently written Python
backend at the same block: prices, pools, held alpha, τ locked, low and
liquidation prices, root proportion to ~1e-11, chain buys to 1 rao, dereg
markers exactly.

## Upgrading subtensor

1. Put the new release's commit or tag in `subtensor.version`.
2. Rebuild (`docker compose build`, or `scripts/build.sh`).
3. Run `--verify 3`. A compile error means a public function or storage
   item this crate uses changed (all of them are in `src/sim.rs` and
   `src/report.rs`); a mismatch means the runtime on chain is not the
   version built.

The state plan needs no attention: reads the new runtime makes are learned
on the first run.

## Layout

```
src/main.rs     command line, update loop, verify
src/project.rs  scenario workers, horizons
src/ext.rs      in-memory externalities: transactions, iteration, gap tracking, fetch on demand
src/state.rs    the plan of state to load, discovery, batched loading
src/rpc.rs      JSON-RPC over HTTP(S): batching, work-limit and rate-limit handling
src/sim.rs      block_step runs, scenarios, sampling, the discovery probe
src/report.rs   current state through the runtime, schema 2 document
src/names.rs    storage item names for logs
scripts/build.sh  build against subtensor.version outside Docker
docs/design.md  how it works and why
```

## Tests

```sh
scripts/build.sh && (cd build/subtensor && SKIP_WASM_BUILD=1 cargo test --release -p dtaostats-native)
```

Unit tests cover the externalities (transactions, iteration, appends,
prefix clearing, gaps, on-demand fetch, skipped walks), the RPC error
handling and storage naming; `--verify` is the end-to-end test against the
chain.
