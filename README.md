# dtaostats native backend

The Python loop follows your Bittensor node and writes subnet statistics at each finalized block. A Rust binary runs subtensor's spec 497 runtime to calculate the next block's emissions and forecast subnet yield and pool prices. The JSON uses the same keys as the Python backend, so the same page can read either file.

From this repository on the machine running your subtensor node, run

```sh
docker compose up
```

The measured cold build took 12.5 min with the network available. The clean-machine timing for the plain command above is pending (@COLD_BUILD_JUDGE_MIN@ min). After startup, the loop writes the first finalized block it reads. That took 0.31 s on loopback with stand-in binaries. The first-file timing with the real binary is pending (@FIRST_OUTPUT_S@ s).

Inside the container, read `/data/dtaostats.json` for the latest block or `/data/blocks/dtaostats-<block>.json` for a particular block. On the Docker host, `docker volume inspect coldev-p3_data` shows the volume's `Mountpoint`. @HOST_PATH_CONFIRMED@ The same files are under that directory as `dtaostats.json` and `blocks/dtaostats-<block>.json`. The loop renames each completed file into place.

`next` comes from running the runtime's own block-start code on the finalized state. Its 13 counters matched the chain exactly on two recorded block pairs. `sim.none` forecasts later blocks without root or miner sales. Block files appear before the forecast finishes. Once a forecast is present, cells remain null until it reaches their horizon. [Design, assumptions and restart behavior](docs/design.md)

## Configuration

The loop reads these environment variables at startup. Compose passes through `NODE_URL`, `REQUEST_SPACING`, `RETENTION_BLOCKS`, `HORIZONS` and `POLL_SECONDS` from the shell. To override another loop setting in the container, add it to the service's `environment` in `docker-compose.yml`.

| Variable | Loop default | Meaning |
|---|---|---|
| `NODE_URL` | `http://127.0.0.1:9944` | Node's HTTP or HTTPS RPC address. Compose uses the host network, so loopback reaches the host's node. |
| `REQUEST_SPACING` | `0` | Minimum seconds between HTTP posts. The listed public Finney entrypoint and archive host have a floor of 2.0 s. |
| `RETENTION_BLOCKS` | `7200` | Keep this many block-numbered JSON files and remove older ones. |
| `HORIZONS` | `7200,50400,201600` | Forecast checkpoints in blocks, by default 1 day, 1 week and 4 weeks. Supply positive integers in strictly increasing order. |
| `OUT_DIR` | `/data` | Directory for output and temporary files. |
| `BIN` | `/usr/local/bin/dtaostats-native-s3` | Path to the native binary. The image sets it to `/app/bin/dtaostats-native-s3`. |
| `SIM_CMD` | empty | An empty value runs `<BIN> simulate`. Set `off` to skip forecasts and their node reads, or supply a command prefix. |
| `SIM_MAX_SECONDS` | `21600` | Wall-clock limit per forecast. A timeout counts as a failed run. |
| `POLL_SECONDS` | `3` | Seconds between polls of the finalized head. |
| `MAX_CALLS_PER_BLOCK` | `10` | HTTP post limit for a block. Reaching the limit skips the block. |
| `CATCHUP_MAX_BLOCKS` | `100` | Read intervening blocks in order if the head is within this distance. Beyond it, warn and jump to the head. Zero always jumps. |
| `BATCH_REQUESTS` | `32` | Maximum JSON-RPC requests grouped into one HTTP post. |
| `LOG_LEVEL` | `INFO` | `DEBUG`, `INFO`, `WARN` or `ERROR`. |
| `MAX_BLOCKS` | `0` | Stop after writing this many blocks. Zero is unlimited. |
| `MAX_CALLS` | `0` | Total HTTP post budget. Stop before sending a post beyond the budget. Zero is unlimited. |

When invoking the loop directly, `--max-blocks`, `--max-calls` and `--no-sim` take precedence over the environment. `CARGO_JOBS` is a separate Compose build argument that limits parallel compilation.

## Resources and node use

The node measurements used an in-process stand-in serving storage from recorded block pair 2. A post is an HTTP round trip and can carry several JSON-RPC requests. Up and down count bytes sent and received by the loop.

