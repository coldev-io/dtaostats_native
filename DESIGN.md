# Design

## Goal

The Python backend of this project (dtaostats_python) re-implements the chain logic
behind every dtaostats metric (its DESIGN.md, section "Metrics", maps each metric to the
subtensor code it follows). That works,
but every subtensor release can silently change what the chain does, and the Python
model has to be kept in step by hand. This tool removes the re-implementation: it runs
the deployed runtime itself.

## Why try-runtime style

`try-runtime` loads live state into `TestExternalities` (through
`frame-remote-externalities`) and calls into a runtime compiled natively. We use exactly
that machinery, as a library:

| need | how |
| --- | --- |
| exact chain logic | the runtime crate of the deployed tag is a dependency; spec version checked against the chain at startup and on every import round |
| current metrics | runtime storage items and getters (`get_subnets_to_emit_to`, `get_root_emission_share`, `get_moving_alpha_price`, `get_block_emission_for_issuance`, ...); "what if all holders sold" = a real swap through `swap_alpha_for_tao` inside `with_transaction` + rollback |
| low latency | `serve` keeps the full state in memory and imports each finalized block with `Executive::execute_block` (0.1-0.3 s), instead of re-reading state over RPC |
| proof of exactness | `execute_block` asserts that state root, digest and extrinsics root equal the header's; one mismatch and the tool stops |
| forecast | the runtime produces empty blocks (`initialize_block`, timestamp inherent, `finalize_block`), all hooks included |
| no wasm executor | the runtime is linked natively (`SKIP_WASM_BUILD=1`), no wasm build, no executor |

Not chosen:

* *Driving `try-runtime-cli`*: it is a CLI around the same library, with no hook to
  compute metrics or to follow blocks.
* *Executing the on-chain wasm*: would make a runtime upgrade transparent (the `:code`
  in state is used), but needs `sc-executor`, host functions, and calling into the
  runtime only through runtime APIs, which do not expose what the metrics need.
  Linking the release crate gives typed access to every storage item and pallet
  function; the price is one rebuild per release, automated below.
* *Patching subtensor*: not needed. The tool uses only public items of the release.

## How it fits together

```
node (RPC) --state, once--> chain.rs (remote-externalities, snapshot cache)
           --block bodies--> follow.rs: Executive::execute_block, root check
                                  |
                 +----------------+------------------+
                 |                                   |
          metrics.rs (every block)          flat.rs copy -> sim.rs, 3 threads
          runtime getters, rolled-back      empty blocks, 28 days, sell scenarios
          swaps                                      |
                 +----------------+------------------+
                                  |
                        report.rs: dtaostats.json / .csv (atomic writes)
```

### Loading state

`chain.rs` builds the storage plan from the runtime's own `storage_info()`: every map
prefix and every storage value of every pallet (values are fetched as keys, because a
prefix scan never returns the value stored at exactly its prefix). `report` can skip a
few big items the hooks never read (EVM/contract code and storage, RPC-only history):
3.2 M instead of 3.56 M keys (3 min and 4.8 GB peak resident from a local node, against
2 min 44 s and 4.5 GB before the fix below). `serve` and `verify` fetch
everything, because real blocks may touch any key. A fetched state is cached as a
snapshot file (raw trie nodes, 1.0 GB, loads in ~8 s); only the newest one per kind is
kept.

### Following

For every new finalized block: fetch the body (`chain_getBlock`), drop the author's seal
from the digest (the node does the same before import), `Executive::execute_block`,
commit. After the batch, `metrics::collect` and the output files are rewritten. Blocks
of a runtime other than the embedded one are never executed (Runtime upgrades, below).
On restart, a cached full state at most 1500 blocks old is caught up by importing blocks
(a lite node keeps the last 2000 bodies), else refetched; the output is not rewritten
until the import has passed the block it already shows.

One subtlety: wallets sign with `CheckMetadataHash` enabled, which puts the hash of the
runtime metadata into the signed payload. The extension takes the hash from the
`RUNTIME_METADATA_HASH` variable at compile time, set only by the wasm builder. Without
it, the first wallet-signed transfer fails with `CannotLookup`. `metadata_hash.rs`
computes the hash from the native runtime's metadata exactly like
`substrate-wasm-builder` (RFC-78, `TAO`, 9 decimals); the bump script writes it into
`.cargo/config.toml`, a test checks the compiled value, and `serve`/`verify` refuse to
start on a mismatch.

### Measuring

Every number is read through the runtime. Pool questions are answered by the swap
pallet: `tao_locked`/`low_price` sell all alpha held except protocol alpha (never sold),
`tao_dereg_excess` and `eq_price` bisect over rolled-back purchases (or sales) for the
point where the spot price meets the liquidation price, `takeover_tao` bisects for the
TAO that buys the takeover amount. The definitions are those of the Python backend (its DESIGN.md, "Metrics");
the code paths are named in comments next to each.

### Forecasting

`sim.rs` produces blocks with only the timestamp inherent; every hook of every pallet
runs as on chain. Three scenarios run in parallel threads on one shared copy of the
state:

| scenario | used for | what is sold |
| --- | --- | --- |
| hold | `*_no_root_sell` | nothing: root dividends stay in the beta baskets, as the chain does by itself |
| root sells | `yield_per_*`, `price_drop_*`, `net_yield_per_4week`, `locked_increase_per_block` | each root dividend credited to a basket (the escrow stake on the validator's hotkey) is taken out and sold on its subnet, every 10 blocks |
| root and miners sell | `est_yield_per_4week`, `yield_4wpct` | additionally, after every epoch, each miner unstakes what it just earned (`unstake_from_subnet`, the `remove_stake` path) |

Empty blocks would run the chain in a void. Inside every simulated block, after the
inherents, the chain's non-trading actors keep acting: the TAO/USD oracle feeds, and
validators re-set their weights. See "Actors in the forecast" below.

Yields are measured, not modelled: the stake-weighted growth of the alpha value of one
share of the hotkeys that earned dividends at the last epoch (`TotalHotkeyAlpha /
TotalHotkeySharesV2`). This includes compounding, validator takes, child/parent splits
and anything else the epoch does.

#### Publishing: one complete forecast per document

* **First output at once.** `serve` writes the document as soon as the state is loaded:
  current metrics, and the forecast columns `null` until the first run has them.
  `meta.forecast_complete` is `false` then, and `meta.forecast_status` gives each
  horizon as `done` (with the block its columns were simulated from), `running` (with
  `eta_seconds` at the run's pace so far) or `waiting`. The first run's horizons appear
  one by one as all three scenarios reach each (Timings: 1 day after ~3 minutes).
* **Then only complete forecasts.** Once a run has every horizon, the document shows it
  (`forecast_complete: true`), all columns from that one run (`forecast_block`,
  `forecast_steps`, `forecast_age_blocks`). It is kept until the next complete run
  replaces it in one piece: no column goes back to `null`, and no document mixes runs.
  `meta.forecast_next` shows the run in flight and its ETA; the log prints the same
  (`forecast from #N: 3.00 of 28 days simulated after 9.1 min, done in ~52 min`).
* **Runs back to back.** By default (`DTAOSTATS_FORECAST_EVERY=0`) a new run starts
  every (last run's duration / `DTAOSTATS_FORECAST_JOBS`), staggered, from the newest
  imported state; one at a time until the first is done. Each run takes 3 cores.
  A fixed interval in minutes can be set instead.
* **Restarts.** The last complete forecast is saved next to the state cache and shown
  again at once after a restart if it started at most 1800 blocks (6 h) before the
  loaded state and used the same horizons and time steps.

RPC errors (node restarted, connection lost) are retried with a backoff of 2 s to 60 s;
the forecast runs, which work on their own copy of the state, carry on.

Shared prefixes were considered: the scenarios diverge at the first root sale
(block 10) and the first miner sale (first epoch), so sharing their common start
would save under 0.2 % of a run.

#### Flat state backend

Profiling the simulation on `TestExternalities` (trie backend) showed half the time in
trie lookups and per-block storage-root computation (`System::finalize` and frontier's
`IntermediateStateRoot` both compute the root). A forecast needs values, not proofs.
`flat.rs` implements `sp_state_machine::Backend` over a `BTreeMap` (plus a per-scenario
delta map) and runs the runtime through the same `sp_state_machine::Ext` (overlay,
storage transactions, iteration). Roots are reported as zero. The test
`flat_backend_matches_trie_backend` checks that 800 blocks on both backends leave
identical pallet storage.

#### Time steps

Per block, a 28-day forecast is 201,600 blocks of the runtime's own work one after the
other, ~3 hours however the blocks are run. The forecast instead produces blocks that
each stand for `K` chain blocks (`--steps` / `DTAOSTATS_FORECAST_STEPS`: one number, or a
schedule such as `1@1d,120`, every block for a day and 120-block steps after; `1` is
per block, exactly the chain). A step is one real block of the runtime, with all its
hooks, numbered `K` after its parent (slot and timestamp too), and:

* **emission:** the block emission is `K` blocks' worth (step patch, Patched
  dependencies below), so issuance, the subnets' TAO and alpha injection, chain buys and
  the pending emissions grow as over `K` blocks;
* **moving prices:** the slow, fast and gamma price EMAs move `K` updates' worth toward
  the block's price (`1 - (1 - w)^K`, step patch);
* **epochs stay real:** every subnet's epoch runs at its own tempo, on the block that
  holds its due block, with its own Yuma and weights; after the step the scheduler's
  `LastEpochBlock` is set back to the due block, so the number of epochs over a horizon
  is the chain's (2,650 in the first simulated day at `K = 120` against 2,663 per
  block). The per-block epoch cap holds `K` blocks' epochs (step patch for the
  Null-consensus cap);
* **basket flush:** the hook flushes one hotkey; the step's other `K - 1` flushes run
  after the block until the queue has been gone through, half before the step's root
  sale and half after it (a credit is admitted only while the spot price is near its
  fast moving price, and the sales open that gap: this way the flushes meet it at its
  average, as on chain);
