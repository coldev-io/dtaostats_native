//! The dump mode's item table and JSON rendering (p3-<label>-pair-<B>.json), decoded with the
//! chain's own types. Every value is read with the pallet's typed storage getter on `Runtime`,
//! rendered by `Render`, and can be parsed back (`from_j`) and SCALE-encoded for the roundtrip mode.
//!
//! Rendering rules: integers are exact JSON integers; fixed-point values are
//! {"bits": N} as stored; structs are objects with their field names; vecs are arrays;
//! unit enums are their variant name; an absent ValueQuery key carries its default and is
//! listed under "absent"; an absent OptionQuery key is null (and also listed under "absent").

use codec::{Compact, Decode, Encode};
use frame_support::{BoundedVec, traits::Get};
use frame_system::LastRuntimeUpgradeInfo;
use node_subtensor_runtime::Runtime;
use pallet_subtensor::{
    ConsensusMode, EpochConsensus, RecycleOrBurnEnum, SubnetLifecycleState, TaoUsdPriceState,
};
use serde_json::{Map, Value, json};
use sp_runtime::Perquintill;
use substrate_fixed::types::{I96F32, U64F64, U96F32};
use subtensor_runtime_common::{AlphaBalance, MechId, NetUid, TaoBalance};

pub trait Render: Sized {
    fn to_j(&self) -> Value;
    fn from_j(v: &Value) -> Option<Self>;
}

macro_rules! render_int {
    ($($t:ty),*) => {$(
        impl Render for $t {
            fn to_j(&self) -> Value {
                serde_json::to_value(*self).expect("integer to json")
            }
            fn from_j(v: &Value) -> Option<Self> {
                serde_json::from_value(v.clone()).ok()
            }
        }
    )*};
}
render_int!(u8, u16, u32, u64, u128, i16, i64, bool);

macro_rules! render_balance {
    ($($t:ty),*) => {$(
        impl Render for $t {
            fn to_j(&self) -> Value {
                u64::from(*self).to_j()
            }
            fn from_j(v: &Value) -> Option<Self> {
                u64::from_j(v).map(<$t>::from)
            }
        }
    )*};
}
render_balance!(TaoBalance, AlphaBalance);

impl Render for NetUid {
    fn to_j(&self) -> Value {
        u16::from(*self).to_j()
    }
    fn from_j(v: &Value) -> Option<Self> {
        u16::from_j(v).map(NetUid::from)
    }
}

impl Render for MechId {
    fn to_j(&self) -> Value {
        u8::from(*self).to_j()
    }
    fn from_j(v: &Value) -> Option<Self> {
        u8::from_j(v).map(MechId::from)
    }
}

macro_rules! render_fixed {
    ($($t:ty => $bits:ty),*) => {$(
        impl Render for $t {
            fn to_j(&self) -> Value {
                json!({ "bits": serde_json::to_value(self.to_bits()).expect("bits to json") })
            }
            fn from_j(v: &Value) -> Option<Self> {
                let bits: $bits = serde_json::from_value(v.get("bits")?.clone()).ok()?;
                Some(<$t>::from_bits(bits))
            }
        }
    )*};
}
render_fixed!(U64F64 => u128, U96F32 => u128, I96F32 => i128);

impl<T: Render> Render for Vec<T> {
    fn to_j(&self) -> Value {
        Value::Array(self.iter().map(Render::to_j).collect())
    }
    fn from_j(v: &Value) -> Option<Self> {
        v.as_array()?.iter().map(T::from_j).collect()
    }
}

impl<T: Render, S: Get<u32>> Render for BoundedVec<T, S> {
    fn to_j(&self) -> Value {
        Value::Array(self.iter().map(Render::to_j).collect())
    }
    fn from_j(v: &Value) -> Option<Self> {
        BoundedVec::try_from(Vec::<T>::from_j(v)?).ok()
    }
}

impl<A: Render, B: Render> Render for (A, B) {
    fn to_j(&self) -> Value {
        json!([self.0.to_j(), self.1.to_j()])
    }
    fn from_j(v: &Value) -> Option<Self> {
        let a = v.as_array()?;
        if a.len() != 2 {
            return None;
        }
        Some((A::from_j(&a[0])?, B::from_j(&a[1])?))
    }
}

