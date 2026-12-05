//! Tests on a small chain built from the runtime's genesis: one subnet registered and
//! started through real extrinsics, stake added, blocks produced by the same code path
//! the forecast uses. No node or network access needed.

use std::collections::BTreeMap;

use frame_support::traits::StorageInfoTrait;
use node_subtensor_runtime::{
    AllPalletsWithSystem, AuraConfig, BalancesConfig, Header, Runtime, RuntimeCall, RuntimeGenesisConfig,
    RuntimeOrigin, SubtensorModuleConfig,
};
use sp_core::twox_128;
use sp_runtime::{
    BuildStorage,
    traits::{Dispatchable, Header as _},
};
use sp_state_machine::{Backend, TestExternalities};
use subtensor_runtime_common::{AccountId, AlphaBalance, NetUid, NetUidStorageIndex};

use crate::{
    flat::{self, FlatExt, State},
    metrics, report,
    sim,
};

const TAO: u64 = 1_000_000_000;

fn coldkey() -> AccountId {
    AccountId::from([1u8; 32])
}
fn hotkey() -> AccountId {
    AccountId::from([2u8; 32])
}
fn staker() -> AccountId {
    AccountId::from([3u8; 32])
}

fn dispatch(who: &AccountId, call: pallet_subtensor::Call<Runtime>) {
    let name = format!("{call:?}");
    RuntimeCall::SubtensorModule(call)
        .dispatch(RuntimeOrigin::signed(who.clone()))
        .unwrap_or_else(|e| panic!("{name}: {e:?}"));
}

/// Genesis + one started dynamic subnet with some stake. Returns the state and the
/// header of the last block.
fn small_chain() -> (TestExternalities<sp_runtime::traits::BlakeTwo256>, Header, NetUid) {
    let balance = 10_000_000 * TAO;
    let storage = RuntimeGenesisConfig {
        balances: BalancesConfig {
            balances: vec![(coldkey(), balance.into()), (staker(), balance.into())],
            ..Default::default()
        },
        aura: AuraConfig { authorities: vec![sp_core::sr25519::Public::from_raw([7u8; 32]).into()] },
        subtensor_module: SubtensorModuleConfig {
            balances_issuance: (2 * balance).into(),
            start_call_delay: Some(0),
            ..Default::default()
        },
        ..Default::default()
    }
    .build_storage()
    .expect("genesis builds");
    let mut ext = TestExternalities::new(storage);
    let mut header = Header::new(0, Default::default(), Default::default(), Default::default(), Default::default());
    let netuid = ext.execute_with(|| {
        header = sim::next_block(&header);
        dispatch(&coldkey(), pallet_subtensor::Call::register_network { hotkey: hotkey() });
        let netuid = pallet_subtensor::NetworksAdded::<Runtime>::iter_keys()
            .find(|n| pallet_subtensor::SubnetOwner::<Runtime>::get(n) == coldkey())
            .expect("subnet registered");
        dispatch(&coldkey(), pallet_subtensor::Call::start_call { netuid });
        dispatch(
            &staker(),
            pallet_subtensor::Call::add_stake {
                hotkey: hotkey(),
                netuid,
                amount_staked: (1_000 * TAO).into(),
            },
        );
        header = sim::next_block(&header);
        netuid
    });
    ext.commit_all().expect("commit");
    (ext, header, netuid)
}

#[test]
fn metrics_on_a_fresh_subnet() {
    let (mut ext, _, netuid) = small_chain();
    let snap = ext.execute_with(metrics::collect);
    assert_eq!(snap.block, 2);
    let n = snap.subnets.iter().find(|s| s.netuid == u16::from(netuid)).expect("listed");
    assert!(n.tao_in > 0.0 && n.alpha_in > 0.0, "{n:?}");
    assert!((n.price - n.tao_in / n.alpha_in).abs() < 1e-15);
    assert!(n.alpha_staked > 0.0);
    // Selling everything held leaves less TAO and a lower price.
    assert!(n.tao_locked < n.tao_in && n.low_price < n.spot);
    // Alpha is conserved: nothing was burned on a fresh subnet beyond the counter.
    let burned = (n.alpha_out - n.alpha_held()).max(0.0);
    assert!((burned - n.alpha_burned_counter).abs() < 1e-6, "{burned} vs {}", n.alpha_burned_counter);
    assert!(n.eq_price.is_finite() && n.eq_price > 0.0);
    assert_eq!(n.dereg_rank, None, "a new subnet is immune");
    assert!(n.immunity_left > 0);
}

