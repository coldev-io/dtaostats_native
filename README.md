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
| `WEIGHTS`       | `refresh`                        | `refresh` or `held`: how validators act    |
| `SUBTENSOR_TAG` | `v498`                           | the subtensor release built in (build arg) |
| `LOG_LEVEL`     | `warn`                           | the runtime's own log level                |

- `HORIZON_DAYS` takes whole days from 1 to 365, ascending, no repeats. 28 days always runs as
  well, for the 4-week yields.
- `ROOT_SELLING=chain` sells the root dividend α that reaches the validators' baskets; `none`
  never sells it. See "Root selling".
- `WEIGHTS=refresh` runs the chain's whole epoch with the validators re-setting their last
  weights; `held` repeats the last epoch's outcome, as Part 2 does. See "Simulating the
  actors".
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
dtaostats-native --horizon DAYS     # one horizon run, timed (--miners, --block, --trace NETUID,
                                    #   --epoch held|refresh|void)
dtaostats-native --health [SECS]    # exit 0 if dtaostats.json is younger than SECS
```

In the container: `docker compose run --rm dtaostats-native dtaostats-native --verify 9640440`.
That block needs an archive node; on a lite node, which keeps only recent state, pick a block
from the last few minutes.

## Output

The same two files as Part 2: same keys, names, order, units and number formats (see Part 2's
README, "Data contract"). The CSV has the same 48 columns.

Part 3 adds two JSON keys at the end:

| Field          | Meaning                                                            |
| -------------- | ------------------------------------------------------------------ |
| `spec_version` | the runtime release of this block (498)                            |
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
INFO  block=9640755 head=best subnets=130 read_s=0.041 write_s=0.003 total_s=0.045 node_calls=4 node_wait_s=0.037 misses=0 pages=1 age_s=0.6 dereg=40 root_sells=true horizons=1d@9640714,7d@-,28d@-,28d_miners_sell@-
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
INFO  horizon 1d from=9640714 blocks=7200 run_s=468.2 blocks_per_s=15 epochs=2643 swaps=162967 swap_errors=0 unsold=20240 flushes=7084 basket_credits=62044 rows_left=397405 root_sold_alpha=87910.043 gamma_due=180 gamma_minted=180 node_reads=31189 last_read_step=3415
```

- `swaps`: pool swaps, chain buys and sales included; `swap_errors`: sales the pool refused.
- `unsold`: basket credits too small to sell (a sale would return 0 rao, `ReservesTooLow`).
  They stay in the basket.
- `flushes`, `basket_credits`, `rows_left`: basket drain turns, the credits they made, and the
  queue rows left at the end; `epoch_credit_alpha`: α the epochs put straight into baskets
  (deferred validators' fund shares; with `WEIGHTS=refresh` also the dividends the baskets'
  holdings earn); `root_sold_alpha`: root α sold.
- `gamma_due`, `gamma_minted`: subnet epochs with gamma to convert, and how many converted.
- `node_reads`, `last_read_step`: values read from the node, and the last step that read one.

A failed block logs `ERROR block=N failed: <reason>` and the loop carries on with the next one;
the last good files stay in place. The node URL is logged as scheme, host and port only.

## Merging a subtensor upgrade

1. Set `SUBTENSOR_TAG` to the new release (one line in `docker-compose.yml`, or
   `SUBTENSOR_TAG=v499 docker compose build`).
2. Build. The Dockerfile clones that tag, adds this crate as one more workspace member, and
   builds with the tag's own `Cargo.lock`, patches and Rust release (read from the tag's
   `rust-toolchain.toml`).
3. If the release renamed something this crate calls, the build fails at that line. Three
   edits are made to the checkout (`scripts/prepare-subtensor.sh`), and each fails the build
   loudly if the tag no longer matches.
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

`src/horizon.rs` steps the chain forward with no trading. One step is the block hook
(`coinbase/block_step.rs`) in the chain's order, with the pallets' own functions:

1. the block emission, the subnets emitted to, their shares (emission gate included) and the
   root sell flag, then `emit_to_subnets`: injection, chain buys, α out;
