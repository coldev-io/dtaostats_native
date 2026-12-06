# dtaostats native

Computes the dtaostats numbers natively, on top of **the subtensor runtime's
own code**: the chain state the runtime needs is loaded from a node, the
runtime computes the current state and the next block, and a fast model on
those runtime-read inputs projects one day, one week and four weeks ahead,
**every block**. Optionally the runtime's own `block_step` runs the
projections exactly in the background. The result is `dtaostats.json` in the
schema the [dtaostats frontend](https://github.com/coldev-io/dtaostats_frontend)
reads.

- **One report per block**: state in a few seconds, four weeks of both
  scenarios in about one second ([Timing](#timing)).
- **The runtime's numbers**: prices, pools, emissions, chain buys, the next
  subnet to prune and the pool what-ifs (τ locked, low price) come from the
  runtime's code on chain state. `--verify` predicts the next block - epochs
  and all - and compares it with the chain value for value: all equal.
- **Exact projections when wanted**: `--exact` runs `block_step` block by
  block through every horizon on background threads and reports it next to
  the fast projections (`exact`), so the fast model is checked against the
  runtime continuously.
- **Not a void**: no user trades, but the chain's actors keep acting - the
  TAO/USD oracle keeps feeding (gamma conversions need it) and validators
  keep their weights and cadence (otherwise epochs, `MinerBurned` and with
  them the emission shares drift within a day). The choices and their
  trade-offs: [docs/design.md](docs/design.md#not-a-void-the-actors-that-keep-acting).
- **Easy to follow subtensor**: nothing in subtensor is modified. The crate
  is dropped into a subtensor checkout (`support/`, already a workspace
  member); `subtensor.version` names the release (v498, live on finney since
  block 9,638,795). A runtime upgrade is a
  one-line change and a rebuild ([Upgrading subtensor](#upgrading-subtensor)).
- **Light on the node**: only the entries the runtime reads are loaded
  (~17k per block; ~450k once per exact run), in batched calls that also
  respect public nodes' scan budgets and rate limits.
- **Self-healing state**: what to load is learned by running the runtime and
  recording what it touches; the list is kept between runs and grows by
  itself when a runtime upgrade reads something new.

How it works, and why: [docs/design.md](docs/design.md).

## Quick start

```sh
docker compose up -d --build      # first build: 30-60 min (see Building)
docker compose logs -f
```

It reads from a subtensor node on this host at port 9944 (reached from the
container as `host.docker.internal:9944`); set `DTAOSTATS_NODE` for another
one, for example `DTAOSTATS_NODE=wss://entrypoint-finney.opentensor.ai:443`.
The node is the only thing the container contacts at runtime.

Building the image downloads from these domains:

- Docker Hub, for the `rust:1.89.0-bookworm` and `debian:bookworm-slim` base images: `registry-1.docker.io`, `auth.docker.io`, `production.cloudflare.docker.com`
- GitHub, for the subtensor source and its git dependencies (mostly `RaoFoundation/polkadot-sdk`): `github.com` (cargo also tries `api.github.com` and does without it)
- crates.io: `index.crates.io`, `static.crates.io`

`./data/dtaostats.json` and `./data/dtaostats.csv` are rewritten
(atomically) for every new finalized block. The tool runs as uid 1000 (`DTAOSTATS_UID`) when it can write
`./data`, otherwise as root, so `./data` needs no setup.

To serve it with the frontend, point it at the frontend's data directory:

```sh
DTAOSTATS_DATA_DIR=../dtaostats_frontend/data docker compose up -d
```

A node of your own is best (an archive node for `--exact` and `--block`).
The public endpoint works, but rate-limits, and for
`--exact` it keeps a block's state for less than an hour, less than a
simulated day can take (the tool then starts over from a newer block).

## Building

The image compiles the subtensor runtime crate natively (no wasm). Compile
jobs default to one per core and can take 1-3 GB each; on a machine with
little memory, limit them: `docker compose build --build-arg CARGO_BUILD_JOBS=4`.

Without Docker: Rust per subtensor's `rust-toolchain.toml` (1.89) and a
C/C++ compiler:

```sh
scripts/build.sh                  # clones subtensor into build/, builds
target/release/dtaostats-native --out data           # one report
target/release/dtaostats-native --out data --loop    # one per block
```

## Options

| option | env | default | |
|---|---|---|---|
| `--node` | `DTAOSTATS_NODE` | `wss://entrypoint-finney.opentensor.ai:443` (compose: `ws://host.docker.internal:9944`) | RPC endpoint (`ws`, `wss`, `http`, `https`) |
| `--out` | `DTAOSTATS_OUT` | `data` | output directory |
| `--loop` | `DTAOSTATS_LOOP=1` | off (on in compose) | a report for every new finalized block |
| `--interval` | `DTAOSTATS_INTERVAL` | `12` | seconds between checks for a new block |
| `--horizons` | `DTAOSTATS_HORIZONS` | `1,7,28` | projection horizons in days (1, 7 and 28 fill the page's columns) |
| `--step` | `DTAOSTATS_STEP` | `20` | blocks per step of the fast projections (`1` = block by block) |
| `--exact` | `DTAOSTATS_EXACT=1` | off | also run the runtime's `block_step` through every horizon in the background |
| `--root-sell-share` | | `1.0` | share of root dividends claimed and sold as they accrue (both scenarios) |
| `--plan` | `DTAOSTATS_PLAN` | `data/state-plan.json` | learned list of state to load (exact runs add `projection-plan.json` next to it) |
| `--block` | | finalized head | snapshot at an older block (needs an archive node) |
| `--verify N` | | | check N one-block predictions against the chain and exit |

Logging uses `RUST_LOG` (default `info`: one line per block with load and
projection times, one per exact horizon reached;
`RUST_LOG=dtaostats_native=debug` adds what is loaded, by storage item, and
the exact runs' daily progress).

## Output

`dtaostats.json` follows schema 2
([format](https://github.com/coldev-io/dtaostats_frontend/blob/main/docs/schema.md)),
the same document the Python backend writes, so the frontend shows either.
`dtaostats.csv` holds the same subnets, one row each, nested fields
flattened with dots (`price_drop.week`), the block in the first column.
Projections come in two scenarios. In both, no user trades and root
dividends are claimed and sold as they accrue (while root is paid), as the
current site's price drops assume; they are the two ends of what miners do:

- `miners_hold`: miners keep their incentive; gives the price drops, the
  nominator yields and `4w yld`.
- `miners_sell`: miners also sell their liquid incentive; gives `4w est`.

The usual columns hold the fast projections of the report's block. With
`--exact`, each subnet also has an `exact` object with the same fields from
the runtime's own runs, and `simulation.exact` says which block each of
those started from (they trail the current block by the time a run takes).

## Timing

Measured on mainnet (133 subnets) on a busy 16-core machine, public endpoint:

| | time |
|---|---|
| state update (load ~17k entries, run the next block, read the model inputs) | 2-6 s |
| fast projections, 1 day + 1 week + 4 weeks, both scenarios | about 1 s |
| `--verify`, per block (the whole block, epochs included) | 40-90 s |
| `--exact`: one simulated day per scenario | 20-40 min |

With a local node, a report per block (12 s) leaves most of the block idle.
The exact runs use two more cores continuously; running `block_step` costs
~100-250 ms per mainnet block, mostly epochs and the swap pallet's
arbitrary-precision math ([details](docs/design.md#cost-and-why-exact-projections-lag)).

## Accuracy

```sh
target/release/dtaostats-native --verify 2
```

```
verify 9642522->9642523  TAO injected    132 subnets, 0 differ
verify 9642522->9642523  alpha injected  132 subnets, 0 differ
verify 9642522->9642523  chain buy TAO   132 subnets, 0 differ
verify 9642522->9642523  alpha emitted   132 subnets, 0 differ
verify 9642522->9642523  moving price    132 subnets, 0 differ
verify 9642522->9642523  gate bar        equal
```

Every value is compared exactly (rao, and the raw bits of the fixed-point
moving price): what the runtime computed here for block N+1 from the state
of block N, against what the chain stored in block N+1.

At the same block, the current-state columns agree with the independently
written Python backend (prices, pools, held alpha, τ locked, low,
liquidation and equilibrium prices, dereg excess, root proportion to ~1e-11,
chain buys to 1 rao, dereg markers exactly), and so do the fast projections
(every horizon within 0.001 percentage points; both implement the same
model, here with the runtime's limits on gamma conversions). How far the
fast model is from the runtime over a horizon is what `--exact` shows.
Measured on mainnet, one day, `miners_hold` (root dividends sold every
block), fast and exact both from block 9,650,431:

| | fast vs exact (`block_step`) |
|---|---|
| price drop | within 0.004 percentage points on all 133 subnets (drops of up to 18 % on small pools) |
| staker yield | median 0.01 % apart (relative), 80 % of subnets within 0.26 % |

Over a week and four weeks (runs started hours apart, before root selling
was added): price drops within 0.24 percentage points, and for pools above
1000 τ the 90th percentile within 0.63 percentage points; the larger gaps
were subnets whose owners changed their miner burn on chain in between.

That agreement needs the chain's actors kept going
([Not a void](docs/design.md#not-a-void-the-actors-that-keep-acting)):
in a void run, gamma stops after an hour and stale validators shift
`MinerBurned`, and single subnets drift by as much as 21 percentage points over
four weeks.

## Upgrading subtensor

1. Put the new release's commit or tag in `subtensor.version`.
2. Rebuild (`docker compose build`, or `scripts/build.sh`).
3. Run `--verify 3`. A compile error means a public function or storage
   item this crate uses changed (they are in `src/sim.rs`, `src/report.rs`
   and `src/fast.rs`); a mismatch means the runtime on chain is not the
   version built.
4. If the release changes the coinbase's arithmetic, `src/fast.rs` follows
   it by hand; `--exact` shows whether it does.

The state plans need no attention: reads the new runtime makes are learned
on the first run.

## Layout

```
src/main.rs     command line, update loop, verify
src/fast.rs     the fast projection model and its inputs
src/project.rs  exact scenario workers, horizons
src/sim.rs      block_step runs, scenarios, sampling, discovery probes
src/report.rs   current state through the runtime, schema 2 document
src/ext.rs      in-memory externalities: transactions, iteration, gap tracking, fetch on demand
src/state.rs    the plans of state to load, discovery, batched loading
src/rpc.rs      JSON-RPC over HTTP(S): batching, work-limit and rate-limit handling
src/names.rs    storage item names for logs
scripts/build.sh  build against subtensor.version outside Docker
docs/design.md  how it works and why
```

## Tests

```sh
scripts/build.sh && (cd build/subtensor && SKIP_WASM_BUILD=1 cargo test --release -p dtaostats-native)
```

Unit tests cover the externalities (transactions, iteration, appends,
prefix clearing, gaps, on-demand fetch, skipped walks, a node that lost the
block), the fast model's pool math, gate and halving, the RPC error handling,
horizons and storage naming; `--verify` is the end-to-end test against the
chain.