* **sales and actors:** the root sellers sell once per step what was credited, the
  miners sell after each epoch, the oracle feeds and validators set or commit weights
  on their own periods (at the first step that reaches them); with the registrations
  actor, the burn price decays `K` times and registrations come at `K` times the rate;
* **block-number events:** steps end on multiples of `K`, and `K` divides 360, so every
  block the runtime acts on by block number (the emission gate's bar every 360 blocks)
  is still produced.

What a step cannot reproduce is the order of events inside its `K` blocks; the
measured effect is in Accuracy, "Time steps against per-block".

### Actors in the forecast

The owner's requirement (2026-12-03): exclude trading, but otherwise let the chain and
its actors behave normally. The runtime's hooks already run every block. What empty
blocks lack is everything that reaches the chain through extrinsics or off-chain
workers. Each such behaviour in v497/v498 was checked against the metrics.

**Measurements.**
* Chain rates come from 901 live finney blocks (9641060-9641960, v498): every call and event counted, by
  `actors_probe.py`.
* Simulated effects come from six 28-day hold runs from block 9641182 (v498): `backtest
  --actors none | oracle | weights | oracle,weights | registrations | all`, compared
  day by day.

`--actors` / `DTAOSTATS_ACTORS` selects the actors (default `oracle,weights`; `all` adds
the opt-in registrations; `none` is the void). `--tao-usd` / `DTAOSTATS_TAO_USD` sets the
price the oracle feeds.

**What the actors change, against the real chain.** The 6-day backtest from block
9589500 (hold scenario, as in "Forecast against the real chain" below; v497 builds,
"Validation of the actors" below), once per actor set, each compared with the chain's real state after
6 days. Weighted error (median per-subnet error in brackets):

| quantity | no actors | oracle | oracle + weights (default) | all three | earlier version (9164c1f) |
| --- | --- | --- | --- | --- | --- |
| `alpha_minted` | 3.87 % (2.11 %) | 3.87 % (2.11 %) | 1.34 % (0.04 %) | 1.33 % (0.04 %) | 1.34 % (0.04 %) |
| `tao_emission` (the split) | 18.64 % (38.61 %) | 18.62 % (38.61 %) | 16.39 % (23.93 %) | 16.40 % (23.95 %) | 16.35 % (23.93 %) |
| `alpha_protocol` | 30.17 % (35.59 %) | 30.17 % (35.59 %) | 5.77 % (3.20 %) | 5.94 % (3.50 %) | 5.77 % (3.21 %) |
| `chain_buy_tao` | 18.50 % (31.70 %) | 18.49 % (31.71 %) | 10.84 % (13.52 %) | 10.60 % (13.76 %) | 10.80 % (13.35 %) |
| `miner_burn` | 98.31 % (100 %) | 98.31 % (100 %) | 29.49 % (0.41 %) | 29.87 % (3.14 %) | 29.49 % (0.41 %) |
| `alpha_burned_counter` | 86.65 % | 86.36 % | 21.62 % | 21.91 % | 21.90 % |
| `price` | 9.15 % (6.31 %) | 9.17 % (6.31 %) | 9.27 % (6.61 %) | 10.42 % (6.64 %) | 9.25 % (6.31 %) |
| `tao_in` | 2.58 % (3.07 %) | 2.58 % (3.07 %) | 2.58 % (3.11 %) | 2.64 % (3.11 %) | 2.58 % (3.11 %) |
| TAO injected per block | 16.3 % | 16.3 % | 4.79 % | 4.28 % | 4.79 % |
| alpha burned, all subnets | 86.8 % | 86.6 % | 8.64 % | 8.36 % | 8.92 % |
| gamma sources' unconverted alpha (real: 1.42 kα) | 14.2 kα | 0.86 kα | 0.86 kα | 0.86 kα | |
| gamma targets' burns since the start (real: 5.19 kα, incl. users' `burn_alpha`) | 0.02 kα | 2.22 kα | 2.23 kα | 2.24 kα | |

* **Weights** carry the emission side. In a void every validator ages out within about
  5000 blocks; the epoch then pays by stake, no miner earns incentive, `MinerBurned`
  falls to 0, and since the emission split scales each subnet's price share by
  `(1 − MinerBurned)`, the TAO split goes wrong (median subnet 39 % off, against 24 %).
  The chain-buy and burn flows follow. With the weights actor the errors are those of
  the earlier version, which kept every `LastUpdate` fresh by writing it.
* **The oracle** matters for the gamma flows only: without it the gamma sources' alpha
  piles up unconverted (14.2 kα after 6 days, real 1.4 kα) and the targets burn nothing
  from gamma (0.02 kα against 2.2 kα with the oracle; the real 5.2 kα also include
  users' `burn_alpha`).
* **Registrations** burned 173.7 τ on day 1 against the chain's 187.7 τ, subnet by
  subnet close (sn120 65.0 against 71.3 τ, sn31 19.3 against 17.8 τ). Over the 6 days
  the chain's registration demand fell (188, 140, then 127 τ a day), while the actor
  held it at ~170 τ a day: 1,025 τ against 835 τ (+23 %), most of the excess on sn120
  (391 against 239 τ) and sn35 (43 against 2 τ: its window held a burst). This is the
  assumption at work: recent demand continues. It moves the TAO-flow totals closer
  (TAO injected 4.28 % instead of 4.79 % off, alpha burned 8.36 % instead of 8.64 %), but
  the per-subnet price error up (10.4 % instead of 9.3 % weighted). The prices that got
  worse are those of the subnets with the largest registration flows: sn120 (1.3 %
  instead of 0.2 % off), sn31 (16.7 % instead of 3.7 %), sn35 (157 % instead of 66 %);
  no subnet's price got better. On sn31 the actor burned 116 τ against the chain's 84 τ,
  yet the price rose 13 points more than with no registrations at all. On the chain,
  registration burns come with the trades of the same miners and of everybody else,
  which take TAO back out; the forecast, which must exclude trading, keeps only the
  burns.

**The choice.** Price and price drop are the headline output, so the default is the
oracle and the weights (`oracle,weights`). Registrations stay available as an opt-in
actor (`--actors all`, or `oracle,weights,registrations`) and are measured here:

* they reproduce the chain's registration burns (day 1 from block 9589500: 174 τ
  against 188 τ; from block 9641182: 116 τ against the 115 τ a day counted in live
  blocks);
* they make the price worse (weighted 9.3 % → 10.4 %, no subnet better, sn31 3.7 % →
  16.7 %), and the flow totals only slightly better;
* the reason: on the chain, registration burns come with trades that take TAO back out.
  Under "exclude trading" only the buy side can be modelled, which biases prices up.

**All behaviours, one by one:**