2. `drain_pending`: the epoch schedule as the chain runs it;
3. for each subnet whose epoch falls in the block, with `WEIGHTS=refresh` (the default): the
   validators re-set their last weights and the chain's whole epoch runs
   (`distribute_emissions_to_subnets`; see "Simulating the actors"). With `WEIGHTS=held`:
   - the miner α the chain withholds (`MinerBurned` of it) is burned or recycled;
   - root's α is split between the root validators, each take staked to its validator, and
     the rest queued with `enqueue_root_dividend` (see "Root selling");
   - the gamma shares are converted (`mint_gamma_emission`, the chain's code).

   Either way, in the miners run the miners' α is then sold through the pool's swap, fees
   included;
4. the basket drain, `flush_pending_basket_deposits_block` (the chain's code);
5. `update_moving_prices` and `update_root_prop`.

Then the block's transactions, which the model assumes: with `ROOT_SELLING=chain`, the α the
step put into baskets is taken out of the basket and sold fee-free, as a claim sells it. The
TAO/USD oracle feeds its last price again through `do_feed_tao_usd_price`, as below.

- With `WEIGHTS=held`, Yuma's work of deciding who gets the α is left out. It moves stake
  between accounts, not α in or out of a pool. Root's split between validators and the miner
  α withheld repeat the last epoch the chain ran instead (see "Simulating the actors").
- Emission shares move as the EMA prices follow the pools, and the gate bar is reset every
  360 blocks, as on chain.
- **The TAO/USD feed.** The gamma mint needs a TAO/USD price fed in the last 300 blocks
  (`subnets/tao_usd_price.rs` 22); without one it fails with `TaoUsdPriceUnavailable`, and
  gamma would stop about 300 blocks into a run. The oracle feeds it from outside the chain,
  so each step feeds the oracle's last value again, signed as the oracle, through the chain's
  own call. The accepted price then climbs towards that feed at the chain's own rate. Over a
  day from block 9,640,423, all 180 gamma conversions due were made.
- One thread per job: each horizon with root selling as set, plus 28 days with the miners
  selling too (for `est_yield_per_4week%`). Each job starts again from the newest block as soon
  as it finishes.
- A run reads from the node only the values the step needs that the block's own read did not
  fetch (`node_reads`, `last_read_step` in its log line). The basket drain reads far more than
  before: about 31,000 values in a day's run.
- Two functions the step calls are `pub(crate)` upstream: the gamma conversion and
  `enqueue_root_dividend`. `scripts/prepare-subtensor.sh` makes them `pub` at build time (one
  word each), rather than copying their code.

### Root selling

On subtensor v498 the chain never sells root's dividend α itself. Its path, from the
chain source (paths under `pallets/subtensor/src`):

1. Each block, root's share of a subnet's α emission, min(0.4100023 × RootProp,
   validator slot), is set aside until the subnet's epoch while the sum of moving
   prices is above 1. Otherwise the chain recycles it (`coinbase/run_coinbase.rs`,
   `emit_to_subnets` and `get_network_root_sell_flag`).
2. At the epoch it is split between the root validators. Each validator's take is
   staked to that validator and is never sold. The rest is queued for the
   validator's basket (`coinbase/run_coinbase.rs` 940-975,
   `staking/deferred_dividends.rs` 167). With no validator to pay, it is recycled
   (`coinbase/run_coinbase.rs` 1079-1085).
3. Each block the basket drain takes one validator's queued rows, in storage key
   order from a cursor, and adds them to its basket as α held on each subnet, with
   no sale (`staking/basket_flush.rs` 370). These rows stay queued: a row worth under
   0.0005 τ at the fast price, and a batch outside the drain's price limits. A credit
   to a holding the pool cannot buy back is recycled. 4,488 rows (8,847 α) were
   queued at block 9,640,423.
4. Stakers redeem their baskets when they choose to claim (`claim_root`). A claim
   sells the claimant's slice of each holding into its pool, fee-free. Nothing claims
   on anyone's behalf (`coinbase/block_step.rs` 34).

Steps 1 to 3 follow the chain: its own code in Part 3, a port of it in Part 2. Both
start from the queue, cursor, baskets, takes and deferred rights read at the start
block. Only step 4 is assumed, and `ROOT_SELLING` sets it:

- `chain` (default): each block, after the block hook, the root stakers claim what
  the drain deposited for them in that block, as a transaction would. The fund
  shares the deposit minted are burned, as a claim burns the shares it redeems
  (`staking/claim_root.rs` 981-987), and the deposited α is sold into its origin
  pool, fee-free (`sell_basket_alpha_for_root_tao`, line 2179). So a fund's value
  per share moves only with its pools, and its share count stays where it started.
  A credit worth under 1 rao cannot be sold, so it stays in the basket. α that mints
  no shares has no claimant and stays too: a deposit with no root stakers, a
  deferred validator's fund share (`staking/deferred_dividends.rs` 106-123), and in
  `refresh` the dividends the baskets' holdings earn.
- Where this differs from a real claim: a claim of s shares out of P sells s/P of
  every holding in the basket (`proportional_take`, `claim_root.rs` 841-842), not
  the newest credits. Selling the new credits on their own pools keeps the sale
  where the dividend arose and needs no valuation of the whole basket each block.
- `none`: nothing is claimed, so root's α stays in the baskets.

Two more assumptions, the same in both parts:

- At each epoch, root's α is split between validators by their share of that
  subnet's last epoch read at the start (`RootAlphaDividendsPerSubnet` grossed up by
  each take), held for the whole horizon. The chain splits by the epoch's own
  dividends, which move with stakes and weights. The total split is the chain's: at
  block 9,640,440, sn107's queue grew by 35.93309 α here and by 35.93646 α on chain.
