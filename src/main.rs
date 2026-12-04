//! dtaostats-native: dtaostats.json produced by the subtensor runtime itself.

/// See Cargo.toml: the allocator is a large part of a simulated block's cost.
#[global_allocator]
static ALLOCATOR: mimalloc::MiMalloc = mimalloc::MiMalloc;

mod chain;
mod flat;
mod follow;
mod metadata_hash;
mod metrics;
mod report;
mod sim;
#[cfg(test)]
mod tests;

use std::{path::PathBuf, time::Instant};

use clap::{Parser, Subcommand};

#[derive(Parser)]
#[command(version, about)]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

/// Who keeps acting in the simulated blocks (DESIGN.md, "Actors in the forecast").
#[derive(clap::Args, Clone)]
struct ActorArgs {
    /// Non-trading actors of the chain that keep acting in simulated blocks: "oracle"
    /// (the TAO/USD feed, without which gamma emission stops after 300 blocks), "weights"
    /// (validators stay active with their weights), "registrations" (opt-in: new neurons
    /// register at each subnet's recent rate; it biases prices up, DESIGN.md), "all"
    /// (all three) or "none" (only the runtime's hooks run).
    #[arg(long, env = "DTAOSTATS_ACTORS", default_value = "oracle,weights")]
    actors: String,
    /// TAO/USD price the oracle feeds, in US dollars (default or empty: its last feed).
    #[arg(long, env = "DTAOSTATS_TAO_USD")]
    // (A string: compose passes an empty value for "unset".)
    tao_usd: Option<String>,
    /// Forecast time steps: chain blocks per simulated block, a divisor of 360 (default
    /// 30), or a schedule of STEP@UNTIL items and a last STEP ("1@1d,30": every block for
    /// a day, then 30-block steps). "1": every block, exactly as the chain (3 h for 28
    /// days instead of about one). DESIGN.md, "Time steps".
    #[arg(long, env = "DTAOSTATS_FORECAST_STEPS", default_value = sim::DEFAULT_STEPS)]
    steps: String,
}

impl ActorArgs {
    fn steps(&self) -> Result<sim::Steps, String> {
        // (Compose passes an empty value for "default".)
        let text = if self.steps.trim().is_empty() { sim::DEFAULT_STEPS } else { self.steps.as_str() };
        let steps = sim::Steps::parse(text)?;
        log::info!("forecast time steps: {}", steps.label());
        Ok(steps)
    }

    fn parse(&self) -> Result<sim::Actors, String> {
        let tao_usd = match self.tao_usd.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            Some(s) => Some(s.parse::<f64>().map_err(|_| format!("bad TAO/USD price {s:?}"))?),
            None => None,
        };
        let actors = sim::Actors::parse(&self.actors, tao_usd)?;
        log::info!("actors in simulated blocks: {}", actors.describe());
        Ok(actors)
    }
}

