//! Forward simulation: the runtime executes empty blocks on top of the live state.
//!
//! Every simulated block goes through `Executive::initialize_block` (all `on_initialize`
//! hooks: coinbase, epochs, basket flush, moving prices, ...), the timestamp inherent,
//! and `Executive::finalize_block` (`on_idle`, `on_finalize`). Inside each block the
//! chain's non-trading actors keep acting ([`Actors`]): the TAO/USD oracle feeds its
//! price, validators commit or re-set their weights and new neurons register, through
//! the pallet's own call code. On top
//! of that, a scenario may sell alpha after each block through the pallet's swap
//! (`swap_alpha_for_tao`, which `remove_stake` uses):
//!
//! * `Hold`: nobody trades; root dividends stay in the validators' beta baskets.
//! * `RootSell`: every root dividend is claimed and sold as soon as it is credited to a
//!   basket (the assumption of the original page's price-drop columns).
//! * `RootAndMinersSell`: in addition, miners sell their incentive after each epoch.
//!
//! In every scenario the validators keep their weights and their cadence: empty blocks
//! carry no `set_weights` or commits, and without [`WeightSetters`] every validator
//! would drop out of consensus after the activity cutoff, changing who earns what.

use std::{collections::BTreeMap, time::Instant};

use codec::Encode;
use node_subtensor_runtime::{
    Executive, Header, Runtime, RuntimeCall, RuntimeOrigin, SubtensorModule, UncheckedExtrinsic,
};
use pallet_subtensor as st;
use sp_consensus_aura::{AURA_ENGINE_ID, Slot};
use sp_runtime::{
    Digest, DigestItem,
    traits::{Dispatchable, Header as _},
};
use subtensor_runtime_common::{AccountId, MechId, NetUid};

use crate::{flat::State, metrics};

/// Milliseconds per block (Aura slot duration).
const SLOT_MS: u64 = 12_000;
pub const BLOCKS_PER_DAY: u32 = 7_200;

/// The forecast horizons of the original page.
pub const DEFAULT_HORIZONS: &str = "1d,7d,28d";

/// The default forecast time step schedule ([`Steps`]).
pub const DEFAULT_STEPS: &str = "30";

/// A forecast horizon: its label as configured ("7d", "12h") and its length in blocks.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Horizon {
    pub label: String,
    pub blocks: u32,
}

impl Horizon {
    /// Key name in `yield_per_<name>`, `net_yield_per_<name>`: the original page's names
    /// for 1, 7 and 28 days, else the label (as in the Python backend's SCHEMA.md).
    pub fn yield_name(&self) -> String {
        self.legacy().map_or(self.label.clone(), |(y, _)| y.into())
    }

    /// Key name in `price_drop_<name>`.
    pub fn drop_name(&self) -> String {
        self.legacy().map_or(self.label.clone(), |(_, d)| d.into())
    }

    fn legacy(&self) -> Option<(&'static str, &'static str)> {
        match self.blocks {
            b if b == BLOCKS_PER_DAY => Some(("day", "one_day")),
            b if b == 7 * BLOCKS_PER_DAY => Some(("week", "one_week")),
            b if b == 28 * BLOCKS_PER_DAY => Some(("4week", "four_weeks")),
            _ => None,
        }
    }
}

/// The horizons of the older `--days N` option: 1, 7 and 28 days up to N, and N days.
pub fn horizons_for_days(days: u32) -> Vec<Horizon> {
    let mut labels: Vec<String> = [1, 7, 28].iter().filter(|&&d| d < days).map(|d| format!("{d}d")).collect();
    if days > 0 {
        labels.push(format!("{days}d"));
    }
    parse_horizons(&labels.join(",")).unwrap_or_default()
}

/// "1d,7d,28d" -> horizons sorted by length (units b(locks), m, h, d, w, as the Python
/// backend's `--horizons`); "" or "none": no forecast.
pub fn parse_horizons(text: &str) -> Result<Vec<Horizon>, String> {
    let mut out: BTreeMap<u32, Horizon> = BTreeMap::new();
    let text = text.trim().to_lowercase();
    if text.is_empty() || text == "none" {
        return Ok(vec![]);
    }
    for part in text.split(',').map(str::trim).filter(|p| !p.is_empty()) {
        let bad = || format!("bad horizon {part:?}: use a positive number and one of b, m, h, d, w (e.g. 1d,7d,28d)");
        let (num, unit) = part.split_at(part.len() - 1);
        let per = match unit {
            "b" => 1,
            "m" => 5,
            "h" => 300,
            "d" => BLOCKS_PER_DAY,
            "w" => 7 * BLOCKS_PER_DAY,
            _ => return Err(bad()),
        };
        let n: u32 = num.parse().ok().filter(|&n| n > 0).ok_or_else(bad)?;
        let blocks = n.checked_mul(per).filter(|&b| b <= 365 * BLOCKS_PER_DAY).ok_or("horizons longer than a year are not supported")?;
        out.entry(blocks).or_insert(Horizon { label: part.to_string(), blocks });
    }
    Ok(out.into_values().collect())
}

/// The forecast's time step: how many chain blocks one simulated block stands for, as a
/// schedule over the forecast ("1@1d,10@7d,30": every block for the first day, 10-block
/// steps up to day 7, 30-block steps after that; "1": every block, exactly as the chain).
///
/// A simulated block of step K is a real block of the runtime (every hook, the actors,
/// the scenarios' sales) whose block number and timestamp advance by K and whose block
/// emission is K blocks' worth (TAO and every subnet's alpha: the one-function runtime
/// patch `patches/pallet-subtensor-step.patch`); the per-block moving averages (moving
/// prices, the registration burn decay) are advanced K times. Epochs stay real and keep
/// their cadence (DESIGN.md, "Time steps").
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Steps {
    /// (step, until block) pairs, ascending; the last one applies to the end.
    pub parts: Vec<(u32, u32)>,
}

impl Steps {
    #[cfg(test)]
    pub fn exact() -> Self {
        Steps { parts: vec![(1, u32::MAX)] }
    }

    #[cfg(test)]
    pub fn is_exact(&self) -> bool {
        self.parts.iter().all(|&(s, _)| s == 1)
    }

    /// "1@1d,10@7d,30": STEP@UNTIL items, the last without UNTIL (units as horizons).
    pub fn parse(text: &str) -> Result<Steps, String> {
        let mut parts = vec![];
        let items: Vec<&str> = text.split(',').map(str::trim).filter(|p| !p.is_empty()).collect();
        if items.is_empty() {
            return Err("empty forecast step schedule".into());
        }
        for (i, item) in items.iter().enumerate() {
            let bad = || format!("bad forecast step {item:?}: use STEP@UNTIL items and a last STEP, e.g. 1@1d,10@7d,30, each STEP a divisor of 360");
            let (step, until) = match item.split_once('@') {
                Some((s, u)) => (s, Some(u)),
                None => (*item, None),
            };
            // A divisor of 360: the runtime acts every 360 blocks (emission gate bar), and
            // steps end on multiples of themselves.
            let step: u32 = step.trim().parse().ok().filter(|&s| s >= 1 && 360 % s == 0).ok_or_else(bad)?;
            let until = match until {
                Some(u) if i + 1 < items.len() => parse_horizons(u).map_err(|_| bad())?.first().ok_or_else(bad)?.blocks,
                None if i + 1 == items.len() => u32::MAX,
                _ => return Err(bad()),
            };
            if parts.last().is_some_and(|&(_, u)| u >= until) {
                return Err(bad());
            }
            parts.push((step, until));
        }
        Ok(Steps { parts })
    }

    /// The step after `done` blocks, from block `block`: never past the next checkpoint in
    /// `marks`, and ending on a multiple of the step, so that every block number the
    /// runtime acts on in multiples of 360 (and of any divisor of it) is still executed.
    pub fn step_at(&self, done: u32, marks: &[u32], block: u32) -> u32 {
        let step = self.parts.iter().find(|&&(_, until)| done < until).map_or(1, |&(s, _)| s);
        let next_mark = marks.iter().copied().find(|&m| m > done).unwrap_or(u32::MAX);
        let next_change = self.parts.iter().map(|&(_, u)| u).find(|&u| u > done).unwrap_or(u32::MAX);
        let aligned = step - block % step;
        aligned.min(next_mark - done).min(next_change - done).max(1)
    }