#[test]
fn simulation_runs_all_scenarios() {
    let (mut ext, header, netuid) = small_chain();
    let base = flat::base_from(&mut ext).expect("flat copy");
    let published = std::sync::Mutex::new(vec![]);
    // Two horizons: 12 hours, then 1 day (only the first 7200 blocks are simulated).
    let horizons = sim::parse_horizons("1d,12h").unwrap();
    assert_eq!(horizons.iter().map(|h| h.blocks).collect::<Vec<_>>(), [3600, 7200]);
    let actors = sim::Actors::default();
    let progress = std::sync::Mutex::new(vec![]);
    let runs = crate::follow::run_scenarios(
        &base,
        &header,
        &horizons,
        &actors,
        &sim::Steps::exact(),
        &|runs: &[sim::Trajectory]| published.lock().unwrap().push(sim::forecast(0, &horizons, runs).from_block),
        &|blocks| progress.lock().unwrap().push(blocks),
    );
    // Progress comes every 900 blocks (for the ETA in the meta), never backwards.
    let progress = progress.into_inner().unwrap();
    assert!(progress.windows(2).all(|w| w[0] <= w[1]) && progress.contains(&900), "{progress:?}");
    assert_eq!(progress.last(), Some(&7200));
    assert_eq!(crate::report::eta_seconds(30.0, 900, 7200), Some(210.0));
    assert_eq!(crate::report::eta_seconds(30.0, 0, 7200), None);
    assert_eq!(
        *published.lock().unwrap(),
        vec![vec![Some(0), None], vec![Some(0), Some(0)]],
        "each horizon published once"
    );
    assert_eq!(runs.len(), 3);
    for run in &runs {
        assert_eq!(run.blocks, sim::BLOCKS_PER_DAY);
        let (p0, y0) = run.samples[&0][&u16::from(netuid)];
        let (p1, _) = run.samples[&sim::BLOCKS_PER_DAY][&u16::from(netuid)];
        assert!(p0 > 0.0 && p1 > 0.0, "{:?}", run.scenario);
        assert!(y0.abs() < 1e-12 || y0.is_nan());
    }
    let from = u64::from(header.number);
    let forecast = sim::forecast(from, &horizons, &runs);
    let f = &forecast.subnets[&u16::from(netuid)];
    assert!(f.price_drop_h[0].is_some() && f.net_yield.is_some());
    assert!(f.est_yield_4w.is_none(), "no 4-week values from a 1-day run");
    assert_eq!(forecast.from_block, [Some(from), Some(from)]);

    // Complete: every horizon reached; a run that stopped early is not.
    assert!(forecast.complete());
    assert_eq!(forecast.block(), Some(from));
    let partial = sim::Forecast { from_block: vec![Some(9), None], ..forecast.clone() };
    assert!(!partial.complete());
}

#[test]
fn step_schedules_parse_and_align() {
    let s = sim::Steps::parse("1@1d, 10@7d, 120").unwrap();
    assert_eq!(s.parts, vec![(1, 7200), (10, 7 * 7200), (120, u32::MAX)]);
    assert_eq!(s.label(), "1@1d,10@7d,120");
    assert!(sim::Steps::parse("1").unwrap().is_exact() && !s.is_exact());
    for bad in ["", "7", "1@1d", "10@7d,1@1d,30", "0", "1@x,10"] {
        assert!(sim::Steps::parse(bad).is_err(), "{bad:?}");
    }
    // Steps end on multiples of themselves, stop at checkpoints and schedule changes.
    let s = sim::Steps::parse("60").unwrap();
    assert_eq!(s.step_at(0, &[7200], 9_650_423), 60 - 9_650_423 % 60);
    assert_eq!(s.step_at(37, &[7200], 9_650_460), 60);
    assert_eq!(s.step_at(7190, &[7200], 9_657_600), 10);
    let s = sim::Steps::parse("1@1d,120").unwrap();
    assert_eq!(s.step_at(7199, &[50_400], 1_000_000), 1);
    assert_eq!(s.step_at(7200, &[50_400], 1_000_000), 120 - 1_000_000 % 120);
    assert_eq!(sim::Steps::exact().step_at(5, &[10], 77), 1);
}

#[test]
fn stepped_simulation_stays_close_to_per_block() {
    // One day of a fresh subnet, per block and in 60-block steps: the emission and the
    // price EMAs of a step stand for 60 blocks, epochs keep their blocks.
    let (mut ext, header, netuid) = small_chain();
    let base = flat::base_from(&mut ext).expect("flat copy");
    let none = &|_: &sim::Trajectory| {};
    let actors = sim::Actors::default();
    let day = sim::BLOCKS_PER_DAY;
    let price = |steps: &sim::Steps| {
        let t = sim::simulate(FlatExt::new(base.clone()), &header, &[day], sim::Scenario::Hold, &actors, steps, none);
        assert_eq!(t.blocks, day);
        t.samples[&day][&u16::from(netuid)].0
    };
    let (p1_parsed, p1, p60) = (price(&sim::Steps::parse("1").unwrap()), price(&sim::Steps::exact()), price(&sim::Steps::parse("60").unwrap()));
    assert_eq!(p1_parsed, p1, "a one-block schedule is the per-block run");
    assert!((p60 / p1 - 1.0).abs() < 0.01, "price {p1} vs {p60}");
}

#[test]
fn horizons_are_named_like_the_python_backend() {
    let h = sim::parse_horizons(" 4w,1D,7d,3d,28d").unwrap();
    let names: Vec<(String, String)> = h.iter().map(|h| (h.yield_name(), h.drop_name())).collect();
    let want = [("day", "one_day"), ("3d", "3d"), ("week", "one_week"), ("4week", "four_weeks")];
    assert_eq!(names, want.map(|(a, b)| (a.to_string(), b.to_string())), "4w and 28d are one horizon");
    assert_eq!(sim::parse_horizons("none").unwrap(), []);
    assert!(sim::parse_horizons("7x").is_err() && sim::parse_horizons("0d").is_err());
    assert!(sim::parse_horizons("366d").is_err());
    let days = |d| sim::horizons_for_days(d).into_iter().map(|h| h.label).collect::<Vec<_>>();
    assert_eq!(days(28), ["1d", "7d", "28d"]);
    assert_eq!(days(3), ["1d", "3d"]);
    assert!(days(0).is_empty());
    for key in ["yield_per_3d", "price_drop_12h", "net_yield_per_4week_no_root_sell", "yield_4wpct"] {
        assert!(report::is_forecast_key(key), "{key}");
    }
    assert!(!report::is_forecast_key("yield_per_year"));
}

