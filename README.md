# dtaostats native

`dtaostats.json` and `dtaostats.csv` for every finalized block, computed by the
subtensor runtime itself.

The program links the runtime of the subtensor release named in
[`SUBTENSOR_TAG`](SUBTENSOR_TAG) (v498, spec 498) as a native Rust library and
runs the runtime's own code on the state of a block, read from a node:

- **The figures of each block** come from the runtime's getters, and the next
  block's emission (TAO injected, chain buys, alpha emitted, root's and the
  stakers' alpha) from the next block's own coinbase, run and rolled back: what
  the chain then records, to the rao. 0.1 to 0.3 s a block on a local node.
- **The forecasts** (1, 7 and 28 days by default) run the subtensor block step
  forward, block by block, from a real block's state: coinbase, emission gate,
  epochs, root's dividend queue, gamma conversions, moving prices. Nothing of the
  chain's economics is written a second time here. Each horizon is renewed on a
  worker of its own: the 1-day figures every 6 to 8 minutes.
- **`verify`** starts real blocks from their parents' state and compares what
  the runtime writes with what the chain stored (identical, value for value), and
  the files' next-block flows with what the chain then recorded.
- **A subtensor upgrade is a one-line change**: put the new tag in
  `SUBTENSOR_TAG`, rebuild, run `verify` (see [Upgrading](#upgrading-subtensor)).
- **Only the node.** At runtime the program connects to the node it is given
  and to nothing else, so it runs on a machine without internet access. One
  container, a healthcheck, and it drops root to the owner of the data
  directory.

The files have the format of dtaostats.io and of the Python backend
(dtaostats_python): the original JSON keys and the 48 original CSV columns in
their order, then the added fields. The dtaostats frontend reads them unchanged.

## Run it

You need a subtensor node whose RPC the container can reach: an archive node, or
a lite node that keeps the state of recent blocks for longer than the longest
forecast runs (`--state-pruning 2400`, eight hours). A forecast reads its start
block's state until it ends, because the chain's background sweeps (root claims,
locks, the beta index) keep reaching keys that the first blocks did not read.

```sh
docker compose up -d
```

With a node that listens only on 127.0.0.1, give the service
`network_mode: host` and `DTAOSTATS_NODE=http://127.0.0.1:9944`.

The first build downloads subtensor at the tag with its crates and compiles the
runtime. That took 4 minutes with empty caches and 6 build jobs
(`docker compose build --build-arg CARGO_BUILD_JOBS=6`; without the argument,
cargo uses every core). Then `./data/dtaostats.json` and `./data/dtaostats.csv`
are written for every finalized block; `docker compose logs -f` shows one line
per block.

| Variable | Default | Meaning |
|---|---|---|
| `DTAOSTATS_NODE` | `http://host.docker.internal:9944` | node RPC, `http(s)://` or `ws(s)://` |
| `DTAOSTATS_DAYS` | `1,7,28` | forecast horizons in days |
| `DTAOSTATS_ROOT_SELLING` | `1` | share of root's dividends sold when paid, 0 to 1 |
| `DTAOSTATS_KEEP` | `0` | also keep the newest N files as `blocks/<block>.json` |
| `DTAOSTATS_FORECAST` | `1` | `0`: current state and next block only |
| `DATA_DIR` | `./data` | where the files go |
| `DTAOSTATS_LOG` | `info` | `error`, `warn`, `info`, `debug` |

Without Docker (needs git, a C compiler and rustup; the Rust version comes from
subtensor's own toolchain file):

```sh
scripts/build.sh                         # clones subtensor at the tag into .subtensor/
target/release/dtaostats-native run --node http://127.0.0.1:9944 --out data
target/release/dtaostats-native once --block 9649356 --node http://127.0.0.1:9944
target/release/dtaostats-native verify --blocks 10 --node http://127.0.0.1:9944
target/release/dtaostats-native forecast --days 1 --node http://127.0.0.1:9944
```

Every variable above is also a flag (`--days 1,7`, `--root-selling 0.5`, ...);
`dtaostats-native --help` lists them.

## How it works

### Reading a block

The runtime asks for one storage key at a time. Asking the node for each one would
take minutes a block, so `src/store.rs` groups the reads:

- A miss on a storage item (pallet and item: the first 32 bytes of the key) loads
  the whole item when it has at most 100,000 keys, so the next reads of that item
  are answered from memory. A one-page probe tells a big item apart cheaply.
- Big items (per-account maps) are read key by key, and iterated a page of 1,000
  keys and values at a time.
- From one block to the next, the keys the last block read are fetched in one
  batch before the runtime starts.

The runtime's writes stay in memory (`src/ext.rs`), with the storage
transactions it opens and rolls back. Nothing is ever written to the node.

### The figures of a block

`src/report.rs` reads each subnet with the runtime's types and getters: pool
reserves, the swap pallet's price and weights, `root_proportion`, emission
weights, `MinerBurned`, registration and immunity. For the next block it runs the
coinbase as `run_coinbase` does, in a transaction that is rolled back:
`get_subnets_to_emit_to`, `get_subnet_block_emissions` (emission shares from
moving prices, the gate and miner burn), `get_subnet_terms` (injection, the
injection cap and chain buys) and `emit_to_subnets`, whose writes give root's
and the stakers' alpha exactly as the chain will queue them. `src/output.rs`
then derives the dtaostats columns (low price, equilibrium price, locked TAO,
liquidation price) with the original's definitions, on the pool's own weights.

### Forecasts

`src/forecast.rs` steps the chain forward from a block's state: for each block,
`frame_system::initialize` (the digest carries the next Aura slot, so swap fees go
to the right author) and the subtensor pallet's `on_initialize`, which is the whole
block step. A forecast changes nothing the chain decides. What it has to decide
is what people do when nobody trades:

- **Validators keep setting weights.** Without new weights a validator drops out
  of Yuma after the activity cutoff, and within a day epochs pay differently. The
  validators active at the start keep their `LastUpdate` fresh.
- **The TAO/USD oracle keeps feeding** its last price through the runtime's own
  call, because gamma conversions stop without a fresh price.
- **Root sells** the share `DTAOSTATS_ROOT_SELLING` of its dividends when the
  chain pays them, at the subnet's epoch, fee-free as a claim sells. The rest
  takes the chain's path into the validators' baskets. `1`, the default, is
  what the original's price-drop columns assume ("price drop due to root
  selling"); `0` is the chain with nobody claiming.
- **Miners sell** the incentive each epoch pays them in the second scenario,
  which gives the "est" columns.

The staker yield is the alpha the chain set aside for alpha stakers
(`PendingValidatorEmission`) over the horizon, per alpha staked at the start.

Each horizon has a worker of its own. The worker reads the state of the newest
finalized block once and runs both scenarios on it side by side (two threads, the
second on a copy of what was read). It publishes the horizon and starts again from
the newest block. A short horizon is therefore renewed as often as its own length
allows, without waiting for the longest one. Each horizon's figures are measured
from the start of the run that reached it. `meta.simulation.runs` gives, per
scenario and horizon, the start block and how long the run took. Until a horizon is
first reached, its fields are `null` and its CSV cells empty. The workers run at a
lower priority (nice +10), so they never delay a block's files.

## Checked against the chain

`verify` runs a real block's hooks from its parent's state as a node does
(`Executive::initialize_block`) and compares what they wrote with the chain. It
also computes the parent's files the way `once` and `run` do, and compares
their next-block flows with what the chain recorded in the block.
`verify --blocks 5` on blocks 9,649,853 to 9,649,857 found every hook record of
every subnet identical, and every predicted flow equal to the chain's record to
the rao, in all five. The last one:

```
verify block 9649857: hooks run in 8.9s on 544176 values read from the node (1618 requests, 1870 calls, 221.77 MB, 7.38s): every hook record identical
  LastEpochBlock             133/133 subnets identical
  MinerBurned                133/133 subnets identical
  PendingGammaEmission       133/133 subnets identical
  PendingOwnerCut            133/133 subnets identical
  PendingRootAlphaDivs       133/133 subnets identical
  PendingServerEmission      133/133 subnets identical
  PendingValidatorEmission   133/133 subnets identical
  RootProp                   133/133 subnets identical
  SubnetAlphaInEmission      133/133 subnets identical
  SubnetAlphaOutEmission     133/133 subnets identical
  SubnetExcessTao            133/133 subnets identical
  SubnetFastMovingPrice      133/133 subnets identical
  SubnetGammaPrice           133/133 subnets identical
  SubnetMovingPrice          133/133 subnets identical
  SubnetTaoInEmission        133/133 subnets identical
  next-block flows the files give at block 9649856 (subnets with an epoch here skip the pots): every one equals the chain's record to the rao
    alpha_emission           132/132 subnets
    alpha_injected           132/132 subnets
    root_alpha               131/131 subnets
    staker_alpha             131/131 subnets
    tao_injected             132/132 subnets
  all subtensor and swap values the hooks wrote: 4215/4231 equal the chain's after the whole block
    SubtensorModule::DeferredBasketRates: 1 of 46 differ (also changed by the block's extrinsics)
    SubtensorModule::SubnetAlphaIn: 3 of 111 differ (also changed by the block's extrinsics)
    SubtensorModule::SubnetAlphaOut: 4 of 132 differ (also changed by the block's extrinsics)
    SubtensorModule::SubnetTAO: 3 of 109 differ (also changed by the block's extrinsics)
    SubtensorModule::SubnetVolume: 3 of 45 differ (also changed by the block's extrinsics)
    SubtensorModule::TotalIssuance: 1 of 1 differ (also changed by the block's extrinsics)
    SubtensorModule::TotalStake: 1 of 1 differ (also changed by the block's extrinsics)
```

The values that differ are pool balances and totals that the block's own
transactions (stakes, unstakes) changed after the hooks ran.

## Speed and load

Measured on a 32-core server that was running other jobs too, against a local
lite node limited to 2 CPUs, with the default settings (three horizons, both
scenarios):

| | |
|---|---|
| a block's files, forecasts aside | 0.1 s median, 26 requests (0.5 MB): one batch of the keys the last block read, plus the listings it iterates. Over the 32 blocks while the three workers started, 90% took under 0.3 s and none over 1.2 s |
| 1-day forecast, both scenarios | renewed every 6 to 8 minutes (342-479 s, the start state's read included); the first after a start takes 6 to 9 minutes (380-559 s) |
| 7-day forecast, both scenarios | 31 minutes (1,846 s) |
| 28-day forecast | 1 h 22 min (4,891 s) for one scenario from a cold start, with the other measurements running beside it; the worker runs the two scenarios side by side |
| memory | 2.8 GB with the three horizons (about 0.9 GB per horizon: two copies of the state it read) |
| node | a run's start state is about 860,000 values (420 MB), fetched in about 18 requests from the keys the previous run read; during a worker's first run, 1,600-3,900 single reads per 1,000 blocks as the chain's sweeps reach new keys, a few dozen in later runs |

A forecast is sequential: each block depends on the one before. Most of its
time is the runtime's own pool maths (big-integer powers for every injection and
swap) and its storage reads. To spare a small machine, forecast fewer horizons
(`DTAOSTATS_DAYS=1,7`) or none (`DTAOSTATS_FORECAST=0`).

## Upgrading subtensor

1. Put the new release tag in `SUBTENSOR_TAG` and rebuild (`docker compose build`
   or `scripts/build.sh`). Every runtime crate comes from that tag's workspace,
   so there is no list of versions to keep in step.
2. Run `verify --blocks 20` against a node on the new runtime. Identical hook
   records mean the new rules run exactly as the chain runs them.
3. If the build fails, a function this program calls changed its signature in the
   new release; the compiler names it. The calls into the runtime are in
   `src/report.rs` and `src/forecast.rs`.

## Output

Same as the Python backend's. `dtaostats.json` has `time` (the block's
timestamp), `block`, one `sn<N>` object per subnet, `summary` (per-block network
totals), `network_immunity_period` and `meta` (block hash, runtime spec, node
usage, and in `simulation.runs` the start block and run time behind each
scenario's horizon fields).

Per subnet, the original keys first: `price`, `trading_price`, `low_price`,
`tao_in`, `alpha_in`, `alpha_out`, `alpha_held`, `alpha_burned`, `alpha_ratio`,
`tao_locked`, `tao_dereg_excess`, `liq_price`, `root_prop`, `yield_4wpct`,
`burnpct`. Then `name`, `moving_price`, `eq_price`, `alpha_staked`,
`alpha_protocol`, `registered_at`, `immunity_left_blocks`, `dereg_unfavorable`,
`dereg_rank`, the ratio and horizon percentages, `miner_burn_pct`,
`withheld_alpha` (whether the miner alpha an owner withholds is recycled or
burned), `fee_pct` (the pool's swap fee), `emission_split`, `root_share`,
`takeover` (the original CSV's takeover scenario) and the next
block's flows (`emission_share`, `tao_emission`, `tao_injected`,
`alpha_injected`, `chain_buy_tao`, `alpha_emission`, `root_alpha`,
`staker_alpha`).

`dtaostats.csv` has the original 48 columns in their order (`F` and the gain
columns empty: their formula could not be derived from the published numbers),
then the added ones.

## Code

```
src/
  main.rs       command line
  runner.rs     run, once, forecast: reading blocks, the forecast workers, writing
  rpc.rs        JSON-RPC over HTTP(S) to the node, batched, with retries
  store.rs      a block's state, read from the node as the runtime asks for it
  ext.rs        the externalities the runtime runs against
  chain.rs      the linked runtime, headers, starting a block
  report.rs     a block's figures and the next block's emission, from the runtime
  forecast.rs   the block step run forward, and the scenario's actors
  output.rs     dtaostats.json and dtaostats.csv
  takeover.rs   the original CSV's takeover columns
  verify.rs     the check against the chain
  logger.rs     log lines with timestamps and levels
scripts/build.sh  build without Docker
SUBTENSOR_TAG     the subtensor release linked
```

## Logs

One line per block, and one when a forecast reaches a horizon (here with
`--days 1,2 --out run-test3`):

```
2026-12-04T16:11:08Z INFO forecast from block 9649669 (root sells 100%, miners sell): 1 days reached in 428s
2026-12-04T16:13:53Z INFO block 9649719: 132 subnets | chain 0.1s (18 requests, 19 calls, 0.34 MB, 0.13s) | forecasts from 1d 9649669, 2d -/- | wrote run-test3/dtaostats.json, run-test3/dtaostats.csv
```

`1d 9649669` is the block the newest 1-day figures start from (`base/est` when
the two scenarios' runs differ, `-` while none has finished). `DTAOSTATS_LOG=debug`
adds a line every 1,000 forecast blocks with what the node was asked for them.

## Tests

```sh
scripts/build.sh    # once, to set up .subtensor/
cd .subtensor && SKIP_WASM_BUILD=1 cargo test -p dtaostats-native
```

The tests cover the storage layer (listings, transactions, appends), the output
formats and the takeover columns against dtaostats.io's numbers; `verify` is the
end-to-end test against a node.
