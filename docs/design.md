# Design

## Goal

Compute the dtaostats numbers natively and as close to the chain's own code
as possible, every block. Two engines share the same loaded state:

- the **runtime itself** - `pallet_subtensor`'s code compiled natively - for
  everything that has to be exact: the current state, the next block, the
  pool what-ifs, `--verify`, and (with `--exact`) whole projections run
  through `block_step` block by block;
- a **fast model** of the coinbase on inputs the runtime reads, for
  projections of every horizon within a second, so every block gets a full
  report.

## How

```
            ┌───────────── subtensor node (RPC) ─────────────┐
            │ state_getKeysPaged / state_queryStorageAt       │
            └───────────────────────▲─────────────────────────┘
                                    │ only the keys the runtime reads
┌──────────────┐  gaps  ┌───────────┴──────────┐  snapshot  ┌──────────────────────────┐
│ MemExt       │──────▶ │ state::discover      │──────────▶ │ every new block:         │
│ (externali-  │        │ plan of keys/prefixes│            │ current state, the next  │
│  ties, trace)│◀────── │ saved between runs   │            │ block, fast::project     │
└──────────────┘        └──────────────────────┘            └──────┬────────────┬──────┘
                                                                   │            │ --exact: newest snapshot
                                                                   │   ┌────────▼─────────────────┐
                                                                   │   │ project::work, 2 threads: │
                                                                   │   │ Pallet::block_step() per  │
                                                                   │   │ block; each horizon       │
                                                                   │   └────────┬─────────────────┘
                                                          ┌────────▼────────────▼────────┐
                                                          │ report: schema 2 JSON,        │
                                                          │ fast columns + "exact"        │
                                                          └───────────────────────────────┘
```

1. **Externalities.** Runtime code reads storage through `sp_io`, which calls
   the `Externalities` set for the thread. `MemExt` (src/ext.rs) is a hash
   map (with an ordered key index for iteration) under nested transaction
   layers (the pallets use storage layers)
   and SCALE `append`. It records two kinds of gaps: a read of a key that is
   neither loaded nor known to be absent, and the start of an iteration over
   a prefix that is not fully loaded (frame iterators call
   `next_storage_key(prefix)` first, so a `next_storage_key` call on a key
   that does not exist is an iteration start).

2. **Discovery.** `state::discover` loads the saved plan, runs `sim::probe`,
   fetches the gaps and repeats until there are none (at most 12 rounds,
   each well under a second once the bulk is loaded). The probe forces every
   subnet's epoch in the same block (normally they are spread over their
   tempos) and crosses an emission-gate update, so a few blocks touch nearly
   everything a four-week run will. The plan (keys and prefixes) is saved
   after every round, so the next run starts complete.

   Loading is shaped for public nodes, which budget storage scans (JSON-RPC
   error -32004 "RPC work limit exceeded") and rate-limit requests (HTTP
   429): values are read 1000 keys per call, eight calls per request; when a
   storage item is iterated under many prefixes (`Weights`, `Keys`, `Bonds`
   of every subnet) the whole item is listed instead, which takes ~70 calls
   for what would otherwise be ~800 scans; refused calls are queued again
   after the delay the node asks for, with fewer calls per request.

   On mainnet (block 9.63M) the per-block plan comes to ~27k entries,
   learned from nothing in six probe rounds and loaded in a few seconds from
   the public endpoint.

   Two refinements keep it small and exact:

   - *Skipped walks.* `block_step` pages through all of `AlphaV2`
     (~350k entries) to maintain the root claimant index, an index for
     extrinsics that touches no pool, price or emission. Walks of that map
     (from its bare prefix or from its saved cursor) are answered with "no
     further key" instead of loading it; reads and partial iterations of
     `AlphaV2` are loaded normally. The list is `sim::skipped_walks`.
   - *A second plan for long runs.* A four-week run reaches state that one
     block does not: every subnet's epoch inputs (~30k UIDs), and the
     root-dividend basket flush, which visits one queued hotkey per block
     (~5.5k of them) and values its basket - ~300k more entries. Loading
     those on every block would triple each update, so long runs keep their
     own plan (`projection-plan.json`), loaded once at the start of each
     run. Before a run, `sim::horizon_probe` runs every epoch and flushes
     the whole basket queue at once on a throwaway copy, and loads what that
     reads. Day one then runs without the node; if it still read anything not
     loaded (a few entries, typically), that is learned, loaded into the same
     snapshot, and day one runs again with the node attached from the start,
     so any further read is fetched on the spot at the snapshot's block and
     the run stays exact. Public nodes keep a block's state for less than an
     hour; if it is gone by then, the run starts over from a newer snapshot.
     Drand pulses for rounds after the snapshot's last one are not missing
     state but not yet published: commits waiting for them stay unrevealed.