- Stakes, takes, weights and baskets change only through these flows.

`totals.root_selling` is the τ value per block of root's whole share, takes
included, at the spot price. It is 0 with `none` or when the chain recycles root's
share.

### Simulating the actors

A horizon leaves out trading by design: nobody stakes, unstakes or swaps. Everything else
should go on as it does on chain. Some of the chain's inputs come only from outside actors,
through transactions, and in a run with no transactions they stop. Each one is listed here,
with how the two parts handle it (paths under `pallets/subtensor/src` unless named).

1. **The TAO/USD oracle.** The gamma mint needs a price fed in the last 300 blocks
   (`subnets/tao_usd_price.rs` 22, `TAO_USD_PRICE_MAX_AGE` in `lib.rs` 323). With no
   feed, gamma stops converting about 300 blocks into a run. Both parts: the oracle feeds
   its last value again every block (`do_feed_tao_usd_price`, line 31), and the accepted
   price climbs to it at the chain's own rate. Trade-off: the USD price stays flat for the
   whole run. No forecast of TAO/USD is attempted.
2. **Validators setting weights.** Yuma counts a validator only while its `LastUpdate` is
   within the activity cutoff (`epoch/run_epoch.rs` 718-733, `get_activity_cutoff_blocks`
   in `utils/misc.rs` 647). With no `set_weights`, every validator passes the cutoff, and
   Yuma then pays no incentive. The miners' α goes to the validators by stake
   (`epoch/run_epoch.rs` 1158-1169, `coinbase/run_coinbase.rs` 1057-1062), and
   `MinerBurned` becomes 0 (line 892). There are two models, chosen in Part 3 by `WEIGHTS`:
   - `refresh`, Part 3's default. Before each epoch, every validator that was active at
     the subnet's first epoch in the run sets its last weights again, so its `LastUpdate`
     is the current block, as `set_weights` leaves it. A weight on a uid that registered
     after its setter last set weights is dropped first: the epoch masks such a weight
     (`epoch/run_epoch.rs` 873-878), and moving `LastUpdate` on would otherwise bring it
     back, which no `set_weights` call does. Then the chain's whole epoch runs
     (`distribute_emissions_to_subnets`, `coinbase/run_coinbase.rs` 553): Yuma, the
     dividends and incentives, and root's queue. Weights already committed and due are
     revealed first, as the block hook does (`reveal_crv3_commits`,
     `coinbase/block_step.rs` 18). No new drand pulse arrives in a run, so nothing
     committed later is revealed. Stakes, bonds and the baskets' own holdings earn and
     move as on chain. `--verify` checks this path against the chain's own hooks at every
     epoch it meets (check 5).
   - `held`, Part 2's only model. Each epoch repeats the outcome of the last epoch the chain
     ran, read at the start block: root's split between validators
     (`RootAlphaDividendsPerSubnet`, grossed up by each take) and the share of miner α
     withheld (`MinerBurned`). Yuma is not run. That is what the chain would do if
     validators kept their weights and nobody's stake moved. It leaves out the dividends
     that the baskets' holdings earn as stakers of their validators. Those dividends were
     7,915 α in a day from block 9,641,335, against 16 α of fund credits under `held`.
     Each validator's take is not staked either. On chain it is staked to the validator
     (`coinbase/run_coinbase.rs` 945-958), which moves no pool, and with no Yuma nothing
     here reads that stake. Staking it would need a node read for every validator's stake
     on every subnet: a run that did so on 3 Dec 2026 did 8 s of work in its first
     6.5 minutes, waiting on the node.
   - Why `refresh` is the default: it runs the chain's own code with the validators doing
     what they do, and it matches the chain exactly at each epoch. Its cost is speed and
     reads. In the same conditions, a 7-day run took 3,108 s against 2,806 s (11% more).
     A 1-day run took 690 s against 549 s, and read about 346,000 values from the node
     against 32,000, nearly all in its first 3,000 steps. Part 2 cannot run Yuma, so it
     uses `held`, and so does the Part 2 v Part 3 comparison.
