# How the native backend calculates a block

The loop reads one finalized block, identified by its hash. Call that block H. The native binary
loads the storage values it needs into memory and runs subtensor's own next-block step. A separate
forecast starts from a finalized block B and advances the same network: one block at a time (the
exact engine), or k blocks per step (the fast engine, the loop's default; see the README's "Fast and
exact"). A file
written at H can carry an older forecast, so read its base block (`meta.sim_block`) before comparing
results.

## Why use the runtime and a small set of storage reads?

| Choice | Reason and consequence |
|---|---|
| Link the pinned runtime | Coinbase, epoch scheduling, pool swaps, rounding and fees follow subtensor's own code and production constants. Each release needs a matching binary. |
| Read selected storage at one hash | Reading pools, emission settings, pendings, clocks and prices lets the service start without copying the whole node. It repeats these reads for each block it follows. The two spec-497 recorded seeds hold 11,246 and 11,245 keys, keys recorded as absent included, and a forecast's gamma add-on read 27 more at golden block 2. |
| Run blocks in local memory | The forecast carries writes forward to the next simulated block. It uses a flat store and skips computing a per-block state root. Chain amounts use integer rao and the runtime's fixed-point prices and shares. |
| Keep the loop outside the runtime | Python handles node access, file publication and process restarts. Rust handles state transitions. After the first complete forecast, the loop keeps publishing new blocks while a forecast runs. |

The starting storage includes subnet totals and clocks. It leaves out the per-neuron hotkeys,
stakes, weights and last-update blocks needed to rebuild who earned a payment. A read of a key the
start did not include gets the storage item's default or absent value; `simulate --unseeded-log
<file>` lists such reads by item, and the loop does not ask for that list. This matters when an
epoch distributes or clears the alpha held for payout, an operation called a drain.

The replay commands are `step`, `dump`, `roundtrip`, `run` and `rawkeys`. To follow the chain and
forecast, the loop needs the binary's `version` and `simulate` commands.

## What "exact" covers

| Point in the block | What the file or comparison means |
|---|---|
| End of H | Each `sn<netuid>.observed` group describes the pool and subnet at H: raw chain values (rao amounts and fixed-point bits as decimal strings) and values derived from them. The emission terms of H+1 are the exception: `tao_emission`, `tao_emission_rao`, `etao`, the four `yield_per_*` keys, `emission_share`, `emission_share_bits`, `gate` and `gate_bits`, which the replay step computes and checks, null with a reason when it could not check them. |
| H+1 before epoch drains | Coinbase applies the gate, allocates emissions and accrues the pending amounts. This is an intermediate point inside the replay. |
| H+1 after drains | A due epoch can clear or distribute those pendings. A later balance alone cannot tell how much accrued earlier in that block. |
| H+1 after subtensor's block step | The replay's `next` balances include any epoch drain, basket flush, moving-price and root-proportion updates. `meta.native_drained` lists the subnets whose epoch drained at H+1 in the replay; their next `RootProp` depends on epoch inputs the starting state does not hold. |
| End of H+1 | The node now shows the finalized child state. Later initialization hooks, user transactions and idle work may have changed a pool since the replay's comparison point. |

The recorded comparison covers `SubnetTaoInEmission`, `SubnetExcessTao`, `SubnetAlphaInEmission`,
`SubnetAlphaOutEmission`, `SubnetProtocolAlpha` and the network-wide `EmissionGateBar`. The pending
counters are `PendingOwnerCut`, `PendingServerEmission`, `PendingValidatorEmission`,
`PendingRootAlphaDivs` and `PendingGammaEmission`. The moving price and root proportion complete
the 13.

For consecutive blocks the loop processes, the live meter compares the prediction made at H with
the values read at the end of H+1. There is no comparison for the first block processed, after a
gap, or when H+1's parent hash is not H's. A subnet matches when its 12 counters and the global gate
bar agree. The README gives its live result. A reading of the finalized child cannot recover an
intermediate balance overwritten later in that block, so a later hook or transaction can make a
correct prediction show as a mismatch, and the meter alone cannot tell which part of the block
changed a counter.

The two spec-497 recorded pairs are ordinary blocks: block 9,632,036 and block 9,631,888, each with
its child.
In the replay of each child block no epoch drained, the gate bar did not change (no gate refresh),
and the scheduler and encrypted-transaction queues were empty; the only events were balance
deposits and one issuance. So the pairs prove the 13 counters on ordinary blocks; they do not cover
an epoch drain or a gate refresh. The spec-498 pair, block 9,650,300, has no epoch drain either
(drained 0). The live meter's one-tempo run, on the spec-497 chain, covered epoch drains on 127 of
130 subnets and one gate block (the README gives its result).
The replay uses the parent's stored price feed and a fixed stand-in block author (a synthetic Aura
digest for slot H+1 and one stand-in authority), for the recorded pairs as for live blocks; it does
not read the real child's author.

## What the forecast assumes

The native forecast accepts the scenarios `none` (the binary's default), `root-basket`, `root` and
`root-miner`; another scenario name is refused with exit code 2. The loop's forecast runs `root`
(filed as `miners_hold`) and `root-miner` (filed as `miners_sell`). Under `none` nobody sells or claims: miners keep their alpha, and with the corrections on
the root share is held as alpha before it reaches a basket. The chain's own trades still run:
protocol buys, gamma conversion (which pays the pool fee) and queued clean-up work can still
change pool prices.

| Selling scenario | Assumption |
|---|---|
| `none` (available) | No discretionary root or miner sales during the horizon. |
| `root-basket` (available, off by default) | No sales either. At each drain of a subnet that has a `RootAlphaDividendsPerSubnet` record at the start block, the runtime's own `distribute_dividends_and_incentives` pays the drain's root alpha: each validator's take is staked and the rest is queued for its basket, which the chain's per-block flush deposits as a stake move to the escrow coldkey, with no pool trade. The one assumption beyond the runtime is the split: the chain derives it from each epoch; the forecast takes it from that record at the start block, in fixed proportions of each amount grossed up by the hotkey's take. A subnet with no record keeps its root alpha held. `meta.basket` gives the escrow alpha of the basket hotkeys and the queued deposits at the latest horizon, and the result files each subnet's cells under the key `root-basket` in place of `none`. The seed must hold the basket items (see below). |
| `root` (run by the loop as `miners_hold`) | At each drain, sell the whole root bucket that `none` holds (the drain's root alpha, with no validator take, plus any lot carried from that subnet's earlier drain) into the subnet's pool, as our Python backend's root mode does and as the root claim sells basket alpha: the runtime's own `swap_alpha_for_tao`, fee-free, at the swap's minimum price, in chunks of at most 1000 times the pool's alpha reserve. The TAO moves from the subnet account to the root subnet account, the protocol outflow and `SubnetRootSellTao` are recorded, and the root reserves are credited (`SubnetTAO`, `SubnetAlphaOut` and `TotalStake` of root); no hotkey's root stake changes. A `ReservesTooLow` failure writes the lot off (burned); any other failure rolls the sale back and carries the lot to the next drain. This is an upper bound on claims. Higher root reserves can change the next injection cap across the network. `meta.root_sell` gives the lots and the alpha sold, the TAO received (and per block), the lots written off and carried, and the carry errors; the cells are filed under the key `root`, and the loop files them as `miners_hold`. |
| `root-miner` (run by the loop as `miners_sell`) | Root sells as in `root`. Then, at the same drain, the miners' server alpha that is held (the server bucket less the withheld share), with any lot carried from the subnet's earlier drain, is sold into the subnet's pool as `remove_stake` sells it: one swap with the swap fee, at the swap's minimum price, for all miners of the subnet together. The TAO leaves the subnet to a stand-in miner account and is recorded as a TAO outflow; the block author's share of the alpha fee goes to the stand-in block author in the exact engine (sold for TAO); the fast engine starts no block and has no author, so it burns that share, as the chain does when a block has no author. Alpha the price limit leaves unsold, and any lot whose sale fails, is carried to the next drain. `--engine fast` runs `root`, `root-miner` and `none`, not `root-basket`. |

The site's one-day, one-week and four-week price drops and its net four-week yield assume the `root`
scenario at the default settings, as the site describes its model. As the shared format defines
them, they are `sim.miners_hold.<h>.price_drop_pct` at 7,200, 50,400 and 201,600 blocks and
`sim.miners_hold.201600.net_yield_pct` = `(100 + y) x (1 - d / 100) - 100`, with `y` the row's
observed four-week yield and `d` the four-week price drop; `sim.miners_sell.201600.est_yield_pct` is
the same with `miners_sell`'s drop. Selling all root alpha credited at every epoch is an upper
bound on claims. The site's four-week alpha yield is 28 times its opening day rate. The native
four-week `alpha_yield_pct` is a new measure of alpha drained over simulated epochs. The original
key `yield_4wpct` (the site's estimated four-week return) is filled from the forecast as the Python
program picks it: `est_yield_pct` of `miners_sell` with `ROOT_SELL=all` and `MINER_SELL=all` (the
defaults), `net_yield_pct` of `miners_hold` with `MINER_SELL=none`, and null with `ROOT_SELL=none`
(no scenario without a sale is run); `meta.model_pending` names it while some row has it null.

In the selling scenarios (`root` and `root-miner`), a failed sale rolls back and the unsold lot
carries to the next drain, except that root's lot is written off (burned) on a `ReservesTooLow`
failure.

**Prices and fees.** The forecast resubmits the starting TAO/USD feed value after each block step.
That keeps the feed fresh while the accepted price follows the runtime's gradual adjustment. A run
with a frozen feed keeps the starting record and timestamp; once it expires, gamma conversion can
fail. The file records the policy in `meta.oracle`. The loop has no setting to select a frozen
feed. With the feed maintained, a run refuses to start when the starting feed is missing or already
stale; a valid feed alone does not guarantee that a conversion succeeds. In the exact engine a fixed stand-in block
author receives fees when a fee transfer succeeds. The fast engine starts no block and has no
author, so the author's share of the miner sale's alpha fee is burned there.

**Parameters and calls.** The run holds the runtime and each subnet's settings at B, including its
own emission split, tempo, gate settings and burn-or-recycle policy. No user stakes, unstakes,
swaps, claims, registrations, weight submissions or gamma deposits arrive. No governance, sudo or
owner call is made, no new Drand pulse arrives, the oracle changes only as the chosen feed policy
says, and the runtime is not upgraded inside the horizon. Work that the chain's own code starts by
itself still runs as chain code, including any migration already in progress in storage.

**Work already in storage.** Each simulated block runs subtensor's start and idle hooks. Existing
epoch deferrals, queued dissolutions or registrations, and matured weight commits can run against
the state available. Idle work has the block weight left after initialization. The simulator leaves
out scheduled calls and encrypted transactions waiting for dispatch. A queue that is not empty at
the starting block limits what can be claimed about end-of-block fields. The model also leaves out
individual payee splits and new validator activity. Because the seed holds no neuron state, the
forecast does not model validators going inactive at the activity cutoff (the README's definitions
list gives the blocks at which they would).

## What happens at a simulated epoch

In the exact engine the runtime chooses the due subnets, including deferrals and priority for null
consensus. The fast engine drains each subnet once per step, at the last of its epoch blocks in the
step, by its tempo alone: no per-block cap, no deferral and no consensus priority. With
incomplete neuron state an epoch can see no earners, recycle the entire root allocation or reset
the miner-withholding ratio. The forecast makes the following adjustments to subnet totals. A
one-block verification replay runs without these adjustments.

| Amount | Forecast treatment |
|---|---|
| Miner incentives | Set aside accrued server alpha. At the drain, apply `MinerBurned` as it stood before this drain (its opening value until the first drain) to the server amount, round down, and recycle or burn it according to `RecycleOrBurn`. The remainder is held alpha. Then write `MinerBurned` as the chain's drain does: the withheld share over the server amount, rounded down. |
| Root dividends | Set aside the root pending every block. At each drain, the root amount that the epoch took goes to the root bucket and the chain's recycle of it (an epoch with no neuron state finds no root earner) is undone; the bucket is held alpha. So every positive root drain is held (under `root-basket`, a subnet with a record at the start block has it paid as described above). The forecast has no rule for a subnet that really has no eligible root earner, which the chain would recycle; the match of a recycle to a drain rests on equal amounts, not on its cause. Both are assumptions, and the no-earner rule is future work. |
| Validator dividends | The yield counts aggregate validator alpha drained after root's share. The amount an individual validator receives depends on the epoch's payouts. |
| Owner cut and gamma | The owner cut stays outstanding. The runtime attempts gamma conversion using the seeded arrears, limits, fees and feed. A failed conversion can leave alpha for a later epoch. |

For `alpha_yield_pct`, take the validator alpha drained during the horizon as a percentage of the
starting staked alpha base. The base is outstanding alpha less protocol holdings, burned alpha, the
pending emissions and unconverted gamma owed by the subnet at B. For `price_drop_pct`, the
percentage fall in pool spot price is `100 x (1 - final / opening)`; a fall is positive. For
example, `sn<netuid>.sim.miners_hold.7200.price_drop_pct` is the drop at 7,200 blocks. The horizon key is
the block count written as decimal text.

Under null consensus with no staked UID, a validator drain goes to miners. With zero total
dividends it can pay no one. With zero total incentive, validators can also receive the server
share. Counting drained validator alpha alone misses these payee-level effects. The basket recycle
check can also reject a correct block if the starting state contains basket entries. The loop's seed does
not read the basket queue, so a forecast starts with it empty. A seed that also reads the queue, the
basket and deferred maps, and the basket hotkeys' stake and share epochs by key (as `root-basket`
needs) lets the chain's own flush deposit the queued credits under `none` too, which moves the root
proportion, the drains and the yields slightly. The flush can also recycle a queued credit (one
whose hotkey is not on root and has no deferred rate). In the 7,200-block `none` run with the queue
seeded (an earlier build), `AlphaRecycled` ended 7.58 alpha higher on 16 subnets than without it; that total also
carries the knock-on changes in the drains, so it is not a count of recycled credits alone.
`DeferredBasketConversions` is not read: only claims, dissolution and hotkey swaps read it.

Under `root-basket` there is a one-block lag: the chain enqueues a root dividend inside the coinbase
and flushes in the same block (block_step.rs:21-25), but the harness pays the drain after the
block's hook, so each credit's first flush chance comes one block later. The extra
`distribute_dividends_and_incentives` call also writes `MinerBurned`, which the harness writes again
right after, and clears `AlphaDividendsPerSubnet[netuid]` (run_coinbase.rs, about line 898); this
is harmless on seeds without neuron state.

In a 720-block run from recorded state with the feed maintained (an earlier build), the runtime processed 263 epochs,
with 257 nonzero server drains and 257 nonzero root drains, and gamma converted 19 times.

## Publication, checkpoints and restarts

The loop catches up missed finalized blocks one by one, reading each at its own hash. If the gap
exceeds `CATCHUP_MAX_BLOCKS`, it reports the gap and resumes at the head. It writes each JSON file
in full before renaming it into place. While no complete forecast is carried (a cold start), the
block that starts the loop's forecast (`SIM_CMD` empty) waits for it, so the first file carries
every forecast cell. After that, block files never wait for a forecast run, only for the gamma
add-on read of a block that starts one.

At most one forecast run goes at a time, from the block where it starts. One run serves all
configured horizons. As it passes each horizon it saves a checkpoint, and it saves none once a
check has failed. Its end checks (drains against epochs, bucket conservation) come after the last checkpoint;
a run that fails them leaves no final result.

- The loop's forecast (`forecast.py`, both scenarios) writes no checkpoint: it is published only
  complete. The rest of this list applies to a `simulate` command given in `SIM_CMD`.
- At a cold start, with no complete result held, rows have no `sim` until the first checkpoint.
  Each horizon is then published from the running forecast's checkpoint in the next block file
  after it is reached (files already written are not changed); a horizon not reached yet has null
  cells with the reason "not reached yet".
- Once a complete result is held, it stays published until the next complete result replaces it.
  The checkpoints of later runs are not read, so a horizon never goes blank.
- When a run whose checkpoints were published fails, what was published before it is put back; at
  a cold start that means every cell null, with a reason naming the failed end checks.

Only a complete result is saved (`sim/latest.json` under `OUT_DIR`). A restart publishes it again if
it was made at the same `FORECAST_STEP` and is at most 7,200 blocks old. `meta.sim_block` is the starting block of the published forecast
and `meta.sim_age_blocks` is the file's block minus that starting block. Rows stop showing a
forecast more than 21,600 blocks old.

`SIM_MAX_SECONDS` bounds one forecast run: a run found still going after it is stopped and counts
as failed. After a failed run, the loop waits 60 s before starting
the next one. Further failures double the wait up to 1 h. A finished run resets the wait.

## When the latest file is stale

The loop sets `meta.stale` on the last good file in two cases. Its health check fails and the
process stays alive. `meta.stale_reason` gives the cause and `meta.stale_fix` the fix.

| Cause | What happens next |
|---|---|
| The node refuses access (HTTP 403 or 429). | The loop stops sending node requests. Restore access and restart the service to resume. |
| The binary's `version` answer is missing or broken. | No block is read. The loop asks the binary again at every poll and logs one recovery line when it gets a usable answer. |

A runtime spec change on the chain is not a stale case: the loop keeps writing files, each flagged
with `meta.native_spec_mismatch`, and logs one warning naming `tools/bump.sh` (see the README's
"Logs, and when something goes wrong").

For the release procedure, see [Update for new chain logic](../README.md#update-for-new-chain-logic).