    /// As written in `meta.forecast_steps`: "1@1d,10@7d,30".
    pub fn label(&self) -> String {
        let blocks = |b: u32| {
            if b % BLOCKS_PER_DAY == 0 { format!("{}d", b / BLOCKS_PER_DAY) } else { format!("{b}b") }
        };
        self.parts
            .iter()
            .map(|&(s, u)| if u == u32::MAX { s.to_string() } else { format!("{s}@{}", blocks(u)) })
            .collect::<Vec<_>>()
            .join(",")
    }
}

type Swap = pallet_subtensor_swap::Pallet<Runtime>;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Scenario {
    Hold,
    RootSell,
    RootAndMinersSell,
}

impl Scenario {
    pub const ALL: [Scenario; 3] = [Scenario::RootSell, Scenario::RootAndMinersSell, Scenario::Hold];
    fn name(self) -> &'static str {
        match self {
            Scenario::Hold => "hold",
            Scenario::RootSell => "root sells",
            Scenario::RootAndMinersSell => "root+miners sell",
        }
    }
}

/// Execute one block containing only the timestamp inherent. Returns its header.
#[cfg(test)]
pub fn next_block(parent: &Header) -> Header {
    next_block_with(parent, |_| {})
}

/// Execute one block: the timestamp inherent, then `actions(block number)` (the actors'
/// calls, inside the block as their extrinsics would be), then finalization.
#[cfg(test)]
pub fn next_block_with(parent: &Header, actions: impl FnOnce(u64)) -> Header {
    next_step_with(parent, 1, false, actions)
}

/// One simulated block standing for `step` chain blocks ([`Steps`]): block number, slot
/// and timestamp advance by `step`, the runtime's block emission is `step` blocks' worth
/// (the step patch), the price EMAs move `step` blocks' worth and it may run the epochs of
/// `step` blocks; with `burn_decay` the registration burn price decays `step` times. The
/// other basket flushes of the step are [`rest_of_step`]. `step` = 1 is exactly
/// [`next_block_with`].
pub fn next_step_with(parent: &Header, step: u32, burn_decay: bool, actions: impl FnOnce(u64)) -> Header {
    let slot = u64::from(pallet_aura::CurrentSlot::<Runtime>::get()) + u64::from(step);
    let digest = Digest {
        logs: vec![DigestItem::PreRuntime(AURA_ENGINE_ID, Slot::from(slot).encode())],
    };
    let header = Header::new(
        parent.number + step,
        Default::default(),
        Default::default(),
        parent.hash(),
        digest,
    );
    // The hooks run with the step set: the block emission is `step` blocks' worth and the
    // price EMAs move as `step` updates at this block's prices would (the step patch).
    pallet_subtensor::sim_step::set(u64::from(step));
    Executive::initialize_block(&header);
    pallet_subtensor::sim_step::set(1);
    // The registration burn price decays once per block in the hook; it matters only to
    // registrations, so with that actor the other step - 1 decays are run here.
    if burn_decay {
        for _ in 1..step {
            SubtensorModule::update_registration_prices_for_networks();
        }
    }

    let timestamp = UncheckedExtrinsic::new_bare(RuntimeCall::Timestamp(
        pallet_timestamp::Call::set { now: slot * SLOT_MS },
    ));
    match Executive::apply_extrinsic(timestamp) {
        Ok(Ok(())) => {}
        other => panic!("timestamp inherent rejected at block {}: {other:?}", header.number),
    }
    actions(u64::from(header.number));
    Executive::finalize_block()
}

/// The rest of a step after its block `n`: the basket flushes of its other step - 1
/// blocks, and in the root-sells scenarios (`root`) the sale of what was credited.
///
/// The flush credits one hotkey's queued root dividends per block, in the block's hook;
/// a credit is admitted only while the spot price is close enough to the fast moving
/// price (`basket_dividend_reference_value`). On chain the flushes meet, on average, the
/// gap that the sales every 10 blocks open and the moving price closes. In a step the gap
/// is smallest after the step's moving-price update and largest after its one sale, so
/// half of the step's flushes run before the sale and half after it. They stop once the
/// queue has been gone through (what the step's epochs queued is credited in one go).
/// With `step` = 1 this is the sale alone, as per block.
fn rest_of_step(step: u32, n: u64, mut root: Option<&mut RootSellers>) {
    // Up to `count` flushes; true once the cursor has gone through the queue.
    let flushes = |count: u32, root: &mut Option<&mut RootSellers>| {
        for _ in 0..count {
            if let Some(root) = root.as_deref_mut() {
                root.before_flush();
            }
            SubtensorModule::flush_pending_basket_deposits_block();
            if let Some(root) = root.as_deref_mut() {
                root.after_flush();
            }
            if st::PendingBasketFlushCursor::<Runtime>::get().is_none() {
                return true;
            }
        }
        false
    };
    let rest = step - 1;
    let (mut before_sale, mut wrapped) = (0, false);
    if rest > 0 {
        // One flush per queued hotkey goes through the queue.
        let mut hotkeys = 0u32;
        let mut last: Option<AccountId> = None;
        for (hotkey, _) in st::PendingBasketDeposits::<Runtime>::iter_keys() {
            if last.as_ref() != Some(&hotkey) {
                hotkeys += 1;
                last = Some(hotkey);
            }
        }
        before_sale = rest.min(hotkeys) / 2;
        wrapped = flushes(before_sale, &mut root);
    }
    if let Some(root) = root.as_deref_mut() {
        root.sell(n, step);
    }
    if !wrapped {
        flushes(rest - before_sale, &mut root);
    }
}

/// The chain's actors that keep acting in the simulated blocks besides the runtime's hooks
/// (DESIGN.md, "Actors in the forecast"). Trading is never among them: the scenarios'
/// sales are the only trades.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Actors {
    /// The TAO/USD oracle keeps feeding, at its cadence: without a feed younger than
    /// `TAO_USD_PRICE_MAX_AGE` (300 blocks) gamma emission stops converting.
    pub oracle: bool,
    /// The price it feeds, in gamma units (1e9 per US dollar); `None`: its last feed.
    pub tao_usd: Option<u64>,
    /// Validators that were active stay active with their last weights, at their
    /// cadence, through the pallet's own code: a timelocked commit where commit-reveal is
    /// on, a weight re-set where it is off. Otherwise every validator falls out of
    /// consensus after the activity cutoff.
    pub weights: bool,
    /// New neurons keep registering on each subnet at the rate of its recent
    /// registrations (`burned_register`: the burn buys alpha that is recycled, the TAO
    /// stays in the pool), with the chain's burn price adjustment running. Opt-in: without
    /// the trades that come with them on the chain, the burns bias prices up (DESIGN.md).
    pub registrations: bool,
    /// The registration counters some blocks before the start (from the node), which
    /// give the price the recent registrations paid; see [`Registrants`].
    pub history: Option<std::sync::Arc<RegistrationHistory>>,
}

/// `RAORecycledForRegistration` per subnet at an earlier block: with the counters at the
/// start, the TAO that the registrations since then burned.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RegistrationHistory {
    pub block: u64,
    pub recycled: BTreeMap<u16, u64>,
}

/// How far back the registration counters are read: a lite node keeps the state of its
/// last 2000 blocks.
pub const REGISTRATION_HISTORY_BLOCKS: u32 = 1800;

impl Default for Actors {
    fn default() -> Self {
        Self { oracle: true, tao_usd: None, weights: true, registrations: false, history: None }
    }
}

impl Actors {
    /// The chain in a void: only the hooks run.
    pub const NONE: Actors = Actors { oracle: false, tao_usd: None, weights: false, registrations: false, history: None };