/// Unit enums render as their variant name; parsing tries every one-byte encoding.
macro_rules! render_enum {
    ($($t:ty),*) => {$(
        impl Render for $t {
            fn to_j(&self) -> Value {
                Value::String(format!("{self:?}"))
            }
            fn from_j(v: &Value) -> Option<Self> {
                let s = v.as_str()?;
                (0u8..=255).find_map(|i| {
                    <$t>::decode(&mut &[i][..]).ok().filter(|e| format!("{e:?}") == s)
                })
            }
        }
    )*};
}
render_enum!(ConsensusMode, EpochConsensus, RecycleOrBurnEnum, SubnetLifecycleState);

impl Render for TaoUsdPriceState {
    fn to_j(&self) -> Value {
        json!({ "accepted": self.accepted, "feed": self.feed, "fed_at": self.fed_at })
    }
    fn from_j(v: &Value) -> Option<Self> {
        Some(TaoUsdPriceState {
            accepted: u64::from_j(v.get("accepted")?)?,
            feed: u64::from_j(v.get("feed")?)?,
            fed_at: u64::from_j(v.get("fed_at")?)?,
        })
    }
}

impl Render for LastRuntimeUpgradeInfo {
    fn to_j(&self) -> Value {
        json!({ "spec_version": self.spec_version.0, "spec_name": self.spec_name.to_string() })
    }
    fn from_j(v: &Value) -> Option<Self> {
        Some(LastRuntimeUpgradeInfo {
            spec_version: Compact(u32::from_j(v.get("spec_version")?)?),
            spec_name: v.get("spec_name")?.as_str()?.to_string().into(),
        })
    }
}

/// One storage item. `map` items are keyed by NetUid alone; VALUE items ignore the argument.
pub struct Item {
    pub name: &'static str,
    pub map: bool,
    pub option: bool,
    pub key: fn(NetUid) -> Vec<u8>,
    pub present: fn(NetUid) -> bool,
    /// Rendered value from the typed getter (ValueQuery default when absent; null for OptionQuery).
    pub value: fn(NetUid) -> Value,
    /// Parse a rendered value back into the chain type and SCALE-encode it (the stored bytes).
    pub reencode: fn(&Value) -> Option<Vec<u8>>,
}

macro_rules! vq_map {
    ($name:literal, $st:ty, $vt:ty) => {
        Item {
            name: $name,
            map: true,
            option: false,
            key: |n| <$st>::hashed_key_for(n),
            present: |n| <$st>::contains_key(n),
            value: |n| <$vt as Render>::to_j(&<$st>::get(n)),
            reencode: |v| <$vt as Render>::from_j(v).map(|x| x.encode()),
        }
    };
}

macro_rules! oq_map {
    ($name:literal, $st:ty, $vt:ty) => {
        Item {
            name: $name,
            map: true,
            option: true,
            key: |n| <$st>::hashed_key_for(n),
            present: |n| <$st>::contains_key(n),
            value: |n| <$st>::get(n).map(|x| <$vt as Render>::to_j(&x)).unwrap_or(Value::Null),
            reencode: |v| <$vt as Render>::from_j(v).map(|x| x.encode()),
        }
    };
}

macro_rules! vq_value {
    ($name:literal, $st:ty, $vt:ty) => {
        Item {
            name: $name,
            map: false,
            option: false,
            key: |_| <$st>::hashed_key().to_vec(),
            present: |_| <$st>::exists(),
            value: |_| <$vt as Render>::to_j(&<$st>::get()),
            reencode: |v| <$vt as Render>::from_j(v).map(|x| x.encode()),
        }
    };
}

macro_rules! oq_value {
    ($name:literal, $st:ty, $vt:ty) => {
        Item {
            name: $name,
            map: false,
            option: true,
            key: |_| <$st>::hashed_key().to_vec(),
            present: |_| <$st>::exists(),
            value: |_| <$st>::get().map(|x| <$vt as Render>::to_j(&x)).unwrap_or(Value::Null),
            reencode: |v| <$vt as Render>::from_j(v).map(|x| x.encode()),
        }
    };
}

/// The Balancer type sits in a private module of the swap pallet, so it is reached through
/// its getter's signature: decode stored bytes as the getter's own return type.
fn decode_like<K, T: Decode>(_getter: fn(K) -> T, bytes: &[u8]) -> Option<T> {
    T::decode(&mut &bytes[..]).ok()
}

type BalancesBalance = <Runtime as pallet_balances::Config>::Balance;
type GammaEmissionValue = pallet_subtensor::subnets::emission_weights::GammaEmission;
type EmissionWeightsValue = pallet_subtensor::subnets::emission_weights::EmissionWeightsVec;

