//! Price-drop horizons: the chain's own emission code stepped forward 1, 7 and 28 days.
//!
//! Each job (one horizon, one selling variant) runs on its own thread, over its own copy of
//! the latest block's state, and starts again from the newest block as soon as it finishes.
//!
//! One step is the block hook with the parts that move pool prices, in the chain's order
//! (`run_coinbase`, then `block_step`'s price updates):
//!   1. block emission, the subnets emitted to, their shares (gate included) and the root
//!      sell flag, then `emit_to_subnets`: injection, chain buys, α out;
//!   2. `drain_pending`: the epoch schedule, as on chain (who is due, the per-block cap);
//!   3. for each subnet whose epoch fell in this block, its price effects (see `epoch`);
//!   4. `update_moving_prices` and `update_root_prop`.
//!
//! What is left out is the Yuma epoch's work of deciding who gets the α: it moves stake
//! between accounts, not α in or out of a pool. `--verify` checks the step against the full
//! hooks every time it runs, so an upstream change to the hook is caught.

use crate::metrics::BLOCKS_PER_DAY;
use crate::node::Rpc;
use crate::state::{Ext, Remote};
use frame_support::traits::Imbalance;
use node_subtensor_runtime::Runtime;
use pallet_subtensor as st;
use std::collections::BTreeMap;
use std::panic::AssertUnwindSafe;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use substrate_fixed::types::U96F32;
use subtensor_runtime_common::{AlphaBalance, NetUid};

type P = st::Pallet<Runtime>;
type System = frame_system::Pallet<Runtime>;

/// One horizon run: how far, and whether the miners sell their α too.
#[derive(Clone, Debug, PartialEq)]
pub struct Job {
    pub days: u32,
    pub miners_sell: bool,
}

impl Job {
    pub fn name(&self) -> String {
        if self.miners_sell { format!("{}d_miners_sell", self.days) } else { format!("{}d", self.days) }
    }
}

/// What a step sells at each subnet's epoch.
#[derive(Clone, Copy, Debug)]
pub struct Sells {
    /// Root's dividend α, as the chain accrued it (ROOT_SELLING=chain).
    pub root: bool,
    /// The miners' α, less what the chain withholds (MinerBurned).
    pub miners: bool,
}

#[derive(Default, Debug, Clone, Copy)]
pub struct StepStats {
    pub epochs: u64,
    pub swaps: u64,
    pub swap_errors: u64,
    /// The last step (1 = first block) that needed the node.
    pub last_read_step: u32,
}

/// One block of the price-moving hook. Must run inside externalities.
pub fn step(n: u32, sells: Sells, stats: &mut StepStats) {
    System::reset_events();
    System::set_block_number(n);

    // run_coinbase, up to and including the epoch schedule.
    let credit = P::get_block_emission();
    let amount = U96F32::saturating_from_num(credit.peek());
    let subnets: Vec<NetUid> = P::get_all_subnet_netuids().into_iter().filter(|n| !n.is_root()).collect();
    let to_emit = P::get_subnets_to_emit_to(&subnets);
    let emissions = P::get_subnet_block_emissions(&to_emit, amount);
    let root_sell_flag = P::get_network_root_sell_flag(&to_emit);
    P::emit_to_subnets(&to_emit, &emissions, credit, root_sell_flag);
    let drained = P::drain_pending(&subnets, u64::from(n));
    for (netuid, (server, _validator, root, _owner_cut)) in drained {
        stats.epochs += 1;
        epoch(netuid, server, root, sells, stats);
    }
    // block_step: prices after emission.
    P::update_moving_prices();
    P::update_root_prop();
    // The timestamp inherent runs after the hooks, so the hooks above saw the last block's time.
    pallet_timestamp::Now::<Runtime>::mutate(|t| *t = t.saturating_add(12_000));
}

/// The parts of a subnet's epoch that move its pool, with the chain's own functions:
/// - miner α withheld for owner hotkeys (MinerBurned of it) is burned or recycled, as
///   `distribute_dividends_and_incentives` does, so α issuance falls as on chain;
/// - the gamma shares are converted (`mint_gamma_emission`, the chain's code);
/// - then the sells this run assumes, through the pool's real swap (fees included).
fn epoch(netuid: NetUid, server: AlphaBalance, root: AlphaBalance, sells: Sells, stats: &mut StepStats) {
    let burned = U96F32::saturating_from_num(u64::from(server)).saturating_mul(st::MinerBurned::<Runtime>::get(netuid));
    let withheld = AlphaBalance::from(burned.saturating_to_num::<u64>().min(u64::from(server)));
    if u64::from(withheld) > 0 {
        match st::RecycleOrBurn::<Runtime>::try_get(netuid) {
            Ok(st::RecycleOrBurnEnum::Recycle) => P::recycle_subnet_alpha(netuid, withheld),
            _ => P::burn_subnet_alpha(netuid, withheld),
        }
    }
    P::mint_gamma_emission(netuid);
    let mut sell = |alpha: AlphaBalance| {
        if u64::from(alpha) == 0 {
            return;
        }
        match P::swap_alpha_for_tao(netuid, alpha, 0u64.into(), false) {
            Ok(_) => stats.swaps += 1,
            Err(_) => stats.swap_errors += 1,
        }
    };
    if sells.root {
        sell(root);
    }
    if sells.miners {
        sell(AlphaBalance::from(u64::from(server) - u64::from(withheld)));
    }
}

