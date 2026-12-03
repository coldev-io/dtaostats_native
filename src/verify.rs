//! Checks the simulator against the chain.
//!
//! Start from the real state of block B, simulate k blocks, and compare what the
//! simulation says about every subnet with the real state of block B+k. The
//! simulation runs the chain's own code, so the two must be identical unless
//! something happened that the projection deliberately leaves out:
//!
//! * extrinsics touched the subnet in those blocks (the projection assumes no trades);
//! * the chain paid out per neuron where the simulation pays out in aggregate
//!   (`sim.rs`, deviation 1): at the subnet's epoch, and between epochs when the queue
//!   of root dividends recycled one it could not deposit. A payout may burn or recycle
//!   another amount of alpha than the simulation did. It may not change the pool, the
//!   emission, or the total of alpha accounted for, and that is checked.
//!
//! With k = 1 anything else is an unexplained difference, and a bug. With k > 1 one
//! subnet's trades shift every subnet's share of emission in later blocks, so
//! differences on untouched subnets are reported as drift, with their size.
//!
//! The same check runs on the first block of every projection (`project.rs`).

use std::collections::{BTreeMap, BTreeSet};

use codec::Decode;
use frame_system::{EventRecord, Phase};
use log::debug;
use node_subtensor_runtime::{Runtime, RuntimeEvent};
use pallet_alpha_assets::{AlphaBurned, AlphaRecycled, TotalAlphaIssuance};
use pallet_subtensor::{
    BlocksSinceLastStep, EmissionGateBar, LastEpochBlock, LastMechansimStepBlock, MinerBurned, PendingEpochAt,
    PendingGammaEmission, PendingOwnerCut, PendingRootAlphaDivs, PendingServerEmission, PendingValidatorEmission,
    RootProp, SubnetAlphaIn, SubnetAlphaInEmission, SubnetAlphaOut, SubnetAlphaOutEmission, SubnetEpochIndex,
    SubnetExcessTao, SubnetFastMovingPrice, SubnetGammaPrice, SubnetMovingPrice, SubnetOwnerCutAccrued,
    SubnetProtocolAlpha, SubnetProtocolFlow, SubnetTAO, SubnetTaoInEmission, TotalStake,
};
use sp_core::crypto::AccountId32;
use sp_runtime::traits::AccountIdConversion;
use subtensor_runtime_common::{NetUid, Token};
use subtensor_swap_interface::SwapHandler;

use crate::report::Check;
use crate::rpc::{Head, Node, Rpc, RpcError, from_hex};
use crate::sim;
use crate::state::{Plan, RemoteState};

type Subtensor = pallet_subtensor::Pallet<Runtime>;
type Swap = pallet_subtensor_swap::Pallet<Runtime>;
type Record = EventRecord<RuntimeEvent, <Runtime as frame_system::Config>::Hash>;