| Operation | Measured use | How measured |
|---|---|---|
| Steady block | 3 posts, 34 requests. 895,754 B up and 1,131,265 B down (about 2.03 MB). | One block after the loop had reached the head. |
| First block or head after a jump | 3 posts, 33 requests | Counted while reading the new head. |
| Missed block within the catch-up limit | 2 posts, 32–33 requests | Counted for each historical block read at its own hash. |
| Block that starts a forecast | 4 posts, 34 requests. An extra 4,599 B up and 4,747 B down. | Compared with the steady-block read. |
| Poll with no new block | 1 post, 70 B up and 102 B down | Polled the same finalized head. |
| Startup to first file | 0.31 s | Started the loop with stand-in binaries and a loopback node. |
| Time per block | Median 0.349 s, maximum 0.411 s | Timed the loop following the stand-in. Real-node response latency is excluded. |
| Block files and retention | 242,804–242,855 B per file. About 1.75 GB for 7,200 files. | Measured JSON sizes, then applied the default retention count. |
| Loop memory | 35.9 MiB | Measured while following blocks with the forecast off. |
| Cold build | 752 s, including 8.0 min compiling dependencies. About 0.9 GB downloaded. Runtime image 186 MB. | Timed the first networked build and measured its download and resulting image. |
| Cached rebuild | 8 s | Rebuilt offline with the dependency layer still cached. |
| Forecast speed | 720 blocks in 19.2–19.6 s, about 27 ms per block on one core | Timed the native binary on recorded chain state. An earlier 3,600-block run with a frozen price feed had a median of 27.8 ms per block. |
| Forecast memory | Peak 16.6 MB | Measured over the 720-block run. Full-horizon measurement pending (@RSS_SIM@ MB). |
| Time to each default horizon | Day @SIM_1D_MIN@ min, week @SIM_1W_MIN@ min, four weeks @SIM_4W_MIN@ min | Elapsed time from one forecast start to each checkpoint. Full-horizon timings are pending. |

Compose limits the service to 4 CPUs and `2g` of memory. The in-memory `/tmp` can use up to `256m` of that limit. The service runs as a non-root user with a read-only root filesystem. The health check has a 10-minute start period and fails if the latest file is missing, older than 300 s or marked stale.

## Why our numbers differ

Each forecast belongs to one subnet row. In the paths below, `<horizon>` is a block count written as a decimal key, such as `7200`.

| Field | How to read the native value |
|---|---|
| `next` | The replay reports balances after the next block's start hook, including any epoch payout. A pending balance can shrink even on a block that accrues fresh emissions. |
| `sim.none.<horizon>.alpha_yield_pct` | Validator alpha drained during the horizon as a percentage of the opening staked alpha base. The site's four-week alpha yield is 28 times its opening day rate. The native four-week yield is a new field that follows the simulated epochs. @YIELD_PROOF@ |
| `sim.none.<horizon>.price_drop_pct` | Percentage fall in pool spot price. The site's day, week and four-week price drops and its net four-week yield assume all newly credited root alpha sells at each epoch, an upper bound on sales. The native forecast assumes nobody sells, so expect a smaller drop. Protocol buys and gamma conversions can still move prices. @PRICE_PROOF@ |
| `drain_note` | Identifies null-consensus subnets where, if no UID holds stake, the drain goes to miners. This matters when reading a drained balance as validator yield. |

The 15 original keys come first in each subnet row, in the order of today's file. The native backend takes the same eight settings as the Python backend (`ALPHA_OUT`, `ALPHA_HELD`, `ALPHA_BURNED`, `ROOT_PROP`, `BURN_PCT`, `YIELD_BASE`, `ROOT_SELL` and `MINER_SELL`). Both use the same names and allowed values, default to the site's definitions and record the selected values in `meta.choices`. With those shared defaults, the Python backend's README table “Why our numbers differ” applies to the original keys.

Before the Python backend added these settings, 4,736 values over 128 subnets matched its writer, with 0 differences.
The comparison against the Python backend's writer at the shared defaults found @PARITY_DEFAULTS@.
@CHOICES_ON_MAIN@

## Upgrading to a new subtensor release

```sh
tools/bump.sh <subtensor-commit-sha> [--src <local subtensor clone>] [--offline]
```

