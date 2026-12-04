# dtaostats native

dtaostats figures computed by the subtensor runtime itself. The runtime is the
chain's own Rust code at the live release, compiled natively. It runs forward from
the state of a block, with no transactions. Nothing about the economics is
re-implemented: the coinbase, chain buys, emission gate, epochs (Yuma), moving
prices, gamma and every later change are whatever that release does.

```
$ dtaostats-native verify --node http://localhost:9944
block 9646091: simulated from 9646090 on 132 subnets with the runtime (spec 498)
  SubnetTaoInEmission        132/132 identical
  SubnetAlphaInEmission      132/132 identical
  SubnetAlphaOutEmission     132/132 identical
  SubnetExcessTao            132/132 identical
  SubnetMovingPrice          132/132 identical
  SubnetProtocolAlpha        132/132 identical
  PendingServerEmission      132/132 identical
  PendingValidatorEmission   132/132 identical
  PendingRootAlphaDivs       132/132 identical
  PendingOwnerCut            132/132 identical
  RootProp                   132/132 identical
  MinerBurned                132/132 identical
  LastEpochBlock             132/132 identical
```

`verify` simulates block N from the state at N−1 and compares, byte for byte, what
the runtime writes before any transaction with what the chain stored at N. It
emulates no actors.

The two engines also check each other. I projected 400 blocks from block 9646000 with
this engine and with the Python backend (Part 2), with root dividends not sold in
either. Across all 132 subnets:

| figure | median difference | maximum difference |
|---|---|---|
| price drop | 0.0000 pp | 0.0001 pp |
| staker yield | 0.0006 pp | 0.0065 pp (small subnets) |
| τ locked | 0.03 % | 0.04 % |

- The yield difference comes from dividends: Python shares them pro rata to stake;
  here they are the actual Yuma result.
- The τ-locked difference comes from fees: here the sale of all staked alpha goes
  through the runtime's swap with its fee; Python's formula has none.

## How it works

**Runtime.** The tool is a member of a subtensor checkout at `SUBTENSOR_REF` (see
`build.sh`), so it links the chain's `node-subtensor-runtime` and the exact
polkadot-sdk crates, patches and lockfile of that release. A simulated block goes
through a real block's life cycle:
1. `frame_system::initialize`, with an Aura slot digest;
2. every pallet's `on_initialize`, which for subtensor is `block_step` and its housekeeping;
3. the timestamp inherent;
4. the emulated actors' calls (below), as transactions;
5. every pallet's `on_finalize`.

Only `on_idle`, which does housekeeping with leftover block weight, is not run.

**State.** The runtime runs against our own `Externalities` (`native/src/remote.rs`),
backed by the node over JSON-RPC:
- Only the state the runtime actually touches is read: about 25 thousand values for
  the first block and a few hundred thousand once every subnet has had an epoch, out of
  a chain state of tens of millions of entries.
- Reads are never sent one at a time. A run that needs state the cache lacks is rolled
  back, and everything it asked for is fetched in one batched request (values with
  `state_queryStorageAt`, key pages with `state_getKeysPaged`); the run is then repeated
  until it needs nothing new. Re-running a block costs microseconds; a round trip to the
  node costs much more.
- Small storage items (per-subnet maps, ...) arrive whole on first touch, so absent keys
  are answered locally.
- Writes go to overlay layers, so the runtime's storage transactions commit and roll
  back as on chain.
- Iteration crosses storage items as the trie does: the key after an item comes from
  one global key lookup, cached.
- Calls the node defers for load, or leaves out of a batch, are retried after the delay
  it asks for.
- An RPC failure is an error the loops retry, not a crash.

**Actors.** "No trading" removes users, not the chain's own actors. In a void some of
them would stop and the chain would drift, so they are emulated by dispatching their
own calls with their own origins:
- **TAO/USD oracle.** It feeds its last price every 100 blocks. Gamma mints need a feed
  at most 300 blocks old (`TAO_USD_PRICE_MAX_AGE`); without it gamma conversion would
  stop after 300 blocks.
- **Validators.** Those setting weights at the snapshot keep doing so with the same
  weights: their `LastUpdate` follows every block. Without this, Yuma drops them after
  the activity cutoff and dividends shift.
- **Root stakers do not claim.** Root dividends stay in the beta baskets as stake, as
  the runtime leaves them.
  - Claiming is a user decision, made per coldkey (52,840 staking coldkeys), and is
    left out like trading.
  - The Python backend (Part 2) assumes the opposite, that stakers claim and sell. The
    two runs bracket the price effect of root selling.