    /// A list of "oracle", "weights" (the two: the default), "registrations" (opt-in),
    /// "all" (the three) or "none".
    pub fn parse(text: &str, tao_usd: Option<f64>) -> Result<Actors, String> {
        let mut out = Actors::NONE;
        for part in text.split(',').map(|p| p.trim().to_lowercase()).filter(|p| !p.is_empty()) {
            match part.as_str() {
                "none" => {}
                "all" => out = Actors { tao_usd: None, registrations: true, ..Actors::default() },
                "oracle" => out.oracle = true,
                "weights" => out.weights = true,
                "registrations" => out.registrations = true,
                _ => {
                    return Err(format!("unknown actor {part:?}: use oracle, weights, registrations, all or none"));
                }
            }
        }
        if let Some(usd) = tao_usd {
            if !(usd.is_finite() && usd > 0.0) {
                return Err(format!("bad TAO/USD price {usd}"));
            }
            out.tao_usd = Some((usd * 1e9).round() as u64);
        }
        Ok(out)
    }

    pub fn describe(&self) -> String {
        let mut parts = vec![];
        if self.oracle {
            parts.push(match self.tao_usd {
                Some(p) => format!("TAO/USD oracle feeding {:.2} USD", p as f64 / 1e9),
                None => "TAO/USD oracle feeding its last price".to_string(),
            });
        }
        if self.weights {
            parts.push("validators committing or re-setting their weights".to_string());
        }
        if self.registrations {
            parts.push("neurons registering at the recent rate".to_string());
        }
        if parts.is_empty() { "none (only the runtime's hooks)".into() } else { parts.join(", ") }
    }

    /// The actors as of the current state.
    pub(crate) fn start(&self) -> ActorSet {
        ActorSet {
            oracle: if self.oracle { OracleFeeder::new(self.tao_usd) } else { None },
            weights: self.weights.then(WeightSetters::new),
            registrations: self.registrations.then(|| Registrants::new(self.history.as_deref())),
        }
    }
}

/// The actors of one simulation, with their counters.
#[derive(Default)]
pub(crate) struct ActorSet {
    pub(crate) oracle: Option<OracleFeeder>,
    pub(crate) weights: Option<WeightSetters>,
    pub(crate) registrations: Option<Registrants>,
}

impl ActorSet {
    /// Inside block `n`, after its inherents.
    /// Inside block `n`, after its inherents; the block stands for `step` chain blocks.
    pub(crate) fn in_block(&mut self, n: u64, step: u32) {
        if let Some(o) = self.oracle.as_mut() {
            o.in_block(n);
        }
        if let Some(w) = self.weights.as_mut() {
            w.in_block(n);
        }
        if let Some(r) = self.registrations.as_mut() {
            r.in_block(step);
        }
    }

    /// Neurons registered since the last call: (subnet, hotkey).
    pub(crate) fn take_new_neurons(&mut self) -> Vec<(NetUid, AccountId)> {
        self.registrations.as_mut().map(|r| std::mem::take(&mut r.new)).unwrap_or_default()
    }

    pub(crate) fn summary(&self) -> String {
        let mut parts = vec![];
        if let Some(o) = &self.oracle {
            parts.push(format!("oracle fed {} times ({} refused)", o.fed, o.refused));
        }
        if let Some(w) = &self.weights {
            parts.push(w.summary());
        }
        if let Some(r) = &self.registrations {
            parts.push(r.summary());
        }
        if parts.is_empty() { "no actors".into() } else { parts.join("; ") }
    }
}

/// Longest look-back for the registration rate.
const REGISTRATION_WINDOW_MAX: u64 = 7 * BLOCKS_PER_DAY as u64;
/// Shortest look-back: a few subnets set an immunity period of 1-300 blocks, where one
/// registration more or less would swing the rate by up to 7200/day. Beyond the immunity
/// period some registrations may already be pruned, so there the rate is a lower bound.
const REGISTRATION_WINDOW_MIN: u64 = 1000;

/// New neurons keep registering, each subnet at the rate it had recently: the UIDs whose
/// `BlockAtRegistration` falls in the last `ImmunityPeriod` blocks (at most 7 days, at
/// most since the subnet was registered), per block. Within the immunity period a new
/// UID cannot be pruned (unless every UID is immune), so that count is every
/// registration of the window. Each one is a real `burned_register` from a fresh
/// coldkey/hotkey pair, funded with the current burn price (minted: on the chain the TAO
/// comes from the registrant's balance); the pallet then swaps the burn into the pool,
/// recycles the alpha, locks any collateral share, prunes the lowest-scoring UID and
/// raises the burn price, and the hook decays it again.
///
/// Demand answers the price: a registration waits while the burn price is above the
/// price the recent registrations paid. That price comes from the registration counters
/// (`RAORecycledForRegistration`, the burned share) [`REGISTRATION_HISTORY_BLOCKS`]
/// blocks before the start and at the start: the TAO they burned, divided by the burned
/// share and by the registrations of that window. Without counters from before the start
/// (no node to ask), or without a registration in that window, the reference is the
/// burn price at the start. Every registration raises the price, so a subnet registers
/// at the measured rate or at the rate the price decay allows back to that reference,
/// whichever is lower (`ln 2 / (half-life · ln mult)` per block). Without this, a fixed
/// rate above that pushes the burn up without bound, and a subnet whose owner has just
/// raised the minimum burn far above what its registrants paid would keep registering.
pub(crate) struct Registrants {
    /// (subnet, registrations per block, accumulated fraction, price registrants pay)
    subnets: Vec<(NetUid, f64, f64, u64)>,
    /// Subnets whose price comes from the counters.
    pub(crate) priced: usize,
    pub(crate) waited: u64,
    keys: u64,
    pub(crate) registered: u64,
    pub(crate) tao: f64,
    pub(crate) refused: BTreeMap<String, u64>,
    new: Vec<(NetUid, AccountId)>,
}

fn registrant_key(index: u64, role: u8) -> AccountId {
    let mut seed = b"dtaostats-native forecast registrant".to_vec();
    seed.extend_from_slice(&index.to_le_bytes());
    seed.push(role);
    AccountId::from(sp_core::hashing::blake2_256(&seed))
}

impl Registrants {
    pub(crate) fn new(history: Option<&RegistrationHistory>) -> Self {
        let now = u64::from(frame_system::Pallet::<Runtime>::block_number());
        let history = history.filter(|h| h.block < now);
        if history.is_none() {
            log::warn!(
                "actors: no registration counters from before the start; registrations wait only for the burn \
                 price to fall back to its level at the start"
            );
        }
        let mut priced = 0;
        let mut subnets = vec![];
        for netuid in SubtensorModule::get_all_subnet_netuids() {
            if netuid.is_root() {
                continue;
            }
            let window = u64::from(st::ImmunityPeriod::<Runtime>::get(netuid))
                .clamp(REGISTRATION_WINDOW_MIN, REGISTRATION_WINDOW_MAX)
                .min(now.saturating_sub(st::NetworkRegisteredAt::<Runtime>::get(netuid)));
            if window == 0 {
                continue;
            }
            let from = now - window;
            let count = st::BlockAtRegistration::<Runtime>::iter_prefix_values(netuid)
                .filter(|&b| b > from && b <= now)
                .count();
            if count > 0 {
                let mut price = u64::from(SubtensorModule::get_burn(netuid));
                if let Some(h) = history {
                    let recent = st::BlockAtRegistration::<Runtime>::iter_prefix_values(netuid)
                        .filter(|&b| b > h.block && b <= now)
                        .count();
                    if recent > 0 {
                        let then = h.recycled.get(&u16::from(netuid)).copied().unwrap_or(0);
                        let burned = u64::from(st::RAORecycledForRegistration::<Runtime>::get(netuid)).saturating_sub(then);
                        let lock = f64::from(st::CollateralLockShare::<Runtime>::get(netuid)) / f64::from(u16::MAX);
                        price = (burned as f64 / (1.0 - lock).max(0.05) / recent as f64) as u64;
                        priced += 1;
                    }
                }
                // Start half way to the first registration.
                subnets.push((netuid, count as f64 / window as f64, 0.5, price));
            }
        }
        Self { subnets, priced, waited: 0, keys: 0, registered: 0, tao: 0.0, refused: BTreeMap::new(), new: vec![] }
    }

    /// Registrations per day over all subnets, at the measured rates.
    pub(crate) fn per_day(&self) -> f64 {
        self.subnets.iter().map(|(_, r, _, _)| r).sum::<f64>() * f64::from(BLOCKS_PER_DAY)
    }