/// Named numbers as stored on chain: balances in rao, fixed-point numbers as their bits.
pub type Values = Vec<(&'static str, i128)>;

/// Everything the simulator stands behind, at one block.
pub struct Aggregates {
    pub block: u64,
    pub chain: Values,
    pub subnets: BTreeMap<NetUid, Values>,
}

/// Values an aggregate epoch may leave different from the chain: how much alpha was
/// burned or recycled, the proportion recorded for the next epoch, and root's
/// proportion, which follows from the alpha issuance.
const EPOCH_VALUES: [&str; 6] =
    ["alpha_out", "alpha_issuance", "alpha_burned", "alpha_recycled", "miner_burned", "root_prop"];
/// Between epochs only the root-dividend queue pays out, and it can only recycle.
const QUEUE_VALUES: [&str; 4] = ["alpha_out", "alpha_issuance", "alpha_recycled", "root_prop"];

/// Reads the current state. Must run inside `RemoteState::execute`.
pub fn aggregates() -> Aggregates {
    let chain = vec![
        ("total_issuance", Subtensor::get_total_issuance().to_u64().into()),
        ("total_stake", TotalStake::<Runtime>::get().to_u64().into()),
        ("root_tao", SubnetTAO::<Runtime>::get(NetUid::ROOT).to_u64().into()),
        ("emission_gate_bar", EmissionGateBar::<Runtime>::get().to_bits() as i128),
    ];
    let subnets = sim::subnets().into_iter().map(|netuid| (netuid, subnet_values(netuid))).collect();
    Aggregates { block: frame_system::Pallet::<Runtime>::block_number().into(), chain, subnets }
}

fn subnet_values(n: NetUid) -> Values {
    vec![
        // The pool and its balancer.
        ("tao_in", SubnetTAO::<Runtime>::get(n).to_u64().into()),
        ("alpha_in", SubnetAlphaIn::<Runtime>::get(n).to_u64().into()),
        ("alpha_out", SubnetAlphaOut::<Runtime>::get(n).to_u64().into()),
        ("alpha_protocol", SubnetProtocolAlpha::<Runtime>::get(n).to_u64().into()),
        ("tao_reservoir", Swap::protocol_tao_reservoir(n).to_u64().into()),
        ("alpha_reservoir", Swap::protocol_alpha_reservoir(n).to_u64().into()),
        ("price", Swap::current_alpha_price(n).to_bits() as i128),
        // Prices derived from it.
        ("moving_price", SubnetMovingPrice::<Runtime>::get(n).to_bits()),
        ("fast_moving_price", SubnetFastMovingPrice::<Runtime>::get(n).map_or(0, |price| price.to_bits() as i128)),
        ("gamma_price", SubnetGammaPrice::<Runtime>::get(n).to_bits() as i128),
        ("root_prop", RootProp::<Runtime>::get(n).to_bits() as i128),
        // This block's emission.
        ("tao_in_emission", SubnetTaoInEmission::<Runtime>::get(n).to_u64().into()),
        ("excess_tao", SubnetExcessTao::<Runtime>::get(n).to_u64().into()),
        ("alpha_in_emission", SubnetAlphaInEmission::<Runtime>::get(n).to_u64().into()),
        ("alpha_out_emission", SubnetAlphaOutEmission::<Runtime>::get(n).to_u64().into()),
        ("protocol_flow", SubnetProtocolFlow::<Runtime>::get(n).into()),
        // Emission waiting for the next epoch.
        ("pending_server_emission", PendingServerEmission::<Runtime>::get(n).to_u64().into()),
        ("pending_validator_emission", PendingValidatorEmission::<Runtime>::get(n).to_u64().into()),
        ("pending_root_alpha", PendingRootAlphaDivs::<Runtime>::get(n).to_u64().into()),
        ("pending_owner_cut", PendingOwnerCut::<Runtime>::get(n).to_u64().into()),
        ("pending_gamma_emission", PendingGammaEmission::<Runtime>::get(n).to_u64().into()),
        ("owner_cut_accrued", SubnetOwnerCutAccrued::<Runtime>::get(n).to_u64().into()),
        // Issuance and burn accounting.
        ("alpha_issuance", TotalAlphaIssuance::<Runtime>::get(n).to_u64().into()),
        ("alpha_burned", AlphaBurned::<Runtime>::get(n).to_u64().into()),
        ("alpha_recycled", AlphaRecycled::<Runtime>::get(n).to_u64().into()),
        ("miner_burned", MinerBurned::<Runtime>::get(n).to_bits() as i128),
        // The epoch schedule.
        ("blocks_since_last_step", BlocksSinceLastStep::<Runtime>::get(n).into()),
        ("last_epoch_block", LastEpochBlock::<Runtime>::get(n).into()),
        ("last_mechanism_step_block", LastMechansimStepBlock::<Runtime>::get(n).into()),
        ("pending_epoch_at", PendingEpochAt::<Runtime>::get(n).into()),
        ("epoch_index", SubnetEpochIndex::<Runtime>::get(n).into()),
    ]
}

/// What happened over one or more blocks that the simulation does not run, as far as
/// explaining differences needs it.
#[derive(Default)]
pub struct Activity {
    /// Subnets named by any event of an extrinsic.
    pub touched: BTreeSet<NetUid>,
    /// Whether any extrinsic did more than the timestamp and randomness inherents do.
    pub extrinsics: bool,
}

impl Activity {
    /// Adds one block, given its raw `System::Events` value.
    fn add_block(&mut self, events: &[u8]) -> Result<(), String> {
        if !prints_as_expected() {
            return Err("netuids or accounts no longer print the way verify::netuids_in reads them".into());
        }
        let records =
            Vec::<Record>::decode(&mut &events[..]).map_err(|e| format!("cannot decode the block's events: {e}"))?;
        // Calls dispatched by the scheduler run during initialization but act like extrinsics.
        let scheduled = records.iter().any(|record| matches!(record.event, RuntimeEvent::Scheduler(_)));
        for record in &records {
            let simulated = match record.phase {
                // The simulation runs the block's initialization and nothing after it.
                Phase::Initialization => !scheduled,
                Phase::ApplyExtrinsic(_) | Phase::Finalization => false,
            };
            if simulated || matches!(record.event, RuntimeEvent::System(_) | RuntimeEvent::Drand(_)) {
                continue;
            }
            self.extrinsics = true;
            self.touched.extend(netuids_in(&format!("{:?}", record.event)));
        }
        Ok(())
    }
}

/// Subnets an event mentions: as a `NetUid` value, which prints as `NetUid(n)`, or
/// through the account holding the TAO of the subnet's pool, which prints as 64 hex
/// digits. A root claim sells alpha on every subnet and names none of them; the
/// transfers out of the pool accounts are what gives it away. Reading the printed
/// event avoids listing every event type of every pallet.
fn netuids_in(text: &str) -> impl Iterator<Item = NetUid> + '_ {
    let named = text.match_indices("NetUid(").filter_map(move |(at, pattern)| {
        let digits: String = text[at + pattern.len()..].chars().take_while(char::is_ascii_digit).collect();
        digits.parse::<u16>().ok().map(NetUid::from)
    });
    let pools = text.split(|c: char| !c.is_ascii_hexdigit()).filter(|run| run.len() == 64).filter_map(|run| {
        let account: [u8; 32] = from_hex(run)?.try_into().ok()?;
        Subtensor::is_subnet_account_id(&AccountId32::new(account))
    });
    named.chain(pools)
}

