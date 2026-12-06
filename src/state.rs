//! Reading a block's subnet state through the runtime's own storage types and getters.
//! Everything here runs inside `Chain::run`.

use node_subtensor_runtime::Runtime;
use pallet_subtensor as st;
use serde::Serialize;
use subtensor_runtime_common::NetUid;
use subtensor_swap_interface::SwapHandler;

type Sub = st::Pallet<Runtime>;
type Swap = pallet_subtensor_swap::Pallet<Runtime>;

/// Raw per-subnet chain values (rao / fixed-point converted to f64 only where noted).
#[derive(Clone, Debug, Default, Serialize)]
pub struct SubnetRaw {
    pub netuid: u16,
    pub mechanism: u16,
    pub registered_at: u64,
    pub tempo: u16,
    pub tao_in: u64,
    pub alpha_in: u64,
    pub alpha_out: u64,
    pub protocol_alpha: u64,
    pub alpha_reservoir: u64,
    pub tao_reservoir: u64,
    pub total_alpha_staked: u64,
    pub subnet_locked: u64,
    pub owner_cut_accrued: u64,
    /// `SubnetMovingPrice` (I96F32) as f64.
    pub moving_price: f64,
    /// The swap pallet's spot price (U64F64) as f64.
    pub trading_price: f64,
    pub trading_price_bits: u128,
    /// `RootProp` (U96F32) as f64.
    pub root_prop: f64,
    /// `MinerBurned` (U96F32) as f64.
    pub miner_burned: f64,
    /// `[burn, recycle, owner, validator, miner]` in u64::MAX parts.
    pub emission_weights: Vec<u64>,
    pub recycle_or_burn: String,
    pub emission_enabled: bool,
    pub tao_in_emission: u64,
    pub alpha_in_emission: u64,
    pub alpha_out_emission: u64,
    pub excess_tao: u64,
    pub root_sell_tao: u64,
    pub pending_server: u64,
    pub pending_validator: u64,
    pub pending_root_alpha: u64,
    pub pending_owner_cut: u64,
    pub volume: u128,
    pub last_epoch_block: u64,
    pub blocks_since_last_step: u64,
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct ChainRaw {
    pub block: u32,
    pub timestamp_ms: u64,
    pub block_emission: u64,
    pub tao_weight: u64,
    pub root_tao: u64,
    pub total_issuance: u64,
    pub total_stake: u64,
    pub tao_in_refund_deployment_block: u64,
    pub subnet_limit: u16,
    pub prune_candidate: Option<u16>,
    pub network_immunity_period: u64,
    pub subnets: Vec<SubnetRaw>,
}

fn fx<T: substrate_fixed::traits::ToFixed + substrate_fixed::traits::Fixed>(x: T) -> f64 {
    x.to_num::<f64>()
}

pub fn subnet(netuid: NetUid) -> SubnetRaw {
    let w = st::SubnetEmissionWeights::<Runtime>::get(netuid);
    SubnetRaw {
        netuid: u16::from(netuid),
        mechanism: st::SubnetMechanism::<Runtime>::get(netuid),
        registered_at: st::NetworkRegisteredAt::<Runtime>::get(netuid),
        tempo: st::Tempo::<Runtime>::get(netuid),
        tao_in: st::SubnetTAO::<Runtime>::get(netuid).into(),
        alpha_in: st::SubnetAlphaIn::<Runtime>::get(netuid).into(),
        alpha_out: st::SubnetAlphaOut::<Runtime>::get(netuid).into(),
        protocol_alpha: st::SubnetProtocolAlpha::<Runtime>::get(netuid).into(),
        alpha_reservoir: Swap::protocol_alpha_reservoir(netuid).into(),
        tao_reservoir: Swap::protocol_tao_reservoir(netuid).into(),
        total_alpha_staked: st::TotalAlphaStaked::<Runtime>::get(netuid).into(),
        subnet_locked: st::SubnetLocked::<Runtime>::get(netuid).into(),
        owner_cut_accrued: st::SubnetOwnerCutAccrued::<Runtime>::get(netuid).into(),
        moving_price: fx(st::SubnetMovingPrice::<Runtime>::get(netuid)),
        trading_price: fx(Swap::current_price(netuid)),
        trading_price_bits: Swap::current_price(netuid).to_bits(),
        root_prop: fx(st::RootProp::<Runtime>::get(netuid)),
        miner_burned: fx(st::MinerBurned::<Runtime>::get(netuid)),
        emission_weights: w.into_inner(),
        recycle_or_burn: format!("{:?}", st::RecycleOrBurn::<Runtime>::get(netuid)),
        emission_enabled: st::SubnetEmissionEnabled::<Runtime>::get(netuid),
        tao_in_emission: st::SubnetTaoInEmission::<Runtime>::get(netuid).into(),
        alpha_in_emission: st::SubnetAlphaInEmission::<Runtime>::get(netuid).into(),
        alpha_out_emission: st::SubnetAlphaOutEmission::<Runtime>::get(netuid).into(),
        excess_tao: st::SubnetExcessTao::<Runtime>::get(netuid).into(),
        root_sell_tao: st::SubnetRootSellTao::<Runtime>::get(netuid).into(),
        pending_server: st::PendingServerEmission::<Runtime>::get(netuid).into(),
        pending_validator: st::PendingValidatorEmission::<Runtime>::get(netuid).into(),
        pending_root_alpha: st::PendingRootAlphaDivs::<Runtime>::get(netuid).into(),
        pending_owner_cut: st::PendingOwnerCut::<Runtime>::get(netuid).into(),
        volume: st::SubnetVolume::<Runtime>::get(netuid),
        last_epoch_block: st::LastEpochBlock::<Runtime>::get(netuid),
        blocks_since_last_step: st::BlocksSinceLastStep::<Runtime>::get(netuid),
    }
}

pub fn chain() -> ChainRaw {
    let mut netuids = Sub::get_all_subnet_netuids();
    netuids.sort();
    ChainRaw {
        block: frame_system::Pallet::<Runtime>::block_number(),
        timestamp_ms: pallet_timestamp::Now::<Runtime>::get(),
        block_emission: Sub::calculate_block_emission().map(u64::from).unwrap_or(0),
        prune_candidate: Sub::get_network_to_prune().map(u16::from),
        network_immunity_period: Sub::get_network_immunity_period(),
        tao_weight: st::TaoWeight::<Runtime>::get(),
        root_tao: st::SubnetTAO::<Runtime>::get(NetUid::ROOT).into(),
        total_issuance: st::TotalIssuance::<Runtime>::get().into(),
        total_stake: st::TotalStake::<Runtime>::get().into(),
        tao_in_refund_deployment_block: st::TaoInRefundDeploymentBlock::<Runtime>::get(),
        subnet_limit: st::SubnetLimit::<Runtime>::get(),
        subnets: netuids.into_iter().map(subnet).collect(),
    }
}
