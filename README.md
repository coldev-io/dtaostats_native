# dtaostats, part 3: native simulation

The dtaostats figures and projections, computed by the subtensor runtime
itself.

The pallets of subtensor `v498` (runtime spec 498) are linked into one
binary as an ordinary Rust library. The binary hands them the state of a
real block, fetched from a node as the code asks for it, and then calls
the functions the chain calls in every block. The chain buys, emission
shares, the emission gate, gamma minting and the pool arithmetic are
therefore the chain's own code in the chain's own fixed-point numbers;
none of it is written a second time here.

- **Same document as part 2.** Schema 2, the same file names and
  settings, so the frontend of part 1 shows it unchanged
  ([What it writes](#what-it-writes)).
- **Checked against the chain.** One simulated block is compared with the
  block the chain produced, value by value, as integers. Over the 12
  blocks up to 9,641,210 all 49,152 values were either identical or
  explained by something the projection leaves out on purpose
  ([Is it right?](#is-it-right)).
- **A document for every block**, half a second after the head changes.
  Projections take longer than a block and are renewed in the background
  ([Speed and load](#speed-and-load)).
- **A subtensor upgrade is one script and a rebuild**
  ([Merging a subtensor upgrade](#merging-a-subtensor-upgrade)).

## How the runtime is used

The approach is that of `try-runtime`: runtime code executed on state
taken from a live node. Two things are done differently so that it can run
for every block. State is fetched as the code reads it, about 9,400 keys
and 2 to 6 MiB per run, instead of every key of the pallets up front. And
the block is stepped through the public functions of the coinbase instead
of `on_initialize`, so that the one part that needs every neuron, the
payout inside an epoch, can be replaced.

**State** ([src/state.rs](src/state.rs)). `RemoteState` implements
substrate's `Externalities`, the interface through which all runtime code
reads and writes storage. A key that is not in memory is asked of the node
at one fixed block hash; if its storage item has fewer than 1,000 keys
(most are keyed by netuid) the whole item comes with it. Writes stay in
memory, storage transactions included. There is no list of storage items
to load: the keys a run read are saved in `OUT_DIR/.read-plan.json`, and
the next run loads them in batches of 1,000.

**One simulated block** (`Tracker::step_block` in [src/sim.rs](src/sim.rs))
is `pallet_subtensor`'s `block_step`, called piece by piece:

| Step of the chain | Called here |
|---|---|
| block number | `System::set_block_number` |
| mint the block's TAO | `get_block_emission` |
| `run_coinbase`: who gets emission | `get_subnets_to_emit_to`, `get_subnet_block_emissions`, `get_network_root_sell_flag` |
| `run_coinbase`: pools, chain buys, alpha emission | `emit_to_subnets` |
| `run_coinbase`: epochs that are due | `drain_pending`, then per subnet `distribute_emissions_to_subnets` (owner cut, gamma minting and conversion, counters) with the payout to neurons replaced, see below |
| price averages | `update_moving_prices`, `update_root_prop` |
| the TAO/USD feed, an extrinsic on chain | `do_feed_tao_usd_price` with the last price |

**Current figures** (`snapshot` in [src/report.rs](src/report.rs)) are read
through the same code: the pallets' storage types (`SubnetTAO`,
`SubnetAlphaIn`, `SwapBalancer`, ...), `Swap::current_alpha_price`,
`get_network_to_prune` for the pruning order, `get_network_immunity_period`,
`get_subnets_to_emit_to`, `get_network_root_sell_flag`, the emission
weights through `emission_weight_to_fixed`. Immunity and the pruning order
are those of the next block, the first in which a registration could
remove a subnet.

**What is not the chain's code** is short, and each item is described
where it is implemented, at the top of [src/sim.rs](src/sim.rs):

1. *The payout inside an epoch is made in aggregate.* The chain runs Yuma
   consensus over every neuron and pays each hotkey. Here the alpha an
   epoch has to distribute (computed by the chain's code) is counted as
   paid to miners, validators and root, and the share of miner emission
   the last real epoch withheld (`MinerBurned`) keeps being burned or
   recycled. This does not touch the pools; it decides only how much alpha
   is burned.
2. *The TAO/USD oracle keeps reporting its last price* if its feed was
   fresh at the start, so gamma keeps being minted as it is today.
3. *Nothing arrives from outside:* no extrinsics, and the parts of
   `block_step` that only serve them are not run (registration prices,
   weight reveals, child keys, root staking maps, the queue of root
   dividends).

The legacy figures that the chain does not compute (`tao_locked`,
`liq_price`, `tao_dereg_excess` and the like) are the formulas of part 2,
in [src/metrics.rs](src/metrics.rs).

## Run it

With a subtensor node on the same host (`ws://127.0.0.1:9944`):

```sh
docker compose up -d --build
docker compose logs -f
```

The latest document is `./out/dtaostats.json`. While the node is not up
the service keeps trying and says so once a minute.

**Docker is not installed on the machine this was written on, so
`Dockerfile` and `docker-compose.yml` have never been run.** The
Dockerfile does one thing, `cargo build --release --locked` in the
official `rust:1.89-bookworm` image, and copies the binary into
`debian:bookworm-slim`. That command, from a copy of the sources without
any build output, is what was measured:

```sh
# needs rustup, git and a C/C++ compiler; rust-toolchain.toml selects Rust 1.89
cargo build --release --locked
```

| | |
|---|---|
| Build time | 459 s on 4 cores of an AMD EPYC 7C13, crate sources already downloaded |
| Memory | 4.1 GB in use on the machine at the peak (1.5 GB before the build) |
| Disk | 2.6 GB of sources in `~/.cargo`, 2.7 GB in `target/` |
| Binary | 4.8 MB (4,773,128 bytes), linked against libc, libm and libgcc only |

The build is that of the runtime: 754 packages in `Cargo.lock`, all but a
handful from subtensor's own lock file. This crate adds six small ones
(SCALE codec, `log`, `serde`, `serde_json`, `tungstenite`, `rustls`). The
runtime's wasm blob is not built (`SKIP_WASM_BUILD`, set in
[.cargo/config.toml](.cargo/config.toml)).

```sh
dtaostats-native run                             # follow the chain
dtaostats-native once --horizons none            # current figures of the head, 3 s
dtaostats-native once --horizons 1d=7200         # with a one-day projection, 2.5 minutes (3 the first time)
dtaostats-native once                            # all three horizons, over an hour
dtaostats-native once --at 9640282 --stdout      # a past block, from an archive node
dtaostats-native verify --blocks 20              # compare simulated blocks with the chain
```

## What it writes

| File | Content |
|---|---|
| `out/dtaostats.json` | The newest block. Replaced in one step, so a reader never sees half a file. |
| `out/blocks/<block>.json` | One file per block, the last 50. |
| `out/.read-plan.json` | The storage keys the last runs read. Deleting it only makes the next start slower. |

The document has the layout of part 2's (its `docs/schema.md` describes
the shared fields): `time`, `block`, `meta`, then one `snN` object per
subnet whose first fifteen fields are those of the previous
`dtaostats.json` in their old order.

An excerpt of the document for block 9,641,175, numbers shortened:

```
{
"time": 1796298276.0,
"block": 9641175,
"meta": {"schema":2, "generator":"dtaostats-native 0.1.0",
         "spec_version":498, "checked_spec_version":498,
         "check":{"block":9641176,"ok":true,"subnets":132,"max_diff":0.0,"failed":[],
                  "values":4096,"exact":4085,"traded":10,"payouts":1,"unexplained":0},
         "horizons":{"1d":7200,"1w":50400,"4w":201600}, "scenarios":{"hold":{...}},
         "projected_from":{"1d":9641175,"1w":9641175,"4w":9641175},
         "network":{"block_emission":0.5, "chain_buy":0.3163, "tao_in":1885641.8,
                    "tao_locked":916517.1, "root_sell":true, "gamma_minting":true, ...}},
"sn64": {"price":0.05838, ..., "yield_4wpct":8.904, "burnpct":0,
         "moving_price":0.05856, "emission_share":0.07406, "chain_buy":0.02954,
         "prune_rank":110, ...,
         "proj":{"1d":{...}, "1w":{...},
                 "4w":{"hold":{"price":0.06197, "price_chg_pct":6.156,
                               "yield_pct":2.589, "net_yield_pct":8.904,
                               "tao_in":195711.8, "chain_buy":5736.2, "to_stakers":72198.5,
                               "to_miners":82656.5, "burned":0, "epochs":560, ...}}}},
...
}
```

What differs from part 2's document:

| | Here | Part 2 |
|---|---|---|
| Scenarios | `hold` only: the chain by itself, nobody sells. Selling is a transaction, and the simulation has none. | `hold`, `miners_sell`, `all_sell` |
| `yield_4wpct` | four-week `net_yield_pct` of `hold`. While there is no projection of 201,600 blocks, the longest one there is, scaled in proportion; `null` without any. | four-week `net_yield_pct` of `miners_sell` |
| `emission_share` | the subnet's part of the TAO the block's coinbase recorded, which is in whole rao | the model's share for the next block |
| `meta.check` | the first simulated block of the newest projection against the chain's next block, with counts (`values`, `exact`, `traded`, `payouts`, `unexplained`) | the model against the document's own block |
| `meta.projected_from` | the block each projection started from; see [Speed and load](#speed-and-load) | not needed |
| Only here | `tao_reservoir`, `alpha_reservoir`; in `proj`: `alpha_in`, `alpha_out`, `alpha_staked`, `to_stakers`, `to_root`, `to_miners`, `to_owner`, `burned`, `recycled`, `epochs` | |
| Only there | | per subnet `emission_enabled`, `started`, `tempo`, `epoch_in`, `share`, `gamma`, `w_owner`, `w_miner`, `w_validator`, `w_burn`, `w_recycle`; in `meta.network` the `gate_*` fields, `moving_alpha`, `moving_price_sum`, `immunity_period`, `max_epochs_per_block`, `root_yield_pct`; the file `dtaostats.csv` |

`meta.spec_version` is the chain's runtime version at the block and
`meta.checked_spec_version` the one linked into the binary. Where they
differ the projections ran other code than the chain's.

## Settings

All are optional. Each is an environment variable (or a line in `.env`
next to `docker-compose.yml`) and a command-line option; see
`dtaostats-native --help`.

| Variable | Default | Meaning |
|---|---|---|
| `NODE_URL` | `ws://127.0.0.1:9944` | The node. `ws://`, `wss://`, `http://` and `https://` are accepted. |
| `OUT_DIR` | `out` | Where the files go (`./out` on the host under Docker). |
| `HORIZONS` | `1d=7200,1w=50400,4w=201600` | Projection horizons as `label=blocks`. `none` gives current figures only. |
| `HEAD` | `best` | `best` or `finalized`. |
| `WORKERS` | one per horizon, at most the CPUs less one | Simulations running at the same time. With fewer workers than horizons the longest horizons share one simulation: each is published when it is reached, and all of them are renewed when the longest is done. |
| `KEEP_BLOCKS` | `50` | Per-block files kept. `0` writes none. |
| `LOG_EVERY` | `25` | Blocks between two summary lines in the log. |
| `LOG_LEVEL` | `INFO` | `DEBUG`, `INFO`, `WARNING` or `ERROR`. |
| `RUNTIME_LOG_LEVEL` | `ERROR` | Level for what the runtime's own code logs. |
| `CHECK` | `1` | `0` (or `--no-check`) skips the comparison of each projection's first block with the chain. |
| `MAX_SCAN_KEYS` | `20000` | A storage map with more keys than this is not iterated; the run stops and says which. |

## Is it right?

`verify` takes the real state of block B, simulates one block, and
compares with the real state of block B+1: 31 values for each subnet
(pool, prices, the block's emission, pending emission, issuance and burn
counters, the epoch schedule) and 4 for the chain, as the integers the
chain stores. Every value must be identical unless

- a transaction of block B+1 touched the subnet (the projection has no
  transactions), or
- an epoch paid out, where the simulation burns or recycles another amount
  of alpha than the chain's per-neuron payout did. Such a difference may
  not change the pool, the emission or the total of alpha accounted for,
  and that is checked.

Anything else is counted as unexplained and makes the exit status 1.

```
$ dtaostats-native verify --blocks 12 --node wss://entrypoint-finney.opentensor.ai:443
9641198 -> 9641199: 4081/4096 values exact at block 9641199, 15 on subnets extrinsics touched; 129 of 132 subnets identical
    sn24   traded: tao_in -3.8e-6, alpha_in +3.8e-6, alpha_out -1.0e-6, price -7.6e-6, alpha_burned -6.2e-6
    sn92   traded: tao_in -3.8e-3, alpha_in +3.8e-3, alpha_out -2.3e-3, price -7.5e-3
    sn103  traded: tao_in -1.6e-4, alpha_in +1.6e-4, alpha_out -1.6e-4, price -3.2e-4
    chain  extrinsics ran: total_issuance +3.7e-10, total_stake -2.3e-6
9641199 -> 9641200: 4090/4096 values exact at block 9641200, 6 on subnets extrinsics touched; 131 of 132 subnets identical
    sn110  traded: tao_in +8.7e-6, alpha_in -8.7e-6, alpha_out +1.3e-6, price +1.7e-5
    chain  extrinsics ran: total_issuance +7.4e-11, total_stake +1.3e-8
9641200 -> 9641201: 4095/4096 values exact at block 9641201, 1 on subnets extrinsics touched; 132 of 132 subnets identical
    chain  extrinsics ran: total_issuance +2.8e-11
9641201 -> 9641202: 4088/4096 values exact at block 9641202, 6 on subnets extrinsics touched, 2 in burn and recycle accounting; 130 of 132 subnets identical
    sn65   epoch ran: alpha_burned -3.7e-14, miner_burned -7.8e-10
    sn67   traded: tao_in +3.5e-5, alpha_in -3.5e-5, alpha_out +2.9e-5, price +6.9e-5
    chain  extrinsics ran: total_issuance +9.2e-11, total_stake +9.9e-9
    largest relative difference on subnets no extrinsic touched: alpha_burned 3.7e-14, miner_burned 7.8e-10
...
12 comparison(s) of 1 block(s): 49152 values, 49058 exact, 82 on subnets extrinsics touched, 12 in burn and recycle accounting, 0 drifted, 0 unexplained
```

| Blocks | Values | Identical | Subnets with transactions | Burn accounting | Unexplained |
|---|---|---|---|---|---|
| 9,641,198 to 9,641,210 (12 comparisons) | 49,152 | 49,058 | 82 | 12 | 0 |
| 9,640,093 → 9,640,094, gamma conversion refused on sn93 | 4,096 | 4,089 | 6 | 1 | 0 |
| 9,640,453 → 9,640,454, gamma conversion made on sn93 | 4,096 | 4,089 | 6 | 1 | 0 |
| 9,640,761 → 9,640,762, a root claim that sells alpha on 128 subnets | 4,096 | 3,454 | 642 | 0 | 0 |

On the two gamma blocks sn28 and sn53 are identical in all 31 values and
sn93 in 30. The exception is the last digit of sn93's burn counter
(9.2e-16 of it), from the epoch that ran there.

An earlier version of the check was run over 120 consecutive blocks
(9,640,687 to 9,640,807): 491,520 values, 488,990 identical, 1,296 on
subnets with transactions, 24 in burn accounting and 1,210 unexplained,
all in two blocks. Those held root claims, which sell alpha on nearly
every subnet without naming one in their events; the check now recognises
them by the transfers out of the pool accounts. The first of the two
blocks is the last row above. The second (9,640,799 → 9,640,800) could not
be run again, because the public archive node stopped answering this
machine.

While following the chain the same comparison is made for the first block
of every projection. Its result is in the document (`meta.check`) and
counted in the log, so a runtime upgrade that changes the emission logic
shows at its first block.

**Against part 2.** For block 9,641,175 both backends were run on the same
node, part 2 with `SCENARIOS=hold`.

Of the current figures, 25 of the 30 fields the two documents share are
identical in all 132 subnets (among them `price`, `tao_in`, `alpha_in`,
`alpha_out`, `tao_locked`, `liq_price`, `moving_price`, `immune_blocks`,
`prune_rank`, `chain_buy`). Four differ in the last digit of a float:
`trading_price` by 3.9e-16, `tao_emission` by 2.1e-16, `quote_weight` by
1.1e-16 and `tao_dereg_excess` by 8.8e-15, relative. `emission_share` is
another quantity in the two documents (see [What it writes](#what-it-writes));
it differs by 1.3e-6 at most. In `meta.network` the sums differ in their
last digit, and `locked_increase` by 5.8e-11.

The projections come from part 2's own model of the coinbase in floating
point and, here, from the runtime:

| Largest difference over the 132 subnets | 1d | 1w | 4w |
|---|---|---|---|
| `price`, relative | 1.3e-11 | 5.6e-11 | 1.0e-10 |
| `tao_in`, relative | 3.9e-11 | 1.7e-10 | 2.9e-10 |
| `chain_buy`, TAO over the horizon | 1.3e-8 | 5.6e-8 | 2.4e-7 |
| `yield_pct`, percentage points | 7.1e-12 | 1.4e-10 | 8.7e-10 |
| `price_chg_pct`, percentage points | 1.3e-9 | 5.6e-9 | 1.1e-8 |
| `net_yield_pct`, percentage points | 1.3e-9 | 5.7e-9 | 1.1e-8 |

After 201,600 blocks the two agree to nine digits. A second pair of runs,
from block 9,641,282, gave the same picture (`price` 1.2e-10 after four
weeks). Part 2 needs 11 s for the three horizons and this part 65
minutes. What this part gives for that: nothing is modelled, so the
comparison with the chain above is of integers, and a change of the
emission logic upstream arrives with a rebuild.

## Speed and load

Measured on an AMD EPYC 7C13 (4 cores, 7.7 GB) against the public
endpoint `wss://entrypoint-finney.opentensor.ai:443`, while other jobs
used the same machine.

A simulated block costs about 20 ms: the runtime's block step for 132
subnets, on one core. A simulation cannot be split over cores, so each
horizon gets its own.

| Horizon | Blocks | Reached after |
|---|---|---|
| one day | 7,200 | 144 s |
| one week | 50,400 | 961 s (16 min) |
| four weeks | 201,600 | 3,897 s (65 min) |

These are the times of one run of `once` from block 9,641,175, which used
62 minutes of one core. Other runs reached one day after 141 to 149 s and
one week after 954 to 1,066 s.

So a projection cannot be new in every block. `run` writes a document for
every block with that block's real figures, half a second after the head
changes, and puts in the latest finished projection of each horizon. A
worker per horizon starts again from the newest head as soon as it is
done. `meta.projected_from` says which block each projection started
from. A projection is as old as its simulation took when it appears, and
twice that when the next one replaces it: with the times above 12 to 24
blocks for one day and 330 to 660 for four weeks, at most 0.33% of the
horizon. `price_chg_pct` is relative to the price at the block the
projection started from.

Load on the node, from the debug log of `run` started in an empty
directory and left for 34 blocks:

| | Requests | Storage values | Received |
|---|---|---|---|
| A document | 7 | 3,306 | |
| Start of a projection, first block check included | 87 | 14,298 | 2.8 MiB |
| The very first projection, which finds out which keys to read | 1,406 | 13,031 | 5.5 MiB |
| A four-week projection in all (`once`, another run) | 318 | 16,262 | 6.1 MiB |

A projection asks the node at its start and hardly afterwards: one key in
a one-day run (the account of the block's author), 14 more keys and items
in the four-week runs. With the default horizons this comes to about 16
requests and 4,700 storage values per block on average, worked out from
the rows above and the times of the simulations.
The simulator itself holds 15 MB of memory.

A public endpoint that rations its clients is given the time it asks for.
While following, a document that would have to wait longer than a block
is given up and the next block tried.

The log has one line at the start, one for the first document and then a
summary every 25 blocks (here every 5). A node that is down, or a
projection that keeps failing, is reported once a minute.

```
12:57:51 INFO  following best heads of wss://entrypoint-finney.opentensor.ai:443; documents go to out
12:57:53 INFO  block 9641541: 1 written, 0 skipped, 0 failed; per block 2.26 s, 67.0 node calls, 2880 keys; projections: 1d not yet, 1w not yet, 4w not yet; first-block checks: 0 made, 0 failed
12:58:46 INFO  block 9641546: 5 written, 0 skipped, 0 failed; per block 0.47 s, 7.0 node calls, 3306 keys; projections: 1d not yet, 1w not yet, 4w not yet; first-block checks: 0 made, 0 failed
...
13:01:47 INFO  block 9641561: 5 written, 0 skipped, 0 failed; per block 0.48 s, 7.0 node calls, 3306 keys; projections: 1d from 9641541 (193 s), 1w not yet, 4w not yet; first-block checks: 1 made, 0 failed
```

(The date in front of each line is cut here. On a first start only one
worker finds out which keys a projection reads, which took 193 s; the
others begin when it is done.)

## Merging a subtensor upgrade

```sh
scripts/sync-subtensor.sh v499
cargo build --release --locked
cargo test --release --locked
./target/release/dtaostats-native verify --blocks 20 --node <a node on the new runtime>
```

The script takes everything that must match subtensor from subtensor's
own repository at that tag:

| What | Where |
|---|---|
| the tag, and the polkadot-sdk revision its workspace uses | `Cargo.toml`, block "subtensor pin" |
| the `[patch]` tables its workspace builds with | `Cargo.toml`, block "subtensor patches" |
| the versions of all shared dependencies | `Cargo.lock`, starting from subtensor's |
| the Rust toolchain | `rust-toolchain.toml`, `Dockerfile` |

Then, in this order:

1. **Build.** The code names every storage item and runtime function
   through the pallets' Rust types (`pallet_subtensor::SubnetTAO`,
   `Subtensor::emit_to_subnets`), the stubbed per-neuron items included.
   A rename, a changed signature or a function made private is a compile
   error at the line to change. No storage key or SCALE layout is written
   by hand, with two exceptions that are named by string because their
   pallets are not dependencies: `Timestamp::Now` and the `System` event
   items.
2. **Test.** `cargo test --release` (28 tests, no node needed) runs the
   new runtime's coinbase on a small made-up chain.
3. **Verify** against a node that runs the new runtime. Unexplained
   differences mean `block_step` or `run_coinbase` gained or changed a
   step: compare them with `Tracker::step_block` (34 lines), which is the
   one place where their order is repeated.

No release newer than `v498` exists yet, so the script was tried in the
other direction, on a copy of this directory:

- `scripts/sync-subtensor.sh v497` took 13 s. `src/` then built against
  `v497` without a change, and the tests passed.
- That binary, run against the live chain (spec 498), printed `the chain
  runs spec 498 but this binary links spec 497; projections may not match
  the chain. Rebuild against the matching subtensor tag`, and `verify`
  still found both blocks it compared identical: the two releases do not
  differ in what a block without transactions does.
- `scripts/sync-subtensor.sh v498` on the same copy gave back `Cargo.toml`,
  `Cargo.lock`, `rust-toolchain.toml` and `Dockerfile` byte for byte.

Until the binary is rebuilt it keeps running. It warns when the chain's
spec version differs from the linked one, repeats that in every summary
line, and writes both versions into the document; `meta.check` shows
whether the first block still matches.

## Layout

```
src/
  main.rs       commands, files
  settings.rs   options and environment
  rpc.rs        JSON-RPC over one WebSocket: batched reads, waits a rationing node asks for
  state.rs      the runtime's storage, fetched from the node on demand
  sim.rs        one simulated block; every difference from the chain is listed at the top
  project.rs    one projection run: load, simulate, snapshot at each horizon
  follow.rs     the follow loop: a document per block, a worker per horizon
  report.rs     current figures read through the runtime, and the document
  metrics.rs    the figures of the previous dtaostats.json
  verify.rs     simulation against chain
  logging.rs    log lines
scripts/sync-subtensor.sh   move to another subtensor release
```

The tests cover the settings, the document layout and field order, the
legacy figures against the previous site's values for block 9,640,282,
the storage layer (lazy reads, the read plan, transactions, stubbed
items), the attribution of differences in `verify`, the rate-limit
replies, and the simulation driver on a made-up chain of two subnets. A
recorded state of the real chain is not among them: it is several
thousand keys and about 1 MiB per block, and against the real chain
`verify` is the test.

## Limits

- **A projection is conditional.** It shows what the chain's code does if
  nobody trades and everybody else keeps doing what they did in the last
  epoch. Subnets are not registered or pruned, hyperparameters do not
  change, the set of validators and what miners earn stay as they are.
  What needs no transaction still happens, because the code is the
  chain's. In both four-week runs made here (from blocks 9,641,175 and
  9,641,282) the runtime's `change_subnet_owner_if_needed` gave subnet 74
  to the hotkey that leads its stake locks, as the storage it then read
  shows; at which simulated block was not recorded. The document has no
  field for the owner, and the share of miner emission withheld on that
  subnet stays what it was under the old owner.
- **Epoch payouts are aggregate** (item 1 above). What the aggregate
  cannot know is recycling that depends on single validators: root's
  share when no validator of a subnet is registered on root, and root
  dividends the chain's deposit queue cannot deposit. Both are counted as
  paid. Child-key burns (`CKBurn`, zero today) would be missed too.
- **Outside `block_step` nothing runs:** the pallet's `on_idle`, the
  hooks of other pallets, the clock (`Timestamp::Now` stays at the start
  block's), the block author (the start block's author receives the fee of
  every gamma conversion).
- **Long horizons are slow**, see above. `once` writes its document when
  the longest horizon is done.
- **The node must still have the start block when a projection reads a
  key for the first time.** Nearly everything is read at the start. What
  cannot be is a key the runtime asks for only when something happens late
  in a run. In both four-week runs made here 9 keys and 5 storage items
  were first read more than 16 minutes after the start, most of them for
  the change of owner on subnet 74 described above. The public endpoint
  answered them, and still served the start block of the first run 301
  blocks (60 minutes) after it. A node with the default
  `--state-pruning 256` drops a block's state
  after 51 minutes. The run then fails with the node's error, the key
  stays in the read plan and the next run loads it at its start, so on
  such a node a first four-week projection can fail several times before
  one succeeds. That path is tested against a made-up node only. Runs of
  100,000 blocks or more load every small storage item whole at their
  start (103 items, 6 s more), which did not make the late reads fewer. A
  node that keeps state for longer than the longest projection takes, 330
  blocks here (`--state-pruning 1000`, or an archive node), avoids the
  case; that was not tried.
- **Public endpoints ration.** A first start lists about a hundred
  storage items. On the public endpoint the first one-day projection then
  took 193 s; with other jobs on the same address it has taken longer.
- **Not run:** the Docker files (no Docker here); a connection lost in
  the middle of following (the code reconnects, no outage was provoked);
  the refusal of a connection with HTTP 429 (its answer is parsed in a
  test, the endpoint never gave it); and a horizon of more than one block
  in `verify --span`, where differences on untouched subnets are reported
  as drift and have not been characterised.