/// Whether a netuid and a pool account still print the way `netuids_in` reads them.
fn prints_as_expected() -> bool {
    let pool: AccountId32 =
        <Runtime as pallet_subtensor::Config>::SubtensorPalletId::get().into_sub_account_truncating(7u16);
    netuids_in(&format!("{:?} {pool:?}", NetUid::from(7))).map(u16::from).eq([7, 7])
}

/// Result of comparing simulated and real state.
pub struct Comparison {
    pub check: Check,
    /// Differences on untouched subnets after more than one block (see module docs).
    pub drifted: usize,
    /// Largest relative drift per value name, over the subnets no extrinsic touched.
    pub drift: BTreeMap<&'static str, f64>,
    /// Subnets identical to the chain on every value.
    pub exact_subnets: usize,
    /// One line for each subnet (and for the chain-wide values) that differs.
    pub lines: Vec<String>,
}

#[derive(Clone, Copy)]
enum Class {
    Traded,
    Payout,
    Drift,
    Unexplained,
}

fn value(values: &Values, name: &str) -> i128 {
    values.iter().find(|(known, _)| *known == name).map_or(0, |(_, value)| *value)
}

/// Value names in which a payout explains a difference between `ours` and `theirs`.
fn payout_values(ours: &Values, theirs: &Values, epoch_ran: bool) -> &'static [&'static str] {
    // Recycling moves alpha out of `alpha_out` and the issuance into the recycled
    // counter, and burning only counts. So these sums do not depend on how much a
    // payout burned or recycled, and a difference in them has another cause.
    let conserved = ["alpha_out", "alpha_issuance"].iter().all(|name| {
        value(ours, name) + value(ours, "alpha_recycled") == value(theirs, name) + value(theirs, "alpha_recycled")
    });
    if !conserved {
        &[]
    } else if epoch_ran {
        &EPOCH_VALUES
    } else if value(theirs, "alpha_recycled") > value(ours, "alpha_recycled") {
        &QUEUE_VALUES
    } else {
        &[]
    }
}