/// Run `blocks` blocks with `actors` on a flat copy of `base`; returns what `inspect` reads
/// at the end and the actors' counters.
fn run_actors<R>(
    base: &flat::Base,
    header: &Header,
    blocks: u64,
    actors: sim::Actors,
    inspect: impl FnOnce() -> R,
) -> (R, sim::ActorSet) {
    let mut ext = FlatExt::new(base.clone());
    let mut cast = ext.execute_with(|| actors.start());
    let mut h = header.clone();
    for _ in 0..blocks {
        h = ext.execute_with(|| sim::next_block_with(&h, |n| cast.in_block(n, 1)));
        ext.commit();
    }
    (ext.execute_with(inspect), cast)
}

fn now() -> u64 {
    u64::from(frame_system::Pallet::<Runtime>::block_number())
}

#[test]
fn actors_parse() {
    assert_eq!(sim::Actors::parse("oracle,weights", None), Ok(sim::Actors::default()));
    let all = sim::Actors { registrations: true, ..sim::Actors::default() };
    assert_eq!(sim::Actors::parse("all", None), Ok(all.clone()));
    assert_eq!(sim::Actors::parse("oracle,weights,registrations", None), Ok(all));
    assert_eq!(sim::Actors::parse("none", None), Ok(sim::Actors::NONE));
    assert_eq!(sim::Actors::parse("", None), Ok(sim::Actors::NONE));
    let a = sim::Actors::parse("oracle,weights", None).unwrap();
    assert!(a.oracle && a.weights && !a.registrations);
    let a = sim::Actors::parse(" Oracle ", Some(412.5)).unwrap();
    assert_eq!(a, sim::Actors { oracle: true, tao_usd: Some(412_500_000_000), ..sim::Actors::NONE });
    assert!(sim::Actors::parse("oracle,trading", None).is_err());
    assert!(sim::Actors::parse("oracle", Some(-1.0)).is_err());
}