fn swap_balancer() -> Item {
    Item {
        name: "Swap.SwapBalancer",
        map: true,
        option: false,
        key: |n| pallet_subtensor_swap::SwapBalancer::<Runtime>::hashed_key_for(n),
        present: |n| pallet_subtensor_swap::SwapBalancer::<Runtime>::contains_key(n),
        value: |n| {
            let quote = pallet_subtensor_swap::SwapBalancer::<Runtime>::get(n).get_quote_weight();
            json!({ "quote": quote.deconstruct() })
        },
        reencode: |v| {
            let q = u64::from_j(v.get("quote")?)?;
            let b = decode_like(
                pallet_subtensor_swap::SwapBalancer::<Runtime>::get::<NetUid>,
                &Perquintill::from_parts(q).encode(),
            )?;
            (b.get_quote_weight().deconstruct() == q).then(|| b.encode())
        },
    }
}

/// CORE: the 57 items rendered under globals / subnets (12 globals + 45 per-netuid maps).
pub fn core_items() -> Vec<Item> {
    use pallet_alpha_assets as aa;
    use pallet_subtensor as st;
    use pallet_subtensor_swap as sw;
    vec![
        // 12 globals
        vq_value!("Balances.TotalIssuance", pallet_balances::TotalIssuance<Runtime>, BalancesBalance),
        vq_value!("SubtensorModule.EmissionBarQuantile", st::EmissionBarQuantile<Runtime>, U64F64),
        vq_value!("SubtensorModule.EmissionBarRank", st::EmissionBarRank<Runtime>, u16),
        vq_value!("SubtensorModule.EmissionGateBar", st::EmissionGateBar<Runtime>, U64F64),
        vq_value!("SubtensorModule.EmissionGateExponent", st::EmissionGateExponent<Runtime>, U64F64),
        vq_value!("SubtensorModule.GammaEnabled", st::GammaEnabled<Runtime>, bool),
        vq_value!("SubtensorModule.MaxEpochsPerBlock", st::MaxEpochsPerBlock<Runtime>, u8),
        vq_value!("SubtensorModule.SubnetMovingAlpha", st::SubnetMovingAlpha<Runtime>, I96F32),
        oq_value!("SubtensorModule.TaoUsdPrice", st::TaoUsdPrice<Runtime>, TaoUsdPriceState),
        vq_value!("SubtensorModule.TaoWeight", st::TaoWeight<Runtime>, u64),
        vq_value!("SubtensorModule.TotalIssuance", st::TotalIssuance<Runtime>, TaoBalance),
        vq_value!("SubtensorModule.TotalStake", st::TotalStake<Runtime>, TaoBalance),
        // 45 per-netuid maps
        vq_map!("AlphaAssets.AlphaBurned", aa::AlphaBurned<Runtime>, AlphaBalance),
        vq_map!("AlphaAssets.AlphaRecycled", aa::AlphaRecycled<Runtime>, AlphaBalance),
        vq_map!("AlphaAssets.TotalAlphaIssuance", aa::TotalAlphaIssuance<Runtime>, AlphaBalance),
        vq_map!("SubtensorModule.BlocksSinceLastStep", st::BlocksSinceLastStep<Runtime>, u64),
        vq_map!("SubtensorModule.EMAPriceHalvingBlocks", st::EMAPriceHalvingBlocks<Runtime>, u64),
        oq_map!("SubtensorModule.FirstEmissionBlockNumber", st::FirstEmissionBlockNumber<Runtime>, u64),
        vq_map!("SubtensorModule.LastEpochBlock", st::LastEpochBlock<Runtime>, u64),
        vq_map!("SubtensorModule.LastMechansimStepBlock", st::LastMechansimStepBlock<Runtime>, u64),
        vq_map!("SubtensorModule.MinerBurned", st::MinerBurned<Runtime>, U96F32),
        vq_map!("SubtensorModule.NetworkRegisteredAt", st::NetworkRegisteredAt<Runtime>, u64),
        vq_map!("SubtensorModule.NetworkRegistrationAllowed", st::NetworkRegistrationAllowed<Runtime>, bool),
        vq_map!("SubtensorModule.NetworksAdded", st::NetworksAdded<Runtime>, bool),
        vq_map!("SubtensorModule.PendingEpochAt", st::PendingEpochAt<Runtime>, u64),
        vq_map!("SubtensorModule.PendingGammaEmission", st::PendingGammaEmission<Runtime>, AlphaBalance),
        vq_map!("SubtensorModule.PendingOwnerCut", st::PendingOwnerCut<Runtime>, AlphaBalance),
        vq_map!("SubtensorModule.PendingRootAlphaDivs", st::PendingRootAlphaDivs<Runtime>, AlphaBalance),
        vq_map!("SubtensorModule.PendingServerEmission", st::PendingServerEmission<Runtime>, AlphaBalance),
        vq_map!("SubtensorModule.PendingValidatorEmission", st::PendingValidatorEmission<Runtime>, AlphaBalance),
        vq_map!("SubtensorModule.RootProp", st::RootProp<Runtime>, U96F32),
        vq_map!("SubtensorModule.SubnetAlphaIn", st::SubnetAlphaIn<Runtime>, AlphaBalance),
        vq_map!("SubtensorModule.SubnetAlphaInEmission", st::SubnetAlphaInEmission<Runtime>, AlphaBalance),
        vq_map!("SubtensorModule.SubnetAlphaOut", st::SubnetAlphaOut<Runtime>, AlphaBalance),
        vq_map!("SubtensorModule.SubnetAlphaOutEmission", st::SubnetAlphaOutEmission<Runtime>, AlphaBalance),
        vq_map!("SubtensorModule.SubnetEmissionEnabled", st::SubnetEmissionEnabled<Runtime>, bool),
        vq_map!("SubtensorModule.SubnetEmissionWeights", st::SubnetEmissionWeights<Runtime>, EmissionWeightsValue),
        vq_map!("SubtensorModule.SubnetEpochIndex", st::SubnetEpochIndex<Runtime>, u64),
        vq_map!("SubtensorModule.SubnetExcessTao", st::SubnetExcessTao<Runtime>, TaoBalance),
        oq_map!("SubtensorModule.SubnetFastMovingPrice", st::SubnetFastMovingPrice<Runtime>, U64F64),
        vq_map!("SubtensorModule.SubnetGammaEmission", st::SubnetGammaEmission<Runtime>, GammaEmissionValue),
        vq_map!("SubtensorModule.SubnetGammaEnabled", st::SubnetGammaEnabled<Runtime>, bool),
        vq_map!("SubtensorModule.SubnetGammaPrice", st::SubnetGammaPrice<Runtime>, U64F64),
        vq_map!("SubtensorModule.SubnetLocked", st::SubnetLocked<Runtime>, TaoBalance),
        vq_map!("SubtensorModule.SubnetMechanism", st::SubnetMechanism<Runtime>, u16),
        vq_map!("SubtensorModule.SubnetMovingPrice", st::SubnetMovingPrice<Runtime>, I96F32),
        vq_map!("SubtensorModule.SubnetOwnerCutAccrued", st::SubnetOwnerCutAccrued<Runtime>, AlphaBalance),
        vq_map!("SubtensorModule.SubnetProtocolAlpha", st::SubnetProtocolAlpha<Runtime>, AlphaBalance),
        vq_map!("SubtensorModule.SubnetRootSellTao", st::SubnetRootSellTao<Runtime>, TaoBalance),
        vq_map!("SubtensorModule.SubnetTAO", st::SubnetTAO<Runtime>, TaoBalance),
        vq_map!("SubtensorModule.SubnetTaoInEmission", st::SubnetTaoInEmission<Runtime>, TaoBalance),
        vq_map!("SubtensorModule.SubtokenEnabled", st::SubtokenEnabled<Runtime>, bool),
        vq_map!("SubtensorModule.Tempo", st::Tempo<Runtime>, u16),
        vq_map!("Swap.BalancerAlphaReservoir", sw::BalancerAlphaReservoir<Runtime>, AlphaBalance),
        vq_map!("Swap.BalancerTaoReservoir", sw::BalancerTaoReservoir<Runtime>, TaoBalance),
        vq_map!("Swap.FeeRate", sw::FeeRate<Runtime>, u16),
        swap_balancer(),
    ]
}