/// Compares the state simulated from block `base` with the chain's real state.
pub fn compare(base: u64, simulated: &Aggregates, real: &Aggregates, activity: &Activity) -> Comparison {
    let span = real.block.saturating_sub(base);
    let mut result = Comparison {
        check: Check {
            block: real.block,
            ok: true,
            subnets: simulated.subnets.len(),
            max_diff: 0.0,
            failed: Vec::new(),
            values: 0,
            exact: 0,
            traded: 0,
            payouts: 0,
            unexplained: 0,
        },
        drifted: 0,
        drift: BTreeMap::new(),
        exact_subnets: 0,
        lines: Vec::new(),
    };
    let unaccounted = if span > 1 { Class::Drift } else { Class::Unexplained };

    for (netuid, ours) in &simulated.subnets {
        let label = format!("sn{}", u16::from(*netuid));
        let Some(theirs) = real.subnets.get(netuid) else {
            result.lines.push(format!("{label:<6} no longer exists on chain"));
            continue;
        };
        let traded = activity.touched.contains(netuid);
        let epoch_ran = [ours, theirs].into_iter().any(|values| value(values, "last_epoch_block") > i128::from(base));
        let payout_values = payout_values(ours, theirs, epoch_ran);
        let classify = |name: &str| {
            if traded {
                Class::Traded
            } else if payout_values.contains(&name) {
                Class::Payout
            } else {
                unaccounted
            }
        };
        let cause = if traded {
            "traded"
        } else if epoch_ran {
            "epoch ran"
        } else {
            "no extrinsic, no epoch"
        };
        if result.tally(&label, cause, ours, theirs, classify, !traded) {
            result.exact_subnets += 1;
        }
    }
    for netuid in real.subnets.keys().filter(|netuid| !simulated.subnets.contains_key(netuid)) {
        result.lines.push(format!("sn{:<4} registered after block {base}", u16::from(*netuid)));
    }
    // Chain-wide totals move with every fee and trade, so any extrinsic explains them.
    let classify = |_: &str| if activity.extrinsics { Class::Traded } else { unaccounted };
    let cause = if activity.extrinsics { "extrinsics ran" } else { "no extrinsics" };
    result.tally("chain", cause, &simulated.chain, &real.chain, classify, false);
    result
}

impl Comparison {
    /// Counts one group of values and writes its line if anything differs. Returns
    /// whether the whole group is identical.
    fn tally(
        &mut self,
        label: &str,
        cause: &str,
        ours: &Values,
        theirs: &Values,
        classify: impl Fn(&str) -> Class,
        track_drift: bool,
    ) -> bool {
        let mut differing = Vec::new();
        let mut unexplained = false;
        for ((name, simulated), (_, real)) in ours.iter().zip(theirs) {
            self.check.values += 1;
            if simulated == real {
                self.check.exact += 1;
                continue;
            }
            debug!("{label} {name}: simulated {simulated}, chain {real}");
            match classify(name) {
                Class::Traded => self.check.traded += 1,
                Class::Payout => self.check.payouts += 1,
                Class::Drift => self.drifted += 1,
                Class::Unexplained => {
                    self.check.unexplained += 1;
                    self.check.ok = false;
                    self.check.max_diff = self.check.max_diff.max((*simulated - *real).unsigned_abs() as f64);
                    if !self.check.failed.contains(name) {
                        self.check.failed.push(name);
                    }
                    unexplained = true;
                }
            }
            let relative = (*real != 0).then(|| (*simulated - *real) as f64 / real.unsigned_abs() as f64);
            if track_drift && let Some(relative) = relative {
                let worst = self.drift.entry(name).or_default();
                *worst = worst.max(relative.abs());
            }
            differing.push(match relative {
                Some(relative) => format!("{name} {relative:+.1e}"),
                None => format!("{name} {simulated} vs 0"),
            });
        }
        if differing.is_empty() {
            return true;
        }
        let shown = differing.iter().take(6).cloned().collect::<Vec<_>>().join(", ");
        let more = differing.len().saturating_sub(6);
        let more = if more > 0 { format!(", and {more} more") } else { String::new() };
        let flag = if unexplained { "UNEXPLAINED " } else { "" };
        self.lines.push(format!("{label:<6} {flag}{cause}: {shown}{more}"));
        false
    }