#[test]
fn validators_keep_setting_their_weights() {
    let (mut ext, header, netuid) = small_chain();
    let index = NetUidStorageIndex::from(netuid);
    let (tempo, cutoff) = ext.execute_with(|| {
        // The owner's validator sets a self-weight, as on a subnet without commit-reveal.
        pallet_subtensor::CommitRevealWeightsEnabled::<Runtime>::insert(netuid, false);
        pallet_subtensor::WeightsSetRateLimit::<Runtime>::insert(netuid, 0);
        dispatch(
            &hotkey(),
            pallet_subtensor::Call::set_weights { netuid, dests: vec![0], weights: vec![u16::MAX], version_key: 0 },
        );
        assert_eq!(pallet_subtensor::LastUpdate::<Runtime>::get(index)[0], now());
        let tempo = u64::from(pallet_subtensor::Tempo::<Runtime>::get(netuid));
        (tempo, pallet_subtensor::Pallet::<Runtime>::get_activity_cutoff_blocks(netuid))
    });
    ext.commit_all().expect("commit");
    let base = flat::base_from(&mut ext).expect("flat copy");
    let start = u64::from(header.number);
    let blocks = cutoff + 2 * (tempo + 1);
    let last_update = || (now(), pallet_subtensor::LastUpdate::<Runtime>::get(index)[0]);

    // With the actor: a weight set once per epoch, so the validator stays active.
    let weights_only = sim::Actors { weights: true, ..sim::Actors::NONE };
    let ((end, updated), cast) = run_actors(&base, &header, blocks, weights_only.clone(), last_update);
    let setters = cast.weights.as_ref().expect("on");
    assert_eq!(setters.validators(), 1);
    assert!(setters.refused.is_empty(), "{:?}", setters.refused);
    assert!(setters.set >= blocks / (tempo + 1), "{} sets in {blocks} blocks", setters.set);
    assert!(updated + tempo + 1 >= end && updated + cutoff >= end, "active: {updated} at {end}");

    // In a void the validator ages out of consensus.
    let ((end, updated), _) = run_actors(&base, &header, blocks, sim::Actors::NONE, last_update);
    assert_eq!(updated, start);
    assert!(updated + cutoff < end, "inactive after the cutoff");

    // With commit-reveal on, a weight set would leave `LastUpdate` alone (the pallet
    // writes it at the commit): the validator commits, stays active, and its revealed row
    // stays as it was, since the commit is never revealed.
    let row = ext.execute_with(|| {
        pallet_subtensor::CommitRevealWeightsEnabled::<Runtime>::insert(netuid, true);
        pallet_subtensor::Weights::<Runtime>::get(index, 0)
    });
    ext.commit_all().expect("commit");
    let base = flat::base_from(&mut ext).expect("flat copy");
    let inspect = || {
        let pending: usize =
            pallet_subtensor::TimelockedWeightCommits::<Runtime>::iter_prefix(index).map(|(_, q)| q.len()).sum();
        (now(), pallet_subtensor::LastUpdate::<Runtime>::get(index)[0], pallet_subtensor::Weights::<Runtime>::get(index, 0), pending)
    };
    let ((end, updated, kept, pending), cast) = run_actors(&base, &header, blocks, weights_only.clone(), inspect);
    let setters = cast.weights.as_ref().expect("on");
    assert!(setters.refused.is_empty(), "{:?}", setters.refused);
    assert_eq!(setters.set, 0);
    assert!(setters.committed >= blocks / (tempo + 1), "{} commits in {blocks} blocks", setters.committed);
    assert!(updated + tempo + 1 >= end && updated + cutoff >= end, "active: {updated} at {end}");
    assert_eq!(kept, row, "weights held");
    assert!(pending <= 4, "unrevealed commits are dropped after their reveal epoch: {pending} pending");

    // An active validator with no row (as sn132's uid 0 at block 9635978) commits too,
    // where commit-reveal is on, and its row stays empty.
    ext.execute_with(|| {
        pallet_subtensor::Weights::<Runtime>::remove(index, 0);
        pallet_subtensor::ValidatorPermit::<Runtime>::mutate(netuid, |p| p[0] = true);
        pallet_subtensor::MinAllowedWeights::<Runtime>::insert(netuid, 1);
    });
    ext.commit_all().expect("commit");
    let base = flat::base_from(&mut ext).expect("flat copy");
    let ((end, updated, kept, _), cast) = run_actors(&base, &header, blocks, weights_only.clone(), inspect);
    let setters = cast.weights.as_ref().expect("on");
    assert_eq!(setters.validators(), 1);
    assert!(setters.refused.is_empty(), "{:?}", setters.refused);
    assert!(setters.committed >= blocks / (tempo + 1), "{} commits in {blocks} blocks", setters.committed);
    assert!(updated + cutoff >= end, "active without a row: {updated} at {end}");
    assert!(kept.is_empty());

    // Where commit-reveal is off it can only set an empty row, which a subnet asking for
    // at least one weight refuses: it is left to age out. With no minimum it re-sets.
    ext.execute_with(|| pallet_subtensor::CommitRevealWeightsEnabled::<Runtime>::insert(netuid, false));
    ext.commit_all().expect("commit");
    let base = flat::base_from(&mut ext).expect("flat copy");
    let (_, cast) = run_actors(&base, &header, blocks, weights_only.clone(), inspect);
    assert_eq!(cast.weights.as_ref().expect("on").validators(), 0);
    ext.execute_with(|| pallet_subtensor::MinAllowedWeights::<Runtime>::insert(netuid, 0));
    ext.commit_all().expect("commit");
    let base = flat::base_from(&mut ext).expect("flat copy");
    let ((end, updated, kept, _), cast) = run_actors(&base, &header, blocks, weights_only, inspect);
    let setters = cast.weights.as_ref().expect("on");
    assert!(setters.refused.is_empty(), "{:?}", setters.refused);
    assert!(setters.set >= blocks / (tempo + 1), "{} sets in {blocks} blocks", setters.set);
    assert!(updated + cutoff >= end, "active: {updated} at {end}");
    assert!(kept.is_empty());
}

fn owner2() -> AccountId {
    AccountId::from([4u8; 32])
}
fn hotkey2() -> AccountId {
    AccountId::from([5u8; 32])
}
fn oracle() -> AccountId {
    AccountId::from([6u8; 32])
}

/// `small_chain` plus a second started subnet, the target of a 10 % gamma share of the
/// first, and a TAO/USD oracle that fed once (200 USD). Returns (state, header, source,
/// target).
fn gamma_chain() -> (TestExternalities<sp_runtime::traits::BlakeTwo256>, Header, NetUid, NetUid) {
    let (mut ext, mut header, source) = small_chain();
    let target = ext.execute_with(|| {
        RuntimeCall::Balances(node_subtensor_runtime::BalancesCall::transfer_keep_alive {
            dest: owner2().into(),
            value: (100_000 * TAO).into(),
        })
        .dispatch(RuntimeOrigin::signed(coldkey()))
        .expect("funded");
        // (Genesis rate-limits network registrations chain-wide.)
        pallet_subtensor::NetworkRateLimit::<Runtime>::put(0);
        dispatch(&owner2(), pallet_subtensor::Call::register_network { hotkey: hotkey2() });
        let target = pallet_subtensor::NetworksAdded::<Runtime>::iter_keys()
            .find(|n| pallet_subtensor::SubnetOwner::<Runtime>::get(n) == owner2())
            .expect("second subnet registered");
        dispatch(&owner2(), pallet_subtensor::Call::start_call { netuid: target });
        dispatch(
            &staker(),
            pallet_subtensor::Call::add_stake { hotkey: hotkey2(), netuid: target, amount_staked: (1_000 * TAO).into() },
        );
        // What root's admin calls set on mainnet: gamma on, the share, the oracle account.
        pallet_subtensor::GammaEnabled::<Runtime>::put(true);
        pallet_subtensor::SubnetGammaEnabled::<Runtime>::insert(target, true);
        pallet_subtensor::SubnetGammaEmission::<Runtime>::mutate(source, |shares| {
            shares.try_push((target, u64::MAX / 10)).expect("room for a share")
        });
        pallet_subtensor::TaoUsdPriceOracle::<Runtime>::put(oracle());
        header = sim::next_block(&header);
        dispatch(&oracle(), pallet_subtensor::Call::feed_tao_usd_price { price: 200 * TAO });
        header = sim::next_block(&header);
        target
    });
    ext.commit_all().expect("commit");
    (ext, header, source, target)
}

