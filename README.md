# dtaostats native — full scenarios (v3)

dtaostats.io's per-subnet numbers, computed by **subtensor's own runtime code** (Rust, linked as a
library at the live release's tag) running natively on your node's state. One `dtaostats.json`
and one `dtaostats.csv` per finalized block, in the live site's format, plus next-block flows
and 1/7/28-day forecasts that come from executing the chain's block hooks.

**This is the full-scenario variant.** Same engine and `verify` as the other builds, plus:

- a **scenario matrix**: any number of forecasts side by side (`SCENARIOS`, default
  `hold,root,root+miners`), each a combination of sellers — root, miners, validators, the subnet
  owner — with the fraction each group sells (`ROOT_SELL`, `MINER_SELL`, `VALIDATOR_SELL`,
  `OWNER_SELL`), including `hold` (nobody sells: the chain's own dynamics alone);
- **forecast yields**: the validator alpha the runtime actually pays over each horizon, per
  subnet (`forecast_yield`), next to the site's linear yield formula;
- **daily price paths**: `forecast.json` with every subnet's pool price and yield for each
  simulated day of every scenario;
- a **complete per-block archive**: `blocks/dtaostats-<block>.json` *and* `.csv` for every
  finalized block, kept forever by default (`KEEP_BLOCKS=0`).

It costs more CPU (one thread per scenario) and disk (about 230 KB per block, ~1.6 GB/day) than
the default build.

```
docker compose up -d        # builds against subtensor v498 and follows ws://host.docker.internal:9944
```

- **Exact.** `verify` re-executes real blocks natively from their parent state (hooks, every
  transaction, `on_idle`/`on_finalize`) and compares *every storage key written, every event and the
  resulting state root* with the chain. Result on main-network blocks: identical state roots
  (see [Verification](#verification)).
- **Fast.** Native code, state read on demand and cached; the next block's keys are fetched in a
  few batched calls. See [Speed and resources](#speed-and-resources).
- **Compatible.** The 15 JSON keys and 29 CSV columns of dtaostats.io first, same order, same
  number formatting (Python `repr`); everything new comes after them.

## How it works

```
 opentensor/subtensor @ v498 ──(cargo workspace member, its own Cargo.lock/patches)──┐
                                                                                      │
 your node ◄── JSON-RPC (ws/http) ── RemoteBackend: sp_state_machine::Backend         │
                                      reads on demand, key ranges cached,             │
                                      next block prefetched in batches                │
                                              │                                       ▼
                                   sp_state_machine::Ext + OverlayedChanges ── node_subtensor_runtime
                                   (the node's own overlay, transactions,         Executive, pallets,
                                    storage appends)                               storage types
                                              │
            ┌─────────────────────────────────┼──────────────────────────────┐
     state of block N                  block N+1's hooks              empty blocks N+1..N+201600
     (getters: pools, stakes, ...)     (coinbase, epochs, ...)        (forecast threads)
            └──────────────► dtaostats.json / .csv / blocks/dtaostats-N.json ◄┘
```

- `src/backend.rs` — an `sp_state_machine::Backend` whose storage is the node's state at one
  block hash. Values are fetched on first use and cached; listed key ranges
  (`state_getKeysPaged`) answer iteration and absent keys locally; every key and key range the
  runtime used is fetched again for the next block in a few batched calls
  (`state_queryStorageAt`). When asked for a storage root it computes the real trie root from
  read proofs (`state_getReadProof`; used by `verify`).
- **Batched speculative reads** (`Chain::run_batched`). The runtime reads storage one key at a
  time, and each key can depend on the previous one, so a cold block would cost thousands of
  sequential node round trips. Instead each block first runs *speculatively*: whatever the cache
  cannot answer is recorded (and treated as absent) rather than fetched; everything recorded is
  fetched in one batch and the block runs again, until a run needs nothing new — that run read
  only real values and is kept. A cold block then needs a handful of batched calls (state of
  block 9,651,270 from the public archive node: 1.3 s instead of 35 s); with a warm cache the
  first run already needs nothing, so it costs nothing extra.
- `src/sim.rs` — runs runtime code inside `sp_state_machine::Ext` (exactly how a node executes a
  native runtime). Nothing of subtensor is re-implemented: we call `Executive::initialize_block`,
  `apply_extrinsic`, `finalize_block`, pallet getters and storage types.
- `src/forecast.rs` — next-block flows (block N+1's `on_initialize` on N's state) and forecasts
  (empty blocks stepped through `Executive`, with a selling scenario applied through the
  runtime's own `swap_alpha_for_tao`).
- `src/stats.rs` — dtaostats.io's presentation formulas (low price, locked τ, liquidation price,
  ...) and the JSON/CSV writers with Python-identical number formatting (`src/pyfmt.rs`).
- `src/verify.rs` — block re-execution and comparison.

The subtensor source is fetched at build time (`scripts/fetch-subtensor.sh`, tag and commit
pinned in `SUBTENSOR_TAG`) and this crate is added as a member of its Cargo workspace, so the
build uses subtensor's own dependency graph, `[patch]` table and polkadot-sdk revision; our
`Cargo.lock` is subtensor's plus our few extra crates. The wasm runtime is not built
(`SKIP_WASM_BUILD=1`); the runtime is compiled natively into our binary. `scripts/build.sh` builds
twice so that the runtime's RFC-78 metadata hash is compiled in, as in subtensor's release build
(signed transactions commit to it; `verify` needs it to accept them).

## Run

### Docker (what the owners asked for)

```
mkdir -p data                 # output folder, owned by you (the container runs as your uid)
docker compose up -d          # first build: about 5-10 minutes on 16 cores
docker compose logs -f
```

Files appear in `./data`: `dtaostats.json`, `dtaostats.csv` (latest block) and
`blocks/dtaostats-<block>.json` (one per finalized block, newest `KEEP_BLOCKS` kept).

The container reaches the node on the Docker host as `host.docker.internal:9944`; the node must
listen on an address the container can reach (`--rpc-external`, firewalled), or uncomment
`network_mode: host` in `docker-compose.yml` and set `NODE_URL=ws://127.0.0.1:9944`. A node on
another machine: `NODE_URL=ws://10.0.0.5:9944 docker compose up -d`. At runtime nothing but the
node is contacted.

### Without Docker

```
sudo apt install clang libclang-dev protobuf-compiler cmake pkg-config libssl-dev git
curl https://sh.rustup.rs -sSf | sh            # Rust 1.89 (rust-toolchain.toml)
./scripts/build.sh                              # fetches subtensor v498, builds
.subtensor/target/release/dtaostats-native      # follow ws://127.0.0.1:9944, write ./data
```

### Commands

```
dtaostats-native                      follow finalized blocks (default)
dtaostats-native once [BLOCK]         one block's files (forecasts included unless FORECAST=off)
dtaostats-native verify BLOCK|A..B|head   re-execute real blocks and compare with the chain
dtaostats-native forecast [BLOCKS]    time a forecast from the head
dtaostats-native dump [BLOCK]         raw per-subnet chain values (JSON)
dtaostats-native health [SECONDS]     exit 0 if dtaostats.json is fresh (Docker healthcheck)
dtaostats-native version              runtime spec, subtensor tag, metadata hash
```

In Docker: `docker compose run --rm dtaostats-native verify head`.

### Settings (environment variables)

| Variable | Default | Meaning |
|---|---|---|
| `NODE_URL` | `ws://127.0.0.1:9944` (`ws://host.docker.internal:9944` in Docker) | node RPC; `ws://`, `wss://`, `http://`, `https://` |
| `OUT_DIR` | `./data` (`/data` in Docker) | output folder |
| `HORIZON_DAYS` | `1,7,28` | forecast horizons in days (any list, 1..365) |
| `SCENARIOS` | `hold,root,root+miners` | forecasts to run, comma-separated; each `hold` or sellers joined by `+` from `root`, `miners`, `validators`, `owner` |
| `ROOT_SELL` | `1` | fraction (0..1) of root's alpha dividends sold in scenarios with `root` |
| `MINER_SELL` | `1` | fraction of miners' incentive (after the chain's withholding) sold with `miners` |
| `VALIDATOR_SELL` | `1` | fraction of alpha validators'/stakers' dividends sold with `validators` |
| `OWNER_SELL` | `1` | fraction of the owner cut sold with `owner` |
| `KEEP_ACTIVE` | `on` | neurons active at the start keep setting their weights during forecasts |
| `ARCHIVE_CSV` | `on` | also write `blocks/dtaostats-<block>.csv` |
| `SELL_EVERY` | `10` | scenario sales are accumulated and sold every this many blocks (1 = every block) |
| `BASKETS` | `skip` | `run`: keep the chain's root-dividend basket accounting in forecasts (no pool effect, about twice the run time) |
| `FORECAST` | `on` | `off`: no forecasts (price-drop columns empty) |
| `NEXT_BLOCK` | `on` | `off`: skip the next-block run (no `next` fields, no `locked_increase`) |
| `ALPHA_OUT` | `site` | `site`: SubnetAlphaOut + dtaostats.io's fixed patch (see below); `chain`: as stored |
| `KEEP_BLOCKS` | `0` | per-block files kept (0 = all) |
| `CATCHUP_MAX` | `50` | blocks processed one by one after a pause; further behind jumps to the head |
| `POLL_MS` | `1000` | finalized-head poll interval |
| `RPC_MAX_BATCH` | `32` | requests per JSON-RPC batch (lower for public endpoints) |
| `RPC_MAX_SCAN_BATCH` | `8` | key-listing requests per batch (the expensive ones for a node) |
| `VERIFY_ROOT` | `on` | `verify` also computes the post-state root |
| `LOG_LEVEL` | `info` | `error`, `warn`, `info`, `debug` |
| `SUBTENSOR_TAG` | from `SUBTENSOR_TAG` file | build argument: another release (see Upgrading) |

A bad value stops the program with a message naming the variable.

## Output

### dtaostats.json

`{"time": …, "block": …, "sn<netuid>": {…}, …}` with subnets in ascending price, like the live
file. Per subnet, first the 15 original keys in the original order:

| Key | Definition (rao converted to τ/α) |
|---|---|
| `price` | `tao_in / alpha_in` |
| `trading_price` | the swap pallet's spot price (`current_price`, balancer weights) |
| `low_price` | `tao_in·alpha_in / (alpha_in + alpha_held − alpha_protocol)²` |
| `tao_in`, `alpha_in` | `SubnetTAO`, `SubnetAlphaIn` |
| `alpha_out` | `SubnetAlphaOut` (+ site patch, `ALPHA_OUT`) |
| `alpha_held` | `TotalAlphaStaked + SubnetProtocolAlpha` |
| `alpha_burned` | `alpha_out − alpha_held` |
| `alpha_ratio` | `alpha_in / alpha_held` |
| `tao_locked` | `tao_in·alpha_in / (alpha_in + alpha_held − alpha_protocol)` |
| `tao_dereg_excess` | `tao_in·(alpha_in − alpha_held)² / (alpha_in + alpha_held)²` if `alpha_in > alpha_held`, else 0 |
| `liq_price` | `tao_in / alpha_held` if registered at or before `TaoInRefundDeploymentBlock`, else `tao_in / (alpha_in + alpha_held)` |
| `root_prop` | `R·w / (R·w + alpha_in + alpha_out)`, R = root `SubnetTAO`, w = `TaoWeight`/2⁶⁴ |
| `yield_4wpct` | 4-week yield net of the forecast price drop with root **and miners** selling (= CSV `est_yield_per_4week%`); `null` until the 28-day forecast has run |
| `burnpct` | `0.41 × MinerBurned` |

Then the keys the Part 1 frontend reads: `moving_price` (`SubnetMovingPrice`), `dereg` (`"now"` for
the subnet `get_network_to_prune` names; for immune subnets priced below it, hours until their
immunity ends, e.g. `"16H"`; else `""`), `registered_at` (as the site prints it: never before the
dTAO launch block 4,920,350). Then ours:

- `eq_price`, `alpha_protocol`, `yield_per_day` (site formula, %), `miner_burned`, `net_yield_4wpct`;
- `price_drop`: `{"1d": {"hold": %, "root": %, "root+miners": %}, "7d": …, "28d": …}`, one entry per
  scenario in `SCENARIOS` order;
- `forecast_yield`: `{"1d": %, "7d": %, "28d": %}`: validator alpha accrued over the horizon in the
  first scenario's run, over the staked alpha at the start;
- `next`: what block N+1's hooks do to the subnet, from running them: `tao_in_emission`,
  `alpha_in_emission`, `alpha_out_emission`, `excess_tao` (chain buy), `to_validators`,
  `to_miners`, `to_root`, `to_owner` (pending-bucket accruals), `epoch` (the subnet's epoch pays out
  in N+1), `price`, `root_prop`, `moving_price` after the block, `native_yield_per_day` (validator
  alpha actually accrued × 7200 / staked alpha, %).

Top level after the subnets: `emission` (τ/block, `calculate_block_emission`), `locked_increase`
(change of Σ`tao_locked` over block N+1's hooks, τ), `root_selling` (Σ 0.41·root_prop·α
emission·price, τ/block), `burned` (Σ burnpct·α emission·price, τ/block), `tao_in_total`,
`tao_locked_total`, `spec_version`, `block_hash`, `forecast_block` (the block the shown forecast
started from), `horizon_days`, `meta`.

### dtaostats.csv

The site's 29 columns in its order (`sn, registered_at, price, low_price, low_price/price%,
eq_price, … , net_yield_per_4week%, miner_burn, est_yield_per_4week%`), Python formatting
(`repr` floats, `%.4f` percentages), then `trading_price, moving_price, dereg`, per horizon a
`price_drop_<d>d_<scenario>%` column per scenario and `forecast_yield_<d>d%`, and the `next_*`
flows. The legacy `price_drop_*` columns use the `root` scenario and `est_yield_per_4week%` the
`root+miners` scenario, when those are in `SCENARIOS` (and 1, 7, 28 in `HORIZON_DAYS`).

### forecast.json

Per scenario: `from_block`, `run_s`, `start_price` per subnet, and `days`: one entry per
simulated day with `price` (tao_in/alpha_in) and `yield_pct` (validator alpha accrued so far over
the starting staked alpha) per subnet. Rewritten with every block from the shown forecasts.

### Forecasts

From block N, empty blocks are made up (Aura slot + 1, timestamp inherent) and run through
`Executive` with every hook — coinbase, epochs with the stored weights, moving prices, root
proportion, `on_idle` work — so emission shares, injections, chain buys, the root-sell switch and
the price EMA evolve as the chain's code makes them evolve. Sellers (selling through the
runtime's own pool swap, with its fee; each scenario combines any of them, `hold` none):

- `root`: the alpha dividends root accrues (`PendingRootAlphaDivs`) — the site's "price drop due
  to root selling";
- `miners`: miners' incentive (`PendingServerEmission`) except the part the chain withholds
  (`MinerBurned`) — the site's "including miner sell pressure";
- `validators`: alpha validators'/stakers' dividends (`PendingValidatorEmission`);
- `owner`: the owner cut (`PendingOwnerCut`).

All scenarios run in parallel threads, each on its own node connection. While the first runs are in
progress, each horizon is published as soon as it is reached; afterwards the last complete run
is shown and a new one starts from the newest block.

Two simplifications keep forecasts fast without moving any pool: accrued sales are sold together
every `SELL_EVERY` blocks (default 10; the site's model steps 20), and the queue of root-dividend
basket deposits is dropped each block (`BASKETS=skip`) — its flush only credits dividends to
validators' basket holdings ("no sell and no redeploy" in the pallet) but costs half of a block's
run time. `SELL_EVERY=1 BASKETS=run` runs the chain exactly as it is, at about half the speed.

## Verification

`verify` executes block N natively on the state of N−1 exactly as an importing node does
(`initialize_block` with N's digest → every extrinsic of N → `finalize_block`) and compares:

1. every storage key the run wrote, byte for byte, with the chain's value at N;
2. `System::Events` at N: every record of every phase (hooks, each extrinsic, finalization);
   the hook-phase records separately (`hook_records_equal`);
3. the state root: the backend computes the trie root of N−1's state plus our changes from
   read proofs, the runtime puts it in the header (and Frontier's Ethereum block) as on the node;
   it must equal N's header `state_root`. Equal roots mean the whole post-state is the chain's
   — no write was missed or added.

Results on main-network blocks (spec 498), all **PASS** (`verify` against the public endpoints):

| Block | Extrinsics | Keys written (by hooks) | Equal | Events (from hooks) | Equal | State root |
|---|---|---|---|---|---|---|
| 9,651,661 | 19 | 3,888 (3,737) | all | 260 (156) | all | **equal** |
| 9,651,962 | 20 | 5,281 (5,174) | all | 227 (162) | all | **equal** |
| 9,652,318 | 7 | 3,013 (2,973) | all | 179 (156) | all | **equal** |
| 9,652,319 | 33 | 4,297 (3,072) | all | 382 (156) | all | **equal** |
| 9,652,320 | 12 | 4,428 (4,215) | all | 268 (226) | all | **equal** |
| 9,652,321 | 15 | 5,202 (5,123) | all | 227 (177) | all | **equal** |
| 9,652,322 | 11 | 5,225 (5,167) | all | 205 (163) | all | **equal** |
| 9,652,574 | 6 | 2,997 (2,954) | all | 176 (154) | all | **equal** |
| 9,653,206 | 6 | 4,113 (4,077) | all | 173 (159) | all | **equal** |
| 9,653,245 | 9 | 3,015 (2,957) | all | 197 (155) | all | **equal** |
| 9,653,416 | 13 | 4,209 (4,084) | all | 245 (180) | all | **equal** |

In every block the hooks wrote the coinbase/epoch storage of all 134 subnets
(`subnets_touched_by_hooks`), and every hook event record (`Phase::Initialization`: emissions,
epoch payouts, the chain's own swaps, ...) is identical byte for byte (`hook_records_equal`).
The state-root check is stronger than any per-record comparison: it proves that the native run
produced exactly the chain's post-state, with no write missed or added.

(An early run of 9,651,613, before the backend computed storage roots, differed in exactly three
keys — `Ethereum::CurrentBlock`, `Ethereum::BlockHash`, `System::Digest` — because Frontier
stores the intermediate state root in its Ethereum block header. With real roots they match.)

Block 9,653,416 is recorded in `tests/fixtures/verify-9653416.json.gz` and re-verified offline by
`cargo test` (about 1 s). Reproduce against any node that has the parent state:

```
dtaostats-native verify head                 # the finalized head
dtaostats-native verify 9651960..9651970     # consecutive blocks share the cache: faster
```

Each run prints one JSON line per block (keys written/equal, differing keys with their storage
names, event comparison, both roots, timings) and a summary line; the exit code is 1 if any
block differs.

## Comparison with dtaostats.io

`tests/fixtures/dtaostats-9651270.{json,csv}` are the live site's files of 2026-12-04, block
9,651,270. `cargo test` recomputes that block offline (recorded node answers) and checks:

| Field | Agreement at block 9,651,270 (132 subnets) |
|---|---|
| subnets and their order (ascending price) | identical |
| `price`, `tao_in`, `alpha_in`, `alpha_out`, `alpha_protocol`, `registered_at` | identical strings in all 132 rows |
| `low_price`, `eq_price`, `tao_locked`, `liq_price`, `alpha_ratio`, `root_prop`, `trading_price` | equal to ≤ 2·10⁻¹⁵ relative (last float digit) |
| `alpha_held`, `alpha_burned` | equal to ≤ 8·10⁻¹³ relative: the site sums individual holdings, we read the chain's `TotalAlphaStaked`; they differ by a few rao |
| percentage columns (`low_price/price%`, `alpha_burned%`, `liq_price/price%`, the four `yield_per_*%`) | identical strings in all 132 rows |
| `tao_dereg_excess` | 81 identical; the rest within 6·10⁻⁵ relative (the site's input differs slightly; same formula) |
| `burnpct` / `miner_burn` | 126 of 132 equal; on subnets 12, 43, 44, 57, 93, 120 the site's miner-burn figure is not the chain's `MinerBurned` at that block (it appears to come from a later epoch or another source) |
| `price_drop_*`, `net_yield_per_4week%`, `est_yield_per_4week%`, `yield_4wpct` | model outputs, see below |

Differences from dtaostats.io, by design:

- **Price drops come from the chain's code.** The site simulates root selling with its own
  simplified pool model in steps of 20 blocks (`tokenomics.py --step 20`). Here every block of the
  horizon runs subtensor's hooks: the emission split, the TAO/alpha injection, the chain's own
  buys with excess TAO (which make prices *rise* on subnets with protocol alpha), moving prices,
  the root-sell switch (root dividends are recycled when Σ moving prices ≤ 1), epochs, and the
  balancer pool's swap math and fee for every sale. The numbers therefore differ from the site's
  — the owners asked for the current live release as the target.
- `yield_per_*%` keep the site's formula (0.41 × (1 − root_prop) × α emission / staked α) for
  compatibility; `next.native_yield_per_day` is the validator alpha the chain actually accrues
  in the next block (it uses each subnet's own emission split, e.g. 0.47 validator share on
  subnet 72), and `net_yield_per_4week%` / `est_yield_per_4week%` combine the site-formula yield
  with our forecast price drops as the site does: `(1 + y)·(1 − drop) − 1`.
- `alpha_out` includes, by default, the site's fixed patch (17,473 α on netuids 1–64, 4,950 on 65,
  2,003 on 66); `ALPHA_OUT=chain` reports `SubnetAlphaOut` as stored (this also changes
  `alpha_burned` and `root_prop`).
- `locked_increase` is measured: Σ `tao_locked` after block N+1's hooks minus before.
- `dereg`: `"now"` is the chain's own prune candidate (`get_network_to_prune`); the site's other
  markers are not reproduced.

## Speed and resources

Measured on a 16-core / 62 GB machine. There was no local subtensor node available for this
work, so node-bound numbers are against the **public** endpoints, which rate-limit hard
(especially key scans); against your own node on the same machine the node part is a small
fraction of these.

| What | Result |
|---|---|
| Re-executing a real block natively (hooks + all extrinsics + `finalize_block` + post-state root), state already fetched | **0.2–1.1 s** CPU incl. the speculative re-runs and the root computation, 60–76 MB RSS (blocks 9,652,574 and 9,653,416 replayed offline) |
| Block N+1's hooks on cached state (next-block flows) | 26–87 ms |
| One forecast block (empty block through `Executive` + scenario sales), steady state | ≈ 23 ms of subtensor hooks + overhead: **45–70 ms**, i.e. 15–20 blocks/s per scenario thread |
| Forecast horizons at that speed (one core per scenario, both scenarios in parallel) | 1 day ≈ 7 min, 7 days ≈ 50 min, 28 days ≈ 3–3.5 h |
| Statistics of one block, cold, public archive node | 1.3–3.7 s (5 batched rounds instead of ~3,700 sequential reads) |
| Next-block flows, cold, public archive node | 16 min: 13 batched rounds, but 871 key scans that the public node throttles; a local node answers those in about a second |
| `verify`, public entrypoint | 100–850 node posts per block |
| Docker image / cold build | 172 MB / 6 min 18 s (16 cores) |

Where the forecast time goes (the `bench` command, warm state, per block): the whole block
48 ms, of which `flush_pending_basket_deposits` 25 ms (root-dividend basket accounting:
simulated valuations, no pool effect — forecasts skip it, see Forecasts), `run_coinbase`
11.5 ms (balancer-pool math in big integers), the CRV3 reveal, moving prices, registration
prices and root proportion 1–2 ms each; one sale on every subnet costs 18 ms, so sales are
batched every 10 blocks.

Resources while following the chain: one core for the block loop (mostly idle between blocks),
one core per forecast scenario, a few hundred MB of memory per forecast thread (the state it
touched), and 230 KB of files per block (`KEEP_BLOCKS` of them).

## Tests

```
./scripts/build.sh && SKIP_WASM_BUILD=1 cargo test --release -p dtaostats-native
```

All tests run offline: the node's answers for the fixture blocks are recorded in
`tests/fixtures/*.json.gz` (`RPC_RECORD=file dtaostats-native …` records, `RPC_REPLAY=file`
replays). They cover the Python number formatting, the site comparison above and a full native
re-execution of a main-network block with state-root equality.

## Upgrading to a new runtime

1. Put the new tag and commit in `SUBTENSOR_TAG` (or `SUBTENSOR_TAG=v499 docker compose build`).
2. Build. If the release renamed something this crate calls, the build fails at that line.
3. `verify head` on a few recent blocks must PASS before deploying.

When the chain runs a spec the binary does not link, the loop logs an error and leaves the last
good files in place.

## Known limits

- **Forecasts are a model.** Besides the scenario's sales nobody transacts: no staking, no
  weight changes (neurons that set weights in the last day keep their weights and stay active;
  their `LastUpdate` is refreshed every 360 blocks), no registrations, no governance, no drand
  pulses (commit-reveal weights are not revealed), timestamps follow the Aura slot. Root sells
  its dividends as they accrue, every block, like the site's model; on chain, root dividends go
  to baskets and are sold only when stakers claim.
- **Run time of the 4-week forecast.** 201,600 blocks through the full runtime per scenario (see
  Speed); until the first run reaches a horizon its fields are `null` / empty, after that the last
  complete run is shown and `forecast_block` says where it started.
- **Node.** Designed for a local full or archive node (`state_getKeysPaged`,
  `state_queryStorageAt`, `state_getReadProof` must be enabled — they are in `--rpc-methods safe`).
  `verify` needs the parent block's state, and a forecast reads the state of the block it
  started from while it runs: use an archive node, or a full node with `--state-pruning` of a few
  thousand blocks (the default 256 can discard it in the middle of a long forecast, which then
  fails and restarts from a newer block). Public endpoints work but rate-limit heavily; the
  client backs off and retries.
- **Runtime upgrades.** One binary links one runtime spec. On a spec mismatch the loop leaves
  the last good files in place and logs what to rebuild.
- **Child tries.** If a verified block changes child storage (contracts), the root comparison is
  skipped and reported; all other comparisons still run.