    fn in_block(&mut self, step: u32) {
        use frame_support::traits::fungible::Mutate;
        for i in 0..self.subnets.len() {
            let (netuid, rate, _, price) = self.subnets[i];
            self.subnets[i].2 += rate * f64::from(step);
            while self.subnets[i].2 >= 1.0 {
                if u64::from(SubtensorModule::get_burn(netuid)) > price {
                    // Too dear for now: the next registration waits for the price to decay.
                    self.subnets[i].2 = 1.0;
                    self.waited += 1;
                    break;
                }
                self.subnets[i].2 -= 1.0;
                self.keys += 1;
                let (coldkey, hotkey) = (registrant_key(self.keys, 0), registrant_key(self.keys, 1));
                let burn = u64::from(SubtensorModule::get_burn(netuid));
                // The burn plus room to stay alive (existential deposit 500 rao).
                let funds = burn.saturating_add(1_000_000);
                let call = RuntimeCall::SubtensorModule(st::Call::burned_register { netuid, hotkey: hotkey.clone() });
                let result = frame_support::storage::with_storage_layer(|| -> Result<(), sp_runtime::DispatchError> {
                    node_subtensor_runtime::Balances::mint_into(&coldkey, funds.into())?;
                    call.dispatch(RuntimeOrigin::signed(coldkey.clone())).map(|_| ()).map_err(|e| e.error)
                });
                match result {
                    Ok(_) => {
                        self.registered += 1;
                        self.tao += burn as f64 / 1e9;
                        self.new.push((netuid, hotkey));
                    }
                    Err(e) => *self.refused.entry(format!("{e:?}")).or_default() += 1,
                }
            }
        }
    }

    fn summary(&self) -> String {
        let refused: u64 = self.refused.values().sum();
        let mut out = format!(
            "{} registrations on {} subnets ({:.0}/day measured, {} priced from the counters; {} block-waits for the price), {:.1} TAO burned",
            self.registered,
            self.subnets.len(),
            self.per_day(),
            self.priced,
            self.waited,
            self.tao
        );
        if refused > 0 {
            let why: Vec<String> = self.refused.iter().map(|(e, c)| format!("{e} x{c}")).collect();
            out += &format!(", {refused} refused ({})", why.join(", "));
        }
        out
    }
}

/// Feeds between the oracle's TAO/USD feeds on the chain (measured: DESIGN.md).
pub(crate) const ORACLE_FEED_EVERY: u64 = 25;

/// The TAO/USD oracle: `feed_tao_usd_price` dispatched with the oracle account's origin
/// every [`ORACLE_FEED_EVERY`] blocks, the pallet's own code (checks, accepted-price
/// ramp, event). Without it, gamma minting refuses every conversion
/// (`TaoUsdPriceUnavailable`) once the last feed is `TAO_USD_PRICE_MAX_AGE` blocks old,
/// and the alpha of gamma shares piles up unconverted: no sale on the source subnet, no
/// buy-and-burn on the target.
pub(crate) struct OracleFeeder {
    oracle: AccountId,
    price: u64,
    last: u64,
    pub(crate) fed: u32,
    pub(crate) refused: u32,
}

impl OracleFeeder {
    fn new(tao_usd: Option<u64>) -> Option<Self> {
        let Some(oracle) = st::TaoUsdPriceOracle::<Runtime>::get() else {
            log::warn!("actors: no TAO/USD oracle account in the state; nothing is fed");
            return None;
        };
        let state = st::TaoUsdPrice::<Runtime>::get();
        let Some(price) = tao_usd.or(state.as_ref().map(|s| s.feed)) else {
            log::warn!("actors: the TAO/USD oracle never fed and no price was given; nothing is fed");
            return None;
        };
        let last = state.map_or(0, |s| s.fed_at);
        Some(Self { oracle, price, last, fed: 0, refused: 0 })
    }

    fn in_block(&mut self, n: u64) {
        if n < self.last.saturating_add(ORACLE_FEED_EVERY) {
            return;
        }
        let call = RuntimeCall::SubtensorModule(st::Call::feed_tao_usd_price { price: self.price });
        match call.dispatch(RuntimeOrigin::signed(self.oracle.clone())) {
            Ok(_) => {
                self.fed += 1;
                self.last = n;
            }
            Err(e) => {
                if self.refused == 0 {
                    log::warn!("actors: TAO/USD feed refused at block {n}: {:?}", e.error);
                }
                self.refused += 1;
                // Try again at the next block.
            }
        }
    }
}

/// One validator's weight row on one mechanism, re-set every `period` blocks.
struct Setter {
    netuid: NetUid,
    mecid: MechId,
    hotkey: AccountId,
    period: u64,
    next: u64,
}

/// Validators that were active at the start keep their weights and stay active, at
/// their cadence, through the call they make on the chain:
/// * where commit-reveal is off, they re-set the row they last set, through
///   `do_set_mechanism_weights` (the code of `set_weights`: checks, `Weights`,
///   `LastUpdate`, event);
/// * where it is on (most subnets), a validator is active from its commit: the pallet
///   writes `LastUpdate` at the timelocked commit, not at the reveal. They commit through
///   `do_commit_timelocked_mechanism_weights`. A commit decrypts only with the drand
///   pulse of its round, which a forecast cannot have, so it is never revealed (the
///   pallet drops it once its reveal epoch is over) and the row they revealed last stays
///   in force: the weights are held, as where commit-reveal is off.
/// Their cadence: once per epoch (`tempo + 1` blocks, at least the rate limit), or the
/// age of their last update if that was longer, never more than the activity cutoff,
/// so who is active stays as it was. Neurons that were inactive, or never set weights
/// (miners), do nothing. A refused call is counted and the validator ages as on the chain.
pub(crate) struct WeightSetters {
    setters: Vec<Setter>,
    pub(crate) set: u64,
    pub(crate) committed: u64,
    pub(crate) refused: BTreeMap<String, u64>,
}

/// The ciphertext of a forecast's weight commit: it is never decrypted.
const HELD_WEIGHTS_COMMIT: &[u8] = b"dtaostats-native forecast: weights held";

impl WeightSetters {
    pub(crate) fn new() -> Self {
        let now = u64::from(frame_system::Pallet::<Runtime>::block_number());
        let mut setters = vec![];
        for (index, updates) in st::LastUpdate::<Runtime>::iter() {
            let Ok((netuid, mecid)) = SubtensorModule::get_netuid_and_subid(index) else { continue };
            if netuid.is_root() {
                continue;
            }
            let cutoff = SubtensorModule::get_activity_cutoff_blocks(netuid);
            let commit_reveal = SubtensorModule::get_commit_reveal_weights_enabled(netuid);
            let permits = st::ValidatorPermit::<Runtime>::get(netuid);
            let epoch = (u64::from(st::Tempo::<Runtime>::get(netuid)) + 1)
                .max(SubtensorModule::get_weights_set_rate_limit(netuid))
                .min(cutoff);
            for (uid, &updated) in updates.iter().enumerate() {
                // The epoch's activity test: inactive once `updated + cutoff < block`.
                let Ok(uid) = u16::try_from(uid) else { continue };
                if updated == 0 || updated.saturating_add(cutoff) < now {
                    continue;
                }
                if st::Weights::<Runtime>::get(index, uid).is_empty() {
                    // A validator with no row still acts on the chain: a commit carries no
                    // row, so where commit-reveal is on it commits like the others. Where it
                    // is off, an empty set is valid only on a subnet that asks for no
                    // minimum number of weights; elsewhere it has no call that keeps it
                    // active without inventing weights, and it ages out.
                    let permit = permits.get(usize::from(uid)).copied().unwrap_or(false);
                    if !permit || !(commit_reveal || SubtensorModule::check_length(netuid, uid, &[], &[])) {
                        continue;
                    }
                }
                let Ok(hotkey) = st::Keys::<Runtime>::try_get(netuid, uid) else { continue };
                let period = now.saturating_sub(updated).max(epoch).max(1);
                setters.push(Setter { netuid, mecid, hotkey, period, next: (updated + period).max(now + 1) });
            }
        }
        Self { setters, set: 0, committed: 0, refused: BTreeMap::new() }
    }

