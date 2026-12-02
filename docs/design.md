# How the native backend calculates a block

The loop reads one finalized block, identified by its hash. Call that block H. The native binary
loads the storage values it needs into memory and runs subtensor's own next-block step. A separate
forecast starts from a finalized block B and advances the same network one block at a time. A file
written at H can carry an older forecast, so read its base block (`meta.sim_block`) before comparing
results.

## Why use the runtime and a small set of storage reads?

| Choice | Reason and consequence |
|---|---|
| Link the pinned runtime | Coinbase, epoch scheduling, pool swaps, rounding and fees follow subtensor's own code and production constants. Each release needs a matching binary. |
| Read selected storage at one hash | Reading pools, emission settings, pendings, clocks and prices lets the service start without copying the whole node. It repeats these reads for each block it follows. The distinct key count for a cold start is @SEED_KEYS@. |
| Run blocks in local memory | The forecast carries writes forward to the next simulated block. It uses a flat store and skips computing a per-block state root. Chain amounts use integer rao and the runtime's fixed-point prices and shares. |
| Keep the loop outside the runtime | Python handles node access, file publication and process restarts. Rust handles state transitions. The loop keeps publishing new blocks while a forecast works through its horizons. |

The starting storage includes subnet totals and clocks. It leaves out the per-neuron hotkeys,
stakes, weights and last-update blocks needed to rebuild who earned a payment. A read of a key the
start did not include gets the storage item's default or absent value and is logged by item. This
matters when an epoch distributes or clears the alpha held for payout, an operation called a drain.

The replay commands are `step`, `dump`, `roundtrip`, `run` and `rawkeys`. To follow the chain and
forecast, the loop needs the binary's `version` and `simulate` commands.

## What "exact" covers

| Point in the block | What the file or comparison means |
|---|---|
| End of H | Each `sn<netuid>.observed` group describes the pool and subnet at H. Raw rao amounts and fixed-point bits are decimal strings. |
| H+1 before epoch drains | Coinbase applies the gate, allocates emissions and accrues the pending amounts. This is an intermediate point inside the replay. |
| H+1 after drains | A due epoch can clear or distribute those pendings. A later balance alone cannot tell how much accrued earlier in that block. |
| H+1 after subtensor's block step | The replay's `next` balances include any epoch drain, basket flush, moving-price and root-proportion updates. `meta.native_drained` lists the subnets whose epoch drained at H+1 in the replay; their next `RootProp` depends on epoch inputs the starting state does not hold. |
| End of H+1 | The node now shows the finalized child state. Later initialization hooks, user transactions and idle work may have changed a pool since the replay's comparison point. |

The recorded comparison covers `SubnetTaoInEmission`, `SubnetExcessTao`, `SubnetAlphaInEmission`,
`SubnetAlphaOutEmission`, `SubnetProtocolAlpha` and the network-wide `EmissionGateBar`. The pending
counters are `PendingOwnerCut`, `PendingServerEmission`, `PendingValidatorEmission`,
`PendingRootAlphaDivs` and `PendingGammaEmission`. The moving price and root proportion complete
the 13.

The live meter compares the prediction made at H with the values read at the end of H+1. A subnet
matches when its 12 counters and the global gate bar agree. The README gives its live result. A
reading of the finalized child cannot recover an intermediate balance overwritten later in that
block.

Both recorded pairs are ordinary blocks: block 9,632,036 and block 9,631,888, each with its child.
In the replay of each child block no epoch drained, the gate bar did not change (no gate refresh),
no gamma conversion ran, and the scheduler and encrypted-transaction queues were empty; the only
events were balance deposits and one issuance. So the pairs prove the 13 counters on ordinary
blocks; an epoch drain, a gate refresh and a gamma conversion are checked only by the live meter.
A historical pair uses the parent's stored price feed and the real author from
the child's header for fee settlement.

## What the forecast assumes

The native forecast accepts only the scenario `none`; another scenario name is refused with exit
code 2. Under `none`, root dividends stay in baskets until claimed and miners keep their alpha. The
forecast assumes no claims. Protocol buys, gamma conversion, fee settlement and queued subtensor
work can still change pool prices.

| Selling scenario | Assumption |
|---|---|
| `none` (available) | No discretionary root or miner sales during the horizon. |
| `root` (planned) | After each subnet's epoch, sell all root alpha credited there in that epoch. Use the fee-free claim path in permitted chunks and credit the TAO to root reserves. This is an upper bound on claims. Higher root reserves can change the next injection cap across the network. |
| `root_miner` (planned) | Add a sale of each miner's liquid pay at the same epoch. Collateral stays locked. The miner sale pays the pool fee and the miner receives the TAO. |

The site's one-day, one-week and four-week price drops and its net four-week yield assume the
`root` scenario. Selling all root alpha credited at every epoch is an upper bound on claims. The
native `none` scenario leaves those dividends in baskets, so its price drop should be smaller. The
site's four-week alpha yield is 28 times its opening day rate. The native four-week
`alpha_yield_pct` is a new measure of alpha drained over simulated epochs. The site's estimated
four-week return (`yield_4wpct`) also assumes miner sales. The file leaves that original key null
(`meta.model_pending` names it).

In the planned selling scenarios, a failed sale rolls back and the unsold lot carries to the next
epoch.

**Prices and fees.** The forecast resubmits the starting TAO/USD feed value after each block step.
That keeps the feed fresh while the accepted price follows the runtime's gradual adjustment. A run
with a frozen feed keeps the starting record and timestamp; once it expires, gamma conversion can
fail. The file records the policy in `meta.oracle`. The loop has no setting to select a frozen
feed. A missing or expired starting feed does not establish a successful conversion. A fixed
stand-in block author receives fees in the forecast. This matters because the runtime can burn fees
when there is no author.