3. **Current state, every block.** For each new finalized block the
   snapshot is loaded, the runtime runs one block (the next block's
   emissions: τ/day, chain buys) without its epochs and basket flush -
   coinbase runs before both in `block_step`, so nothing reported depends on
   them, and their state (every UID of every subnet, a different basket
   every block) stays out of the per-block load; `--verify` and the
   projections run the whole block. The report's own reads
   run through the runtime too: prices from the swap pallet, τ locked and the low price by
   executing the sale in a storage transaction that is rolled back, the next
   subnet to prune from `get_network_to_prune`. This takes seconds (most of
   it loading state), so the current columns are always fresh.

4. **Fast projections, every block.** `fast::Inputs::read` reads what the
   model needs through the runtime at the snapshot - which subnets emit
   (`get_subnets_to_emit_to`), emission weights, pools and balancer
   reservoirs, moving and fast prices, the gate, the epoch schedule, gamma
   routes - and `fast::project` steps both scenarios through every horizon
   (default 20 blocks per step) in about a second. The model follows
   `block_step`'s coinbase step by step (see the module comment): halving,
   shares through the Hill gate, capped injection and chain buys,
   price-neutral injection with reservoirs, the alpha-out split and its
   recycling, moving prices on the runtime's fixed-point grid. Gamma converts
   at each source's epoch, within the runtime's 2% sale floor and purchase
   ceiling around the fast moving prices, on routes the runtime can credit.
   It is the Python backend's model (the two agree to 0.001 percentage
   points at the same block) with the runtime's gamma limits.

5. **Exact projections (`--exact`).** Two worker threads (`miners_hold`,
   which after every block sells root's dividends through the runtime's own
   `swap_alpha_for_tao`, and `miners_sell`, which sells the miners' liquid
   incentive with them) call `pallet_subtensor::Pallet::block_step()` - the
   body of the pallet's `on_initialize` - for every block, with the block
   number set and events reset each block. Each horizon is published the
   moment it is reached, labelled with the block the run started from
   (`simulation.exact`); then the worker starts over from the newest
   snapshot. They show how far the fast model is from the runtime.

6. **Report.** The current state, the next block's emissions and both kinds
   of projections become the same schema 2 document the Python backend
   writes, so the frontend shows either: fast projections in the usual
   columns, exact ones under `exact` per subnet. It is rewritten on every
   new block and whenever an exact horizon lands.

## Cost, and why exact projections lag

Running the real `block_step` is exact but not free. Measured on mainnet
(block 9.63M, 131 subnets, one core of a busy machine):

| part of `block_step` | per block |
|---|---|
| coinbase without epochs (shares, gate, injection, chain buys) | ~20 ms |
| epochs (~0.36 per block, 120-220 ms each, Yuma on up to 256 UIDs) | ~55 ms |
| root-dividend basket flush (one hotkey per block, NAV of its basket) | 5-45 ms |
| moving prices, CRV3 reveals, registration prices, root proportion | ~10 ms |

Most of it is the runtime's own arithmetic: the swap pallet's balancer
prices with arbitrary-precision `exp`/`ln` (`safe_bigmath`), fixed-point
epochs, SCALE decoding. A simulated day takes minutes and four weeks take
hours, so exact projections trail the current state; the report does not
wait for them - the fast model fills the columns every block. What this tool does to keep its own share small:

- `MemExt` answers point reads from a hash map with a cheap hash (storage
  keys are hashes already), and keeps one set of known-absent keys and one
  of complete prefixes, so a read of an absent key is one or two lookups;
- jemalloc instead of the system allocator (the runtime allocates heavily;
  the subtensor node offers jemalloc for the same reason);
- a no-op `tracing` subscriber: without one, every `sp_io` storage call's
  span is forwarded to `log`;
- nothing that does not touch the numbers is loaded or walked (*Skipped
  walks*).

Nothing in the projected numbers is approximated to make it faster: no
skipped epochs (epochs recycle owner incentive, which changes alpha
issuance, root proportion and so chain buys) and no skipped basket flush
(it recycles alpha too).

## Cross-check with the Python backend