    fn in_block(&mut self, n: u64) {
        for s in self.setters.iter_mut().filter(|s| s.next <= n) {
            s.next = n + s.period;
            let index = SubtensorModule::get_mechanism_storage_index(s.netuid, s.mecid);
            let Ok(uid) = SubtensorModule::get_uid_for_net_and_hotkey(s.netuid, &s.hotkey) else {
                *self.refused.entry("not registered".into()).or_default() += 1;
                continue;
            };
            let origin = RuntimeOrigin::signed(s.hotkey.clone());
            let commit_reveal = SubtensorModule::get_commit_reveal_weights_enabled(s.netuid);
            let result = frame_support::storage::with_storage_layer(|| {
                if commit_reveal {
                    let commit = HELD_WEIGHTS_COMMIT.to_vec().try_into().expect("a short commit");
                    // No pulse of this round will ever exist.
                    let round = u64::MAX;
                    let version = SubtensorModule::get_commit_reveal_weights_version();
                    SubtensorModule::do_commit_timelocked_mechanism_weights(origin, s.netuid, s.mecid, commit, round, version)
                } else {
                    let (uids, values): (Vec<u16>, Vec<u16>) =
                        st::Weights::<Runtime>::get(index, uid).into_iter().unzip();
                    let version = SubtensorModule::get_weights_version_key(s.netuid);
                    SubtensorModule::do_set_mechanism_weights(origin, s.netuid, s.mecid, uids, values, version)
                }
            });
            match result {
                Ok(()) if commit_reveal => self.committed += 1,
                Ok(()) => self.set += 1,
                Err(e) => *self.refused.entry(format!("{e:?}")).or_default() += 1,
            }
        }
    }

    pub(crate) fn validators(&self) -> usize {
        self.setters.len()
    }

    fn summary(&self) -> String {
        let refused: u64 = self.refused.values().sum();
        let mut out = format!(
            "{} validator rows kept active: {} weight re-sets, {} commits (commit-reveal subnets)",
            self.validators(),
            self.set,
            self.committed
        );
        if refused > 0 {
            let why: Vec<String> = self.refused.iter().map(|(e, c)| format!("{e} x{c}")).collect();
            out += &format!(", {refused} refused ({})", why.join(", "));
        }
        out
    }
}

/// What a nominator of a dividend-earning validator owns: per hotkey, the stake weight
/// at the start and the alpha value of one share.
#[derive(Default)]
struct StakeProbe {
    hotkeys: BTreeMap<NetUid, Vec<(AccountId, f64, f64)>>,
}

fn share_value(hotkey: &AccountId, netuid: NetUid) -> f64 {
    let alpha = u64::from(st::TotalHotkeyAlpha::<Runtime>::get(hotkey, netuid)) as f64;
    let shares = f64::from(st::TotalHotkeySharesV2::<Runtime>::get(hotkey, netuid));
    if shares > 0.0 { alpha / shares } else { 0.0 }
}

impl StakeProbe {
    fn new(netuids: &[NetUid]) -> Self {
        let mut hotkeys: BTreeMap<NetUid, Vec<_>> = BTreeMap::new();
        for &netuid in netuids {
            for (hotkey, divs) in st::AlphaDividendsPerSubnet::<Runtime>::iter_prefix(netuid) {
                let stake = u64::from(st::TotalHotkeyAlpha::<Runtime>::get(&hotkey, netuid));
                let value = share_value(&hotkey, netuid);
                if u64::from(divs) > 0 && stake > 0 && value > 0.0 {
                    hotkeys.entry(netuid).or_default().push((hotkey, stake as f64, value));
                }
            }
        }
        Self { hotkeys }
    }

    /// Stake-weighted growth of the share value since the start (0.0 = none).
    fn yield_since_start(&self, netuid: NetUid) -> f64 {
        let Some(keys) = self.hotkeys.get(&netuid) else { return f64::NAN };
        let (num, den) = keys.iter().fold((0.0, 0.0), |(n, d), (hk, w, v0)| {
            (n + w * share_value(hk, netuid) / v0, d + w)
        });
        num / den - 1.0
    }
}

/// Miners whose fresh incentive is sold after each epoch.
struct MinerSellers {
    miners: BTreeMap<NetUid, Vec<AccountId>>,
    before: BTreeMap<NetUid, Vec<u64>>,
    sold_tao: f64,
}

impl MinerSellers {
    fn new(netuids: &[NetUid]) -> Self {
        let mut miners = BTreeMap::new();
        for &netuid in netuids {
            let owner = st::SubnetOwnerHotkey::<Runtime>::get(netuid);
            let keys: Vec<AccountId> = st::Keys::<Runtime>::iter_prefix_values(netuid)
                .filter(|hk| *hk != owner)
                .filter(|hk| st::AlphaDividendsPerSubnet::<Runtime>::get(netuid, hk) == 0.into())
                .collect();
            miners.insert(netuid, keys);
        }
        Self { miners, before: BTreeMap::new(), sold_tao: 0.0 }
    }

    /// A neuron registered during the simulation (registrations actor) mines and sells too.
    fn add(&mut self, netuid: NetUid, hotkey: AccountId) {
        self.miners.entry(netuid).or_default().push(hotkey);
    }

    /// Before block `n`: remember the stake of miners on subnets whose epoch may fire.
    fn before_block(&mut self, n: u64) {
        self.before.clear();
        for (&netuid, keys) in &self.miners {
            let due = SubtensorModule::should_run_epoch(netuid, n)
                || st::PendingEpochAt::<Runtime>::get(netuid) != 0;
            if due {
                let stakes = keys
                    .iter()
                    .map(|hk| u64::from(st::TotalHotkeyAlpha::<Runtime>::get(hk, netuid)))
                    .collect();
                self.before.insert(netuid, stakes);
            }
        }
    }

    /// After block `n`: every miner on a subnet whose epoch ran sells what it gained.
    /// The gains are taken out of the miners' stakes (as `remove_stake` would) and sold
    /// in one swap per subnet: the same alpha into the same pool in the same block, so
    /// the price path differs only by the fee rounding of one swap versus several,
    /// while dozens of swaps per epoch were the most expensive part of this scenario.
    fn after_block(&mut self, n: u64) {
        for (netuid, stakes) in std::mem::take(&mut self.before) {
            if st::LastEpochBlock::<Runtime>::get(netuid) != n {
                continue;
            }
            let mut taken = 0u64;
            for (hotkey, before) in self.miners[&netuid].iter().zip(stakes) {
                let now = u64::from(st::TotalHotkeyAlpha::<Runtime>::get(hotkey, netuid));
                if now <= before {
                    continue;
                }
                let coldkey = st::Owner::<Runtime>::get(hotkey);
                taken += u64::from(SubtensorModule::decrease_stake_for_hotkey_and_coldkey_on_subnet(
                    hotkey,
                    &coldkey,
                    netuid,
                    (now - before).into(),
                ));
            }
            if taken > 0 {
                self.sold_tao += metrics::sell_alpha(netuid, taken, false);
            }
        }
    }
}

/// Root dividends sold as they reach the beta baskets. The basket flush credits one
/// hotkey's queued dividends per block (`flush_pending_basket_deposits_block`) to the
/// basket escrow account's stake; whatever that stake gained in new shares is taken out of
/// it, as an unstake would, and sold on its subnet every [`ROOT_SELL_EVERY`] blocks in one
/// swap per subnet (one swap per credited hotkey and subnet would cost ~100 swaps a block).
#[derive(Default)]
struct RootSellers {
    escrow: Option<AccountId>,
    /// Every subnet but root (the hook's flush may credit what the block's epochs queued).
    netuids: Vec<NetUid>,
    /// Before the flush: (hotkey, subnet, escrow stake, value of one share of the hotkey).
    watched: Vec<(AccountId, NetUid, u64, f64)>,
    /// The watched hotkey had queued dividends.
    watched_queued: bool,
    owed: BTreeMap<NetUid, u64>,
    sold_tao: f64,
    /// Last block: alpha taken out of the baskets, and (alpha, TAO) sold, per subnet.
    last_taken: BTreeMap<NetUid, u64>,
    last_sold: BTreeMap<NetUid, (u64, f64)>,
    /// Blocks whose flush found queued root dividends, and those that credited any.
    flushes: u32,
    credited_flushes: u32,
    warned: bool,
}

/// Blocks between the root dividend sales of the `RootSell` scenarios.
const ROOT_SELL_EVERY: u64 = 10;

