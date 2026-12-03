//! The chain state the stats need at one block, read through the runtime's own storage
//! types and getters (no storage keys or decoding written by hand).
//!
//! Must run inside `sp_externalities::set_and_run_with_externalities`.
//!
//! Units follow Part 2 (`dtaostats_python/dtaostats/model.py`): amounts in τ and α (rao / 1e9),
//! fixed-point numbers as floats. The values the chain itself works out (pool price, root's
//! share, block emission, the root sell flag, the dereg candidate) come from the pallets'
//! functions, so they are exactly what the runtime would use at this block.

use codec::Decode;
use node_subtensor_runtime::Runtime;
use pallet_subtensor as st;
use std::collections::BTreeMap;
use subtensor_runtime_common::NetUid;
use subtensor_swap_interface::SwapHandler;

type P = st::Pallet<Runtime>;
type Swap = <Runtime as st::Config>::SwapInterface;

pub const RAO: f64 = 1e9;
const U32: f64 = 4_294_967_296.0; // I96F32 / U96F32 fractional bits
const U64: f64 = 18_446_744_073_709_551_616.0; // U64F64, TaoWeight
const PERQUINTILL: f64 = 1e18;
const WEIGHT_ONE: f64 = u64::MAX as f64; // SubnetEmissionWeights parts

#[derive(Clone, Debug)]
pub struct Subnet {
    pub netuid: u16,
    pub tao: f64,
    pub alpha_in: f64,
    pub alpha_out: f64,
    pub protocol: f64,
    pub staked: f64,
    pub root_prop: f64,
    pub miner_burned: f64,
    /// [burn, recycle, owner, validator, miner]
    pub weights: [f64; 5],
    /// (target netuid, share of α emission)
    pub gamma: Vec<(u16, f64)>,
    /// get_moving_alpha_price: the EMA price, or 1 for a stable subnet
    pub moving_price: f64,
    pub registered_at: u64,
    pub first_emission: Option<u64>,
    pub alpha_out_emission: f64,
    pub quote_weight: f64,
    pub alpha_burned: f64,
    /// The swap pallet's current price: what the chain trades and injects at.
    pub pool_price: f64,
    /// get_root_emission_share: root's cut of the α emission, off the validator slot.
    pub root_share: f64,
}

impl Subnet {
    pub fn held(&self) -> f64 {
        self.staked + self.protocol
    }
    /// Unweighted pool price τ/α (the `price` column).
    pub fn spot_price(&self) -> f64 {
        if self.alpha_in != 0.0 { self.tao / self.alpha_in } else { 0.0 }
    }
}

#[derive(Clone, Debug)]
pub struct Snapshot {
    pub block: u32,
    pub spec_version: u32,
    /// Chain timestamp, seconds.
    pub time: f64,
    /// τ per block, from the issuance (calculate_block_emission).
    pub block_emission: f64,
    /// get_network_root_sell_flag over the subnets emitted to.
    pub root_sell_flag: bool,
    /// get_network_to_prune.
    pub dereg: Option<u16>,
    pub refund_block: u64,
    pub subnets: BTreeMap<u16, Subnet>,
}

fn rao<T: Into<u64>>(v: T) -> f64 {
    v.into() as f64 / RAO
}

fn raw_u64(key: &[u8]) -> u64 {
    sp_io::storage::get(key).and_then(|v| u64::decode(&mut &v[..]).ok()).unwrap_or(0)
}

/// Read everything at the current state (inside externalities).
pub fn read() -> Snapshot {
    let block = frame_system::Pallet::<Runtime>::block_number();
    let spec_version = frame_system::LastRuntimeUpgrade::<Runtime>::get().map(|u| u.spec_version.0).unwrap_or(0);
    let now = pallet_timestamp::Now::<Runtime>::get();
    let all = P::get_all_subnet_netuids();
    let to_emit = P::get_subnets_to_emit_to(&all);
    let block_emission = P::calculate_block_emission().map(rao).unwrap_or(0.0);

    let mut subnets = BTreeMap::new();
    for n in all.iter().copied().filter(|n| !n.is_root()) {
        subnets.insert(u16::from(n), subnet(n));
    }
    Snapshot {
        block,
        spec_version,
        time: now as f64 / 1000.0,
        block_emission,
        root_sell_flag: P::get_network_root_sell_flag(&to_emit),
        dereg: P::get_network_to_prune().map(u16::from),
        refund_block: st::TaoInRefundDeploymentBlock::<Runtime>::get(),
        subnets,
    }
}

fn subnet(n: NetUid) -> Subnet {
    let w = st::SubnetEmissionWeights::<Runtime>::get(n);
    let weight = |i: usize| w.get(i).copied().unwrap_or(0) as f64 / WEIGHT_ONE;
    Subnet {
        netuid: u16::from(n),
        tao: rao(st::SubnetTAO::<Runtime>::get(n)),
        alpha_in: rao(st::SubnetAlphaIn::<Runtime>::get(n)),
        alpha_out: rao(st::SubnetAlphaOut::<Runtime>::get(n)),
        protocol: rao(st::SubnetProtocolAlpha::<Runtime>::get(n)),
        staked: rao(st::TotalAlphaStaked::<Runtime>::get(n)),
        root_prop: st::RootProp::<Runtime>::get(n).to_bits() as f64 / U32,
        miner_burned: st::MinerBurned::<Runtime>::get(n).to_bits() as f64 / U32,
        weights: [weight(0), weight(1), weight(2), weight(3), weight(4)],
        gamma: st::SubnetGammaEmission::<Runtime>::get(n).iter().map(|(t, s)| (u16::from(*t), *s as f64 / WEIGHT_ONE)).collect(),
        moving_price: P::get_moving_alpha_price(n).to_bits() as f64 / U64,
        registered_at: st::NetworkRegisteredAt::<Runtime>::get(n),
        first_emission: st::FirstEmissionBlockNumber::<Runtime>::get(n),
        alpha_out_emission: rao(st::SubnetAlphaOutEmission::<Runtime>::get(n)),
        // The Balancer's weight field is private; read its stored Perquintill parts.
        quote_weight: raw_u64(&pallet_subtensor_swap::SwapBalancer::<Runtime>::hashed_key_for(n)) as f64 / PERQUINTILL,
        alpha_burned: rao(pallet_alpha_assets::AlphaBurned::<Runtime>::get(n)),
        pool_price: Swap::current_alpha_price(n).to_bits() as f64 / U64,
        root_share: P::get_root_emission_share(n).to_bits() as f64 / U32,
    }
}