Supply the release commit. With `--src` the script reads that commit from your clone. Without it, it fetches the commit. To run the upgrade script offline, supply both `--src` and `--offline` and have the dependencies cached.

1. The script reads the release sources. Before changing either Cargo file, it checks that each storage item it can derive still exists with the same kind, hasher and key type. It lists declarations outside subtensor's tree as unchecked, including those in System, Balances and Scheduler.
2. It rewrites `Cargo.toml` to follow subtensor's revisions and patches, resolves `Cargo.lock` from the release lock, builds the binary and compares its reported spec version with the runtime source.
3. It runs the unit tests and recorded replay tests for the matching spec. If the spec changed, it skips the old pairs and prints the command to record a new pair on your node. The closing summary lists the old and new commits, changes, unchecked declarations and any work left to do.

After the script succeeds, rebuild the image and restart the service with `docker compose up --build` (@REBUILD_CMD_CONFIRMED@). A plain `docker compose up` can reuse the old binary. Rebuilding the image for a new release needs network access even after an `--offline` upgrade. A changed `Cargo.lock` invalidates the cached dependency layer, so Docker reruns `cargo fetch`, the Dockerfile's only download step.

On the first failure the script prints `BUMP STOP at step <x>: <what to check>` and exits with status 1. A failure or interrupt restores both Cargo files byte for byte. A run at the current pin with a warm cache took 64 s and reproduced both Cargo files, the 6 declaration files and the binary byte for byte.

## Logs

`docker compose logs -f native` shows one `INFO` line identifying each written block. When there is a prediction from the preceding block, the line also reports how many subnets matched and the running total. The JSON records the comparison in `meta.native_meter` and the totals since startup in `meta.native_meter_total`.

```text
@LOG_LINES@
```

- At startup, a `WARN` reports when the loop raises `REQUEST_SPACING` to the public host's minimum. A catch-up jump produces one `WARN` naming the missed blocks.
- A runtime version mismatch produces one `ERROR` naming `tools/bump.sh`. If a missing or broken binary `version` response recovers, the loop logs one `INFO` line.
- On HTTP 403 or 429 the loop logs one `ERROR` and stops sending requests. It stays alive, so Compose's restart policy does not restart it. Restore node access and restart the service manually to resume. Node requests ignore proxy settings and redirects.
- `DEBUG` adds timings for the storage read, native step, file write and forecast stages.

## Tests

```sh
tests/run.sh <path to the binary>
```

The main branch has 7 suites with 167 tests, all run with the network cut (`unshare -rn`). The release count is pending (@TEST_COUNTS@). Both recorded parent/child pairs reproduce the chain's 13 counters. The next-block meter passes on the recorded fixtures. Its result on live blocks is pending (@METER_RESULT@).

## Dependencies

The binary links subtensor (no patches inside it) and the polkadot-sdk fork and revision that subtensor pins, with subtensor's `[patch]` tables. `Cargo.lock` holds 741 packages. The Dockerfile fetches the locked dependencies, builds offline and copies the binary into a Python runtime image. Both base images are pinned by digest. The loop uses the Python standard library. Its final dependency inventory is pending (@LOOP_DEPS@).

## Known limits

- The loop keeps the last good file and sets `meta.stale` when the node refuses access (HTTP 403 or 429), when the chain's runtime version differs from the binary's, or when the binary's `version` answer is missing or broken. Read `meta.stale_reason` for the cause. The process stays up in all three cases.
- Only the `none` selling scenario runs. Yield counts aggregate drains. Individual validator payments, activity changes and user trades can make a realized return differ.
- Root-dividend recycling depends on whether each subnet has an eligible root earner. How the forecast identifies a recycle and how it treats later drains without an earner are assumptions that still need proof. The basket recycle check can reject a correct block when its starting state contains basket entries. No starting state carries basket entries today.
- An unreached horizon has null cells. A restart can reuse the latest saved forecast. Its base block and age travel with the file.

## Next steps

- Add `root` and `root_miner` sales, run scenarios in parallel and backtest them over past days.
- Rehearse moving down one subtensor release. Add prefix reads and a full-state starting point for faster cold starts on local archive nodes.
- Count actual payouts to recipients and publish CSV. Fill the @NULL_EMISSION_KEYS@ next-block emission-term keys that still read as null.