/// Flushes of queued root dividends without a single credit after which the root-sells
/// scenario is reported as broken: mainnet has ~60 queued validator hotkeys, so this is
/// several full rounds of the flush cursor. The pallet re-queues a credit it cannot value
/// (missing stake rows, for one) with a debug log only.
pub(crate) const ROOT_FLUSH_STALL: u32 = 200;

impl RootSellers {
    /// Root dividends were queued again and again but never credited to a basket.
    fn stalled(&self) -> bool {
        self.flushes >= ROOT_FLUSH_STALL && self.credited_flushes == 0
    }

    fn escrow_stake(&self, hotkey: &AccountId, netuid: NetUid) -> u64 {
        let escrow = self.escrow.as_ref().expect("set before use");
        u64::from(SubtensorModule::get_stake_for_hotkey_and_coldkey_on_subnet(hotkey, escrow, netuid))
    }

    /// Before a block: remember the escrow stake of the hotkey its flush will process, on
    /// every subnet (the block's epochs, which run before the flush, may queue new credits).
    fn before_block(&mut self) {
        self.last_taken.clear();
        self.last_sold.clear();
        if self.netuids.is_empty() {
            self.netuids = SubtensorModule::get_all_subnet_netuids().into_iter().filter(|n| !n.is_root()).collect();
        }
        self.watch(true);
    }

    /// Remember the escrow stake of the hotkey the next flush will process (same cursor
    /// walk as the pallet), on the subnets it has queued credits on.
    fn before_flush(&mut self) {
        self.watch(false);
    }

    fn watch(&mut self, every_subnet: bool) {
        self.escrow.get_or_insert_with(SubtensorModule::get_beta_escrow_account_id);
        let mut keys = match st::PendingBasketFlushCursor::<Runtime>::get() {
            Some(raw) => st::PendingBasketDeposits::<Runtime>::iter_keys_from(raw),
            None => st::PendingBasketDeposits::<Runtime>::iter_keys(),
        };
        let Some((hotkey, _)) = keys.next() else { return };
        drop(keys);
        self.watched_queued = true;
        let netuids: Vec<NetUid> = if every_subnet {
            self.netuids.clone()
        } else {
            st::PendingBasketDeposits::<Runtime>::iter_key_prefix(&hotkey).collect()
        };
        self.watched = netuids
            .into_iter()
            .map(|n| (hotkey.clone(), n, self.escrow_stake(&hotkey, n), share_value(&hotkey, n)))
            .collect();
    }

    /// Take out of the escrow what the flush credited to the watched hotkey.
    fn after_flush(&mut self) {
        if std::mem::take(&mut self.watched_queued) {
            self.flushes += 1;
        }
        let mut credited = false;
        for (hotkey, netuid, before, value) in std::mem::take(&mut self.watched) {
            let now = self.escrow_stake(&hotkey, netuid);
            // An epoch in the same block raises the value of the escrow's shares (the
            // hotkey's dividends): only what new shares hold is a credit.
            let kept = if value > 0.0 { (before as f64 * (share_value(&hotkey, netuid) / value)) as u64 } else { before };
            if now > kept {
                let escrow = self.escrow.as_ref().expect("set before use");
                let taken = SubtensorModule::decrease_stake_for_hotkey_and_coldkey_on_subnet(
                    &hotkey,
                    escrow,
                    netuid,
                    (now - kept).into(),
                );
                *self.owed.entry(netuid).or_default() += u64::from(taken);
                *self.last_taken.entry(netuid).or_default() += u64::from(taken);
                credited = true;
            }
        }
        if credited {
            self.credited_flushes += 1;
        }
        if self.stalled() && !self.warned {
            self.warned = true;
            log::warn!(
                "root sells: {} basket flushes of queued root dividends credited nothing; \
                 the state is probably missing storage the flush reads (per-coldkey stake), \
                 so this run sells no root dividends",
                self.flushes
            );
        }
    }

    /// Every ROOT_SELL_EVERY chain blocks (with steps: at the step that passes one).
    fn sell(&mut self, n: u64, step: u32) {
        if n / ROOT_SELL_EVERY > (n - u64::from(step)) / ROOT_SELL_EVERY {
            for (netuid, alpha) in std::mem::take(&mut self.owed) {
                let tao = metrics::sell_alpha(netuid, alpha, false);
                self.sold_tao += tao;
                self.last_sold.insert(netuid, (alpha, tao));
            }
        }
    }
}

/// Per-block trace of the root dividends of one subnet (`None`: summed over all
/// subnets) in the root-sells scenario, as CSV: when the chain accrues them
/// (`PendingRootAlphaDivs`, every block), moves them at the subnet's epoch into the basket
/// queue (`PendingBasketDeposits`), credits them to the baskets (the flush walks one
/// validator hotkey per block), and when this scenario sells them. `*_alpha` columns are
/// alpha (mixed subnets in the totals), `*_tao` columns their spot value in TAO;
/// `sold_tao` is what the sales returned.
pub fn trace_root_dividends(
    mut ext: impl State,
    header: &Header,
    netuid: Option<NetUid>,
    blocks: u32,
    actors: &Actors,
    steps: &Steps,
) -> String {
    let rao = |a: u64| a as f64 / 1e9;
    let ours = move |n: NetUid| netuid.is_none_or(|m| m == n);
    let pending = || -> BTreeMap<NetUid, u64> {
        st::PendingRootAlphaDivs::<Runtime>::iter()
            .filter(|(n, _)| ours(*n))
            .map(|(n, a)| (n, u64::from(a)))
            .collect()
    };
    let spot = |n: NetUid| Swap::current_price(n).to_num::<f64>();
    let mut cast = ext.execute_with(|| actors.start());
    let mut root = RootSellers::default();
    let mut out = String::from(
        "block,pending_alpha,accrued_alpha,to_queue_alpha,queued_alpha,credited_alpha,sold_alpha,\
         accrued_tao,credited_tao,sold_tao,price\n",
    );
    let mut parent = header.clone();
    let mut before = ext.execute_with(pending);
    let netuids: Vec<NetUid> = ext.execute_with(|| {
        SubtensorModule::get_all_subnet_netuids().into_iter().filter(|n| !n.is_root()).collect()
    });
    let mut cadence = EpochCadence::default();
    let mut done = 0;
    while done < blocks {
        let step = steps.step_at(done, &[blocks], parent.number);
        done += step;
        let row = ext.execute_with(|| {
            let n = u64::from(parent.number) + u64::from(step);
            root.before_block();
            if step > 1 {
                cadence.before_step(&netuids, step);
            }
            parent = next_step_with(&parent, step, actors.registrations, |n| cast.in_block(n, step));
            root.after_flush();
            rest_of_step(step, n, Some(&mut root));
            if step > 1 {
                cadence.after_step(n, step);
            }
            let now = pending();
            // Per subnet: an epoch drains the pending amount into the queue.
            let (mut accrued, mut accrued_tao, mut to_queue) = (0, 0.0, 0);
            for (&m, &p) in &now {
                let p0 = before.get(&m).copied().unwrap_or(0);
                let (acc, drained) = if p >= p0 { (p - p0, 0) } else { (p, p0) };
                accrued += acc;
                to_queue += drained;
                accrued_tao += rao(acc) * spot(m);
            }
            before = now;
            let pending_sum: u64 = before.values().sum();
            let queued: u64 = st::PendingBasketDeposits::<Runtime>::iter()
                .filter(|(_, m, _)| ours(*m))
                .map(|(_, _, a)| u64::from(a))
                .sum();
            let (mut credited, mut credited_tao) = (0, 0.0);
            for (&m, &a) in root.last_taken.iter().filter(|(m, _)| ours(**m)) {
                credited += a;
                credited_tao += rao(a) * spot(m);
            }
            let (sold, sold_tao) = root
                .last_sold
                .iter()
                .filter(|(m, _)| ours(**m))
                .fold((0, 0.0), |(a, t), (_, (sa, st))| (a + sa, t + st));
            // The traced subnet's spot price (empty for totals).
            let price = netuid.map(|m| format!("{:.9}", spot(m))).unwrap_or_default();
            format!(
                "{n},{:.9},{:.9},{:.9},{:.9},{:.9},{:.9},{accrued_tao:.9},{credited_tao:.9},{sold_tao:.9},{price}\n",
                rao(pending_sum),
                rao(accrued),
                rao(to_queue),
                rao(queued),
                rao(credited),
                rao(sold),
            )
        });
        ext.commit();
        out += &row;
    }
    out
}