/// EXTRA: every other global VALUE or NetUid-keyed MAP in decls.txt that holds no account id.
/// (BlockEmission is deprecated in v497 but still stored; it is read as declared.)
#[allow(deprecated)]
pub fn extra_items() -> Vec<Item> {
    use pallet_subtensor as st;
    use pallet_subtensor_swap as sw;
    vec![
        // 7 globals
        vq_value!("SubtensorModule.BlockEmission", st::BlockEmission<Runtime>, u64),
        vq_value!("SubtensorModule.CKBurn", st::CKBurn<Runtime>, u64),
        vq_value!("SubtensorModule.DissolveCleanupQueue", st::DissolveCleanupQueue<Runtime>, Vec<NetUid>),
        vq_value!("SubtensorModule.MaturityRate", st::MaturityRate<Runtime>, u64),
        vq_value!("SubtensorModule.StakeThreshold", st::StakeThreshold<Runtime>, u64),
        vq_value!("SubtensorModule.UnlockRate", st::UnlockRate<Runtime>, u64),
        oq_value!("System.LastRuntimeUpgrade", frame_system::LastRuntimeUpgrade<Runtime>, LastRuntimeUpgradeInfo),
        // 37 per-netuid maps
        vq_map!("SubtensorModule.ActivityCutoff", st::ActivityCutoff<Runtime>, u16),
        vq_map!("SubtensorModule.ActivityCutoffFactorMilli", st::ActivityCutoffFactorMilli<Runtime>, u32),
        vq_map!("SubtensorModule.AlphaSigmoidSteepness", st::AlphaSigmoidSteepness<Runtime>, i16),
        vq_map!("SubtensorModule.AlphaValues", st::AlphaValues<Runtime>, (u16, u16)),
        vq_map!("SubtensorModule.BondsMovingAverage", st::BondsMovingAverage<Runtime>, u64),
        vq_map!("SubtensorModule.BondsPenalty", st::BondsPenalty<Runtime>, u16),
        vq_map!("SubtensorModule.Burn", st::Burn<Runtime>, TaoBalance),
        vq_map!("SubtensorModule.BurnHalfLife", st::BurnHalfLife<Runtime>, u16),
        vq_map!("SubtensorModule.CommitRevealWeightsEnabled", st::CommitRevealWeightsEnabled<Runtime>, bool),
        vq_map!("SubtensorModule.Difficulty", st::Difficulty<Runtime>, u64),
        vq_map!("SubtensorModule.Kappa", st::Kappa<Runtime>, u16),
        oq_map!("SubtensorModule.LastYumaStepBlock", st::LastYumaStepBlock<Runtime>, u64),
        vq_map!("SubtensorModule.LiquidAlphaConsensusMode", st::LiquidAlphaConsensusMode<Runtime>, ConsensusMode),
        vq_map!("SubtensorModule.LiquidAlphaOn", st::LiquidAlphaOn<Runtime>, bool),
        vq_map!("SubtensorModule.MaxAllowedValidators", st::MaxAllowedValidators<Runtime>, u16),
        vq_map!("SubtensorModule.MaxBurn", st::MaxBurn<Runtime>, TaoBalance),
        vq_map!("SubtensorModule.MaxDifficulty", st::MaxDifficulty<Runtime>, u64),
        vq_map!("SubtensorModule.MechanismCountCurrent", st::MechanismCountCurrent<Runtime>, MechId),
        oq_map!("SubtensorModule.MechanismEmissionSplit", st::MechanismEmissionSplit<Runtime>, Vec<u16>),
        vq_map!("SubtensorModule.MinBurn", st::MinBurn<Runtime>, TaoBalance),
        vq_map!("SubtensorModule.MinDifficulty", st::MinDifficulty<Runtime>, u64),
        vq_map!("SubtensorModule.OwnerCutAutoLockEnabled", st::OwnerCutAutoLockEnabled<Runtime>, bool),
        vq_map!("SubtensorModule.RecycleOrBurn", st::RecycleOrBurn<Runtime>, RecycleOrBurnEnum),
        vq_map!("SubtensorModule.RegistrationsThisBlock", st::RegistrationsThisBlock<Runtime>, u16),
        vq_map!("SubtensorModule.RegistrationsThisInterval", st::RegistrationsThisInterval<Runtime>, u16),
        vq_map!("SubtensorModule.RevealPeriodEpochs", st::RevealPeriodEpochs<Runtime>, u64),
        vq_map!("SubtensorModule.SubnetEpochConsensus", st::SubnetEpochConsensus<Runtime>, EpochConsensus),
        vq_map!("SubtensorModule.SubnetProtocolFlow", st::SubnetProtocolFlow<Runtime>, i64),
        oq_map!("SubtensorModule.SubnetState", st::SubnetState<Runtime>, SubnetLifecycleState),
        vq_map!("SubtensorModule.SubnetTaoFlow", st::SubnetTaoFlow<Runtime>, i64),
        oq_map!("SubtensorModule.SubnetUidToLeaseId", st::SubnetUidToLeaseId<Runtime>, u32),
        vq_map!("SubtensorModule.SubnetVolume", st::SubnetVolume<Runtime>, u128),
        vq_map!("SubtensorModule.SubnetworkN", st::SubnetworkN<Runtime>, u16),
        vq_map!("SubtensorModule.TotalAlphaStaked", st::TotalAlphaStaked<Runtime>, AlphaBalance),
        vq_map!("SubtensorModule.WeightsVersionKey", st::WeightsVersionKey<Runtime>, u64),
        vq_map!("SubtensorModule.Yuma3On", st::Yuma3On<Runtime>, bool),
        vq_map!("Swap.PalSwapInitialized", sw::PalSwapInitialized<Runtime>, bool),
    ]
}