#[derive(Subcommand)]
enum Cmd {
    /// Fetch the state at a block into a snapshot file.
    Snapshot {
        #[command(flatten)]
        state: chain::StateArgs,
    },
    /// Show how many keys / bytes each storage item holds in the loaded state.
    Stats {
        #[command(flatten)]
        state: chain::StateArgs,
    },
    /// Time the phases of simulated blocks.
    Bench {
        #[command(flatten)]
        state: chain::StateArgs,
        #[arg(long, default_value_t = 720)]
        blocks: u32,
        /// Commit the overlay to the backend every this many blocks.
        #[arg(long, default_value_t = 1)]
        chunk: u32,
        /// Run on the trie-backed state (computes real storage roots) instead of the
        /// flat key-value state used by `report`.
        #[arg(long)]
        trie: bool,
    },
    /// Compute dtaostats once and write dtaostats.json / dtaostats.csv.
    Report {
        #[command(flatten)]
        state: chain::StateArgs,
        /// Forecast horizons, e.g. "1d,7d,28d" (units b, m, h, d, w; default none:
        /// current metrics only). 28 days take hours; the output is rewritten as each
        /// horizon completes.
        #[arg(long, default_value = "none")]
        horizons: String,
        /// Older form of `--horizons`: 1, 7 and 28 days up to N, and N days.
        #[arg(long, conflicts_with = "horizons")]
        days: Option<u32>,
        /// Output directory ("-": JSON to stdout).
        #[arg(long, env = "DTAOSTATS_OUT", default_value = "out")]
        out: PathBuf,
        /// Every per-subnet key in dtaostats.json, not only the core set (the CSV
        /// always has all). The variable takes 1/0, true/false, yes/no.
        #[arg(long, env = "DTAOSTATS_JSON_EXTRAS", value_parser = clap::builder::BoolishValueParser::new())]
        json_extras: bool,
        #[command(flatten)]
        actors: ActorArgs,
    },
    /// Follow the chain: execute every finalized block natively, rewrite the output after
    /// each one, and keep a forecast running in the background.
    Serve {
        #[command(flatten)]
        state: chain::StateArgs,
        /// Forecast horizons, named as in the Python backend: 1d, 7d and 28d keep the
        /// original page's keys (yield_per_day, price_drop_one_week, ...), others are named
        /// by their label (yield_per_3d). Units b, m, h, d, w; "none": no forecast.
        #[arg(long, env = "DTAOSTATS_HORIZONS", default_value = sim::DEFAULT_HORIZONS)]
        horizons: String,
        /// Older form of `--horizons`: 1, 7 and 28 days up to N, and N days (0: none).
        #[arg(long, env = "DTAOSTATS_DAYS", conflicts_with = "horizons")]
        days: Option<u32>,
        /// Output directory.
        #[arg(long, env = "DTAOSTATS_OUT", default_value = "out")]
        out: PathBuf,
        /// Every per-subnet key in dtaostats.json, not only the core set (1/0 in the
        /// variable).
        #[arg(long, env = "DTAOSTATS_JSON_EXTRAS", value_parser = clap::builder::BoolishValueParser::new())]
        json_extras: bool,
        /// Start a new forecast run every this many minutes (runs overlap). 0: as often
        /// as `--forecast-jobs` runs allow, i.e. the last run's duration / jobs, staggered.
        #[arg(long, env = "DTAOSTATS_FORECAST_EVERY", default_value_t = 0)]
        forecast_every: u64,
        /// At most this many forecast runs at a time (3 cores each). 0: as many as the
        /// machine's cores allow, keeping 2 for following the chain, at most 4.
        #[arg(long, env = "DTAOSTATS_FORECAST_JOBS", default_value_t = 0)]
        forecast_jobs: usize,
        /// Also keep one `<block>.json` per block in this directory.
        #[arg(long, env = "DTAOSTATS_ARCHIVE_DIR")]
        // (A string: compose passes an empty value for "off", which a path refuses.)
        archive_dir: Option<String>,
        /// Blocks the archive keeps (0 = all; 7200 = one day, ~1 GB with the core keys).
        #[arg(long, env = "DTAOSTATS_ARCHIVE_KEEP", default_value_t = 7200)]
        archive_keep: u64,
        #[command(flatten)]
        actors: ActorArgs,
    },
    /// Per-block (per-step with `--steps`) trace of one subnet's root dividends (accrual,
    /// epoch, basket queue, basket credit, sale) in the root-sells scenario, as CSV.
    TraceRoot {
        #[command(flatten)]
        state: chain::StateArgs,
        /// Subnet to trace (default: totals over all subnets).
        #[arg(long)]
        netuid: Option<u16>,
        #[arg(long, default_value_t = 720)]
        blocks: u32,
        #[command(flatten)]
        actors: ActorArgs,
    },
    /// Print the runtime's metadata hash (for `RUNTIME_METADATA_HASH`).
    MetadataHash,
    /// Simulate `--days` days without trading from a past block and write the current
    /// metrics of the simulated state after each day (`OUT/day<N>/dtaostats.json`), to
    /// compare with the real chain at the same blocks (`scripts/backtest_compare.py`).
    Backtest {
        #[command(flatten)]
        state: chain::StateArgs,
        #[arg(long, default_value_t = 7)]
        days: u32,
        #[arg(long, default_value = "backtest")]
        out: PathBuf,
        #[command(flatten)]
        actors: ActorArgs,
    },
    /// Exit 0 while the output is recent and not marked stale (container health check).
    Health {
        #[arg(long, env = "DTAOSTATS_OUT", default_value = "out")]
        out: PathBuf,
        /// Unhealthy once the output's block is older than this many blocks (12 s each).
        #[arg(long, default_value_t = 50)]
        max_behind: u64,
    },
    /// Load the full state at a block and re-execute the next blocks, checking that every
    /// storage root matches the chain.
    Verify {
        #[command(flatten)]
        state: chain::StateArgs,
        #[arg(long, default_value_t = 10)]
        blocks: u32,
    },
}