#[test]
fn oracle_keeps_gamma_converting() {
    let (mut ext, header, source, target) = gamma_chain();
    let tempo = ext.execute_with(|| u64::from(pallet_subtensor::Tempo::<Runtime>::get(source)));
    let base = flat::base_from(&mut ext).expect("flat copy");
    // Past the feed's maximum age, then two more epochs of the source subnet.
    let blocks = pallet_subtensor::TAO_USD_PRICE_MAX_AGE + 2 * (tempo + 1) + 2;
    let read = || {
        let gamma = pallet_subtensor::GammaDeposits::<Runtime>::get(target, hotkey())
            .map_or(0, |d| u64::from(d.balance));
        let unconverted = u64::from(pallet_subtensor::UnconvertedGammaEmission::<Runtime>::get(source, target));
        let price = pallet_subtensor::Pallet::<Runtime>::mint_tao_usd_price(now()).ok();
        let feed = pallet_subtensor::TaoUsdPrice::<Runtime>::get().map(|s| s.feed);
        (gamma, unconverted, price, feed)
    };

    // In a void the feed expires: gamma minting refuses every conversion and the alpha
    // allotted to the share piles up.
    let ((gamma_void, unconverted_void, price, _), _) = run_actors(&base, &header, blocks, sim::Actors::NONE, read);
    assert_eq!(price, None, "feed expired");
    assert!(unconverted_void > 0);

    // The oracle keeps feeding its last price: the share keeps converting.
    let oracle_only = sim::Actors { oracle: true, ..sim::Actors::NONE };
    let ((gamma, unconverted, price, feed), cast) = run_actors(&base, &header, blocks, oracle_only, read);
    let feeder = cast.oracle.as_ref().expect("on");
    assert_eq!(feeder.refused, 0);
    assert!(u64::from(feeder.fed) >= blocks / sim::ORACLE_FEED_EVERY - 1, "{} feeds", feeder.fed);
    assert_eq!(feed, Some(200 * TAO));
    assert_eq!(price, Some(200 * TAO));
    assert!(gamma > gamma_void, "converted: {gamma} vs {gamma_void}");
    assert!(unconverted < unconverted_void, "{unconverted} vs {unconverted_void}");

    // A given price: the feed moves at once, the accepted price ramps toward it.
    let at_300 = sim::Actors { oracle: true, tao_usd: Some(300 * TAO), ..sim::Actors::NONE };
    let ((_, _, price, feed), _) = run_actors(&base, &header, 50, at_300, read);
    assert_eq!(feed, Some(300 * TAO));
    let price = price.expect("fresh");
    assert!(price > 200 * TAO && price < 300 * TAO, "ramping: {price}");
}