/// Items whose value holds an account id: named with a present-count only.
pub struct Excluded {
    pub name: &'static str,
    pub map: bool,
    pub key: fn(NetUid) -> Vec<u8>,
}

pub fn excluded_items() -> Vec<Excluded> {
    use pallet_subtensor as st;
    vec![
        Excluded { name: "SubtensorModule.SubnetOwner", map: true, key: |n| st::SubnetOwner::<Runtime>::hashed_key_for(n) },
        Excluded { name: "SubtensorModule.SubnetOwnerHotkey", map: true, key: |n| st::SubnetOwnerHotkey::<Runtime>::hashed_key_for(n) },
        // Vec<NetworkRegistrationInfo<AccountId>>: coldkey + hotkey per entry.
        Excluded { name: "SubtensorModule.NetworkRegistrationQueue", map: false, key: |_| st::NetworkRegistrationQueue::<Runtime>::hashed_key().to_vec() },
        // Raw storage key of the hotkey-keyed PendingBasketDeposits map: holds a hotkey.
        Excluded { name: "SubtensorModule.PendingBasketFlushCursor", map: false, key: |_| st::PendingBasketFlushCursor::<Runtime>::hashed_key().to_vec() },
        // Migration cursor: hashed keys of hotkey / coldkey-keyed maps and a hotkey state.
        Excluded { name: "SubtensorModule.SeedBetaBasketV2Migration", map: false, key: |_| st::migrations::migrate_seed_beta_basket::SeedBetaBasketV2Migration::<Runtime>::hashed_key().to_vec() },
    ]
}