3. **Timelocked weight reveals.** These are covered by 2. In `held`, weights are not read.
4. **Root claims.** These are covered by `ROOT_SELLING` (see "Root selling").
5. **Left out, as trading, or because they do not move a pool:**
   - registrations of neurons and subnets, so no subnet is dissolved to make room for a
     new one;
   - changes to takes, hyperparameters and child keys (`try_set_pending_children`);
   - deposits into baskets and gamma;
   - the block hook's upkeep of registration prices, the beta index and root coldkeys.

   None of these moves α or τ in a pool unless someone trades.

How far apart the two models are (Part 3, `ROOT_SELLING=chain`, both run from the same
block at the same time). The number of subnets out of 132 whose price drop differs by
more than 0.1 and by more than 1 percentage point:

| Horizon | From      | Over 0.1 pp | Over 1 pp | Largest             |
| ------- | --------- | ----------- | --------- | ------------------- |
| 1 day   | 9,642,383 | 17          | 1         | sn84, 16.10 v 14.96 |
| 7 days  | 9,641,013 | 41          | 14        | sn76, 20.41 v 22.85 |
| 28 days | not run   |             |           |                     |

- The 1-day pair is from the current code (3 Dec, after the claims burn their shares). The
  7-day pair is from an earlier build, when the epoch's basket credits were still sold; it
  was not repeated because `refresh` from 9,642,432 failed on the lite node (see "Limits").
- Most of the gap is the dividends the baskets' holdings earn as stakers of their
  validators under `refresh` (7,927 α in the day), which `held` leaves out, and the rest is
  stakes and bonds moving.
- With no weights set at all (`--epoch void`), 92 subnets moved by more than 0.1 pp at
  7 days against `held`, and 28 by more than 1 pp (earlier build).
- A 28-day pair takes about 4 hours and needs a node with the start block's state for that
  long. Run it with `dtaostats-native --horizon 28 --block N --epoch refresh` and again
  with `--epoch held`.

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
4. root's dividend and the TAO/USD feed in the step: the basket drain's cursor must end where
   the hooks left it, the root α queued at each epoch subnet must be within 0.1% of what the
   hooks queued (the step splits it between validators by the last epoch's shares, so it is
   not exact), and the feed must be fresh after the block;
5. the step with the chain's whole epoch (the `WEIGHTS=refresh` path) against the full hooks,
   on every untraded subnet, those with an epoch included: pool values and the root queue
   must be equal. The weight re-set is reported apart: at a verify block it changes nothing
   for a validator that is already active, but it can unmask weights set before a uid
   registered;
6. on a gate block (BLOCK a multiple of 360), that the emission gate bar was rewritten and
   matches.