/// Keeps every subnet's epoch on its chain cadence when a simulated block stands for
/// several chain blocks. The scheduler fires an epoch at the first block at least
/// `tempo` after the last one; with steps that block can lie up to `step - 1` blocks
/// past the due one, and the next epoch would be due that much later. After a step in
/// which an epoch ran, its `LastEpochBlock` is set back to the block it was due at, so
/// the epochs of the forecast fall at the chain's blocks (to within one step) and their
/// number over a horizon is the chain's. The per-block epoch cap (`MaxEpochsPerBlock`)
/// is scaled by the step, as the step holds that many blocks' epochs.
#[derive(Default)]
struct EpochCadence {
    cap: Option<u8>,
    due: Vec<(NetUid, u64)>,
}

impl EpochCadence {
    fn before_step(&mut self, netuids: &[NetUid], step: u32) {
        let cap = *self.cap.get_or_insert_with(SubtensorModule::get_max_epochs_per_block);
        let scaled = u32::from(cap).saturating_mul(step).min(u32::from(u8::MAX)) as u8;
        st::MaxEpochsPerBlock::<Runtime>::put(scaled);
        self.due = netuids
            .iter()
            .map(|&n| {
                let last = st::LastEpochBlock::<Runtime>::get(n);
                (n, last.saturating_add(u64::from(st::Tempo::<Runtime>::get(n))))
            })
            .collect();
    }

    fn after_step(&mut self, n: u64, step: u32) {
        for (netuid, due) in std::mem::take(&mut self.due) {
            let fired = st::LastEpochBlock::<Runtime>::get(netuid) == n;
            if fired && due < n && due + u64::from(step) > n {
                st::LastEpochBlock::<Runtime>::insert(netuid, due);
            }
        }
        if let Some(cap) = self.cap {
            st::MaxEpochsPerBlock::<Runtime>::put(cap);
        }
    }
}

/// Spot prices and staker yields along one simulated trajectory.
#[derive(Clone, Debug, Default)]
pub struct Trajectory {
    pub scenario: Option<Scenario>,
    /// blocks simulated -> netuid -> (spot price, yield since start)
    pub samples: BTreeMap<u32, BTreeMap<u16, (f64, f64)>>,
    /// blocks simulated -> total TAO locked (sum over subnets)
    pub tao_locked: BTreeMap<u32, f64>,
    pub blocks: u32,
    pub seconds: f64,
    /// Root-sells scenarios: TAO the root dividend sales returned, and whether the basket
    /// flush never credited the queued dividends (see [`ROOT_FLUSH_STALL`]).
    pub root_sold_tao: f64,
    pub root_stalled: bool,
}

/// Blocks between the progress reports of [`simulate`] (3 hours of chain time).
const PROGRESS_EVERY: u32 = 900;

/// Called with the trajectory so far after each checkpoint (horizon, with a new sample)
/// and every [`PROGRESS_EVERY`] blocks (`blocks` advanced, no new sample).
pub type OnCheckpoint<'a> = &'a (dyn Fn(&Trajectory) + Sync);

/// Simulate up to the longest of `marks` (blocks, ascending) on `ext`, starting after
/// block `header`, sampling at every mark.
pub fn simulate(
    mut ext: impl State,
    header: &Header,
    marks: &[u32],
    scenario: Scenario,
    actors: &Actors,
    steps: &Steps,
    on_checkpoint: OnCheckpoint,
) -> Trajectory {
    let days = marks.last().copied().unwrap_or(0).div_ceil(BLOCKS_PER_DAY);
    let started = Instant::now();
    let netuids: Vec<NetUid> = ext.execute_with(|| {
        SubtensorModule::get_all_subnet_netuids().into_iter().filter(|n| !n.is_root()).collect()
    });
    let miners_sell = scenario == Scenario::RootAndMinersSell;
    let root_sells = scenario != Scenario::Hold;
    let (probe, mut cast, mut sellers, mut root) = ext.execute_with(|| {
        (StakeProbe::new(&netuids), actors.start(), MinerSellers::new(&netuids), RootSellers::default())
    });
    let epoch_index = || netuids.iter().map(|&n| st::SubnetEpochIndex::<Runtime>::get(n)).collect::<Vec<_>>();
    let epochs_at_start = ext.execute_with(epoch_index);
    let sample = |probe: &StakeProbe| {
        netuids
            .iter()
            .map(|&n| (u16::from(n), (Swap::current_price(n).to_num::<f64>(), probe.yield_since_start(n))))
            .collect::<BTreeMap<_, _>>()
    };

    let mut traj = Trajectory { scenario: Some(scenario), ..Default::default() };
    traj.samples.insert(0, ext.execute_with(|| sample(&probe)));
    traj.tao_locked.insert(0, ext.execute_with(metrics::total_tao_locked));
    let total = marks.last().copied().unwrap_or(0);
    let mut parent = header.clone();
    let mut done = 0;
    let mut cadence = EpochCadence::default();
    while done < total {
        let step = steps.step_at(done, marks, parent.number);
        parent = ext.execute_with(|| {
            let n = u64::from(parent.number) + u64::from(step);
            if miners_sell {
                sellers.before_block(n);
            }
            if root_sells {
                root.before_block();
            }
            if step > 1 {
                cadence.before_step(&netuids, step);
            }
            let header = next_step_with(&parent, step, actors.registrations, |n| cast.in_block(n, step));
            for (netuid, hotkey) in cast.take_new_neurons() {
                if miners_sell {
                    sellers.add(netuid, hotkey);
                }
            }
            if miners_sell {
                sellers.after_block(n);
            }
            if root_sells {
                root.after_flush();
            }
            rest_of_step(step, n, root_sells.then_some(&mut root));
            if step > 1 {
                cadence.after_step(n, step);
            }
            header
        });
        // One block per commit: the overlay stays small, which keeps reads fast.
        ext.commit();
        let before = done;
        done += step;
        if done / BLOCKS_PER_DAY > before / BLOCKS_PER_DAY {
            let day = done / BLOCKS_PER_DAY;
            log::info!(
                "sim [{}]: day {day}/{days} (block #{}), {:.0?} elapsed",
                scenario.name(),
                parent.number,
                started.elapsed()
            );
        }
        // Progress (every 3 hours of chain time) for the ETA in the output's meta.
        if done / PROGRESS_EVERY > before / PROGRESS_EVERY && !marks.contains(&done) {
            traj.blocks = done;
            traj.seconds = started.elapsed().as_secs_f64();
            on_checkpoint(&traj);
        }
        if marks.contains(&done) {
            traj.samples.insert(done, ext.execute_with(|| sample(&probe)));
            traj.tao_locked.insert(done, ext.execute_with(metrics::total_tao_locked));
            traj.blocks = done;
            traj.seconds = started.elapsed().as_secs_f64();
            on_checkpoint(&traj);
        }
    }
    log::info!(
        "sim [{}]: done; sold for {:.1} TAO by root ({} of {} basket flushes credited), {:.1} TAO by miners",
        scenario.name(),
        root.sold_tao,
        root.credited_flushes,
        root.flushes,
        sellers.sold_tao
    );
    log::info!("sim [{}]: actors: {}", scenario.name(), cast.summary());
    let epochs: Vec<u64> = ext.execute_with(epoch_index).iter().zip(&epochs_at_start).map(|(b, a)| b - a).collect();
    let idle: Vec<String> = netuids.iter().zip(&epochs).filter(|(_, e)| **e == 0).map(|(n, _)| n.to_string()).collect();
    log::info!(
        "sim [{}]: {} epochs on {} subnets; without an epoch: [{}]",
        scenario.name(),
        epochs.iter().sum::<u64>(),
        netuids.len(),
        idle.join(", ")
    );
    traj.root_sold_tao = root.sold_tao;
    traj.root_stalled = root.stalled();
    traj.blocks = total;
    traj.seconds = started.elapsed().as_secs_f64();
    traj
}