/// Names of items keyed by something other than NetUid alone, with their key counts.
pub fn not_per_subnet() -> Map<String, Value> {
    let mut m = Map::new();
    m.insert(
        "SubtensorModule.UnconvertedGammaEmission".into(),
        json!({ "kind": "DMAP (NetUid, NetUid)", "keys": pallet_subtensor::UnconvertedGammaEmission::<Runtime>::iter_keys().count() }),
    );
    m.insert(
        "System.Account".into(),
        json!({ "kind": "MAP AccountId (seed pot rows)", "keys": frame_system::Account::<Runtime>::iter_keys().count() }),
    );
    m
}

/// Render one block view: (globals, subnets, absent) for `items` over `netuids`.
pub fn render(items: &[Item], netuids: &[u16]) -> (Map<String, Value>, Map<String, Value>, Map<String, Value>) {
    let (mut globals, mut subnets, mut absent) = (Map::new(), Map::new(), Map::new());
    for n in netuids {
        subnets.insert(n.to_string(), Value::Object(Map::new()));
    }
    for it in items {
        if it.map {
            let mut gone = Vec::new();
            for &n in netuids {
                let nu = NetUid::from(n);
                if !(it.present)(nu) {
                    gone.push(json!(n));
                }
                subnets
                    .get_mut(&n.to_string())
                    .and_then(Value::as_object_mut)
                    .expect("netuid row")
                    .insert(it.name.into(), (it.value)(nu));
            }
            if !gone.is_empty() {
                absent.insert(it.name.into(), Value::Array(gone));
            }
        } else {
            let nu = NetUid::ROOT;
            if !(it.present)(nu) {
                absent.insert(it.name.into(), json!([null]));
            }
            globals.insert(it.name.into(), (it.value)(nu));
        }
    }
    (globals, subnets, absent)
}

pub fn excluded_counts(netuids: &[u16]) -> Map<String, Value> {
    let mut m = Map::new();
    for e in excluded_items() {
        let present = if e.map {
            netuids.iter().filter(|&&n| sp_io::storage::exists(&(e.key)(NetUid::from(n)))).count()
        } else {
            usize::from(sp_io::storage::exists(&(e.key)(NetUid::ROOT)))
        };
        m.insert(e.name.into(), json!({ "present": present }));
    }
    m
}