#[test]
fn neurons_keep_registering_at_the_recent_rate() {
    // 100 blocks of history with 2 registrations near the end: 2 per 100 blocks.
    let (mut ext, mut header, netuid) = small_chain();
    ext.execute_with(|| {
        for _ in 0..98 {
            header = sim::next_block(&header);
        }
        for seed in [10u8, 11] {
            dispatch(&staker(), pallet_subtensor::Call::burned_register { netuid, hotkey: AccountId::from([seed; 32]) });
        }
    });
    ext.commit_all().expect("commit");
    // The window: since the subnet was registered (shorter than its immunity period).
    let (window, start_burn) = ext.execute_with(|| {
        let window = now() - pallet_subtensor::NetworkRegisteredAt::<Runtime>::get(netuid);
        (window, u64::from(pallet_subtensor::Pallet::<Runtime>::get_burn(netuid)))
    });
    let dear = flat::base_from(&mut ext).expect("flat copy");
    // The same chain where a registration does not raise the burn price.
    // (and whose two registrations burned 2 x the price now: see the counters below)
    let counter = 1_000_000 + 2 * start_burn;
    ext.execute_with(|| {
        pallet_subtensor::BurnIncreaseMult::<Runtime>::insert(netuid, substrate_fixed::types::U64F64::from_num(1));
        pallet_subtensor::RAORecycledForRegistration::<Runtime>::insert(netuid, subtensor_runtime_common::TaoBalance::from(counter));
    });
    ext.commit_all().expect("commit");
    let flat_price = flat::base_from(&mut ext).expect("flat copy");
    let read = || {
        (
            u64::from(pallet_subtensor::SubnetTAO::<Runtime>::get(netuid)),
            pallet_subtensor::SubnetworkN::<Runtime>::get(netuid),
            u64::from(pallet_subtensor::Pallet::<Runtime>::get_burn(netuid)),
        )
    };
    let registering = sim::Actors { registrations: true, ..sim::Actors::NONE };

    // A steady burn price: the measured rate, 2 per `window` blocks.
    let (tao_void, n_void, _) = run_actors(&flat_price, &header, 200, sim::Actors::NONE, read).0;
    let ((tao, n, _), cast) = run_actors(&flat_price, &header, 200, registering.clone(), read);
    let r = cast.registrations.as_ref().expect("on");
    assert!(r.refused.is_empty(), "{:?}", r.refused);
    assert!((r.per_day() - 2.0 / window as f64 * 7200.0).abs() < 1e-9, "{} per day", r.per_day());
    assert!((3..=5).contains(&r.registered), "{} registrations in 200 blocks", r.registered);
    assert_eq!(u64::from(n), u64::from(n_void) + r.registered, "each one takes a UID");
    assert!(tao > tao_void, "the burns went into the pool: {tao} vs {tao_void}");
    let steady = r.registered;

    // Priced from the counters: registrations that burned what the price is now register
    // as before; registrations that burned nothing (the owner has since raised the
    // minimum burn, say) mean nobody pays the price now.
    let history = |burned: u64| {
        let recycled = [(u16::from(netuid), counter - burned)].into_iter().collect();
        // From the subnet's registration: the two registrations above.
        let h = sim::RegistrationHistory { block: u64::from(header.number) - window, recycled };
        sim::Actors { registrations: true, history: Some(std::sync::Arc::new(h)), ..sim::Actors::NONE }
    };
    let (_, cast) = run_actors(&flat_price, &header, 200, history(2 * start_burn), read);
    let r = cast.registrations.as_ref().expect("on");
    assert_eq!((r.priced, r.registered), (1, steady));
    let (_, cast) = run_actors(&flat_price, &header, 200, history(0), read);
    let r = cast.registrations.as_ref().expect("on");
    assert_eq!((r.priced, r.registered), (1, 0));

    // Each registration raises the price by 26 %: the next one waits until it has decayed
    // back to the starting price, so fewer happen and the price stays within one raise.
    let ((_, _, burn), cast) = run_actors(&dear, &header, 200, registering, read);
    let r = cast.registrations.as_ref().expect("on");
    assert!(r.refused.is_empty(), "{:?}", r.refused);
    assert!(r.registered >= 1 && r.registered < steady, "{} vs {steady}", r.registered);
    assert!(r.waited > 0);
    assert!(burn as f64 <= start_burn as f64 * 1.26 + 1.0, "{burn} vs {start_burn}");
}

/// Storage of the pallets whose state the forecast reads.
fn pallet_storage(ext: &mut impl State) -> BTreeMap<Vec<u8>, Vec<u8>> {
    let prefixes: Vec<[u8; 16]> =
        ["SubtensorModule", "Swap", "AlphaAssets", "Balances"].map(|p| twox_128(p.as_bytes())).to_vec();
    ext.execute_with(|| {
        let mut out = BTreeMap::new();
        let mut key = Vec::new();
        while let Some(next) = sp_io::storage::next_key(&key) {
            if prefixes.iter().any(|p| next.starts_with(p)) {
                out.insert(next.clone(), sp_io::storage::get(&next).expect("listed").to_vec());
            }
            key = next;
        }
        out
    })
}

/// The flat backend must give the runtime exactly the same state as the trie backend.
#[test]
fn flat_backend_matches_trie_backend() {
    let (mut trie, header, _) = small_chain();
    let mut flat = FlatExt::new(flat::base_from(&mut trie).expect("flat copy"));
    let mut h_trie = header.clone();
    let mut h_flat = header;
    for _ in 0..800 {
        h_trie = State::execute_with(&mut trie, || sim::next_block(&h_trie));
        State::commit(&mut trie);
        h_flat = flat.execute_with(|| sim::next_block(&h_flat));
        flat.commit();
    }
    assert_eq!(h_trie.number, h_flat.number);
    let (a, b) = (pallet_storage(&mut trie), pallet_storage(&mut flat));
    assert_eq!(a.len(), b.len());
    for (k, v) in &a {
        assert_eq!(b.get(k), Some(v), "key {}", sp_core::hexdisplay::HexDisplay::from(k));
    }
}

#[test]
fn flat_iteration_skips_deleted_keys() {
    let mut map = BTreeMap::new();
    for k in [b"a1".to_vec(), b"a2".to_vec(), b"a3".to_vec(), b"b1".to_vec()] {
        map.insert(k, vec![1]);
    }
    let mut ext = FlatExt::new(std::sync::Arc::new(map));
    ext.execute_with(|| {
        sp_io::storage::clear(b"a2");
        sp_io::storage::set(b"a25", &[2]);
    });
    ext.commit();
    let keys = ext.execute_with(|| {
        let mut out = vec![];
        let mut k = b"a".to_vec();
        while let Some(n) = sp_io::storage::next_key(&k) {
            out.push(n.clone());
            k = n;
        }
        out
    });
    assert_eq!(keys, vec![b"a1".to_vec(), b"a25".to_vec(), b"a3".to_vec(), b"b1".to_vec()]);
    ext.execute_with(|| {
        let _ = sp_io::storage::clear_prefix(b"a", None);
        assert_eq!(sp_io::storage::next_key(b""), Some(b"b1".to_vec()));
    });
}

#[test]
fn compiled_metadata_hash_matches_runtime() {
    crate::metadata_hash::check().expect("RUNTIME_METADATA_HASH up to date");
}