/// The forecast's assumptions without any trading (the hold scenario: no trades, the
/// actors keep acting), for backtests against the real chain. `at_day` sees the simulated
/// state after every day.
pub fn simulate_hold<S: State>(
    mut ext: S,
    header: &Header,
    days: u32,
    actors: &Actors,
    steps: &Steps,
    mut at_day: impl FnMut(u32, &mut S),
) {
    let started = Instant::now();
    let netuids: Vec<NetUid> = ext.execute_with(|| {
        SubtensorModule::get_all_subnet_netuids().into_iter().filter(|n| !n.is_root()).collect()
    });
    let mut cast = ext.execute_with(|| actors.start());
    let mut cadence = EpochCadence::default();
    let marks: Vec<u32> = (1..=days).map(|d| d * BLOCKS_PER_DAY).collect();
    let mut parent = header.clone();
    let mut done = 0;
    while done < days * BLOCKS_PER_DAY {
        let step = steps.step_at(done, &marks, parent.number);
        parent = ext.execute_with(|| {
            let n = u64::from(parent.number) + u64::from(step);
            if step > 1 {
                cadence.before_step(&netuids, step);
            }
            let header = next_step_with(&parent, step, actors.registrations, |n| cast.in_block(n, step));
            rest_of_step(step, n, None);
            if step > 1 {
                cadence.after_step(n, step);
            }
            header
        });
        ext.commit();
        done += step;
        if done % BLOCKS_PER_DAY == 0 {
            let day = done / BLOCKS_PER_DAY;
            log::info!(
                "backtest: day {day}/{days} (block #{}), {:.0?} elapsed; actors: {}",
                parent.number,
                started.elapsed(),
                cast.summary()
            );
            at_day(day, &mut ext);
        }
    }
}

/// Per-subnet forecast columns (fractions, not percent), `None` where not simulated yet.
#[derive(Clone, Debug, Default, serde::Serialize, serde::Deserialize)]
pub struct SubnetForecast {
    /// Per horizon: alpha yield of a dividend-earning stake (root sells).
    pub yield_h: Vec<Option<f64>>,
    /// Per horizon: spot price drop (root sells).
    pub price_drop_h: Vec<Option<f64>>,
    /// Longest horizon: (1 + yield)(1 - drop) - 1, root sells.
    pub net_yield: Option<f64>,
    /// Same with miners selling too.
    pub est_yield: Option<f64>,
    /// Longest horizon: price drop and net yield when nobody sells.
    pub price_drop_hold: Option<f64>,
    pub net_yield_hold: Option<f64>,
    /// `est_yield` at 28 days, if that is a horizon (`yield_4wpct` of the original page).
    pub est_yield_4w: Option<f64>,
}

/// The forecast columns of one run: every horizon and scenario simulated from one block.
#[derive(Clone, Debug, Default, serde::Serialize, serde::Deserialize)]
pub struct Forecast {
    pub horizons: Vec<Horizon>,
    /// Per horizon: the block its run started from (`None`: not reached).
    pub from_block: Vec<Option<u64>>,
    pub subnets: BTreeMap<u16, SubnetForecast>,
    /// Change of the total TAO locked up to the shortest horizon, per block (root sells).
    pub locked_increase_per_block: Option<f64>,
    /// The run's time step schedule ([`Steps::label`]).
    #[serde(default)]
    pub steps: String,
    /// Wall-clock seconds the run took.
    #[serde(default)]
    pub seconds: f64,
}

impl Forecast {
    /// Every horizon reached by every scenario.
    pub fn complete(&self) -> bool {
        !self.horizons.is_empty() && self.from_block.iter().all(Option::is_some)
    }

    /// The block the run started from.
    pub fn block(&self) -> Option<u64> {
        self.from_block.iter().flatten().min().copied()
    }
}

/// Combine the trajectories of the three scenarios. A checkpoint counts as available
/// once every scenario has reached it.
pub fn forecast(from_block: u64, horizons: &[Horizon], runs: &[Trajectory]) -> Forecast {
    let run = |s: Scenario| runs.iter().find(|t| t.scenario == Some(s));
    let (base, miners, hold) =
        (run(Scenario::RootSell), run(Scenario::RootAndMinersSell), run(Scenario::Hold));
    let mut out = Forecast { horizons: horizons.to_vec(), ..Default::default() };
    out.from_block = horizons
        .iter()
        .map(|h| {
            let reached = |t: Option<&Trajectory>| t.is_some_and(|t| t.samples.contains_key(&h.blocks));
            (reached(base) && reached(miners) && reached(hold)).then_some(from_block)
        })
        .collect();
    let (Some(start), Some(longest), Some(first)) =
        (base.and_then(|t| t.samples.get(&0)), horizons.last(), horizons.first())
    else {
        return out;
    };
    let at = |t: Option<&Trajectory>, blocks: u32, netuid: u16| {
        t.and_then(|t| t.samples.get(&blocks)).and_then(|s| s.get(&netuid)).copied()
    };
    for (&netuid, &(p0, _)) in start {
        let drop = |t, b| at(t, b, netuid).map(|(p, _)| 1.0 - p / p0);
        let yld = |t, b| at(t, b, netuid).map(|(_, y)| y);
        let net = |t, b| Some((1.0 + yld(t, b)?) * (1.0 - drop(t, b)?) - 1.0);
        let l = longest.blocks;
        out.subnets.insert(
            netuid,
            SubnetForecast {
                yield_h: horizons.iter().map(|h| yld(base, h.blocks)).collect(),
                price_drop_h: horizons.iter().map(|h| drop(base, h.blocks)).collect(),
                net_yield: net(base, l),
                est_yield: net(miners, l),
                price_drop_hold: drop(hold, l),
                net_yield_hold: net(hold, l),
                est_yield_4w: net(miners, 28 * BLOCKS_PER_DAY),
            },
        );
    }
    out.locked_increase_per_block = base.and_then(|t| {
        Some((t.tao_locked.get(&first.blocks)? - t.tao_locked.get(&0)?) / f64::from(first.blocks))
    });
    out
}

/// Time the phases of `blocks` simulated blocks, committing every `chunk` blocks.
pub fn bench(mut ext: impl State, header: &Header, blocks: u32, chunk: u32) {
    use std::time::Duration;
    let (mut init, mut apply, mut fin, mut commit) =
        (Duration::ZERO, Duration::ZERO, Duration::ZERO, Duration::ZERO);
    let mut parent = header.clone();
    let mut done = 0;
    let mut slowest = (Duration::ZERO, 0u32);
    while done < blocks {
        let steps = chunk.min(blocks - done);
        parent = ext.execute_with(|| {
            let mut header = parent.clone();
            for _ in 0..steps {
                let t0 = Instant::now();
                let slot = u64::from(pallet_aura::CurrentSlot::<Runtime>::get()) + 1;
                let digest = Digest {
                    logs: vec![DigestItem::PreRuntime(AURA_ENGINE_ID, Slot::from(slot).encode())],
                };
                let h = Header::new(
                    header.number + 1,
                    Default::default(),
                    Default::default(),
                    header.hash(),
                    digest,
                );
                Executive::initialize_block(&h);
                let t1 = Instant::now();
                let xt = UncheckedExtrinsic::new_bare(RuntimeCall::Timestamp(
                    pallet_timestamp::Call::set { now: slot * SLOT_MS },
                ));
                let _ = Executive::apply_extrinsic(xt);
                let t2 = Instant::now();
                header = Executive::finalize_block();
                let t3 = Instant::now();
                init += t1 - t0;
                apply += t2 - t1;
                fin += t3 - t2;
                if t3 - t0 > slowest.0 {
                    slowest = (t3 - t0, header.number);
                }
            }
            header
        });
        let t = Instant::now();
        ext.commit();
        commit += t.elapsed();
        done += steps;
    }
    let per = |d: Duration| d.as_secs_f64() * 1e3 / blocks as f64;
    log::info!(
        "{blocks} blocks, chunk {chunk}: per block init {:.2} ms, timestamp {:.2} ms, finalize {:.2} ms, commit {:.2} ms; slowest block #{} {:.0} ms",
        per(init), per(apply), per(fin), per(commit), slowest.1, slowest.0.as_secs_f64() * 1e3
    );
}