The Python backend models the same runtime with its own formulas. At the
same block both report identical current state: prices, pools, held and
protocol alpha, τ locked, low and liquidation prices, root proportion and
miner burn agree to ~1e-11 (float formatting), chain buys to within 1 rao,
dereg markers and the next subnet to prune exactly. Two independent
implementations agreeing is a good sign for both.

## Why this shape

- **Exact by construction.** There is no formula to keep in sync: a runtime
  change is picked up by building against the new release. `--verify`
  checks it: the per-block emission views of the next block (TAO and alpha
  injected, chain buys, alpha emitted, moving prices, the gate bar) must
  equal the chain's, value for value.
- **Easy to keep up with subtensor.** Nothing in subtensor is modified: the
  crate is dropped into `support/` of a checkout, where the workspace already
  picks it up, and `subtensor.version` names the release. Upgrading is
  changing that line; the code only uses public pallet functions and storage
  items (`block_step`, `swap_alpha_for_tao`, `get_network_to_prune`, ...).
- **Light on the node.** Only what the runtime reads is fetched, in batched
  calls: ~27k entries per update, ~450k for a projection run, out of the
  chain's millions.
  There is no full-state snapshot to scrape (30-40 minutes for mainnet
  according to subtensor's own CI).
- **Fresh where it can be.** The current state is reported on every block;
  projections are published horizon by horizon as the runtime reaches them,
  each labelled with its starting block.

## What `block_step` covers and what it does not

Covered (runtime code): TAO block emission, emission shares and the gate,
alpha emission and halving, injection and balancer weights, chain buys,
the alpha-out split by emission weights, epochs (Yuma or Null) with all
their recycling and burning, owner cut, root dividends to baskets,
gamma conversions, moving prices, root proportion.

Not run: other pallets' hooks (no effect on pools), extrinsics (no user
trading is the premise; root stakers' claims and, in `miners_sell`, miners'
sales are the exceptions, made through the runtime's own swap),
`on_idle` subnet dissolution, new subnet registrations, the drand pulses
for commit-reveal weights (not fetched: weights stay as they are) and the
root claimant index walk (see *Skipped walks*). The oracle's feeds and the
validators' weight setting are kept going on purpose (next section).

## Not a void: the actors that keep acting

Running `block_step` with no extrinsics at all is the chain in a void, and
two things then die that change the numbers:

1. **The TAO/USD oracle.** Its feed arrives by extrinsic. A gamma mint
   needs a feed at most 300 blocks old (`TAO_USD_PRICE_MAX_AGE`), so after
   an hour every gamma conversion fails (`TaoUsdPriceUnavailable`) and the
   source subnets' alpha is no longer sold. On chain the oracle feeds
   continuously: the unconverted gamma backlog is empty.
2. **Weight setting.** Validators set weights by extrinsic too. Without it
   they all pass the activity cutoff within about a day, and epochs then
   pay incentive differently. That moves the owners' `MinerBurned`, which
   scales the emission shares: a subnet whose owner withholds 100 % of
   miner incentive (and so gets no TAO emission) starts receiving emission
   in a void run, which is an artifact, not a forecast.

What the exact runs do instead (`sim::Actors`, only for projections; the
next-block report and `--verify` run the chain untouched):

| actor | what it keeps doing | trade-off |
|---|---|---|
| TAO/USD oracle | feeds its last price every 100 blocks, through the runtime's own `do_feed_tao_usd_price` | TAO/USD is held constant; inside `block_step` it only values the gamma credited (and its minimum-amount check), never the alpha sold |
| validators and other active neurons | keep their cadence: before each epoch of their subnet, `LastUpdate` of every neuron active at the snapshot moves on by the blocks elapsed; their weights stay as they are | weights are held constant, and commit-reveal commits are not revealed (drand pulses after the snapshot do not exist yet), which is what "nobody changes anything" means |

Alternatives considered: feeding a TAO/USD trend (speculation, and it does
not change alpha amounts); patching the oracle's age check (would modify
the runtime, against the premise of this tool); submitting real
`set_weights` extrinsics (needs signatures and the commit-reveal flow for
the same effect on epochs as keeping `LastUpdate` fresh); leaving the void
(numbers that describe a chain nobody runs).

Owners change nothing (burn, weights, gamma shares, emission split), no
subnets register or dissolve, root stakers claim and sell their dividends
as they accrue (both scenarios), and miners either hold (`miners_hold`) or
sell (`miners_sell`) their incentive. The
fast model makes the same assumptions implicitly: `MinerBurned` and the
emission weights stay as they are, and gamma converts within the runtime's
limits.