/// Spot price τ/α of every subnet with a pool (inside externalities).
pub fn spot_prices() -> BTreeMap<u16, f64> {
    P::get_all_subnet_netuids()
        .into_iter()
        .filter(|n| !n.is_root())
        .filter_map(|n| {
            let t = u64::from(st::SubnetTAO::<Runtime>::get(n)) as f64;
            let a = u64::from(st::SubnetAlphaIn::<Runtime>::get(n)) as f64;
            (a > 0.0 && t > 0.0).then(|| (u16::from(n), t / a))
        })
        .collect()
}

/// The newest block's state, shared with the jobs.
pub struct Base {
    pub block: u32,
    pub remote: Remote,
}

pub struct Done {
    pub from_block: u32,
    pub run_s: f64,
    /// Price drop in percent, by subnet.
    pub drops: BTreeMap<u16, f64>,
}

#[derive(Default)]
pub struct Shared {
    pub latest: Mutex<Option<Arc<Base>>>,
    pub done: Mutex<BTreeMap<String, Arc<Done>>>,
}

/// One subnet's pool and emission now (inside externalities), for `--horizon --trace`.
fn trace_line(n: NetUid, block: u32) -> String {
    let rao = |v: u64| v as f64 / 1e9;
    let tao = rao(st::SubnetTAO::<Runtime>::get(n).into());
    let alpha = rao(st::SubnetAlphaIn::<Runtime>::get(n).into());
    format!(
        "trace sn{} block={block} price={:.6} tao_in_emission={:.6} excess_tao={:.6} moving_price={:.6} gate_bar={:.6}",
        u16::from(n),
        tao / alpha,
        rao(st::SubnetTaoInEmission::<Runtime>::get(n).into()),
        rao(st::SubnetExcessTao::<Runtime>::get(n).into()),
        st::SubnetMovingPrice::<Runtime>::get(n).to_num::<f64>(),
        st::EmissionGateBar::<Runtime>::get().to_num::<f64>(),
    )
}

/// Run one job once from `base`; the drops in percent. `trace`: log one subnet ten times a run.
pub fn run(rpc: &Rpc, base: &Base, job: &Job, root_sells: bool, trace: Option<u16>) -> (Done, StepStats, u64) {
    let t = Instant::now();
    let mut ext = Ext::new(rpc, base.remote.clone(), false);
    let sells = Sells { root: root_sells, miners: job.miners_sell };
    let mut stats = StepStats::default();
    let start = sp_externalities::set_and_run_with_externalities(&mut ext, spot_prices);
    let blocks = job.days * BLOCKS_PER_DAY;
    // The last step that read from the node. A lite node prunes the base block's state after
    // about 256 blocks (51 minutes), so a run must not need the node late in a long run.
    let mut last_read_step = 0;
    for i in 1..=blocks {
        let before = ext.stats.misses + ext.stats.pages;
        sp_externalities::set_and_run_with_externalities(&mut ext, || {
            step(base.block + i, sells, &mut stats);
            if let Some(n) = trace.filter(|_| i % (blocks / 10).max(1) == 0) {
                log::info!(target: "dtaostats", "{}", trace_line(NetUid::from(n), base.block + i));
            }
        });
        if ext.stats.misses + ext.stats.pages != before {
            last_read_step = i;
        }
    }
    stats.last_read_step = last_read_step;
    let end = sp_externalities::set_and_run_with_externalities(&mut ext, spot_prices);
    let drops = start.iter().filter_map(|(n, p0)| end.get(n).map(|p1| (*n, 100.0 * (1.0 - p1 / p0)))).collect();
    let done = Done { from_block: base.block, run_s: t.elapsed().as_secs_f64(), drops };
    (done, stats, ext.stats.misses + ext.stats.pages)
}

/// Start one thread per job. Each waits for a base, runs, publishes, and starts again.
pub fn spawn(jobs: Vec<Job>, shared: Arc<Shared>, node_url: String, root_sells: bool) {
    for job in jobs {
        let shared = shared.clone();
        let url = node_url.clone();
        std::thread::Builder::new()
            .name(format!("horizon-{}", job.name()))
            .spawn(move || {
                let rpc = Rpc::new(&url);
                loop {
                    let Some(base) = shared.latest.lock().expect("lock").clone() else {
                        std::thread::sleep(Duration::from_millis(500));
                        continue;
                    };
                    match std::panic::catch_unwind(AssertUnwindSafe(|| run(&rpc, &base, &job, root_sells, None))) {
                        Ok((done, stats, node_reads)) => {
                            let blocks = job.days * BLOCKS_PER_DAY;
                            log::info!(
                                target: "dtaostats",
                                "horizon {} from={} blocks={} run_s={:.1} blocks_per_s={:.0} epochs={} swaps={} swap_errors={} node_reads={} last_read_step={}",
                                job.name(), done.from_block, blocks, done.run_s, blocks as f64 / done.run_s,
                                stats.epochs, stats.swaps, stats.swap_errors, node_reads, stats.last_read_step
                            );
                            shared.done.lock().expect("lock").insert(job.name(), Arc::new(done));
                        }
                        Err(_) => {
                            // The panic hook has logged why (usually the node no longer has
                            // the base block's state). Start again from the newest block.
                            log::warn!(target: "dtaostats", "horizon {} from={} abandoned, starting again", job.name(), base.block);
                            std::thread::sleep(Duration::from_secs(12));
                        }
                    }
                }
            })
            .expect("spawn horizon thread");
    }
}