- Drand pulses and commit-reveal weights are not emulated. Weights stay as last
  revealed, which "validators keep their weights" already assumes.

## Output and cadence

Running the chain exactly is heavy. A simulated block costs about 100 ms of CPU here:
- About 28 thousand storage reads and 4 thousand writes per block, which is what
  `block_step` does on chain. Storage access is only about 15% of the time.
- Nearly all the rest is the chain buys. In every block about 45 subnets buy alpha with
  their excess TAO, and each buy evaluates the weighted pool's power function in the
  runtime's 256-bit arithmetic (`Balancer::exp_scaled`). Blocks with an epoch cost a
  little more (about 130 ms).
- That is the runtime's own work and cannot be skipped without leaving the chain's
  logic. On chain it runs as WASM, which is slower still.

At that rate:

| horizon | blocks  | one projection |
|---------|---------|----------------|
| day     | 7,200   | about 12 min   |
| week    | 50,400  | about 1.4 h    |
| 4 weeks | 201,600 | about 5.6 h    |

So a projection cannot be redone every block, and `run` separates the two:

- **Every new finalized block** gets a `dtaostats.json` with that block's current
  figures, read exactly:
  - price, pools, alpha held and burned, root proportion;
  - low price and `tao_locked` from an actual runtime sale of all staked alpha, rolled
    back afterwards;
  - liquidation and equilibrium prices.
- **One worker thread per horizon** (`day`, `week`, `4week` by default) runs projections
  back to back, each from the newest block.
  - Every JSON carries each horizon's latest finished projection, and `projections`
    records which block it started from and how long it took. Price drops and yields are
    measured from that start.
  - A projection is sequential, but cores are plentiful: `--workers N` runs N staggered
    workers per horizon, so each horizon refreshes N times as often (4 weeks every
    ~5.6/N h). Workers on one machine share nothing, and each reads the state it needs.
- For figures at every block, use the Python backend (Part 2). It projects all horizons
  in seconds per block, within 1 rao of this engine for a single block; this engine is
  the exact reference.

`once --block N` runs everything from one block, sequentially, and writes one file.

Staker yield (`yield_per_*%`) has the same definition as in the Python backend: the
alpha dividends the epochs pay (`AlphaDividendsPerSubnet`) over all alpha staked,
compounded per epoch. It is the subnet-wide return of an average stake, not that of
any particular validator.

The output keeps the layout and field names of the Python backend and today's
dtaostats.json (`{"block", "time", "sn86": {...}}`), so the frontend shows it unchanged.

## Run

```sh
DTAOSTATS_NODE=http://localhost:9944 docker compose up -d     # ./data/dtaostats.json
```

The image is built from `rust:1.89` (subtensor's toolchain) and ships on
`debian:bookworm-slim`. Without Docker:

```sh
./build.sh                                     # clones subtensor at SUBTENSOR_REF, builds
B=build/subtensor/target/release/dtaostats-native
$B verify --node http://localhost:9944         # check against the chain
$B once --block 9646000 --node http://localhost:9944 --horizons day=7200
$B run  --node http://localhost:9944           # loop; see --help
```

Options (all also as `DTAOSTATS_*` environment variables):
- `--node`: subtensor RPC; http(s) and ws(s) both work.
- `--out`: output directory.
- `--horizons`: `label=blocks,...`.
- `--history N`: also keep `blocks/<block>.json` for the last N outputs.
- `--cache FILE`: keep the fetched state in a file, for repeated runs on one block
  without the node.
- `--workers N` (`run`): staggered projection workers per horizon.

`DTAOSTATS_PROFILE=1` times every pallet's `on_initialize` separately (in the
progress log).

`RUST_LOG=info,pallet_subtensor=debug` shows the runtime's own logging, which is off by
default: discarded trial runs log errors about state they did not have yet.

## Following runtime upgrades

1. Put the new release's commit or tag in `SUBTENSOR_REF`.
2. Run `./build.sh` (or `docker compose build`).

There is nothing to merge: the tool uses the runtime's public storage and dispatch
API, not copies of its code. If the chain runs a different spec version than the
build, the tool logs a warning on every run. `verify` then shows whether the build
still matches the chain.

## Tests

```sh
cd build/subtensor && cargo test --release -p dtaostats-native   # externalities, offline
```

`verify` is the end-to-end test against a node.
