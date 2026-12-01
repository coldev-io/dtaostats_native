//! dtaostats-native: dtaostats.json produced by the subtensor runtime itself.

mod chain;
mod metrics;
mod report;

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
    /// Compute dtaostats once and write the JSON.
    Report {
        #[command(flatten)]
        state: chain::StateArgs,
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
        Cmd::Report { state, out } => {
            let t = Instant::now();
            let (mut ext, _) = chain::load(&state).await?;
            log::info!("block #{} loaded in {:.1?}", ext.header.number, t.elapsed());
            let t = Instant::now();
            let snapshot = ext.execute_with(metrics::collect);
            log::info!("{} subnets measured in {:.1?}", snapshot.subnets.len(), t.elapsed());

            report::write(&out, &report::dtaostats_json(&snapshot))?;
        }
    }
    Ok(())
}
