# dtaostats native

The dtaostats.io numbers, worked out by the subtensor runtime itself, for every new block.

- It links the subtensor runtime (pallet-subtensor and the pallets around it, at one release
  tag) into a Rust program, as a native library.
- It runs the runtime's own code over your node's state, which it reads on demand.
- For each new block (best or finalised, as `FOLLOW` says) it writes `dtaostats.json` and
  `dtaostats.csv`, in Part 2's formats, so the Part 1 frontend reads them unchanged.
- The price-drop horizons (1, 7 and 28 days) step the runtime's own emission code forward,
  block by block, on worker threads.
- `--verify BLOCK` runs a real block's hooks and checks the result against the chain byte for
  byte. It is the acceptance test for a subtensor upgrade.

Nothing in the chain's logic is ported by hand. A new emission rule in a new release is picked
up by rebuilding against the new tag.

## Run

You need a subtensor node with its RPC on port 9944 of the same machine (an archive node, or a
lite node: see "Limits"). Then:

```
docker compose up -d --build        # first build: several minutes
docker compose logs -f
```

The files land in `./data`. To feed the Part 1 frontend, point the output at its `data` folder:

```
DATA_DIR=../dtaostats_frontend/data docker compose up -d
```

- The image is built on two official images, pinned by digest: `rust` for the build and
  `debian:bookworm-slim` to run. The run stage holds one binary.
- The service never runs as root. It runs as the owner of the data folder, or as user 65534 if
  Docker had to create the folder.
- A healthcheck marks the container unhealthy if `dtaostats.json` is more than 2 minutes old.

### Settings

| Variable        | Default                          | Meaning                                    |
| --------------- | -------------------------------- | ------------------------------------------ |
| `NODE_URL`      | `ws://host.docker.internal:9944` | your node's WebSocket RPC                  |
| `DATA_DIR`      | `./data`                         | host folder for the files (compose only)   |
| `HORIZON_DAYS`  | `1,7,28`                         | price-drop horizons, in days               |
| `ROOT_SELLING`  | `chain`                          | `chain` or `none`, as in Part 2            |
| `FOLLOW`        | `best`                           | `best` or `finalized`: which heads to use  |
| `SUBTENSOR_TAG` | `v497`                           | the subtensor release built in (build arg) |
| `LOG_LEVEL`     | `warn`                           | the runtime's own log level                |

- `HORIZON_DAYS` takes whole days from 1 to 365, ascending, no repeats. 28 days always runs as
  well, for the 4-week yields.
- `ROOT_SELLING=chain` sells root's dividend α as the chain pays it; `none` never sells it.
  See Part 2's README, "Root selling".
- `FOLLOW=best` writes the files for each new best block as it is imported, within about a
  second. A best block can still be replaced by another at the same height (a short reorg);
  the program then logs `block=N replaced: was <hash>, now <hash>` once and writes the new
  block. `FOLLOW=finalized` waits for finality (about 25 seconds more), so the files never
  show a block that is later replaced.
- A bad value stops the service at start with a line naming the variable.
- Outside Docker, `NODE_URL` defaults to `ws://127.0.0.1:9944` and the files go to `./data`
  (`OUTPUT_DIR`).

### Commands

```
dtaostats-native                    # follow new blocks (what the container runs)
dtaostats-native --once [BLOCK]     # one block's files, then exit (no horizons)
dtaostats-native --verify BLOCK     # run BLOCK's hooks from BLOCK-1; exit 1 unless byte-exact
dtaostats-native --horizon DAYS     # one horizon run, timed (--miners, --block, --trace NETUID)
dtaostats-native --health [SECS]    # exit 0 if dtaostats.json is younger than SECS
```

In the container: `docker compose run --rm dtaostats-native dtaostats-native --verify 9633600`.
That block needs an archive node; on a lite node, which keeps only recent state, pick a block
from the last few minutes.

## Output