    /// One-line summary.
    pub fn summary(&self) -> String {
        let Check { block, values, exact, traded, payouts, unexplained, .. } = self.check;
        let mut parts = vec![format!("{exact}/{values} values exact at block {block}")];
        for (count, what) in [
            (traded, "on subnets extrinsics touched"),
            (payouts, "in burn and recycle accounting"),
            (self.drifted, "drifted"),
            (unexplained, "UNEXPLAINED"),
        ] {
            if count > 0 {
                parts.push(format!("{count} {what}"));
            }
        }
        parts.join(", ")
    }
}

/// How a check ended.
pub enum Outcome {
    Checked(Comparison),
    /// The block to compare with has not been produced yet.
    NotYet,
    /// The comparison cannot be made, and why.
    Unavailable(String),
}

/// Fetches the chain's real state for comparisons. Remembers which keys that takes.
#[derive(Default)]
pub struct Checker {
    plan: Option<Plan>,
}

impl Checker {
    /// Compares `simulated`, reached by simulating from `base`, with the chain's block
    /// of the same number.
    pub fn check(
        &mut self,
        rpc: &mut Rpc,
        base: &Head,
        simulated: &Aggregates,
        max_scan_keys: usize,
    ) -> Result<Outcome, RpcError> {
        // Collect what extrinsics did in every block of the span.
        let events_key = frame_support::storage::storage_prefix(b"System", b"Events").to_vec();
        let mut activity = Activity::default();
        let mut hash = base.hash.clone();
        for number in base.number + 1..=simulated.block {
            let Some(next) = rpc.block_hash(number)? else { return Ok(Outcome::NotYet) };
            if number == base.number + 1 && rpc.block(&next)?.parent != base.hash {
                return Ok(Outcome::Unavailable(format!("block {} was replaced by a fork", base.number)));
            }
            let events = rpc.storage_many(std::slice::from_ref(&events_key), &next)?.pop().flatten();
            if let Err(reason) = activity.add_block(&events.unwrap_or_default()) {
                return Ok(Outcome::Unavailable(reason));
            }
            hash = next;
        }

        let mut state = RemoteState::new(hash, sim::stubbed_items(), sim::discarded_items(), max_scan_keys);
        if let Some(plan) = &self.plan {
            state.preload(rpc, plan)?;
        }
        let real = match state.execute(rpc, aggregates) {
            Ok(real) => real,
            Err(reason) => return Ok(Outcome::Unavailable(reason)),
        };
        self.plan = Some(state.plan());
        Ok(Outcome::Checked(compare(base.number, simulated, &real, &activity)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn netuids_are_read_from_event_text() {
        // The exact forms the check relies on.
        assert!(prints_as_expected());
        let pool = format!("{}{}", "6d6f646c73756274656e73722c00", "0".repeat(36));
        let other = "9fe89c0f4bc7d238d584c32595b10299728a476d19b6a2ccb3216015d44d6c2f";
        let text = format!(
            "StakeAdded({other} (5FgNa2o3...), 100, NetUid(64), 3) Moved {{ from: NetUid(1), to: NetUid(120) }} \
             NetUidStorageIndex(9) Transfer {{ from: {pool} (5EYCAe5j...), to: {other} (5FgNa2o3...) }}"
        );
        let found: Vec<u16> = netuids_in(&text).map(u16::from).collect();
        assert_eq!(found, vec![64, 1, 120, 44]);
    }

    fn state(block: u64, tao_in: i128, alpha_out: i128, alpha_recycled: i128, last_epoch: i128) -> Aggregates {
        let values = vec![
            ("tao_in", tao_in),
            ("alpha_out", alpha_out),
            ("alpha_issuance", alpha_out + 100),
            ("alpha_recycled", alpha_recycled),
            ("last_epoch_block", last_epoch),
        ];
        Aggregates {
            block,
            chain: vec![("total_stake", 1000)],
            subnets: BTreeMap::from([(NetUid::from(1), values.clone()), (NetUid::from(2), values)]),
        }
    }

    #[test]
    fn differences_are_attributed() {
        let quiet = Activity::default();
        let chain = state(11, 5, 70, 3, 2);
        // Identical states: everything exact.
        let same = compare(10, &state(11, 5, 70, 3, 2), &chain, &quiet);
        assert_eq!((same.check.values, same.check.exact, same.exact_subnets), (11, 11, 2));
        assert!(same.lines.is_empty());

        // A pool difference with no extrinsic and no epoch is unexplained.
        let off = compare(10, &state(11, 6, 70, 3, 2), &chain, &quiet);
        assert_eq!(off.check.unexplained, 2);
        assert_eq!((off.check.ok, off.check.max_diff, &off.check.failed), (false, 1.0, &vec!["tao_in"]));
        assert!(same.check.ok && same.check.failed.is_empty());
        assert!(off.lines.iter().all(|line| line.contains("UNEXPLAINED")));

        // The same difference on subnets an extrinsic touched is expected.
        let busy = Activity { touched: BTreeSet::from([NetUid::from(1), NetUid::from(2)]), extrinsics: true };
        let traded = compare(10, &state(11, 6, 70, 3, 2), &chain, &busy);
        assert_eq!((traded.check.traded, traded.check.unexplained), (2, 0));

        // The chain's queue recycled one alpha the simulation still counts as outstanding.
        let queue = compare(10, &state(11, 5, 71, 2, 2), &chain, &quiet);
        assert_eq!((queue.check.payouts, queue.check.unexplained), (6, 0));
        // Between epochs the simulation cannot have recycled more than the chain. At an epoch it can.
        let reverse = compare(10, &state(11, 5, 69, 4, 2), &chain, &quiet);
        assert_eq!((reverse.check.payouts, reverse.check.unexplained), (0, 6));
        let epoch = compare(10, &state(11, 5, 69, 4, 11), &state(11, 5, 70, 3, 11), &quiet);
        assert_eq!((epoch.check.payouts, epoch.check.unexplained), (6, 0));
        // Alpha that appears from nowhere is never a payout, and neither is a pool difference.
        let leak = compare(10, &state(11, 5, 71, 3, 11), &state(11, 5, 70, 3, 11), &quiet);
        assert_eq!((leak.check.payouts, leak.check.unexplained), (0, 4));
        let pool = compare(10, &state(11, 6, 69, 4, 11), &state(11, 5, 70, 3, 11), &quiet);
        assert_eq!((pool.check.payouts, pool.check.unexplained), (6, 2));

        // Over several blocks, untouched subnets drift instead.
        let later = compare(10, &state(13, 6, 70, 3, 2), &state(13, 5, 70, 3, 2), &quiet);
        assert_eq!((later.drifted, later.check.unexplained), (2, 0));
        assert!((later.drift["tao_in"] - 0.2).abs() < 1e-12);
    }
}