A staker's basket claim (`BasketClaimed`) sells the claimant's slice of every holding in that
basket, so its pools move without being named in the event. Every subnet the basket held is
counted as traded then. With a claim in the block that is nearly every subnet (131 of 133 at
9,640,650 and 9,640,652), so check 1 then proves little on its own; checks 3 and 4 do not
depend on it.

## Accuracy

Measured on finney (spec 498) with a local lite node, 3 Dec 2026:

| Block     | Kind                | Hook-written values | Untraded subnets | Stepper v hooks | Root queued, step v chain |
| --------- | ------------------- | ------------------- | ---------------- | --------------- | ------------------------- |
| 9,640,440 | gate, epoch sn107   | 3,059 of 3,059      | 0 differ         | 1,584 of 1,584  | 4.3e-5 apart              |
| 9,640,646 | epoch sn35          | 3,054 of 3,059      | 0 differ         | 1,584 of 1,584  | 4.6e-6 apart              |
| 9,640,647 | epoch sn132         | 3,059 of 3,059      | 0 differ         | 1,584 of 1,584  | 6.0e-6 apart              |
| 9,640,649 | epoch sn130         | 3,050 of 3,059      | 0 differ         | 1,584 of 1,584  | 6.1e-6 apart              |
| 9,640,653 | 11 blocks, no epoch | all pass            | 0 differ         | 1,596 of 1,596  | no epoch                  |

- The 11 blocks are 9,640,653 to 9,640,663, each verified on its own.
- Every value that differs belongs to a subnet traded by a transaction in that block. At
  9,640,440 the gate bar was rewritten and matches byte for byte.
- Of all keys the hooks wrote (3,814 at 9,640,440), 2 differ: substrate's well-known keys
  `:extrinsic_index` and `:intrablock_entropy`, which the transactions write.
- In every block the drain's cursor ended where the chain's did and the TAO/USD feed was
  fresh after the step (check 4).
- Check 5, the chain's whole epoch run by the step (`WEIGHTS=refresh`), passed at 9,640,440
  and 9,640,647 (sn107 and sn132), and at 9,641,334, 9,641,340 and 9,641,342 (epochs on sn1,
  sn90 and sn57). Every pool value of every untraded subnet was equal, epoch subnets
  included, and so were the root queue and cursor. At 9,641,334 it first failed (the queue
  was 1.7e-6 apart), because sn1's committed weights were revealed in the block hook before
  the epoch. The step now reveals due commits first, as the hook does.
- 9,640,650 and 9,640,652 hold basket claims; they pass, but see "Verify" for what check 1
  means there.

### Against Part 2

At block 9,640,439 (`tests/fixtures/`), against Part 2's files for the same block:

- Every JSON key matches to the last digit, or within 4.5e-16 relative (one float rounding),
  apart from these:
  - `trading_price`: within 1e-14 relative. Ours is the swap pallet's own price.
  - `totals.root_selling`: 2e-9 relative. Root's share is the runtime's fixed point here and
    a float in Part 2.
  - the horizon fields, which `--once` does not run here.
- Every CSV column matches as text, apart from the horizon columns.

Price drops, both parts run from the same state (block 9,640,423), every subnet:

| `ROOT_SELLING` | Horizon | Over 0.01 pp | Largest gap     |
| -------------- | ------- | ------------ | --------------- |
| `none`         | 1 day   | 0 of 132     | 4e-7 pp, sn58   |
| `none`         | 7 days  | 0 of 132     | 3e-6 pp, sn31   |
| `none`         | 28 days | 0 of 132     | 5e-6 pp, sn116  |
| `chain`        | 1 day   | 0 of 132     | 3e-7 pp, sn31   |
| `chain`        | 7 days  | 0 of 132     | 2e-6 pp, sn31   |
| `chain`        | 28 days | not yet run  |                 |

- Part 3 here runs `WEIGHTS=held`, Part 2's model, so that both make the same assumptions.
- The run counters agree too. At 7 days with `chain`: 499,894 basket credits in both,
  702,347.962 α of root dividends sold in Part 3 and 702,347.966 in Part 2, and fund shares
  burned 11,969,481,531,310 against 11,969,481,609,923 (7e-9 apart).