| behaviour (how it reaches the chain; finney rate) | why it matters to the metrics | in a void (measured) | approach chosen | alternatives and trade-offs | effect of the choice (28 days from 9641182) |
| --- | --- | --- | --- | --- | --- |
| **TAO/USD oracle** (`feed_tao_usd_price`, signed by the root-set oracle account; every 25 blocks on average, 288/day) | Gamma minting needs a feed at most `TAO_USD_PRICE_MAX_AGE` = 300 blocks old. Seven subnets route 0.1-10 % of their alpha emission as gamma shares to sn51, sn28 and sn53. Each epoch the share is sold on the source pool, and the TAO buys and burns target alpha. | After 300 blocks every conversion is refused (`TaoUsdPriceUnavailable`). The alpha piles up unconverted (in `alpha_pending`), sources keep their alpha in the pool, and targets lose the buy-and-burn. From block 9641182: 4.5 kα unconverted after 1 day, 100 kα after 28 days (1.0 kα with the oracle). | **Simulate.** The real call, with the oracle account's origin, every 25 blocks, at its last feed (`--tao-usd` to set one). | The price only scales the gamma credited, which no metric reads. Only the feed's freshness matters, so a held price loses nothing. Rejected: replaying past feeds (possible in a backtest, not in a forecast); a TAO/USD path (a market forecast); writing `TaoUsdPrice` directly (same effect, but skips the call's checks and event); a signed extrinsic after swapping in a dev key for the oracle account (a state edit, and the fee, nonce and mortality machinery adds nothing). | 28 days, against no oracle: sn76 −20.6 % price (8 % of its emission sold as gamma), sn97 −3.8 %, sn120 −2.2 %, sn91 −1.3 %, sn3 −1.1 %; target sn51 +1.6 %; 6 subnets move > 1 %. Backtest: unconverted 0.86 kα against the chain's 1.42 kα (14.2 kα without). |
| **Validators' weights** (`set_weights` / `set_mechanism_weights`, 9.0k/day; CRv3 timelocked commits, 20.8k/day, revealed by the runtime once a drand pulse arrives) | A neuron counts as active while `LastUpdate + ActivityCutoffFactorMilli × tempo ≥ block`. Inactive validators' stake drops out of consensus and dividends. | Every validator is inactive after the cutoff (about 5000 blocks on most subnets); the epoch then pays other neurons. No miner earns incentive, so `MinerBurned` falls to 0 and the emission split, which scales each subnet's price share by `(1 − MinerBurned)`, goes wrong. | **Simulate.** Each validator active at the start acts once per epoch (Cadence below), through the call that keeps it active on its subnet: where commit-reveal is on (most subnets), a timelocked commit (`do_commit_timelocked_mechanism_weights`), which is where the pallet writes `LastUpdate`; where it is off, a re-set of its last row (`do_set_mechanism_weights`). | Weights themselves are held: new weights would be a model of each validator's opinion of each miner. The commits are never revealed (no drand pulse of their round can exist; the pallet drops them after their reveal epoch), so the last revealed row stays in force. Rejected: re-setting the row on commit-reveal subnets too (tried first: the pallet does not write `LastUpdate` there, so those validators aged out as in a void, and registrations then pruned them); revealing for real (needs drand's threshold BLS signature); moving `LastUpdate` in storage (the earlier version: same mask, no checks or events, and it read the deprecated cutoff). | 28 days from block 9641182, against the oracle alone: `tao_emission` moves > 10 % on 103 subnets; `dividend_stake` > 1 % on 121 (> 10 % on 38); `yield_per_year` > 1 % on 120; prices > 1 % on 31; `miner_burn` summed over subnets 185 → 3,813. Backtest: the split's median subnet error 39 % → 24 %, `alpha_protocol` 30 % → 5.8 %. |
| **Registrations** (`burned_register`, `register_limit`; 1,390/day, 115 TAO/day, 3.2 % of the coinbase's TAO into pools; more than the subnet's own coinbase TAO on sn33, sn91, sn79 and sn32) | The burn buys alpha on the pool, which is recycled (any collateral share stays staked on the new hotkey): TAO into the pool, alpha out of circulation. The new neuron prunes the lowest-scoring UID, and the burn price rises, then decays per block in the hook. | No registrations: the burn price decays to its floor, and the pools lose that TAO inflow. | **Simulate, opt-in** (off by default; `--actors all`). Each subnet registers at its recent rate, through real `burned_register` calls from fresh key pairs funded with the burn price, and waits while the burn price is above what recent registrants paid (Registrations below). | Measured, then chosen: it reproduces the chain's burns but, without the trades that come with them, biases prices up (backtest above: price error 9.3 % → 10.4 %), so it is not the default. It is also a TAO→pool flow driven by demand nobody can know, so its rate is an assumption: the recent past continues, at the recent price. Rejected: leaving it out (the larger error, given the size above); a fixed rate whatever the price (tried first: the burn ran away, 1,164 τ on day 2 against ~131 τ/day on the chain); the steady-state rate `ln 2 / (half-life · ln mult)` alone (it ignores the measured history; it now only bounds the rate, as the chain's own price dynamics do); a synthetic TAO inflow (not the chain's action: no pruning, burn dynamics or recycling). | Backtest from block 9589500: registration burns 174 τ against the chain's 188 τ on day 1, 1,025 τ against 835 τ over 6 days; price error 9.3 % → 10.4 % weighted, no subnet better. 14 days from block 9641182 (against oracle + weights): 1,534 τ burned on 65 subnets; prices > 1 % on 14 subnets, > 10 % on 4: sn132 +305 % (354 τ), sn7 +53 % (103 τ), sn31 +33 % (299 τ), sn78 +14 %. |
| **Root claims** (`claim_root`, `claim_root_with_hotkey`; 208/day) | A claim sells the claimant's share of the basket for TAO and stakes the TAO on root. | Baskets keep accruing root dividends. | **Exclude: trading.** The root-sells scenarios are the claim (each credited dividend sold at once); hold is nobody claiming. | — | — |
| **Trades** (stake add/remove/move/swap/transfer, limit orders, user gamma mints; 16.4k/day) | Prices, pools, stakes. | — | **Exclude: trading** (the owner's rule). Only the scenarios' sales trade. | — | — |
| **Drand pulses** (unsigned `write_pulse` from the off-chain worker; 28.9k/day) | They reveal timelocked weight commits and commitments. | Commits pending at the start never reveal. | **None.** Weights are covered by the weights actor; commitments are read by no metric. | A pulse is drand's threshold signature and cannot be produced. | — |
| **Owner and root settings** (`AdminUtils.*`: tempo, weights version, gamma shares, `RecycleOrBurn`, burn bounds, ...; 1 call in the sample) | Emission split, cadence, burn. | Held. | **Hold.** Settings in the state at the start apply; scheduled ones run in their hooks. | Owner decisions cannot be foreseen. | — |
| **Validator takes, childkeys** (1 call in the sample) | Dividend split. | Held; pending childkeys apply at their epoch (hook). | **Hold.** | Decisions cannot be foreseen. | — |
| **Subnet registration, dissolution, `start_call`** (3 calls in the sample, mostly queue operations) | A new subnet deregisters the lowest one; a subnet that is not started does not emit. | Held; the registration queue in the state is processed in `on_idle`. | **Hold.** | Which subnet would be pruned is a market outcome. | — |
| **Axon, prometheus, commitments** (10.2k/day) | No metric reads them. | — | **None.** | — | — |
| **v498 additions** (gamma transfers, deposits and withdrawals, `GammaBalances`, subnet services, the gamma precompile, `remove_stake` of everything) | No metric reads gamma balances or services; the gamma conversion (`mint_gamma_emission_share`, `tao_usd_price.rs`) and the coinbase are unchanged from v497. | — | **None** (user actions; transfers of gamma move no alpha or TAO in pools). | — | The oracle actor's call and its effect are the same on v497 and v498 builds. |

**How the actors act.** They act inside the block, after the timestamp inherent, as
their extrinsics would. They call the pallet's own code with the real account's origin:
* the oracle: `feed_tao_usd_price`;
* the validators, where commit-reveal is on: `do_commit_timelocked_mechanism_weights`,
  the code of `commit_timelocked_mechanism_weights`; the pallet writes `LastUpdate` at
  the commit, not at the reveal (`internal_set_weights` skips it when commit-reveal is
  on);
* the validators, where commit-reveal is off: `do_set_mechanism_weights`, the function
  that `set_weights` and `set_mechanism_weights` end in;
* the registrants: the `burned_register` call, from fresh synthetic key pairs.

So the call's checks, storage writes and events are the chain's. What is not run is the
transaction envelope: signature, nonce, fee, mortality, the custom extensions. The oracle
pays no fee on a successful feed, and validators pay none for weights. Nothing in the
metrics depends on that envelope, and running it would mean forging signatures or
replacing the accounts' keys in the state.

**Cadence.**
* The oracle feeds when its last feed is 25 blocks old. On finney the 36 feeds of the
  sample came 25 blocks apart in the median (17 of 35 gaps exactly 25, all within
  15-35). The cadence does not matter as long as no gap reaches 300 blocks.
* A validator acts (commits or re-sets) once per epoch (`tempo + 1` blocks, at least
  the weights rate limit). If its last update at the start was older than that, it acts
  at that age.
  It never waits past the activity cutoff (`ActivityCutoffFactorMilli × tempo`). So
  whoever was active stays active and whoever was inactive stays inactive.
* A validator with no weight row acts too, where it can. On commit-reveal subnets a
  commit carries no row, so it commits like the others and its row stays empty. Where
  commit-reveal is off, an empty set is valid only on a subnet that asks for no minimum
  number of weights (`check_length`); elsewhere no call keeps it active without
  inventing weights, and it ages out. Found in validation: an earlier draft left all
  of them out, and at block 9635978 sn132's uid 0 (1,977 α of stake, empty row, on
  commit-reveal) aged out ~3,000 blocks in, while on the chain it kept committing (its
  `LastUpdate` moved to 9639891 and 9641674). Such validators are rare (1 of about
  1,000 active at block 9643183, on sn12).
* A refused call is counted by error and logged at the end of the run. It is not
  replaced by a storage write: a validator that the chain would refuse ages out, as it
  would on the chain.
* From block 9641182, in 28 days (oracle and weights): 1,028 validator rows kept
  active with 155,204 weight re-sets and 415,801 commits, none refused; the oracle fed
  8,064 times, none refused. With registrations also on, a few validators are pruned
  by the new neurons and their calls are refused as not registered (5 on day 1, 45 by
  day 2).

**Registrations (opt-in).** A registration burn is a normal network actor, not
trading: nobody ends up holding the alpha it buys (it is recycled), and the TAO stays in
the pool. Left out, the forecast misses 3.2 % of the coinbase's TAO inflow chain-wide,
and more than the subnet's own coinbase TAO on sn33, sn91, sn79 and sn32. On the chain,
though, those burns come with trades that take TAO back out, and the backtest shows the
net effect on prices is worse with the burns alone (the choice, above). The actor is
kept, tested and measured for `--actors all`. Its rate is an assumption, stated here.
* **Rate.** Per subnet: the UIDs whose `BlockAtRegistration` falls in the last
  `ImmunityPeriod` blocks (at most 7 days, at most the subnet's age), divided by that
  window. Within its immunity period a new UID can only be pruned when no other UID is
  left to prune, so the state still holds every registration of that window, with no
  archive scan. From block 9641182 this gives 1,497/day on 65 subnets; 1,390/day were
  counted in the 901 live blocks after it. The window is shorter than 7 days (5000
  blocks on most subnets, the median immunity period), and at least 1000 blocks: a few
  subnets set an immunity period of 1-300 blocks, where one registration more or less
  would swing the rate by up to 7200/day (there the count is a lower bound, since some
  may already be pruned). A subnet without a registration in its window gets none.
* **Each registration is a real `burned_register`** from a fresh coldkey/hotkey pair,
  funded with the current burn price (minted into the new coldkey; the Balances total
  is not read by any metric, and the subtensor `TotalIssuance` does not move, as on the
  chain, because the burn is a transfer to the subnet account). The pallet then does
  what it does on finney: swaps the burn into the pool, recycles the alpha, locks any
  collateral share on the new hotkey, prunes a UID, raises the burn price by
  `BurnIncreaseMult`, and the hook decays it with `BurnHalfLife`.
* **Demand answers the price.** A registration waits while the burn price is above the
  price the recent registrations paid. That price is read from the chain's own counter
  of registration burns (`RAORecycledForRegistration`, the burned share of each price):
  its growth over the last 1800 blocks, divided by the burned share (1 − the collateral
  lock share) and by the registrations of those blocks. The counters 1800 blocks back
  come from the node: a lite node keeps 2000 blocks, so `serve` reads them from its own
  node at each forecast start; `report`, `backtest` and `trace-root` from `--rpc` (an
  archive node for past blocks). Without them, or without a registration in those
  blocks, the reference is the burn price at the start. (A node warp-synced less than
  1800 blocks ago has no such block yet: the bundled one, in its first 6 hours.)
  * Why a price at all: each registration multiplies the burn by `mult` and the hook
    halves it every `half-life` blocks, so above `ln 2 / (half-life · ln mult)` per
    block (60/day at the defaults 360 and 1.26) the price can only climb. The first
    version registered at the measured rate whatever the price: on day 2 from block
    9641182 it burned 1,164 τ, nine times the chain's ~131 τ/day. With the wait, a
    subnet registers at the measured rate or at the rate that holds the reference
    price, whichever is lower; the real chain cannot sustain more either, except at
    `MaxBurn`.
  * Why the price paid rather than the price at the start: at block 9635978 the owner
    of sn84 had just raised its minimum burn from 0.0005 to 0.8 τ. Its 45 registrations
    of the window had paid about 0.001-0.002 τ each, and none came after the raise (the
    chain's counter did not move until block 9641182 at least). Referenced to the
    price at the start, the actor registered 60 a day at 0.8 τ: 48 τ a day into a pool
    of 232 τ, and a `price_drop_one_day` of −32.6 % (a rise) instead of 16.5 %.
    Referenced to the price paid, sn84 registers nobody.
  * Day 1 from block 9641182: 1,460 registrations burning 115.7 τ (38 subnets priced
    from the counters); the 901 live blocks after it: 1,390 a day, 115 τ a day.
* **UID slots and pruning.** Each registration prunes the non-immune UID with the lowest
  pruning score, as on the chain; the pallet zeroes the weights that pointed at it. The
  synthetic neuron then receives no weights (validators re-set their stored rows, where
  its entry is now 0), so it earns nothing, and once its immunity ends it is the next
  to go. Pruning picks the lowest emission first, so validators with dividends are
  safe; in the 1-day run from block 9641182 about 20 weight-committing neurons a day
  were pruned (they kept weights but were their subnet's lowest earners), as they would
  be by real registrations. Before the weights fix (commit-reveal subnets, above) this also pruned
  real validators that had aged out to zero emission; it was found this way. We keep the chain's rule (real registrations that prune) rather than
  capping at an observed prune rate: the rule is the chain's, the pruned UIDs are the
  ones earning least, and a cap would be a second assumption on top of the rate.
* New neurons join the miners who sell in the root+miners scenario (they earn nothing,
  so they sell nothing).

**The earlier version** moved `LastUpdate` forward before each block, keeping its age.
* It gave the same activity mask without the call.
* It read the deprecated `ActivityCutoff` item instead of `ActivityCutoffFactorMilli ×
  tempo`. The two disagree on sn18, sn19, sn38 and sn82. On sn19 (360 vs 7200 blocks), a
  validator whose last update was 361-7200 blocks old was treated as inactive and was
  left to age out within the forecast.
* It also kept every neuron's update fresh, including miners that never set weights.

`sim::Actors`, `OracleFeeder`, `WeightSetters` and `Registrants` in `sim.rs`. The tests run a genesis
chain:
* a validator stays active with the actor and ages out past the cutoff without it;
  with commit-reveal on it commits once per epoch, stays active, its row is unchanged
  and at most a few unrevealed commits are pending;
* a subnet registers at its measured rate while the burn price holds, each new neuron
  takes a UID and the burns reach the pool; where each registration raises the price,
  registrations wait and the price stays within one raise of its start;
* a gamma share converts with the oracle and piles up unconverted without it;
* a given `--tao-usd` moves the feed at once, and the accepted price then ramps toward it.

#### Validation of the actors

Historical blocks run v497 (the first v498 block is 9638795). HEAD pins v498. The
validations ran on v497 builds:
* the forecast at block 9635978 on commit b9539e4, the actors' last code change;
* the 6-day backtest from block 9589500 on commit a43ff5f for every actor set. The one
  later change to the actors (b9539e4: validators with an empty row commit, Cadence
  above) was re-run there for the default set: every value of every subnet on every
  day is identical to a43ff5f's, so the table stands for b9539e4.
The 28-day measurements from block 9641182 ran on v498 builds of a43ff5f; a 1-day run
of b9539e4 from there gives identical output (288 feeds, 1,028 validator rows, none
refused).

**Old against new: the forecast at block 9635978** (`report`, horizons 1d, 7d, 28d,
state from the archive, v497 build of commit b9539e4), the earlier version (9164c1f)
against the default (`oracle,weights`). The current-state columns (price, reserves, ...)
are identical: the actors act only in simulated blocks. Forecast columns:

| column | subnets moved > 0.01 pp | > 0.1 pp | > 1 pp | largest move |
| --- | --- | --- | --- | --- |
| `yield_per_day` | 0 | 0 | 0 | — |
| `yield_per_week` | 1 | 1 | 0 | sn19 +0.15 pp |
| `yield_per_4week` | 1 | 1 | 0 | sn19 3.31 → 4.28 |
| `price_drop_one_day` | 7 | 2 | 0 | sn76 2.56 → 3.42 |
| `price_drop_one_week` | 11 | 7 | 1 | sn76 15.81 → 20.44 |
| `price_drop_four_weeks` | 50 | 12 | 6 | sn76 42.9 → 52.4 |

The difference is the oracle: the earlier version let the feed die, so gamma stopped
converting after 300 blocks. With the feed, `price_drop_four_weeks` of the gamma sources
rises (sn76 +9.5 pp, sn97 +3.6, sn120 +2.4, sn91 +1.2, sn3 +1.2, sn81 +0.9) and that of
the target falls (sn51 −1.7 pp). The one other move, sn19's `yield_per_4week` (+0.97 pp,
one epoch a day there), is within the difference between writing `LastUpdate` and
calling the pallet; it was not traced further. Before the empty-row fix (Cadence,
above), sn132 also moved (`yield_per_4week` 420.7 → 79.0); now it is 420.7 in both.

The weights actor reproduces what the earlier version did by writing `LastUpdate`,
through the chain's own calls. Each actor's own contribution, one step at a time
(subnets moved > 1 pp / largest move; the runs without weights do not reach the changed
code, and the registrations step compares two runs of a43ff5f):

| step | `yield_per_4week` | `price_drop_one_week` | `price_drop_four_weeks` |
| --- | --- | --- | --- |
| none → oracle | 0 | 1 / sn76 +4.6 | 6 / sn76 +9.5 |
| oracle → oracle + weights | 123 / sn130 −226 | 11 / sn129 +5.1 | 42 / sn95 +18.3 |
| oracle + weights → all | 0 / sn78 −0.5 | 8 / sn31 −8.2 | 13 / sn31 −37.3 |

Without weights (the void), `yield_per_4week` moves on 123 subnets by 3.8 pp in the
median: every validator ages out and dividends go by stake. With registrations, prices
of the high-churn subnets rise (sn31's one-week price drop 1.57 → −6.63 %). The sn84
artefact of an earlier draft of the registrations actor (one-day drop 16.5 → −32.6 %
after the owner raised its minimum burn to 0.8 τ) is gone: 16.24 % with registrations,
16.50 % without, now that registrations wait for the price recent registrants paid.


## Timings

Measured on a 32 vCPU AMD EPYC (Milan) machine with 125 GB RAM, finney block ~9.63 M.

| step | time |
| --- | --- |
| first build, native (cold cargo cache, incl. git checkouts) | 12 min |
| `docker compose build` from scratch (official rust image) | 3 min 44 s compile, 179 MB image; 6 min 26 s on another box with 12 of its 32 cores busy |
| rebuild after a change in this crate | 1 min (thin LTO: 3.5 min) |
| full state fetch from a local lite node (3.56 M keys) | 2 min 20 s - 2 min 39 s |
| snapshot load (full state) | 7-9 s |
| current metrics, 128 subnets | 3-5 s |
| import of one real block incl. root check | 110-330 ms, typ. 200 ms |
| catch-up of 246 blocks from a cached state | 70 s |
| copy of the state for the forecast | 6 s |
| simulated block, trie backend | 110 ms (init 85, finalize 22.5, commit 2.6) |
| simulated block, flat backend | 52.6 ms (init 51.4, finalize 0.2, commit 1.0) |
| forecast, 1 day, 3 scenarios in parallel | 464 s (hold 370 s, root sells 422 s, root+miners 464 s) |
| forecast, 28 days, 3 scenarios in parallel | 3 h 03 min (hold 10,660 s, root sells 10,978 s, root+miners 9,331 s); 1 week after 51 min |
| same, with the swap power-function cache (patched safe-bigmath) | 1 day 354 s |
| **default since then: 30-block steps**, 1 day | 173-183 s |
| 30-block steps, 7 days / 28 days | 1,159-1,203 s / 4,318-4,434 s (in `serve`, with 1-4 runs side by side) |

### Speed-up of the forecast

Profile of the simulated blocks (`perf`, 600 blocks from 9631100), by inclusive time:
the balancer's fixed-point power function (`safe_bigmath` `ln1p`/`exp_scaled`, used by
every swap and swap quote) 53 %; the basket flush 46 % (of which its
`try_realizable_tao_for_alpha` quotes 41 %); `run_coinbase` 41 % (its chain buys 16 %);
storage reads 20 % (hashing of keys 7 %); memory allocation 13 %. Nearly all of it is
the runtime's own arithmetic, which has to run for the result to be the chain's. What
was changed, each step measured on the same snapshot and the same machine:

| change | init per simulated block | 1 day, 3 scenarios | 28 days | output |
| --- | --- | --- | --- | --- |
| before (system allocator) | 69.5 ms | 692 s | 3 h 59 min | |
| fat LTO, 1 codegen unit | 62.3 ms | | | |
| mimalloc | 53.3 ms | | | |
| mimalloc + fat LTO | 49.7 ms | 548 s | | JSON and CSV byte-identical to before |
| mimalloc + thin LTO / + x86-64-v3 | 51.4 / 50.8 ms | | | |
| adopted: mimalloc + thin LTO, miners' sales batched | 51.4 ms | 464 s | 3 h 03 min | identical except `est_yield_per_4week` (median 0.003 pp, max 0.15 pp) |

The "before" and "after" 28-day runs ran at the same time on the same machine, so
they shared its memory bandwidth (and, for part of the "after" run, a test `serve` and a
build); the 1-day runs also ran next to a 28-day run. Before the change the 28-day time
had been extrapolated to 4.9 h. The two 28-day outputs are identical (to the 7
significant digits of the JSON) except `est_yield_per_4week`, the only column the
batched miner sales touch; the root sells scenario sold 15,439.9 τ in both. Thin LTO
was kept over fat LTO (3 % slower, half the build time) and over `x86-64-v3` (the image
should run on any x86-64). Tried and dropped: a hash map for the flat backend's point
reads (no gain: 68.3 vs 69.5 ms); sharing the scenarios' common prefix (they diverge
after 10 blocks, see above); per-subnet parallelism (subnets share the coinbase, the
TAO issuance and the root network inside one block, so they cannot be split). Skipping
hooks or blocks between epochs was not done: every block moves pool prices, moving
averages and the basket queue, so a skipped block would no longer be the chain's
result.

Even so the runtime's own per-block work stays: 28 days are ~200,000 blocks' worth of
hooks, 3 h 37 min per block on this machine. The default 30-block steps (Time steps,
under Forecasting; accuracy under Accuracy) bring that to 1 h 12-14 min, since epochs and
basket flushes, ~90 % of the time, still run as often as on the chain.

Timeline of the locked-down run below (`docker compose up -d`, image built, host node
on 9944, empty cache, default settings), seconds after `up`:

| what | after `up` |
| --- | --- |
| first document (current metrics, forecast columns `null`, `forecast_complete: false`, status with ETA) | 183 s (full state fetch from the local node) |
| 1-day columns | 362 s (6 min) |
| 1-week columns | 1,327 s (22 min) |
| all columns, `forecast_complete: true` | 4,507 s (75 min) |
| then a new complete forecast every | 17-21 min (4 runs staggered), each 365-375 blocks (~74 min) old when shown |

Current metrics are rewritten after every block throughout (one block of latency).

### Resources

One set of figures, used by README.md and the compose limits.

**With the default 30-block steps** (2026-12-04, the locked-down run below: `docker
compose up -d`, 4 runs staggered back to back, `docker stats` every minute over 3 h):
3.5 GiB and 3 cores with the first run alone; 7.3-7.5 GiB and 11 cores once 4 runs
overlap; **8.6 GiB peak** (8.5 GiB for the last hour, runs at different stages), 11-12
cores (per block, below: 7.5 GiB peak). The compose limit of 10 GiB covers it.

**Per block** (the earlier default; `DTAOSTATS_FORECAST_STEPS=1`). Measured 2026-12-02 on the
32 vCPU box above, `serve --forecast-every 1 --forecast-jobs 4` against a local lite
node, so that 4 runs of 28 days started within 5 minutes and ran side by side to the
end (the worst case: with the then default hourly starts the runs are at different stages).
Resident memory and CPU time sampled every minute (`ps`):

| time (runs started 07:27-07:30) | resident memory | CPU, cores |
| --- | --- | --- |
| 07:30, fourth run starting | 5.6 GiB | 10.3 |
| 07:52 | 5.8 GiB | 12.3 |
| 08:22 | 6.1 GiB | 12.3 |
| 09:22 | 6.5 GiB | 12.3 |
| 10:16, before the miner-sales scenarios finish | 7.0 GiB | 12.3 |
| 10:22 | 6.7 GiB | 8.3 |
| 10:42 | **7.5 GiB (peak)** | 8.3 |
| 10:45-10:50, runs done (11,931-12,035 s each), new runs starting | 6.6-7.0 GiB | 5-10 |

Over the 3 h 18 min from 07:29 to 10:47 the process used 11.7 cores on average, and
12.3 while all twelve scenario threads ran. It kept importing every block (1045 blocks, no lag warning). The
runs took 9 % longer than a single run (3 h 03 min) with the four of them, two backtests
and some builds sharing the machine's memory bandwidth. Following the chain alone
takes 2.5-3 GiB, so each 28-day run adds about 1.2 GiB by its end (its three scenarios'
changes to the shared state).

Other points:

* **Full-state fetch.** At start-up, when no cached state is less than 1500 blocks old,
  the fetch peaks at 5.8 GiB while the fetched pairs become a trie (container memory,
  `docker stats`). It then drops to about 3 GiB.
* **One 28-day `report`** peaks at 3.0 GB.
* **Compose limit.** The default `mem_limit: 10g` covers the 4-run peak (8.6 GiB) and the
  fetch peak, which never meets runs in flight. State is loaded only when the process
  starts (or resumes after a runtime upgrade); on RPC errors it reconnects and keeps the
  state it has. CPU follows
the runs: each scenario is one thread, so a run uses 3 cores and following the chain
less than one; `DTAOSTATS_FORECAST_JOBS=0` sizes the runs to the cores the container
gets (`available_parallelism`, which honours a `cpus` limit).

### Locked-down run

The owner's test setup, reproduced on the 32 vCPU box (2026-12-04, HEAD code): a
subtensor v498 lite node on the host's port 9944, `docker compose build --no-cache
--pull`, then `docker compose up -d` with the defaults, and the compose network locked
down with iptables before the container started:

```sh
# DOCKER-USER (traffic the host forwards): only the DNATed connection to host port 9944
iptables -I DOCKER-USER 1 -s $SUBNET -p tcp --dport 9944 -m conntrack --ctstate DNAT --ctorigdstport 9944 -j ACCEPT
iptables -I DOCKER-USER 2 -s $SUBNET -j LOG --log-prefix "DTAO-FWD-DROP "
iptables -I DOCKER-USER 3 -s $SUBNET -j DROP
# INPUT (traffic to the host itself): only tcp 9944
iptables -I INPUT 1 -s $SUBNET -p tcp --dport 9944 -j ACCEPT
iptables -I INPUT 2 -s $SUBNET -j LOG --log-prefix "DTAO-IN-DROP "
iptables -I INPUT 3 -s $SUBNET -j DROP
tcpdump -i br-<compose network> -w bridge.pcap
```

Over 3 h 04 min (20:38-23:42 UTC): 100,977 packets on the compose bridge, every IPv4
packet to or from port 9944 of the host (0 other; the rest ARP and the kernel's IPv6
multicast reports when the interface came up), no DNS query (`host.docker.internal`
comes from `/etc/hosts`), 0 packets logged or dropped by either rule set; 918 finalized
blocks imported, every state root matching; the container `healthy`. Timeline and
resources: Timings and Resources, above.

The build, with a DNS capture on the host: 6 min 47 s from scratch (image 181 MB),
lookups of `registry-1.docker.io`, `deb.debian.org` (CDN `debian.map.fastlydns.net`),
`index.crates.io`, `static.crates.io` and `github.com` only. (The first attempt also
asked `static.rust-lang.org`: rustup re-installing the `1.89` channel of
`rust-toolchain.toml` over the image's 1.89.0. The Dockerfile now sets
`RUSTUP_TOOLCHAIN=$RUST_VERSION`, the image's own toolchain.)

## Changes in chain logic

The tool's answer to "the chain changed" is a version bump, not a code change. The
metrics, the forecast and the block import all call the runtime crate of the deployed
release (`node-subtensor-runtime` at its tag): every pallet function, storage item and
hook is subtensor's own code, compiled natively. Nothing here restates chain logic, so
nothing here can drift from it. A new release is taken in by
`scripts/bump_subtensor.py vNNN` (below): pins, `[patch]` tables and lock file from the
release itself, two builds, tests. 497 → 498 took 3 min 26 s on 32 cores, changed four
generated files and no line of code, and the result re-executed live v498 blocks with
every state root matching. Code changes are needed only when a release renames or
removes an item this tool reads, and then the build fails at each such place. Each
imported block's state-root check then proves that the build and the chain agree.

### Patched dependencies

Two dependencies are built from a checkout with a small patch, both kept in `patches/`
and applied by `scripts/vendor_patched.sh` (the Dockerfile runs it before the build;
`.cargo/config.toml` points cargo at `vendor/`, which is not in git). The script fetches
the pinned commits, checks them and applies the patches; `bump_subtensor.py` moves the
subtensor pin with the release and stops if a patch no longer applies.

* `pallet-subtensor-step.patch` (4 files, 51 lines added, 6 changed) adds the forecast's time step
  (Time steps, above): a thread-local `sim_step` that is 1 unless a forecast thread sets
  it, used at four places: the block emission (`get_block_emission_for_issuance`,
  times the step), the three price moving averages (`update_moving_price`,
  `update_fast_moving_price`, `update_gamma_price`: the weight of `step` updates,
  `1 - (1 - w)^step`), and the per-block epoch cap while a Null-consensus subnet is due
  (`epoch_schedule_for_block`: at most `step` instead of 1). At step 1 every one of them
  returns the release's own value, so block import and step-1 forecasts are the release,
  bit for bit. Proof: the patched build re-executes live blocks with every state root
  matching (`verify`, and `serve` checks each imported block), and its `report
  --horizons 1d --steps 1` JSON is byte-identical to that of the unpatched build
  (Accuracy, "Time steps against per-block").
* `safe-bigmath-ln2-cache.patch` speeds up the swap's fixed-point power function, which
  every swap and swap quote calls (53 % of a simulated block): `ln(1/2)` is computed once
  per precision instead of on every call, and results are memoized per thread (a pure
  function of its arguments, the cache is cleared at 65,536 entries). Outputs are
  unchanged: safe-bigmath's own tests pass with the patch, and forecasts with and without
  it are byte-identical. A simulated block went from 66.7-68.4 ms to 40.9 ms.

## Merging subtensor upgrades

The crate depends on the release by tag; `scripts/bump_subtensor.py vNNN` derives
everything else from the release's own files:

1. the `tag`/`rev` pins in `Cargo.toml` (subtensor and its polkadot-sdk fork);
2. `.cargo/config.toml` from the release's `[patch]` tables (vendored crates become git
   patches on the same tag; node-only patches are dropped, and patches cargo reports as
   unused for this crate graph are pruned);
3. `Cargo.lock` seeded from the release's lock, so shared crates resolve to the versions
   the deployed runtime was built with;
4. build, compute and write `RUNTIME_METADATA_HASH`, rebuild, test.

No hand-maintained list of storage items or patches exists: the scrape plan comes from
the runtime's `storage_info()`. Code changes are needed only if a pallet renames an item
or getter this tool reads; the compiler points at each one. Timing: a release bump
costs one cold-ish build (~12 min on 32 cores).

Dry run on a clean clone: `bump_subtensor.py v496 --no-build` rewrote the pins,
`.cargo/config.toml`, `Cargo.lock` and the compose node tag; `bump_subtensor.py v497` then
went back, built twice (metadata hash in between) and passed the tests, 6.5 minutes in
all with a warm cargo cache. The tree came back identical except one crate in
`Cargo.lock` (`scale-decode` 0.16.0, the release's version, instead of 0.16.2).

### Runtime upgrades

The chain can enact a new runtime before this tool is rebuilt. Block N runs on the
runtime stored in the state after N−1, so the block holding `set_code` is the last one
the old runtime executes. `serve` checks the spec version of every block before it
imports it and stops importing at the first block with another version. It then:

* keeps the last good output and marks it stale: `meta.stale = true`,
  `meta.stale_reason` ("chain runs spec_version 498, this build embeds 497"),
  `meta.stale_command` (`python3 scripts/bump_subtensor.py v498`, then
  `docker compose up -d --build`), `meta.stale_since` (unix time). Only the JSON is
  rewritten; numbers and the CSV stay as they were;
* stays up instead of exiting, so compose does not restart it in a loop. It checks
  the node's version every minute and repeats the error with the command every 10
  minutes. If the node goes back to the embedded version, it resumes;
* fails the health check: `dtaostats-native health` (the compose healthcheck) exits 1
  when the output is marked stale, or when its block is more than `--max-behind` blocks
  (default 50, 10 minutes) older than the clock, whatever the cause.

A restart on an upgraded chain checks the version first and loads no state. Before this
change, the process exited, compose restarted it, it reloaded the cached old state and
rewrote the JSON with an older block, and the healthcheck stayed green.

Drill (`scripts/upgrade_drill.py`: a proxy in front of the node that reports spec
version 498 from a given time on), on a 32 vCPU box against its lite node, 2026-12-02:

| step | observed |
| --- | --- |
| proxy switches to 498 at 07:25:51 | last import `#9632688` at 07:25:50 |
| 07:26:03 | `ERROR chain runs spec_version 498, this build embeds 497: output frozen at #9632688 and marked stale; run python3 scripts/bump_subtensor.py v498, then rebuild (docker compose up -d --build)` |
| `health --out out` | exit 1: `output frozen at #9632688: chain runs spec_version 498, this build embeds 497` |
| process | still running; JSON block 9632688, `stale: true`, CSV unchanged |
| restart `serve` against the 498 proxy | same error within 1 s, no state loaded, output still 9632688 and stale, health exit 1 |
| proxy back to 497 (07:28:08) | 07:31:10 `the node runs spec_version 497 again: resuming`; cached state #9632638 loaded; `output already at #9632688: next written once caught up past it`; first write #9632715 with `stale: false`; health ok |

No block older than the frozen one was written at any point.

#### The real upgrade: 497 → 498 at block 9638795 (2026-12-03)

Finney enacted spec version 498 at block 9638795 (found by bisecting
`state_getRuntimeVersion` on the archive). The previous submission (9164c1f, v497)
behaved as in the drill. Started against a v498 lite node, it logged
`chain runs spec_version 498, this build embeds 497: no output yet; run python3
scripts/bump_subtensor.py v498, then rebuild` within a second and loaded no state, and
`health` exited 1. A running instance would have frozen its last v497 block, marked it
stale and stayed up.

`bump_subtensor.py v498` took 3 min 26 s on 32 cores with a warm cargo cache: pins,
`[patch]` tables, `Cargo.lock` from the release, two builds with the new metadata hash
in between, and the tests. It changed four files (`Cargo.toml`, `Cargo.lock`,
`.cargo/config.toml`, the compose node tag) and needed no code change. The v498 build
then:

* re-executed 15 live v498 blocks (9641183-9641197) with every state root matching
  (`verify`, full state from the lite node, 2 min 43 s, 6.0 GB peak);
* ran a 1-day forecast from block 9641182 with the actors on, in 7 min 51 s;
* at the actors' last code change (b9539e4; later commits are documentation), built by
  `docker compose build --no-cache` from a `git archive` (5 min 30 s), `serve` followed
  the live v498 chain from a v498 lite node, healthy, every imported block's state root
  matching (55 of 55), and its 1-day forecast from block 9643984 (8 min 4 s, default
  actors) fed the oracle 288 times and kept 1,028 validator rows active with 5,534
  weight re-sets and 14,812 commits, none refused.

What v498 changed (v497..v498 diff of `pallets/` and `runtime/`):

* gamma transfers, deposits and withdrawals, a `GammaBalances` map (gamma held at no
  hotkey), subnet services, a gamma precompile, `remove_stake` for all positions, swap
  fixes.
* Untouched: the coinbase, the emission split, the TAO/USD price module and the gamma
  emission's conversion. The new storage holds gamma, not alpha or TAO, so no metric
  reads it and the forecast actors are unaffected.

Historical blocks before 9638795 run v497. The validations against them (the forecast
at 9635978, the 6-day backtest from 9589500: "Validation of the actors") were run on v497
builds of the actor code (commits a43ff5f and b9539e4, which give identical backtests);
HEAD pins v498.

## Accuracy

### Time steps against per-block

The default 30-block steps against the same build per block (`--steps 1`), from the same
state (finney #9650423, full snapshot), every subnet, all three scenarios; absolute
differences in percentage points (`scripts/forecast_diff.py REF CAND --markdown`).

1 day (per block 354 s, steps 178 s, both runs sharing the machine with others):

| key | subnets | median | p95 | max | largest (per block / steps) |
| --- | --- | --- | --- | --- | --- |
| `yield_per_day` | 132 | 0.0003 | 0.0013 | 0.0040 | sn57 0.980/0.984, sn131 0.773/0.777, sn133 1.271/1.274 |
| `price_drop_one_day` | 132 | 0.0014 | 0.3321 | 3.1523 | sn78 21.174/24.326, sn47 18.869/20.279, sn131 15.971/16.584 |
| `net_yield_per_day` | 132 | 0.0012 | 0.3335 | 3.1592 | sn78 -20.988/-24.147, sn47 -18.531/-19.946, sn131 -15.321/-15.936 |
| `est_yield_per_day` | 132 | 0.0033 | 0.4621 | 2.0485 | sn131 -19.168/-17.120, sn78 -20.148/-19.199, sn47 -17.466/-18.340 |
| `price_drop_one_day_no_root_sell` | 132 | 0.0000 | 0.0001 | 0.0015 | sn76 0.888/0.890, sn97 0.131/0.132, sn80 -1.147/-1.146 |
| `net_yield_per_day_no_root_sell` | 132 | 0.0003 | 0.0013 | 0.0036 | sn57 0.903/0.907, sn131 0.703/0.706, sn133 1.055/1.058 |

28 days (one run of each, all horizons; per block 13,018 s = 3 h 37 min, steps 4,577 s
= 1 h 16 min, side by side on the same machine). The longer horizons agree more closely
than the first day: what the steps shift on the root-sold subnets is mostly *when* in
the first day the dividends are sold, not how much over weeks.

| key | subnets | median | p95 | max | largest (per block / steps) |
| --- | --- | --- | --- | --- | --- |
| `yield_per_week` | 132 | 0.0003 | 0.0020 | 0.0367 | sn133 8.761/8.798, sn132 4.387/4.395, sn57 7.098/7.103 |
| `price_drop_one_week` | 132 | 0.0005 | 0.0741 | 0.2464 | sn132 68.878/69.124, sn133 66.954/67.199, sn35 53.124/52.974 |
| `yield_per_4week` | 132 | 0.0003 | 0.0054 | 0.4209 | sn133 34.193/34.614, sn132 20.822/20.994, sn129 20.421/20.464 |
| `price_drop_four_weeks` | 132 | 0.0010 | 0.0518 | 0.4886 | sn116 29.112/29.601, sn113 69.914/70.142, sn132 90.206/90.404 |
| `net_yield_per_4week` | 132 | 0.0012 | 0.0607 | 0.5249 | sn116 -23.094/-23.619, sn113 -65.060/-65.312, sn132 -88.166/-88.389 |
| `est_yield_per_4week` (= `yield_4wpct`) | 132 | 0.0008 | 0.0244 | 0.2008 | sn133 -74.536/-74.737, sn116 0.543/0.436, sn84 -90.281/-90.353 |
| `price_drop_four_weeks_no_root_sell` | 132 | 0.0000 | 0.0006 | 0.0013 | sn116 -2.668/-2.667, sn76 21.012/21.013, sn83 -7.384/-7.385 |
| `net_yield_per_4week_no_root_sell` | 132 | 0.0003 | 0.0021 | 0.0044 | sn131 14.072/14.077, sn57 16.749/16.753, sn133 16.599/16.602 |

`locked_increase_per_block` (root sells scenario, first day): −0.029326 per block vs −0.029273 (0.2 %).

**Where the steps differ, and why.** The hold scenario (`*_no_root_sell`) and the
yields agree to hundredths of a point. The differences concentrate on the root-sells
columns of the few subnets whose price falls ~20 % a day under root selling (sn78,
sn47, sn131/132). There the root dividends reach the sellers through the basket flush,
whose credits are admitted only while the spot price is within a band of its fast
moving price; the sales themselves open that gap. Whether a given credit is admitted is
a threshold decision, and with steps the gap at each flush is that of the step's
average rather than of each block. The amount sold over a day is the same within 4 %
(785 τ with 30-block steps against 759 τ per block), but on those subnets more of it
comes early, and the one-day drop differs by up to 3 points (sn78: 21.2 % per block,
24.3 % with steps). The same sensitivity is visible per block: the small change in how
the sellers count credits (below) moved sn47's one-day drop by 0.37 points.

Larger steps were measured too (1 day, p95 / max of `price_drop_one_day`): 10 blocks
0.08 / 1.7, 30 blocks 0.33 / 3.2, 120 blocks 0.27 / 3.9, 360 blocks 0.14 / 3.6, and at
7 days 30 blocks 0.28 / 0.56, 120 blocks 0.36 / 0.70, 360 blocks 0.33 / 2.31. They are
hardly faster (epochs and basket flushes, which steps do not thin out, are ~90 % of the
time: 1 day takes 178 s at 30, 162 s at 120, 131 s at 360), so 30 is the default.

**Epoch coarsening, measured and left out.** Running one epoch in three (the others'
emission carried to it) on top of 120-block steps made a day 38 % faster, but moved
yields by up to 0.19 points (sn107: 0.200 % → 0.010 % a day) and `est_yield_per_day` by
up to 5.7 points: not small enough. Epochs stay real.

**Step adaptations that were needed** (each found by this comparison):

* *Epoch cap.* While a Null-consensus subnet is due, the runtime runs one epoch per
  block. In a 120-block step that let 61 epochs run in a day instead of 2,663 (yields
  fell to zero on most subnets). The step patch allows `K` (2,650 in a day now).
* *Basket flush.* One hotkey per block: without the other `K - 1` flushes root dividends
  sat in the queue (0.3 τ sold in a day instead of 759). With them run after the step's
  sale, the flushes met the smallest gap and admitted too much (915 τ at 120-block
  steps); split around the sale, 783 τ (785 τ at 30).
* *Moving prices.* Running the EMA updates `K` times cost 37 % of the time; the patch
  moves them `K` updates' worth in one (`1 - (1 - w)^K`), which is exact for a price that
  does not move inside the step.

**Root sellers counting.** The sellers took what the escrow stake of the watched hotkey
gained during the block's flush. Two corrections, which change per-block results too:
the hook's flush runs after the block's epochs, so the escrow stake on every subnet of
that hotkey is watched (an epoch may queue a new credit and the same flush credit it),
and a rise in the value of the escrow's existing shares (the hotkey's own dividends from
an epoch in the same block) is not counted as a credit. Per block, this changed the
one-day columns by at most 0.37 points (median 0.0003).


### Current metrics against the Python backend (same block)

`scripts/compare.py` on both outputs, 128 subnets, at blocks 9630369 and 9630693:

| keys | agreement |
| --- | --- |
| price, tao_in, alpha_in, alpha_out, alpha_held, alpha_burned, alpha_ratio, alpha_staked, alpha_protocol, alpha_pending, alpha_burned_counter, root_prop, burnpct, moving_price, balancer_weight_tao, emission columns and shares, dividend_stake, validator_take, dereg_rank, immune, owner, ... (45 keys) | identical |
| trading_price, liq_price, takeover_alpha | ≤ 6e-16 relative |
| tao_locked, low_price, eq_price, tao_dereg_excess, takeover_tao | ≤ 3e-11 (the Python backend uses closed-form balancer math, we run the swap pallet) |
| root_share (and yield_per_year through it) | median 2e-9, worst 2e-6 (sn130): we take the chain's U96F32 result, the Python backend recomputes it in float |
| summary scalars, dereg_next | identical except root_selling_per_block (2e-9, root_share) |

Two independent implementations agree, so the Python backend's comparison against dtaostats.io
(its DESIGN.md, "Accuracy against dtaostats.io") carries over unchanged.

### Current metrics against dtaostats.io (same block, 9630693)

| keys | agreement |
| --- | --- |
| price, tao_in, alpha_in | identical, 128/128 |
| trading_price, liq_price | ≤ 4e-15 relative |
| tao_dereg_excess | within 0.01 τ on all 104 subnets with the old dissolution rule; 0 = 0 on 19 of the other 24 |
| alpha_out | identical on 63 subnets; the original adds a fixed per-netuid offset (2,003 / 4,950 / 17,473 α) that the chain already applied once (the Python backend's DESIGN.md explains it) |
| alpha_held, tao_locked, low_price | median 1.5e-4 / 8e-5: we count pending alpha as held |

The same pattern, subnet for subnet, as the Python backend found at block 9630140.

### Forecast against the Python backend (28 days from block 9631100)

One end-to-end run of `report --days 28` from the full state at block 9631100 (3 h 03 min,
3.0 GB peak resident), against the Python backend at the same block (version 0c19b22,
`--json-extras`, 20-block steps, root dividends through the epoch and the basket flush).
128 subnets; ratio = native / Python, quantiles over subnets; "close" = within 5 % or
0.1 percentage points (pp); all keys in percent:

| key | median ratio (p10-p90) | close | within 1 pp | p90 abs. difference | largest differences (native vs Python) |
| --- | --- | --- | --- | --- | --- |
| `yield_per_day` | 1.000 (0.993-1.000) | | | | sn58 0.52 vs 0.17, sn120 0.22 vs 0.09 |
| `yield_per_week` | 0.998 (0.959-1.000) | | | | sn130 7.1 vs 9.7, sn58 3.6 vs 1.2 |
| `yield_per_4week` | 0.990 (0.862-1.000) | 102 | 109 | 2.2 pp | sn130 28.4 vs 65.2, sn78 12.6 vs 41.4, sn7 13.1 vs 29.0 |
| `net_yield_per_4week` | 1.004 (0.920-1.084) | 98 | 111 | 1.1 pp | sn76 -36.9 vs -49.0, sn58 14.3 vs 3.2 |
| `est_yield_per_4week` (= `yield_4wpct`) | 1.008 (0.693-1.393) | 44 | 91 | 5.5 pp | sn58 36.0 vs -33.0, sn122 -5.2 vs -38.5 |
| `price_drop_one_day` | 0.842 (0.798-1.053) | 105 | 119 | 0.56 pp | sn78 21.2 vs 17.9, sn130 10.3 vs 12.7 |
| `price_drop_one_week` | 0.991 (0.970-1.005) | 120 | 125 | 0.28 pp | sn76 15.4 vs 20.5, sn78 83.7 vs 81.5 |
| `price_drop_four_weeks` | 0.948 (0.923-1.015) | 95 | 105 | 1.6 pp | sn76 42.3 vs 53.7, sn97 -0.04 vs 3.8 |
| `price_drop_four_weeks_no_root_sell` | 0.999 (0.974-0.999) | 120 | 122 | 0.07 pp | sn76 0.05 vs 21.1, sn97 -2.9 vs 0.9 |
| `net_yield_per_4week_no_root_sell` | 0.991 (0.742-0.999) | 93 | 102 | 4.9 pp | sn130 16.5 vs 65.2, sn78 7.4 vs 41.4 |
| `locked_increase_per_block` | -0.0282 vs -0.0272 τ | | | | |

Reading it:

* **The two backends agree on most subnets.** One executes every block of the runtime;
  the other integrates the same chain logic in Python with 20-block steps. Price drops
  over 1 and 4 weeks agree within 1 pp on 125 and 105 of 128 subnets; the root-sell-free
  drop on 122.
* **1-day price drop: 0.84×.** The native run puts less root alpha on the market on the
  first day. [docs/root-dividend-timing.md](docs/root-dividend-timing.md) traces it per
  block: within a day the basket flush credits ~70 % of the accrued root dividends and
  the queue grows. The Python backend adopted the epoch and flush pipeline after the first
  comparison (which moved its 1-day drop by 0.925×; the ratio was 0.758 before). The gap
  closes by the week (0.991).
* **Largest differences are on a few young or thin subnets** (sn130, sn78, sn76, sn58,
  sn7): their 4-week yields and drops depend on how the epoch result, the emission share
  and the pool depth evolve over the month, which compounds the step differences.
* **`est_yield_per_4week` differs most** (only 44 subnets within 5 %): it is a
  difference of two large terms (dividend yield minus the price drop with miners
  selling), and the miner-sale scenario is modelled differently: here each miner's
  incentive is taken out of its stake and sold right after each epoch pays it, the
  Python backend sells the miners' share of each step's alpha emission as it is emitted.

Native output and the Python backend output used for this table are reproducible with
`dtaostats-native report --snapshot data/finney-9631100-full.snap --days 28
--json-extras` and `python -m dtaostats --block 9631100 --json-extras`.

### Forecast against the real chain: 6-day backtest from block 9589500

The forecast was run from a past block and compared with what the chain actually did.

* **Start:** finney block 9589500 (2026-11-26 07:27 UTC, 2455 blocks after v497 was
  enacted at 9587045), fetched from the public archive node with `scripts/fetch_state.py`: 2.82 M
  keys, 336 MiB, 60 minutes at about one request per second, with HTTP 429 back-offs.
* **Forecast:** `backtest --pairs finney-9589500.pairs --days 6`, the hold scenario
  (empty blocks, validators keep their weights) for 43,200 blocks, in 38 minutes. Two
  runs gave byte-identical outputs.
* **End:** block 9632700 (2026-12-02 07:27 UTC), read from a lite node.
* **Daily points:** the Python backend at archive blocks +7200·d. Its current metrics
  agree with this tool to 1e-6 on every non-forecast key at both 9589500 and 9632700
  (`scripts/compare.py`).
* **Excluded:** sn78, sn129 and sn130 were registered or replaced in the window; 125
  subnets are compared.
* **Counters:** AlphaAssets::{TotalAlphaIssuance, AlphaRecycled}, written by the
  backtest next to each output and read over RPC for the daily points.

`scripts/backtest_compare.py START PREDICTED ACTUAL` produced the table below.
"Weighted" is Σ|predicted − real| / Σ|real| over the subnets, so large subnets count
by size. Groups:

* **emission:** set by the emission schedule.
* **split:** the subnets' shares of the block emission. They follow the moving
  prices through the emission gate.
* **users:** extrinsics the forecast does not run.
* **trades:** pool reserves and stakes.

| key (6 days) | compared | group | median error | p90 | within 1 % | within 5 % | weighted | Σ predicted / Σ real |
| --- | --- | --- | --- | --- | --- | --- | --- | --- |
| alpha minted (TotalAlphaIssuance + AlphaRecycled) | change | emission | 0.04 % | 1.10 % | 110/125 | 119/125 | 1.34 % | 0.9941 |
| `alpha_emission` | per block at the end | emission | 0 | 0 | 125/125 | 125/125 | 0 | 1.0000 |
| `root_prop` | end value | emission | 0.55 % | 0.58 % | 122/125 | 125/125 | 0.46 % | 0.9970 |
| `alpha_in` + `alpha_out` | change | users, trades | 0.37 % | 11.3 % | 90/125 | 107/125 | 3.0 % | 1.0099 |
| `tao_emission` (`tao_in_emission` + `chain_buy_tao`) | end value | split | 23.9 % | 100 % | 2/104 | 17/104 | 16.4 % | 1.0000 |
| `tao_in_emission` | end value | split | 18.5 % | 100 % | 5/104 | 25/104 | 26.9 % | 0.9521 |
| `chain_buy_tao` | end value | split | 13.4 % | > 1000 % | 1/52 | 15/52 | 10.8 % | 1.0254 |
| `alpha_protocol` (alpha the chain buys bought) | change | split | 3.2 % | 100 % | 16/55 | 30/55 | 5.8 % | 0.9889 |
| `alpha_burned_counter` | change | users | 100 % | 100 % | 30/108 | 35/108 | 21.9 % | 0.9473 |
| `miner_burn` | end value | users | 0.41 % | > 1000 % | 32/63 | 36/63 | 29.5 % | 1.1487 |
| `moving_price` | end value | trades | 6.2 % | 19.0 % | 5/125 | 55/125 | 8.0 % | 1.0521 |
| `price` | end value | trades | 6.3 % | 21.3 % | 6/125 | 52/125 | 9.3 % | 1.0678 |
| `tao_in` | end value | trades | 3.1 % | 10.8 % | 20/125 | 87/125 | 2.6 % | 1.0193 |

| totals (6 days) | predicted | real | error |
| --- | --- | --- | --- |
| TAO issuance growth | 21,600 τ | 21,486 τ | 0.53 % |
| emission per block | 0.5 τ | 0.5 τ | 0 |
| TAO injected / chain buys per block at the end | 0.1648 / 0.3352 τ | 0.1731 / 0.3269 τ | 4.8 % / 2.5 % |

How the errors grow (median over subnets, weighted in brackets; daily points against
the Python backend at the archive):

| day | alpha minted | `root_prop` | `tao_emission` | `moving_price` | `price` | `tao_in` | TAO issuance growth |
| --- | --- | --- | --- | --- | --- | --- | --- |
| 1 | 0.00 % (0.34 %) | 0.02 % (0.02 %) | 2.9 % (4.9 %) | 0.46 % (1.1 %) | 0.90 % (1.8 %) | 0.45 % (0.49 %) | 0.59 % |
| 2 | 0.00 % (0.48 %) | 0.16 % (0.11 %) | 10.5 % (7.8 %) | 1.6 % (3.0 %) | 2.6 % (5.3 %) | 1.3 % (1.5 %) | 0.58 % |
| 3 | 0.01 % (0.71 %) | 0.24 % (0.18 %) | 9.5 % (11.1 %) | 2.6 % (5.1 %) | 3.1 % (5.9 %) | 1.6 % (1.7 %) | 0.55 % |
| 4 | 0.02 % (0.89 %) | 0.29 % (0.24 %) | 11.8 % (11.5 %) | 3.1 % (6.2 %) | 3.6 % (6.9 %) | 1.8 % (1.9 %) | 0.53 % |
| 5 | 0.03 % (1.11 %) | 0.55 % (0.43 %) | 21.5 % (12.8 %) | 5.1 % (7.2 %) | 6.0 % (8.0 %) | 3.0 % (2.4 %) | 0.53 % |
| 6 | 0.04 % (1.34 %) | 0.55 % (0.46 %) | 23.9 % (16.4 %) | 6.2 % (8.0 %) | 6.3 % (9.3 %) | 3.1 % (2.6 %) | 0.53 % |

The emission-driven columns stay within a fraction of a percent. The trade-driven ones
grow roughly in step with the drift of the moving prices, which is what trades cause.
Reproduce with:

```sh
python3 scripts/fetch_state.py --block 9589500 --out data/finney-9589500.pairs
dtaostats-native backtest --pairs data/finney-9589500.pairs --days 6 --out pred
dtaostats-native backtest --at 9632700 --days 0 --out real   # a node that still has the state
python3 scripts/backtest_compare.py pred/day0/dtaostats.json pred/day6/dtaostats.json real/day0/dtaostats.json
```

**Emission-driven quantities follow the chain.**

* **Alpha minted per subnet.** The chain's own counter (issuance plus recycled) shows
  how much alpha the coinbase created. After one day the median error is 0.001 % and
  120 of 125 subnets are within 1 %; after six days the median is 0.04 % and 110 are
  within 1 %. The outliers are subnets whose owner changed the miner burn in the window
  (sn92: 55 % → 9 %, sn97: 80 % → 25 %). Miner burn scales the subnet's emission share,
  and with it the alpha injected into the pool.
* **Alpha emission per block, the 0.5 τ block emission and TAO issuance from emission**
  are exact.
* **`root_prop`** is within 0.6 % on every subnet. It moves with the alpha issuance,
  which the forecast gets right, and with root stake, which trades move a little.

**Where the forecast differs, the chain was moved by things the forecast leaves out by
design (it simulates the chain with no transactions).**

* **Trades.**
  * Prices drift: the median subnet is 0.9 % off after a day and 6.3 % after six. With
    no trades, the simulated pools only take emission, chain buys and the scenario's
    sales, while the real pools also take every stake and unstake.
  * Moving prices follow (6.2 %).
  * Through the emission gate, a steep sigmoid around the gate bar, the moving prices set
    each subnet's share of the 0.5 τ.
  * Small subnets near the bar swing between gated and emitting. Hence per-subnet
    `tao_emission` errors of 24 % median, while the total is exact (Σ ratio 1.0000) and
    the weighted error is 16 %.
  * `alpha_in` + `alpha_out` departs from the counter-based figure (median 0.37 %, but
    weighted 3.0 %) because alpha also leaves `alpha_out` in ways that are neither
    swaps nor recycling: stake taken out through the staking interface of other pallets
    (`decrease_stake` in `lib.rs`) and collateral burns (`subnets/collateral.rs`), up
    to 4,200 α in one day on sn31. The mint counter does not move with these.
* **User extrinsics.**
  * The real TAO issuance grew 114 τ less than emitted: registrations and other burns
    recycle TAO.
  * `alpha_burned_counter` moves with `burn_alpha` calls (the forecast only has the
    coinbase's own burns: within 1 % on the 30 subnets without user burns).
  * `miner_burn` changes when owners set new weights (3 subnets above); the forecast
    keeps the weights of the start.
* **Through the split.** `alpha_protocol` grows by what the chain buys purchase, so it
  inherits the errors of the split and of the prices (weighted 5.8 % after six days).

A forecast can only be compared with the real chain on these quantities. The yield and
price-drop columns are, by construction, the outcome of a world without trades.
Validating them against the chain would mean predicting the trades.

### Against the chain

Every block imported by `serve`/`verify` is checked bit for bit against the chain's state
root; 60 consecutive finney blocks (9630370-9630429, 6-35 extrinsics each) and the
blocks of a 15-minute `serve` run all reproduced.

### Fixed: root sells on the lean state (found by a cross-benchmark at block 9635978)

Until commit e57dd07 the lean state (`report` without `--full`, `backtest`,
`trace-root`, `scripts/fetch_state.py`) skipped the per-coldkey stake shares
(`SubtensorModule::AlphaV2`). The per-block basket flush
(`flush_pending_basket_deposits_block`) values and credits each queued root dividend
through the basket escrow coldkey's stake; without those rows the pallet re-queued every
credit (with a debug log only), no root dividend reached a basket, and the root-sells
scenario sold nothing: its price drops equalled the hold scenario. `serve` and `verify`
fetch the full state and were not affected, nor were the hold columns, the yields, the
current metrics and the 6-day backtest (hold scenario).

It showed up when the forecasts of all public implementations were compared at one
block: our one-shot `report` had zero 1-day root-sell drop on every subnet. `trace-root`
over 700 blocks from block 9635978 credited 0 α on the old lean state and 8,522 α (8,474 α
sold, 65.5 τ) on the full state; on the fixed lean state the trace is identical to the
full one, row for row. The scrape now keeps `AlphaV2` (+338 k keys, +17 s, +0.3 GB, see
Loading state), and each run counts the basket flushes that found queued root dividends
and those that credited any: 200 flushes without a credit log a warning, so a state
missing storage the flush reads cannot hide again.

## Known gaps

* The forecast is ~200,000 blocks' worth of the runtime's hooks: 75 minutes for a
  complete forecast with the default 30-block steps (Timings), 3.6 hours per block. A
  complete forecast every ~20 minutes comes from 4 overlapping runs, which costs 12
  cores; on a smaller machine set `DTAOSTATS_FORECAST_JOBS` lower and forecasts refresh
  less often.
* The 30-block steps move the root-sells columns of the few subnets whose price falls
  ~20 % a day by up to 3 points on the first day (Accuracy, "Time steps against
  per-block"); `DTAOSTATS_FORECAST_STEPS=1` is exact, at 2.8× the time.
* `est_yield_per_4week` differs most from the Python backend (Accuracy): the two model
  miners' sales differently.
* The takeover-simulation columns `TH` .. `underwater` use the Python backend's
  reconstruction of the original page's stylised model (arithmetic on the pool, not chain
  logic); the original's `F` and `gain*` columns are not reproduced by either backend.
* The root-sells scenario sells basket credits every 10 blocks rather than at each
  claim; real claims are user actions the chain does not schedule.