The same two files as Part 2: same keys, names, order, units and number formats (see Part 2's
README, "Data contract"). The CSV has the same 48 columns.

Part 3 adds two JSON keys at the end:

| Field          | Meaning                                                            |
| -------------- | ------------------------------------------------------------------ |
| `spec_version` | the runtime release of this block (497)                            |
| `horizons`     | for each horizon run: `days`, `miners_sell`, `from_block`, `run_s` |

- `from_block` is the block whose state that horizon started from. The price drops are as of
  that block, which is older than `block` (see "Measured").
- Until a horizon's first run finishes (about 2 minutes for 1 day, 54 minutes for 28 days
  after a start), its cells are empty in the CSV and `null` in the JSON, and `from_block` is `null`.
  The frontend shows them as `-`.
- `net_yield_per_4week%` and `est_yield_per_4week%` (and the JSON's `yield_4wpct`) need the
  28-day runs, so they fill in last.

## Logging

One line per block:

```
INFO  block=9633780 head=best subnets=128 read_s=0.037 write_s=0.003 total_s=0.041 node_calls=4 node_wait_s=0.032 misses=0 pages=1 age_s=2.0 dereg=40 root_sells=true horizons=1d@9633770,7d@9633700,28d@-,28d_miners_sell@-
```

- `read_s`: reading the state and running the getters; `write_s`: the metrics and both files.
- `node_calls`, `node_wait_s`: calls to the node for this block and the time spent waiting.
- `misses`: values read one at a time (not prefetched); `pages`: key pages listed.
- `head`: `best` or `finalized`, the `FOLLOW` setting.
- `age_s`: seconds from the block's timestamp to the files being written. With
  `FOLLOW=finalized`, waiting for finality is most of it.
- `horizons`: the block each horizon was last worked out from (`-`: not yet).

One line per finished horizon run:

```
INFO  horizon 1d from=9633783 blocks=7200 run_s=116.5 blocks_per_s=62 epochs=2623 swaps=2563 swap_errors=0 node_reads=272 last_read_step=282
```

A failed block logs `ERROR block=N failed: <reason>` and the loop carries on with the next one;
the last good files stay in place. The node URL is logged as scheme, host and port only.

## Merging a subtensor upgrade

1. Set `SUBTENSOR_TAG` to the new release (one line in `docker-compose.yml`, or
   `SUBTENSOR_TAG=v498 docker compose build`).
2. Build. The Dockerfile clones that tag, adds this crate as one more workspace member, and
   builds with the tag's own `Cargo.lock`, patches and Rust release (read from the tag's
   `rust-toolchain.toml`).
3. If the release renamed something this crate calls, the build fails at that line. Two edits
   are made to the checkout (`scripts/prepare-subtensor.sh`), and each fails the build loudly
   if the tag no longer matches.
4. Run `--verify` on a recent block of the new runtime, and on a gate block (a multiple of
   360). Both must print `PASS`. Then `docker compose up -d`.

When the chain upgrades its runtime before you rebuild, each block logs that its spec differs
from the build's, and the last good files stay in place until the new image runs.

## Design

```
subtensor @ SUBTENSOR_TAG --(workspace member)--> dtaostats-native (one binary)
                                                     |
   your node (ws) <-- reads, pinned to a block hash -+  Ext: sp_externalities::Externalities
                                                     |    our writes, then a cache, then the node
                                                     v
                    pallet_subtensor::Pallet::<Runtime> getters and hooks, natively
                          |                                   |
             every block: current state          worker threads: horizons
                          v                                   v
                         dtaostats.json + dtaostats.csv (one pair per block)
```

### State

`src/state.rs` gives the runtime a state to run on: `sp_externalities::Externalities` over the
node's state at one block hash.

- Reads go to our own writes first, then a cache of the node's state, then the node.
- The first miss in a storage map lists the map. A map of under 1,000 keys (every per-subnet
  map) is loaded whole in two calls, and absent keys are then answered locally.