#[test]
fn json_has_the_python_backend_layout() {
    let (mut ext, header, _) = small_chain();
    let snap = ext.execute_with(metrics::collect);
    let meta = report::Meta {
        block_hash: format!("{:?}", header.hash()),
        spec_version: 1,
        forecast_runs: vec![],
        json_extras: true,
        horizons: sim::parse_horizons(sim::DEFAULT_HORIZONS).unwrap(),
    };
    let doc = report::dtaostats_json(&snap, None, &meta);
    let top: Vec<&str> = doc.as_object().unwrap().keys().map(String::as_str).collect();
    assert_eq!(&top[..2], ["time", "block"]);
    assert_eq!(top.last(), Some(&"meta"));
    let sn = doc.as_object().unwrap().iter().find(|(k, _)| k.starts_with("sn")).unwrap().1;
    let keys: Vec<&str> = sn.as_object().unwrap().keys().map(String::as_str).collect();
    // The Python backend's per-subnet keys, in its order.
    let expected = "price trading_price low_price tao_in alpha_in alpha_out alpha_held alpha_burned \
        alpha_ratio tao_locked tao_dereg_excess liq_price root_prop yield_4wpct burnpct registered_at \
        moving_price eq_price balancer_weight_tao alpha_protocol alpha_staked alpha_pending \
        alpha_burned_counter tao_emission tao_in_emission alpha_in_emission chain_buy_tao \
        alpha_emission burn_share recycle_share owner_share validator_share miner_share gamma_share \
        gamma_targets root_share miner_burn dividend_stake validator_take yield_per_day \
        yield_per_week yield_per_4week yield_per_year price_drop_one_day price_drop_one_week \
        price_drop_four_weeks net_yield_per_4week est_yield_per_4week \
        price_drop_four_weeks_no_root_sell net_yield_per_4week_no_root_sell emitting immune \
        immune_days_left dereg_rank dereg_unfavorable owner_lock_refund age_days takeover_possible \
        takeover_alpha takeover_tao owner TH TH0f X1 X2 stakef phi adebt abought underwater";
    assert_eq!(keys, expected.split_whitespace().collect::<Vec<_>>());
    // The JSON as written: the core keys by default (shared schema), rounded forecasts.
    let core = report::json_view(&serde_json::json!({ "sn1": sn, "meta": { "json_extras": false } }));
    let core_keys: Vec<&str> = core["sn1"].as_object().unwrap().keys().map(String::as_str).collect();
    assert_eq!(core_keys, report::JSON_CORE);
    let full = report::json_view(&doc);
    assert_eq!(full.as_object().unwrap().iter().find(|(k, _)| k.starts_with("sn")).unwrap().1, sn);
    let csv = report::dtaostats_csv(&doc);
    let mut lines = csv.lines();
    assert!(lines.next().unwrap().starts_with("sn,registered_at,price,low_price,low_price/price%"));
    assert_eq!(lines.count(), snap.subnets.len());
    assert_eq!(doc["meta"]["horizons"], serde_json::json!(["1d", "7d", "28d"]));
    assert_eq!(doc["meta"]["forecast_from_block"], serde_json::json!({"1d": null, "7d": null, "28d": null}));

    // Other horizons: keys named by label, still core; 4-week-only keys gone.
    let meta = report::Meta { horizons: sim::parse_horizons("1d,3d").unwrap(), ..meta };
    let doc = report::dtaostats_json(&snap, None, &meta);
    let sn = doc.as_object().unwrap().iter().find(|(k, _)| k.starts_with("sn")).unwrap().1;
    for key in ["yield_per_day", "yield_per_3d", "price_drop_3d", "net_yield_per_3d_no_root_sell"] {
        assert!(sn.get(key).is_some(), "{key}");
    }
    assert!(sn.get("yield_4wpct").is_none() && sn.get("yield_per_week").is_none());
    let core = report::json_view(&serde_json::json!({ "sn1": sn, "meta": { "json_extras": false } }));
    assert!(core["sn1"].get("est_yield_per_3d").is_some());
    let csv = report::dtaostats_csv(&doc);
    let header = csv.lines().next().unwrap();
    assert!(header.contains(",yield_per_day%,") && header.ends_with(",net_yield_per_3d_no_root_sell%"), "{header}");
    assert!(!header.contains("yield_per_week%") && !header.contains("yield_4wpct"), "{header}");
}

