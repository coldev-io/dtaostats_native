# When root dividends reach the market (v497)

Per-block trace of the runtime's root-dividend pipeline over 2160 simulated blocks
(6 hours) from finney block 9631100, root-sells scenario. Every simulated block runs the
chain's hooks. Validators keep their weights. Each basket credit is taken out of the
escrow stake as it lands and sold every 10 blocks.

Reproduce (prints the per-block CSV; the file next to this one sums it per 60 blocks):

```sh
dtaostats-native trace-root --snapshot data/finney-9631100-full.snap --blocks 2160   # all subnets
dtaostats-native trace-root --snapshot data/finney-9631100-full.snap --blocks 2160 --netuid 1
```

## Pipeline

1. **Accrual.** Every block, `run_coinbase` adds each subnet's root alpha dividend to
   `PendingRootAlphaDivs`. That is `accrued_*` in the trace.
2. **Epoch.** At the subnet's epoch the pending amount is drained (`to_queue_alpha`). The
   validator take goes to the validator's own stake and is not sold. The rest is
   queued per validator hotkey in `PendingBasketDeposits` (`enqueue_root_dividend`).
3. **Basket flush.** Every block `flush_pending_basket_deposits_block` credits the
   deposits of one validator hotkey, across all its subnets, to the beta basket. The
   hotkey is chosen by a cursor over `PendingBasketFlushCursor`. A credit that the basket's
   dividend price check rejects is recycled. Credited alpha is `credited_*`.
4. **Sale.** In this scenario, credited alpha is sold (`sold_*`).

## Result, all subnets

| window | accrued (τ value) | credited = sold (τ value) | sold / accrued | basket queue at end |
| --- | --- | --- | --- | --- |
| 360 blocks | 41.5 τ | 29.8 τ | 0.72 | |
| 720 blocks | 83.0 τ | 57.3 τ | 0.69 | |
| 1440 blocks | 165.5 τ | 118.1 τ | 0.71 | |
| 2160 blocks | 247.7 τ | 176.7 τ | 0.71 | 7,773 α (2,258 α at the start) |

The accrual rate is 0.1147 τ per block. This matches `root_selling_per_block` (0.1158 τ),
which is the spot value of one block of root dividends.

Of the alpha drained at epochs (31,317 α), the baskets were credited with 22,759 α
(73 %), the queue grew by 5,515 α (18 %), and the remaining 9 % went to validator takes
or was recycled.

So within a day the chain puts about 70 % of the accrued root dividends on the market,
not 100 %. A model that sells each block's root dividend at accrual sells about
1.4× as much alpha in the first day, and its 1-day price drop is larger.

`price_drop_one_day`, native 1-day run against the Python backend from the same block
9631100 (128 subnets, median ratio native / Python, p10-p90 in brackets):

| Python backend version | root dividends sold | median ratio |
| --- | --- | --- |
| fb01466 | at accrual | 0.758 (0.733-1.074) |
| 0c19b22 (epoch drain, take withheld, basket flush rate, 2 % price check) | as the chain credits them | 0.842 (0.798-1.053) |

The Python backend's own change moved its drop by a median 0.925×. `yield_per_day` agrees
in both cases (median ratio 1.000).

The flush serves one hotkey per block. With more queued hotkeys than blocks per
cycle, the queue is a growing backlog over these 6 hours.

Per-60-block sums: [root-dividend-timing.csv](root-dividend-timing.csv). Alpha columns
add up alpha of different subnets; the `_tao` columns are the comparable ones.
