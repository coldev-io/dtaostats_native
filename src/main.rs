//! dtaostats-native: dtaostats.json produced by the subtensor runtime itself.

mod chain;
mod metrics;
mod report;
mod sim;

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
    },
    /// Compute dtaostats once and write the JSON.
    Report {
        #[command(flatten)]
        state: chain::StateArgs,
        /// Days to simulate forward (0: current metrics only).
        #[arg(long, default_value_t = 28)]
        days: u32,
        /// Output file ("-" for stdout).
        #[arg(long, default_value = "dtaostats.json")]
        out: PathBuf,
    },
}

#[tokio::main]
async fn main() {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or(
        // The runtime logs every emission step at debug level; keep it quiet by default.
        "info,runtime=warn,remote-ext=info",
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
        Cmd::Bench { state, blocks, chunk } => {
            let (ext, _) = chain::load(&state).await?;
            sim::bench(ext, blocks, chunk);
        }
        Cmd::Report { state, days, out } => {
            let t = Instant::now();
            let (mut ext, snapshot_file) = chain::load(&state).await?;
            log::info!("block #{} loaded in {:.1?}", ext.header.number, t.elapsed());
            let t = Instant::now();
            let snapshot = ext.execute_with(metrics::collect);
            log::info!("{} subnets measured in {:.1?}", snapshot.subnets.len(), t.elapsed());

            let forecast = if days > 0 {
                // Two independent copies of the state, one per scenario, run in parallel.
                let base = ext;
                let (miners, _) = chain::load(&chain::StateArgs {
                    snapshot: Some(snapshot_file),
                    ..state
                })
                .await?;
                let a = std::thread::spawn(move || sim::simulate(base, days, false));
                let b = std::thread::spawn(move || sim::simulate(miners, days, true));
                let (a, b) = (a.join(), b.join());
                let (a, b) = (a.map_err(|_| "simulation panicked")?, b.map_err(|_| "simulation panicked")?);
                log::info!(
                    "simulated {} blocks per scenario in {:.0}s / {:.0}s",
                    a.blocks, a.seconds, b.seconds
                );
                Some(sim::forecast(&a, &b))
            } else {
                None
            };
            report::write(&out, &report::dtaostats_json(&snapshot, forecast.as_ref()))?;
        }
    }
    Ok(())
}