- `none` is one 28-day run, compared on every day: 0 over on all 28.
- With miners selling (`chain`, 1 day, measured before the stakers-only sale): 0 of 132
  over, every subnet within 4e-7 pp.
- How this was reached: both parts were stepped block by block from 9,640,423 and every
  pool compared, and at each first difference the chain source for that step was read.
  Part 2 had eight differences from the chain (its swap α fee left the pool; its sales
  were constant product; emission added τ scaled by the weights; the moving price kept
  more than 32 fraction bits; the basket's reference values, the gamma price limits and a
  deferred validator's dividend split were not whole rao; root's split between validators
  was a float), and Part 3 one (a miner's sale dropped its α fee instead of settling it to
  the block author). All are fixed, each with its chain source in its commit.
- The last of them was at block 8,598. The credit Part 2 queued for one validator on sn35
  was 140 rao (7e-6) larger than Part 3's, which put a credit exactly on the basket's 2%
  limit in Part 2 and just over it in Part 3, and the drops parted from there. The chain
  works out each validator's slice as `calculate_dividend_distribution` does
  (`coinbase/run_coinbase.rs` 712-724): the validator's share of the total is divided
  first, in U96F32 with 32 fraction bits, and the pending root α multiplied by it. For a
  share of 3.2e-5 the 32 bits lose up to 7e-6 of the slice. Part 3 runs that maths; Part 2
  did it in floats. Part 2 now does it in integers at 32 fraction bits, rounding down each
  step, as the runtime does. Its basket checks are integer rao too, as
  `ensure_basket_dividend_price_impact` does them in U256 (`staking/basket_flush.rs`
  877-905), so a credit on the limit is decided the same way.
- Both parts gave gamma 180 of 180 conversions in a day, 1,260 of 1,260 in 7 days and 5,040 of 5,040 in 28 days.

## Measured

M1 Max (10 cores), local lite node on the same machine, 3 Dec 2026 on v498 unless the row
says 2 Dec (v497, not measured again). Rows marked (Linux) ran in the image under Docker
(OrbStack, arm64); the rest ran natively on macOS. On 3 Dec other jobs were running at the
same time (two 28-day runs and Part 2), so the horizon times are under load.

| What                       | Result                                          |
| -------------------------- | ----------------------------------------------- |
| Image build, `--no-cache`  | 5 min 26 s (Linux; cargo caches warm, see below) |
| Image                      | 173 MB (Linux; one binary on bookworm-slim)     |
| Per block, steady state    | median 0.043 s, 90th 0.065 s, 4 node calls      |
| First block after a start  | 0.05 to 0.11 s, 47 node calls                   |
| Block to files, `best`     | median 0.8 s, 90th 1.4 s after its timestamp    |
| Block to files, `finalized`| median 26.8 s, 90th 28.5 s (2 Dec)              |
| `--verify`, epoch block    | 1.5 s, 2,345 values and 124 key pages read      |
| Horizon step, `held`       | 48 to 76 ms a block                             |
| Horizon step, `refresh`    | 62 to 96 ms a block                             |
| 1-day horizon              | `held` 450 to 549 s; `refresh` 690 s            |
| 7-day horizon              | `held` 2,787 to 2,806 s; `refresh` 3,108 s      |
| 28-day horizon             | `held`, `ROOT_SELLING=none`: 9,594 s (2.7 h)    |
| 28 days, miners selling    | not measured on v498                            |
| Memory (RSS)               | 73 to 80 MB with all four horizon jobs (2 Dec)  |

- A first build on a new machine also compiles every crate with nothing cached; that was
  not timed on a clean machine.
- Per block and block to files (`best`): 74 blocks over 15 minutes, after the first, with the
  four horizon jobs running (`WEIGHTS=refresh`). The slowest was 0.12 s, and 1.9 s after
  its timestamp. With `held`, 46 blocks: median 0.041 s, 0.8 s after the timestamp. Finality,
  not this program, is most of the `finalized` 26.8 s.
