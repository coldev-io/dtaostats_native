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
        /// Days to simulate forward (0: current metrics only; 28 takes hours, the
        /// output is rewritten as each horizon completes).
        #[arg(long, default_value_t = 0)]
        days: u32,
        /// Output directory ("-": JSON to stdout).
        #[arg(long, env = "DTAOSTATS_OUT", default_value = "out")]
        out: PathBuf,
        /// Every per-subnet key in dtaostats.json, not only the core set (the CSV
        /// always has all).
        #[arg(long, env = "DTAOSTATS_JSON_EXTRAS")]
        json_extras: bool,
    },
    /// Follow the chain: execute every finalized block natively, rewrite the output after
    /// each one, and keep a forecast running in the background.
    Serve {
        #[command(flatten)]
        state: chain::StateArgs,
        /// Days to simulate forward (0: no forecast).
        #[arg(long, env = "DTAOSTATS_DAYS", default_value_t = 28)]
        days: u32,
        /// Output directory.
        #[arg(long, env = "DTAOSTATS_OUT", default_value = "out")]
        out: PathBuf,
        /// Every per-subnet key in dtaostats.json, not only the core set.
        #[arg(long, env = "DTAOSTATS_JSON_EXTRAS")]
        json_extras: bool,
        /// Start a new forecast run every this many minutes (runs overlap).
        #[arg(long, env = "DTAOSTATS_FORECAST_EVERY", default_value_t = 60)]
        forecast_every: u64,
        /// At most this many forecast runs at a time (3 cores each). 0: as many as the
        /// machine's cores allow, keeping 2 for following the chain, at most 4.
        #[arg(long, env = "DTAOSTATS_FORECAST_JOBS", default_value_t = 0)]
        forecast_jobs: usize,
    },
    /// Per-block trace of one subnet's root dividends (accrual, epoch, basket queue,
    /// basket credit, sale) in the root-sells scenario, as CSV on stdout.
    TraceRoot {
        #[command(flatten)]
        state: chain::StateArgs,
        /// Subnet to trace (default: totals over all subnets).
        #[arg(long)]
        netuid: Option<u16>,
        #[arg(long, default_value_t = 720)]
        blocks: u32,
    },
    /// Print the runtime's metadata hash (for `RUNTIME_METADATA_HASH`).
    MetadataHash,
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
        Cmd::Report { state, days, out, json_extras } => {
            let t = Instant::now();
            let (mut ext, _) = chain::load(&state).await?;
            log::info!("block #{} loaded in {:.1?}", ext.header.number, t.elapsed());
            let t = Instant::now();
            let snapshot = ext.execute_with(metrics::collect);
            log::info!("{} subnets measured in {:.1?}", snapshot.subnets.len(), t.elapsed());
            let meta = report::Meta {
                block_hash: format!("{:?}", sp_runtime::traits::Header::hash(&ext.header)),
                spec_version: node_subtensor_runtime::VERSION.spec_version,
                forecast_running_from: vec![],
                json_extras,
            };
            report::write(&out, &report::dtaostats_json(&snapshot, None, &meta))?;
            let forecast = if days > 0 {
                let header = ext.header.clone();
                let base = flat::base_from(&mut ext)?;
                drop(ext);
                let t = Instant::now();
                let from = u64::from(header.number);
                let partial = |runs: &[sim::Trajectory]| {
                    let f = sim::forecast(from, days, runs);
                    let meta = report::Meta { forecast_running_from: vec![from], ..meta.clone() };
                    if let Err(e) = report::write(&out, &report::dtaostats_json(&snapshot, Some(&f), &meta)) {
                        log::warn!("{e}");
                    }
                };
                let runs = follow::run_scenarios(&base, &header, days, &partial);
                log::info!("simulated {} days x {} scenarios in {:.0?}", days, runs.len(), t.elapsed());
                Some(sim::forecast(u64::from(header.number), days, &runs))
            } else {
                None
            };
            report::write(&out, &report::dtaostats_json(&snapshot, forecast.as_ref(), &meta))?;
        }
        Cmd::Serve { state, days, out, json_extras, forecast_every, forecast_jobs } => {
            metadata_hash::check()?;
            let schedule = follow::Schedule {
                every: std::time::Duration::from_secs(60 * forecast_every),
                jobs: match forecast_jobs {
                    0 => {
                        let cores = std::thread::available_parallelism().map_or(1, |n| n.get());
                        cores.saturating_sub(2).div_euclid(3).clamp(1, 4)
                    }
                    n => n,
                },
            };
            log::info!("forecast: a run every {forecast_every} min, at most {} at a time", schedule.jobs);
            follow::serve(state, out, days, schedule, json_extras).await?
        }
        Cmd::Verify { state, blocks } => {
            metadata_hash::check()?;
            follow::verify(state, blocks).await?
        }
        Cmd::TraceRoot { state, netuid, blocks } => {
            let (mut ext, _) = chain::load(&state).await?;
            let header = ext.header.clone();
            let flat = flat::FlatExt::new(flat::base_from(&mut ext)?);
            drop(ext);
            print!("{}", sim::trace_root_dividends(flat, &header, netuid.map(Into::into), blocks));
        }
        Cmd::MetadataHash => println!("{}", metadata_hash::compute()?),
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
