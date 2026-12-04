# dtaostats native

`dtaostats.json` and `dtaostats.csv` computed by the subtensor runtime itself: the
runtime of the deployed release is linked natively, loaded with chain state, and
stepped forward block by block to forecast prices and yields. It is exact (a built-in
self-check proves it bit for bit against the node's own execution path) and about
7.5 times faster than running that path.

## How it works

1. **The runtime, linked natively.** This crate is built inside a checkout of the
   subtensor release named in [`SUBTENSOR_TAG`](SUBTENSOR_TAG) (`v497` = spec 497), as one
   more workspace member (`support/*` is already a member glob). It compiles with the
   release's own `Cargo.lock`, `[patch]` sections and toolchain. No subtensor code is
   changed.
2. **State.** Loaded from your node (all of `SubtensorModule`, `Swap`, `AlphaAssets`,
   `Balances`, `System`, `Drand`, `Timestamp`: about 3.5 M keys) or from a try-runtime
   snapshot, for example subtensor's own nightly CI artifact. With `--follow`, every
   finalized block refreshes the per-subnet storage (pools, prices, emission state:
   about 32 k keys) in one RPC call, and the full state is reloaded every 24 hours.
3. **Current numbers** come from the runtime's storage types and getters: the swap
   pallet's spot price, emission shares after the emission gate, root's cut of the
   validator slot, the eTAO emission split, gamma shares, the dissolution rule and the
   pruning order. Pool what-ifs (τ locked, low price, equilibrium, dereg excess) use
   the Balancer curve with each pool's own weights.
4. **Forecasts** run `SubtensorModule::on_initialize` (coinbase, emission gate, chain
   buys, epochs with Yuma consensus, gamma conversions, basket flushes, moving prices)
   block by block with no extrinsics, for 1, 7 and 28 days, in two scenarios:
   - `hold`: nobody trades, only the chain acts. Gives the price drops and yields.
   - `sell`: at every epoch, miners sell what they earned and root dividends are sold.
     Gives `4w est`.

## Exact, and fast

A node runs this logic on a trie (every read walks trie nodes) and computes Balancer
exponents with 280-bit big-integer series. The simulation replaces both:

- **A flat in-memory store** ([`src/flat.rs`](dtaostats-native/src/flat.rs)): a hash index
  for reads, sorted keys for iteration, storage transactions, and forks that share the
  loaded state, so each scenario only pays for what it changes.
- **A fast path for the Balancer power function**
  ([`vendor/safe-bigmath`](vendor/safe-bigmath/VENDORED.md)): double-double arithmetic
  that returns `floor(scale · (n/d)^(a/b))` only when the value is at least 1e-6 from an
  integer (its error is below 1e-9), and otherwise defers to the original code. Results
  are bit-identical by construction; on 600,000 random swap-shaped inputs it answered
  93 % of calls about 900 times faster and differed on none.

`--self-check BLOCKS` proves the combination on real state. It runs the same blocks on
the node's path (trie storage, original math) and on this one, then compares digests
of the entire state:

```
$ dtaostats-native --snapshot mainnet.snap --self-check 720
node path (trie, exact math): 720 blocks in 53.1s, state digest b3f6ef9802bf3669…
fast path (flat, fast math):  720 blocks in 7.1s, state digest b3f6ef9802bf3669…
self-check passed: identical state after 720 blocks, 7.5x faster
```

That is about 10 ms per simulated block on one core.

## Run

### Docker

```sh
mkdir -p data cache
DTAOSTATS_UID=$(id -u) DTAOSTATS_GID=$(id -g) docker compose up -d --build
docker compose logs -f
```

The image builds on the official `rust` image and runs on `debian:bookworm-slim`. The
first build compiles the runtime natively, which takes a while. Point
`DTAOSTATS_NODE` at your node (default `ws://host.docker.internal:9944`, this machine).
`./data/dtaostats.json` and `./data/dtaostats.csv` are rewritten atomically every
finalized block; the frontend can serve that directory.

### Without Docker

Rust (subtensor's `rust-toolchain.toml` picks the version), a C compiler and `protoc`:

```sh
scripts/build.sh                                           # -> bin/dtaostats-native
bin/dtaostats-native --node ws://127.0.0.1:9944 --follow   # every block, until stopped
bin/dtaostats-native --node ws://127.0.0.1:9944            # one report, then exit
bin/dtaostats-native --snapshot mainnet.snap               # from a snapshot, no node
```

Subtensor's nightly mainnet snapshot (about 700 MB) is a convenient offline source:

```sh
id=$(gh api 'repos/opentensor/subtensor/actions/artifacts?name=try-runtime-snap-v0.10.1-mainnet&per_page=1' --jq '.artifacts[0].id')
gh api repos/opentensor/subtensor/actions/artifacts/$id/zip > snap.zip && unzip snap.zip
```

### Options

| option | env | default | |
|---|---|---|---|
| `--node` | `DTAOSTATS_NODE` | `ws://127.0.0.1:9944` | node RPC endpoint |
| `--snapshot` | `DTAOSTATS_SNAPSHOT` | | load a try-runtime snapshot instead of the node |
| `--cache` | `DTAOSTATS_CACHE` | | also save the fetched state as a snapshot |
| `--out` | `DTAOSTATS_OUT` | `data` | output directory |
| `--horizons` | `DTAOSTATS_HORIZONS` | `1,7,28` | forecast horizons in days |
| `--follow` | `DTAOSTATS_FOLLOW` | off | refresh every finalized block and re-run forecasts |
| `--forecast-every` | `DTAOSTATS_FORECAST_EVERY` | `30` | minutes between forecast starts |
| `--reload-hours` | `DTAOSTATS_RELOAD_HOURS` | `24` | hours between full state reloads |
| `--self-check` | | | prove the fast engine exact over this many blocks (needs `--snapshot`) |

Logging is `RUST_LOG` (default `info`): one line per written block, one per simulated
day of each scenario, and the reason for any failure. Node URLs are logged as scheme,
host and port only.

## Output

`dtaostats.json` keeps the shape of today's file (`time`, `block`, one `snNN` object
per subnet with the same 15 keys) and adds:

| field | meaning |
|---|---|
| `moving_price` | the EMA price that sets emission shares and the pruning order |
| `name`, `symbol` | the subnet's identity and token symbol |
| `alpha_staked`, `alpha_protocol`, `alpha_pending` | the parts of `alpha_held`: stake, protocol α bought by chain buys, α emitted but not yet paid out |
| `yield_day`, `yield_week`, `yield_4w`, `yield_year` | α paid to validators and nominators per α staked, simulated (`yield_year` = 365 × daily) |
| `drop_day`, `drop_week`, `drop_4w` | simulated price change, `hold` scenario (negative: the price rises) |
| `drop_4w_sell` | the same in the `sell` scenario |
| `net_yield_4w`, `est_yield_4w` | 4-week yield combined with `drop_4w` and `drop_4w_sell` |
| `emission_split` | the subnet's eTAO split (burn, recycle, owner, validator, miner), root's cut and gamma shares |
| `tao_emission`, `chain_buy_tao` | τ per block from the coinbase, and the last chain buy |
| `dereg_rank`, `dereg_unfavorable`, `immunity_left_blocks` | position in the pruning queue, whether pool α shares the payout at dissolution, immunity left |
| `summary` | network totals: emission, τ in pools and locked, chain buys, burned value per block |

`dtaostats.csv` has today's columns in their order, then the new ones. The takeover-model
columns (`TH` to `gain140000`) are left out: their definition is not public.

## Upgrading subtensor

1. Put the new release in `SUBTENSOR_TAG` (or `SUBTENSOR_TAG=v498 docker compose build`).
2. Run `scripts/build.sh`. If the release pins a different `safe-bigmath` revision, the
   build says so and links the unmodified crate (slower, still exact).
3. Run `--self-check` on a fresh snapshot.

The tool refuses to run against a chain whose spec version differs from the linked
runtime, and says which tag to build.

## Resources and limits

- About 6 GB of RAM at peak (the full state plus a fork per scenario), one core per
  scenario while forecasting.
- Simulated blocks carry no extrinsics: no trading (except the `sell` scenario), staking,
  weight setting or registrations.
- Between full reloads, per-neuron state (weights, bonds, stakes) can be up to a day old.
  It only changes how emission is shared among neurons, not the pools.

## Tests

```sh
cd .subtensor && SKIP_WASM_BUILD=1 cargo test --release -p dtaostats-native
```

Unit tests cover the flat store (transactions, iteration, forks, digests), the pool
math against closed forms and the output formats; `--self-check` covers the runtime
end to end.