#[tokio::main]
async fn main() {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or(
        // The runtime logs every emission step at debug level; keep it quiet by default.
        "info,runtime=warn,frame_executive=warn,remote-ext=info",
    ))
    .init();

    if let Err(e) = run(Cli::parse().cmd).await {
        log::error!("{e}");
        std::process::exit(1);
    }
}

async fn run(cmd: Cmd) -> Result<(), String> {
    match cmd {
        Cmd::Snapshot { state } => {
            let t = Instant::now();
            let (ext, path) = chain::load(&state).await?;
            log::info!("block #{} in {} ({:.1?})", ext.header.number, path.display(), t.elapsed());
        }
        Cmd::Stats { state } => {
            let (mut ext, _) = chain::load(&state).await?;
            ext.execute_with(report::print_storage_stats);
        }
        Cmd::Bench { state, blocks, chunk, trie } => {
            let (mut ext, _) = chain::load(&state).await?;
            let header = ext.header.clone();
            if trie {
                sim::bench(ext, &header, blocks, chunk);
            } else {
                let t = Instant::now();
                let base = flat::base_from(&mut ext)?;
                log::info!("flat state: {} keys in {:.1?}", base.len(), t.elapsed());
                drop(ext);
                sim::bench(flat::FlatExt::new(base), &header, blocks, chunk);
            }
        }
        Cmd::Report { state, horizons, days, out, json_extras, actors } => {
            let horizons = pick_horizons(&horizons, days)?;
            let steps = actors.steps()?;
            let mut actors = actors.parse()?;
            let t = Instant::now();
            let (mut ext, _) = chain::load(&state).await?;
            log::info!("block #{} loaded in {:.1?}", ext.header.number, t.elapsed());
            if !horizons.is_empty() {
                chain::add_registration_history_from(&mut actors, &state.rpc, &mut ext).await;
            }
            let t = Instant::now();
            let snapshot = ext.execute_with(metrics::collect);
            log::info!("{} subnets measured in {:.1?}", snapshot.subnets.len(), t.elapsed());
            let meta = report::Meta {
                block_hash: format!("{:?}", sp_runtime::traits::Header::hash(&ext.header)),
                spec_version: node_subtensor_runtime::VERSION.spec_version,
                forecast_runs: vec![],
                json_extras,
                horizons: horizons.clone(),
            };
            // One write, with the complete forecast (DESIGN.md, "Publishing").
            let forecast = if !horizons.is_empty() {
                let header = ext.header.clone();
                let base = flat::base_from(&mut ext)?;
                drop(ext);
                let t = Instant::now();
                let from = u64::from(header.number);
                let runs = follow::run_scenarios(&base, &header, &horizons, &actors, &steps, &|_: &[sim::Trajectory]| {}, &|_| {});
                let longest = horizons.last().map_or("", |h| h.label.as_str());
                log::info!("simulated {longest} x {} scenarios in {:.0?}", runs.len(), t.elapsed());
                let mut f = sim::forecast(from, &horizons, &runs);
                f.steps = steps.label();
                f.seconds = t.elapsed().as_secs_f64();
                Some(f)
            } else {
                None
            };
            report::write(&out, &report::dtaostats_json(&snapshot, forecast.as_ref(), &meta))?;
        }
        Cmd::Serve {
            state,
            horizons,
            days,
            out,
            json_extras,
            forecast_every,
            forecast_jobs,
            archive_dir,
            archive_keep,
            actors,
        } => {
            metadata_hash::check()?;
            let horizons = pick_horizons(&horizons, days)?;
            let schedule = follow::Schedule {
                steps: actors.steps()?,
                actors: actors.parse()?,
                every: (forecast_every > 0).then(|| std::time::Duration::from_secs(60 * forecast_every)),
                jobs: match forecast_jobs {
                    0 => {
                        let cores = std::thread::available_parallelism().map_or(1, |n| n.get());
                        cores.saturating_sub(2).div_euclid(3).clamp(1, 4)
                    }
                    n => n,
                },
            };
            let labels: Vec<&str> = horizons.iter().map(|h| h.label.as_str()).collect();
            let every = match forecast_every {
                0 => "as often as the runs allow".to_string(),
                m => format!("a run every {m} min"),
            };
            log::info!("forecast horizons [{}]: {every}, at most {} at a time", labels.join(", "), schedule.jobs);
            let archive = archive_dir.filter(|d| !d.is_empty()).map(PathBuf::from);
            let output = report::Output { dir: out, json_extras, archive, keep: archive_keep };
            follow::serve(state, output, horizons, schedule).await?
        }
        Cmd::Verify { state, blocks } => {
            metadata_hash::check()?;
            follow::verify(state, blocks).await?
        }
        Cmd::TraceRoot { state, netuid, blocks, actors } => {
            let steps = actors.steps()?;
            let mut actors = actors.parse()?;
            let (mut ext, _) = chain::load(&state).await?;
            chain::add_registration_history_from(&mut actors, &state.rpc, &mut ext).await;
            let header = ext.header.clone();
            let flat = flat::FlatExt::new(flat::base_from(&mut ext)?);
            drop(ext);
            print!("{}", sim::trace_root_dividends(flat, &header, netuid.map(Into::into), blocks, &actors, &steps));
        }
        Cmd::MetadataHash => println!("{}", metadata_hash::compute()?),
        Cmd::Backtest { state, days, out, actors } => {
            let steps = actors.steps()?;
            let mut actors = actors.parse()?;
            let mut ext = chain::load(&state).await?.0;
            chain::add_registration_history_from(&mut actors, &state.rpc, &mut ext).await;
            let header = ext.header.clone();
            let from = format!("{:?}", sp_runtime::traits::Header::hash(&header));
            let flat = flat::FlatExt::new(flat::base_from(&mut ext)?);
            drop(ext);
            let write = |day: u32, ext: &mut flat::FlatExt| {
                let snapshot = flat::State::execute_with(ext, metrics::collect);
                let meta = report::Meta {
                    block_hash: format!("simulated {day} days from {from}"),
                    spec_version: node_subtensor_runtime::VERSION.spec_version,
                    forecast_runs: vec![],
                    json_extras: true,
                    horizons: vec![],
                };
                let doc = report::dtaostats_json(&snapshot, None, &meta);
                let dir = out.join(format!("day{day}"));
                if let Err(e) = report::write(&dir, &doc) {
                    log::warn!("{e}");
                }
                // The chain's alpha counters per subnet: minted alpha = d(TotalAlphaIssuance)
                // + d(AlphaRecycled), whatever users did with it (scripts/backtest_compare.py).
                let counters = flat::State::execute_with(ext, || {
                    use pallet_alpha_assets::{AlphaRecycled, TotalAlphaIssuance};
                    type R = node_subtensor_runtime::Runtime;
                    let per_subnet = |items: Vec<(u16, u64)>| {
                        let map: serde_json::Map<String, serde_json::Value> = items
                            .into_iter()
                            .map(|(n, a)| (format!("sn{n}"), serde_json::json!(a as f64 / 1e9)))
                            .collect();
                        serde_json::Value::Object(map)
                    };
                    let issued = TotalAlphaIssuance::<R>::iter().map(|(n, a)| (u16::from(n), u64::from(a)));
                    let recycled = AlphaRecycled::<R>::iter().map(|(n, a)| (u16::from(n), u64::from(a)));
                    // TAO burned by registrations so far (the registrations actor's flow).
                    let registrations = pallet_subtensor::RAORecycledForRegistration::<R>::iter()
                        .map(|(n, t)| (u16::from(n), u64::from(t)));
                    serde_json::json!({
                        "total_alpha_issuance": per_subnet(issued.collect()),
                        "alpha_recycled": per_subnet(recycled.collect()),
                        "tao_recycled_for_registration": per_subnet(registrations.collect()),
                    })
                });
                let text = counters.to_string();
                if let Err(e) = report::write_text(&dir.join("counters.json"), &text) {
                    log::warn!("{e}");
                }
            };
            let mut flat = flat;
            write(0, &mut flat);
            sim::simulate_hold(flat, &header, days, &actors, &steps, write);
        }
        Cmd::Health { out, max_behind } => {
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_err(|e| e.to_string())?
                .as_secs();
            println!("{}", report::health(&out, max_behind, now)?);
        }
    }
    Ok(())
}

/// `--horizons`, or the older `--days` if given.
fn pick_horizons(horizons: &str, days: Option<u32>) -> Result<Vec<sim::Horizon>, String> {
    match days {
        Some(d) => Ok(sim::horizons_for_days(d)),
        None => sim::parse_horizons(horizons),
    }
}