- Key iteration pages keys from the node, 1,000 at a time.
- The keys one block read are fetched in one batch for the next block, so a block costs about
  4 calls.

### Every block

For each new head (from a subscription to best or to finalised heads), `src/snapshot.rs` reads
what the stats need through the runtime's own storage types and getters:

- the pool, emission and stake values of every subnet;
- the swap pallet's current price (`trading_price`);
- root's share of each subnet's emission (`get_root_emission_share`);
- the block emission, the root sell flag and the dereg candidate (`get_network_to_prune`).

`src/metrics.rs` is a line-by-line port of Part 2's `metrics.py`: the dtaostats formulas
(locked τ, low price, yields and so on) are dtaostats' own, not the chain's. `src/output.rs`
prints numbers exactly as Part 2 (Python) does, and writes the pair of files by renaming them
into place back to back.

### Horizons

`src/horizon.rs` steps the chain forward with no trading. One step is the block hook's
price-moving part, in the chain's order, with the pallets' own functions:

1. the block emission, the subnets emitted to, their shares (emission gate included) and the
   root sell flag, then `emit_to_subnets`: injection, chain buys, α out;
2. `drain_pending`: the epoch schedule as the chain runs it;
3. for each subnet whose epoch falls in the block: the miner α the chain withholds
   (`MinerBurned` of it) is burned or recycled, the gamma shares are converted
   (`mint_gamma_emission`, the chain's code), then the run's sells go through the pool's own
   swap (`swap_alpha_for_tao`, fees included): root's dividend α, and in the miners run the
   miners' α;
4. `update_moving_prices` and `update_root_prop`.

- Left out: the Yuma epoch's work of deciding who gets the α. It moves stake between accounts,
  not α in or out of a pool.
- Emission shares move as the EMA prices follow the pools, and the gate bar is reset every
  360 blocks, as on chain. Part 2 held each subnet's emission fixed.
- Sells happen at each subnet's epoch, when the chain pays the α out, not every block.
- One thread per job: each horizon with root selling as set, plus 28 days with the miners
  selling too (for `est_yield_per_4week%`). Each job starts again from the newest block as soon
  as it finishes.
- A run reads from the node at its start block only the values the step needs that the block's
  own read did not fetch: a few hundred in all (`node_reads`).
- The gamma conversion is `pub(crate)` upstream. `scripts/prepare-subtensor.sh` makes it `pub`
  at build time (one word), rather than copying its code.

### Verify

`--verify BLOCK` (`src/verify.rs`) loads the state of BLOCK-1, runs `System::initialize` with
the block's real digest and every pallet's `on_initialize` (what block import runs before the
transactions), then checks:

1. every value the coinbase and epoch schedule write, for every subnet and root (23 storage
   items, about 3,000 values), byte for byte against the chain at BLOCK. Subnets named in the
   block's transaction events (trades) are reported apart, since the transactions run after
   the hooks;
2. every other key the hooks wrote, byte for byte, reported by storage item;
3. the horizon step against the full hooks on 12 pool values for every subnet without an epoch
   in the block. They must be equal, or the step has drifted from the hook;
4. on a gate block (BLOCK a multiple of 360), that the emission gate bar was rewritten and
   matches.

## Accuracy

Measured on finney with a local lite node, 2 Dec 2026:

| Block     | Kind        | Hook-written values | Untraded subnets | Stepper v hooks |
| --------- | ----------- | ------------------- | ---------------- | --------------- |
| 9,633,600 | gate, epoch | 3,033 of 3,036      | 0 differ         | 1,572 of 1,572  |
| 9,633,678 | epoch       | 3,036 of 3,036      | 0 differ         | 1,572 of 1,572  |
| 9,633,960 | gate        | 3,056 of 3,059      | 0 differ         | checked         |
| 9,634,057 | epoch       | 3,056 of 3,059      | 0 differ         | checked         |

- Every value that differs belongs to a subnet traded by a transaction in that block: at
  9,633,600 one of `SubnetTAO`, `SubnetAlphaIn` and `SubnetAlphaOut` each, across sn51, sn68
  and sn116. On both gate blocks the gate bar was rewritten and matches byte for byte. The last
  two rows ran in the Docker image.
- Of all keys the hooks wrote (3,787 at 9,633,600), 9 differ, and transactions write every
  one of them too: the 3 above, `TotalIssuance` (both pallets'), `TotalStake`, `SubnetVolume`,
  and two of substrate's well-known keys.

### Against Part 2

At block 9,633,599 (`tests/fixtures/`), against Part 2's files for the same block:

- Every JSON key matches to the last digit, apart from these:
  - `trading_price`: within 5e-16 relative. Ours is the swap pallet's own price.
  - `totals.root_selling`: 5.6e-6 relative. The chain's default validator share is
    (1 − 11,796/65,535)/2 = 0.4100023; Part 2 uses 0.41.
  - the horizon fields: Part 3's come from the runtime's stepping (below).
- Every CSV column matches as text, apart from the horizon columns and the yields. A yield is
  the validator slot less root's share, so the same 5.6e-6 moves the 4th decimal now and then.
  sn78 is the extreme: its slot is 0.40 and root takes 0.3972, so its yield is 8e-4 lower.
- 1-day drops: within 0.2 points of Part 2 on 9 of the 10 largest. sn35 is the exception
  (10.5% against 1.65%): its EMA price was 0.018 with the pool at 0.010 after a fall, so its
  emission share shrinks all day as the EMA follows. Part 2 holds its emission at 0.012 τ a
  block; the runtime cuts its chain buys from 0.0025 to 0.0005 τ a block (`--trace 35`). That
  is about 13 τ less buying over the day into a pool of about 260 τ, which on its own is worth
  roughly 9 points of price. Most likely the whole gap, but not proved term by term.

## Measured

M1 Max (10 cores), local lite node on the same machine, 2 Dec 2026. Rows marked (Linux) ran
in the image under Docker (OrbStack, arm64); the rest ran the same code natively on macOS.

| What                       | Result                                          |
| -------------------------- | ----------------------------------------------- |
| Image build, `--no-cache`  | 5 min 4 s (Linux; cargo caches warm, see below) |
| Image                      | 173 MB (Linux; one binary on bookworm-slim)     |
| Per block, steady state    | median 0.049 s, 90th 0.26 s, 4 node calls       |
| First block after a start  | 0.06 to 0.08 s, 47 node calls                   |
| Block to files, `best`     | median 1.3 s, 90th 2.3 s after its timestamp    |
| Block to files, `finalized`| median 26.8 s, 90th 28.5 s after its timestamp  |
| `--verify`, epoch block    | 2.5 s, 3,639 values read from the node          |
| Horizon step               | 15.7 ms a block (Linux; 64 blocks a second)     |
| 1-day horizon              | 113 s (Linux), 114 to 117 s with all four jobs  |
| 7-day horizon              | 802 s (13.4 minutes)                            |
| 28-day horizon             | 3,237 s (54 minutes)                            |
| 28 days, miners selling    | 3,478 s (58 minutes)                            |
| Memory (RSS)               | 73 to 80 MB with all four horizon jobs running  |

- A first build on a new machine also compiles every crate with nothing cached; that was
  not timed on a clean machine.
- Per block: 41 blocks over 6 minutes. The slowest (2.0 s) was all waiting on the node, which
  was syncing old blocks at the time. Finality, not this program, is most of the 26.8 s.
- Block to files: 21 blocks in each mode, both run side by side on 2 Dec. No best block was
  replaced while they ran, so the reorg line has not yet been seen in a log.
- Horizon times are with jemalloc. Without it a 1-day run took 135 s in the same container.
- The horizons refresh as fast as they finish: the 1-day drops are at most about 4 minutes
  old, the 7-day about 27 minutes, the 28-day about 1 hour 50 minutes.
- Profile of the step: 77% is `swap_tao_for_alpha` for the chain buys every subnet makes
  every block, almost all in the swap pallet's arbitrary-precision maths. That is the chain's
  own code, so it stays.

## Tests

```
scripts/build.sh test                                  # build, then cargo test --release, offline
node tests/frontend-check.mjs ../dtaostats_frontend data  # after a run has written ./data
```

- `tests/replay.rs` replays recorded node answers (`tests/fixtures/*.jsonl.gz`) with no node:
  - `--verify 9633600`, a gate block with an epoch (sn107), must pass byte-exact;
  - the replay must refuse any read it did not record (`--verify 9633601` fails);
  - `--once 9633599` must match Part 2's files for that block (see "Against Part 2").
- Unit tests: Python's float printing, and the log's dates.
- `tests/frontend-check.mjs` runs the Part 1 frontend's own `normalise()` and page renderer
  on a pair of files.

To record a fixture: `dtaostats-native --verify BLOCK --record FILE` (and `--once` likewise),
then `gzip -9` it.

## Limits

- **Horizon refresh.** A 28-day run takes 54 minutes, so the 4-week drops lag the newest
  block by up to twice that. 77% of a step is the swap pallet's arbitrary-precision Balancer
  maths for the chain buys every subnet makes every block. That is the chain's own code; we do not replace it.
- **Lite nodes** keep about 256 blocks of state (51 minutes). A run reads the node only when
  it first meets a value, and the log's `last_read_step` says when that last happened. In a
  7-day run it was step 43,339 of 50,400 (about 600 values: hotkey owners,
  registration blocks, child keys), 11.5
  minutes in. In a 28-day run it was step 169,813: 45 minutes in for the root run and 49 for
  the miners run, against the lite node's 51. Both finished here, but on a slower machine with
  a lite node a 28-day run may never finish. Use an archive node there.
  A run whose read fails (the start block pruned) stops, logs the node's error and
  `abandoned, starting again`, and starts again from the newest block. That path has not yet
  happened in a measured run.
- **Not simulated:** transactions (trades, stakes, claims). A horizon is "the chain with no
  trading" plus the sells it assumes, as in Part 2.
- **Child storage** and a real storage root are not implemented: the hooks use neither today.
  If a future release does, `--verify` fails, naming it.
- **Runtime upgrades:** one build serves one spec version (see "Merging a subtensor upgrade").
- `F`, `gain*` and the other columns Part 2 leaves empty stay empty.

## Code

| File                           | What it does                                              |
| ------------------------------ | --------------------------------------------------------- |
| `src/main.rs`                  | settings, the block loop, the commands, logging           |
| `src/node.rs`                  | WebSocket JSON-RPC client, recorder and replayer          |
| `src/state.rs`                 | the runtime's state: our writes over the node's state     |
| `src/snapshot.rs`              | one block's values, through the runtime's getters         |
| `src/metrics.rs`               | every column (port of Part 2's `metrics.py`)              |
| `src/output.rs`                | the JSON and CSV text, the paired write                   |
| `src/horizon.rs`               | the horizon step and its worker threads                   |
| `src/verify.rs`                | `--verify`                                                |
| `src/logger.rs`                | one-line log format                                       |
| `scripts/prepare-subtensor.sh` | adds the crate to a subtensor checkout (Docker and local) |
| `scripts/build.sh`             | local build and tests without Docker                      |

### Dependencies

Everything the runtime needs comes from the subtensor tag's own lockfile. This crate adds:

- `tungstenite` and `rustls` (the WebSocket client, TLS for `wss://`);
- `tikv-jemallocator` (already in subtensor's lockfile).