- No best block was replaced while these ran, so the reorg line has not yet been seen in a
  log.
- On v497 a step took 15.7 ms, measured in the Linux container with nothing else running.
  On v498 the steps above (48 to 96 ms) were measured on macOS with four to seven other
  runs going, so the two are not like for like and the ratio is not a measurement. What is
  measured is where a v498 step spends its time, and the new work is the chain's own. A 20 s profile of a 28-day `held` run with `ROOT_SELLING=chain` (macOS
  `sample`, 3 Dec 2026, 15,136 samples): 65% in the basket drain
  (`flush_pending_basket_deposits_block`), 60% of the whole inside it valuing basket
  holdings (`try_realizable_tao_for_alpha`, which runs the Balancer swap maths,
  `exp_scaled`, for every holding of the basket it visits); 24% in `emit_to_subnets` (the
  injection and chain buys); 3% in the assumed claims and sales (`after_hooks`).
- No speed-up that keeps the results bit-identical was found. The drain and the emission
  are the chain's code, run as they are. The jobs already run in parallel, one thread each,
  and `after_hooks` is 3% of a step.
- The horizons refresh as fast as they finish, so the 28-day drops can be up to about twice
  a run's time old.

## Tests

```
scripts/build.sh test                                  # build, then cargo test --release, offline
node tests/frontend-check.mjs ../dtaostats_frontend data  # after a run has written ./data
```

- `tests/replay.rs` replays recorded node answers (`tests/fixtures/*.jsonl.gz`) with no node:
  - `--verify 9640440`, a gate block with an epoch (sn107), must pass byte-exact, and its
    check 4 must show the step queuing sn107's root α as the hooks did (77.81586 α on chain,
    77.81250 α in the step), the drain's cursor where the hooks left it, and a fresh TAO/USD
    feed (fixes 2 and 3);
  - `--verify 9640647`, an epoch block (sn132) with no trades, must pass byte-exact;
  - at 9640440, the step with the chain's whole epoch (`WEIGHTS=refresh`) must equal the hooks
    on every untraded subnet, sn107's epoch included, root queue and cursor too (check 5);
  - the replay must refuse any read it did not record (`--verify 9640441` fails);
  - `--once 9640439` must match Part 2's files for that block (see "Against Part 2").
- Unit tests: Python's float printing, and the log's dates.
- `tests/frontend-check.mjs` runs the Part 1 frontend's own `normalise()` and page renderer
  on a pair of files.

To record a fixture: `dtaostats-native --verify BLOCK --record FILE` (and `--once` likewise),
then `gzip -9` it.

## Limits

- **Horizon refresh.** A 28-day run takes about 3 hours, so the 4-week drops lag the newest
  block by up to twice that. About 65% of a step is the chain's basket drain valuing basket
  holdings, and 24% the injection and chain buys (see "Measured"). That is the chain's own
  code; we do not replace it.
- **Lite nodes and 28 days.** A lite node keeps about 256 blocks of state (51 minutes). A run
  reads the node only when it first meets a value, and the log's `last_read_step` says when
  that last happened. A 7-day `held` run on the lite node last read at step 337 and finished
  (2,787 s). The `refresh` runs last read at about step 3,100. A 28-day run (`held`,
  `ROOT_SELLING=none`, from 9,640,423) last read at step 163,173, about 2.2 hours in at
  today's speed, far past the lite node's 51 minutes. **So with a lite node the 28-day
  horizon (and the 4-week yields) will not finish.** Use an archive node, or a node that keeps
  at least 4 hours of state. What is read so late was not looked into.
  `refresh` can fail on a lite node even at 7 days: on 3 Dec 2026 two 7-day `refresh` runs
  from 9,642,432 (one on the build before the share burn, one after) both failed about
  52 minutes in, reading a key page of a block the node had discarded. Which map is read
  that late was not found (a failed read now names its storage item).
  A run whose read fails (the start block pruned) stops, logs the node's error and
  `abandoned, starting again`, and starts again from the newest block.
- **Not simulated:** transactions (trades, stakes). A horizon is "the chain with no trading"
  plus the claims and sells it assumes (see "Root selling"), as in Part 2.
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