#[test]
fn stale_output_fails_the_health_check() {
    let (mut ext, header, _) = small_chain();
    let snap = ext.execute_with(metrics::collect);
    let meta = report::Meta {
        block_hash: format!("{:?}", header.hash()),
        spec_version: 1,
        forecast_runs: vec![],
        json_extras: false,
        horizons: vec![],
    };
    let dir = std::env::temp_dir().join(format!("dtaostats-health-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    assert!(report::health(&dir, 50, 0).is_err(), "no output yet");
    assert_eq!(report::mark_stale(&dir, "r", "c"), Ok(None), "nothing to mark");

    report::write(&dir, &report::dtaostats_json(&snap, None, &meta)).unwrap();
    let time = snap.time as u64;
    assert!(report::health(&dir, 50, time + 49 * 12).is_ok());
    assert!(report::health(&dir, 50, time + 51 * 12).is_err(), "too old");
    assert_eq!(report::published_block(&dir), Some(snap.block as u32));

    let csv = std::fs::read_to_string(dir.join("dtaostats.csv")).unwrap();
    let block = report::mark_stale(&dir, "chain runs spec_version 498", "bump").unwrap();
    assert_eq!(block, Some(snap.block as u32));
    let err = report::health(&dir, 50, time).unwrap_err();
    assert!(err.contains("spec_version 498"), "{err}");
    let doc: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(dir.join("dtaostats.json")).unwrap()).unwrap();
    assert_eq!(doc["meta"]["stale"], true);
    assert_eq!(doc["meta"]["stale_command"], "bump");
    assert_eq!(doc["block"], snap.block, "numbers kept");
    assert_eq!(std::fs::read_to_string(dir.join("dtaostats.csv")).unwrap(), csv, "CSV untouched");

    // A fresh output clears the mark.
    report::write(&dir, &report::dtaostats_json(&snap, None, &meta)).unwrap();
    assert!(report::health(&dir, 50, time).is_ok());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn per_block_archive_keeps_the_last_blocks() {
    let dir = std::env::temp_dir().join(format!("dtaostats-archive-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let output = report::Output { dir: dir.clone(), json_extras: false, archive: Some(dir.join("blocks")), keep: 3 };
    for block in 100..106 {
        let doc = serde_json::json!({ "time": 0.0, "block": block, "sn1": { "price": 1.0, "TH": 2.0 }, "meta": {} });
        output.write(&doc).unwrap();
    }
    let mut kept: Vec<String> = std::fs::read_dir(dir.join("blocks"))
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    kept.sort();
    assert_eq!(kept, ["103.json", "104.json", "105.json"]);
    let archived = std::fs::read_to_string(dir.join("blocks/105.json")).unwrap();
    assert_eq!(archived, std::fs::read_to_string(dir.join("dtaostats.json")).unwrap(), "same as the current file");
    assert!(!archived.contains("TH"), "core keys only, as the current file");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn scrape_plan_covers_storage_values() {
    let (prefixes, keys) = crate::chain::scrape_plan();
    let infos = AllPalletsWithSystem::storage_info();
    let timestamp = infos.iter().find(|i| i.storage_name == b"Now").expect("Timestamp::Now");
    assert!(keys.contains(&timestamp.prefix), "storage values are fetched as keys");
    assert!(!prefixes.contains(&timestamp.prefix));
    assert!(keys.contains(&b":code".to_vec()));
}

#[test]
fn scrape_plan_keeps_the_stake_rows_the_basket_flush_reads() {
    // The basket flush values root dividends through the escrow coldkey's stake
    // (AlphaV2): a lean state without it sold no root dividends.
    let (prefixes, _) = crate::chain::scrape_plan();
    for item in [&b"AlphaV2"[..], b"TotalHotkeyAlpha", b"PendingBasketDeposits"] {
        let prefix = [twox_128(b"SubtensorModule"), twox_128(item)].concat();
        assert!(prefixes.contains(&prefix), "{} is fetched", String::from_utf8_lossy(item));
    }
}

#[test]
fn root_sell_scenario_sells_queued_root_dividends() {
    // A root validator with a root dividend waiting in the basket queue: the flush credits
    // it to the basket and the root-sells scenario sells it; the hold scenario does not.
    let (mut ext, header, netuid) = small_chain();
    ext.execute_with(|| {
        // Genesis leaves staking on root disabled (mainnet has it on).
        pallet_subtensor::SubtokenEnabled::<Runtime>::insert(NetUid::ROOT, true);
        dispatch(&coldkey(), pallet_subtensor::Call::root_register { hotkey: hotkey() });
        dispatch(
            &staker(),
            pallet_subtensor::Call::add_stake { hotkey: hotkey(), netuid: NetUid::ROOT, amount_staked: (1_000 * TAO).into() },
        );
        pallet_subtensor::PendingBasketDeposits::<Runtime>::insert(hotkey(), netuid, AlphaBalance::from(50 * TAO));
    });
    ext.commit_all().expect("commit");
    let base = flat::base_from(&mut ext).expect("flat copy");
    let none = &|_: &sim::Trajectory| {};
    let actors = sim::Actors::default();
    let sell = sim::simulate(FlatExt::new(base.clone()), &header, &[50], sim::Scenario::RootSell, &actors, &sim::Steps::exact(), none);
    assert!(sell.root_sold_tao > 0.0, "root dividends sold: {}", sell.root_sold_tao);
    assert!(!sell.root_stalled);
    let hold = sim::simulate(FlatExt::new(base), &header, &[50], sim::Scenario::Hold, &actors, &sim::Steps::exact(), none);
    assert_eq!(hold.root_sold_tao, 0.0);
    let (p_sell, _) = sell.samples[&50][&u16::from(netuid)];
    let (p_hold, _) = hold.samples[&50][&u16::from(netuid)];
    assert!(p_sell < p_hold, "selling lowers the price: {p_sell} vs {p_hold}");
}

#[test]
fn trie_state_backend_lists_every_key() {
    let (mut ext, _, _) = small_chain();
    let n = ext.backend.keys(Default::default()).expect("iter").count();
    let base = flat::base_from(&mut ext).expect("flat copy");
    assert_eq!(base.len(), n);
}