**Parameters and calls.** The run holds the runtime and each subnet's settings at B, including its
own emission split, tempo, gate settings and burn-or-recycle policy. No user stakes, unstakes,
swaps, claims, registrations, weight submissions or gamma deposits arrive. There are no governance,
sudo or owner changes, new Drand pulses, oracle changes beyond the chosen feed policy, or upgrades
and migrations inside the horizon.

**Work already in storage.** Each simulated block runs subtensor's start and idle hooks. Existing
epoch deferrals, queued dissolutions or registrations, and matured weight commits can run against
the state available. Idle work has the block weight left after initialization. The simulator leaves
out scheduled calls and encrypted transactions waiting for dispatch. A queue that is not empty at
the starting block limits what can be claimed about end-of-block fields. The model also leaves out
individual payee splits and new validator activity. It assumes validators keep setting weights
often enough to remain active.

## What happens at a simulated epoch

The runtime chooses the due subnets, including deferrals and priority for null consensus. With
incomplete neuron state an epoch can see no earners, recycle the entire root allocation or reset
the miner-withholding ratio. The forecast makes the following adjustments to subnet totals. A
one-block verification replay runs without these adjustments.

| Amount | Forecast treatment |
|---|---|
| Miner incentives | Set aside accrued server alpha. At the drain, hold `MinerBurned` at its opening value. Apply that fraction to the server amount, round down, and recycle or burn it according to `RecycleOrBurn`. The remainder is held alpha. |
| Root dividends | Set aside the root pending so an empty neuron set cannot force a recycle. Under `none`, assume a subnet with a positive opening root share has an eligible earner and holds the alpha. If a recorded drain indicates it had no earner, assume it recycles its whole root allocation. Other paths can recycle the same amount. Both the attribution and the treatment of later drains are assumptions. |
| Validator dividends | The yield counts aggregate validator alpha drained after root's share. The amount an individual validator receives depends on the epoch's payouts. |
| Owner cut and gamma | The owner cut stays outstanding. The runtime attempts gamma conversion using the seeded arrears, limits, fees and feed. A failed conversion can leave alpha for a later epoch. |

For `alpha_yield_pct`, take the validator alpha drained during the horizon as a percentage of the
starting staked alpha base. The base is outstanding alpha less protocol holdings, burned alpha, the
pending emissions and unconverted gamma owed by the subnet at B. For `price_drop_pct`, the
percentage fall in pool spot price is `100 x (1 - final / opening)`; a fall is positive. For
example, `sn<netuid>.sim.none.7200.price_drop_pct` is the drop at 7,200 blocks. The horizon key is
the block count written as decimal text.

Under null consensus with no staked UID, a validator drain goes to miners. With zero total
dividends it can pay no one. With zero total incentive, validators can also receive the server
share. Counting drained validator alpha alone misses these payee-level effects. The basket recycle
check can also reject a correct block if the starting state contains basket entries. No starting
state carries basket entries today.

In a 720-block run from recorded state, the runtime processed 263 epochs, with 257 nonzero server
drains and 257 nonzero root drains. Gamma converted 19 times with the feed maintained and 3 times
with it frozen. Repeating the same inputs with the same binary reproduced the result except for
the elapsed time in `meta.sim_s`.

## Publication, checkpoints and restarts

The loop catches up missed finalized blocks one by one, reading each at its own hash. If the gap
exceeds `CATCHUP_MAX_BLOCKS`, it reports the gap and resumes at the head. It writes each JSON file
in full before renaming it into place. Block files never wait for a forecast.

At most one forecast run goes at a time, from the newest block. One run serves all configured
horizons. As it passes each horizon it saves a checkpoint, and it saves none once a check has
failed. Its end checks (drains against epochs, bucket conservation) come after the last checkpoint;
a run that fails them leaves no final result.

- At a cold start, with no complete result held, each horizon is published from the running
  forecast's checkpoint as soon as it is reached; a horizon not reached yet has null cells with the
  reason "not reached yet".
- Once a complete result is held, it stays published until the next complete result replaces it.
  The checkpoints of later runs are not read, so a horizon never goes blank.
- When a run whose checkpoints were published fails, what was published before it is put back; at
  a cold start that means every cell null, with a reason naming the failed end checks.

Only a complete result is saved (`sim/latest.json` under `OUT_DIR`). A restart publishes it again if
it is at most 7,200 blocks old. `meta.sim_block` is the starting block of the published forecast
and `meta.sim_age_blocks` is the file's block minus that starting block. Rows stop showing a
forecast more than 21,600 blocks old.

`SIM_MAX_SECONDS` bounds one forecast run. After a failed run, the loop waits 60 s before starting
the next one. Further failures double the wait up to 1 h. A finished run resets the wait.

## When the latest file is stale

The loop sets `meta.stale` on the last good file in three cases. Its health check fails and the
process stays alive. `meta.stale_reason` gives the cause and `meta.stale_fix` the fix.

| Cause | What happens next |
|---|---|
| The node refuses access (HTTP 403 or 429). | The loop stops sending node requests. Restore access and restart the service to resume. |
| The chain's runtime spec version differs from the binary's. | The loop stops writing block files and starting forecasts, logs one error naming `tools/bump.sh` and checks again at each new finalized head. It resumes once the versions agree. |
| The binary's `version` answer is missing or broken. | No block is read. The loop asks the binary again at every poll and logs one recovery line when it gets a usable answer. |

For the release procedure, see [Moving to a new subtensor release](../README.md#moving-to-a-new-subtensor-release).
