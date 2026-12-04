//! Current state of every subnet, read through the runtime's own storage types and
//! getters. Must run inside `FlatState::execute_with`.

use std::collections::BTreeMap;

use node_subtensor_runtime::{Runtime, SubtensorModule, Swap};
use pallet_subtensor as st;
use subtensor_runtime_common::{NetUid, Token};

use crate::pool::Pool;

const RAO: f64 = 1e9;
const PERQUINTILL: f64 = 1e18;

/// One subnet at the measured block. Amounts in τ and α, prices in τ/α.
#[derive(Clone, Debug, Default)]
pub struct Subnet {
    pub netuid: u16,
    pub name: String,
    pub symbol: String,
    pub registered_at: u64,
    pub price: f64,
    pub moving_price: f64,
    pub tao_in: f64,
    pub alpha_in: f64,
    pub alpha_out: f64,
    pub alpha_staked: f64,
    pub alpha_protocol: f64,
    /// Emitted but not yet distributed or deposited (paid out at coming epochs).
    pub alpha_pending: f64,
    /// TAO-side Balancer weight of the pool.
    pub w_quote: f64,
    pub root_prop: f64,
    /// Share of miner incentive withheld from miners, 0..1.
    pub miner_burned: f64,
    /// Emission split `[burn, recycle, owner, validator, miner]` and root's cut, 0..1.
    pub split: [f64; 5],
    pub root_share: f64,
    pub gamma_share: f64,
    /// τ per block this subnet receives from the coinbase.
    pub tao_emission: f64,
    /// Last block's chain buy (τ swapped for α by the protocol).
    pub chain_buy_tao: f64,
    pub alpha_out_emission: f64,
    /// Dissolution: pool α also has a claim (subnets registered after the refund change).
    pub dissolve_dilutes: bool,
    pub immunity_left_blocks: i64,
    pub dereg_rank: Option<u32>,
}

impl Subnet {
    /// α owned by someone: staked, protocol-owned or emitted and pending.
    pub fn alpha_held(&self) -> f64 {
        self.alpha_staked + self.alpha_protocol + self.alpha_pending
    }

    /// α that was issued and is now owned by nobody.
    pub fn alpha_burned(&self) -> f64 {
        (self.alpha_out - self.alpha_held()).max(0.0)
    }

    /// α that shares the pool's τ when the subnet is dissolved.
    pub fn dissolution_claims(&self) -> f64 {
        let base = self.alpha_staked + self.alpha_protocol;
        if self.dissolve_dilutes { base + self.alpha_in } else { base }
    }

    pub fn pool(&self) -> Pool {
        Pool { alpha: self.alpha_in, tao: self.tao_in, w_quote: self.w_quote }
    }
}

/// Global numbers of the measured block.
#[derive(Clone, Debug, Default)]
pub struct Network {
    pub block: u64,
    pub block_emission: f64,
}

fn tao<T: Token>(v: T) -> f64 {
    v.to_u64() as f64 / RAO
}

/// Measure every subnet. Call inside the runtime's externalities.
pub fn measure() -> (Network, Vec<Subnet>) {
    let block = SubtensorModule::get_current_block_as_u64();
    let netuids: Vec<NetUid> = SubtensorModule::get_all_subnet_netuids().into_iter().filter(|n| !n.is_root()).collect();
    let emitting = SubtensorModule::get_subnets_to_emit_to(&netuids);
    let block_emission = SubtensorModule::calculate_block_emission().map(tao).unwrap_or(0.0);
    let emissions = SubtensorModule::get_subnet_block_emissions(
        &emitting,
        substrate_fixed::types::U96F32::saturating_from_num(block_emission * RAO),
    );
    let refund_block = st::TaoInRefundDeploymentBlock::<Runtime>::get();
    let immunity = SubtensorModule::get_network_immunity_period();
    let pending = pending_alpha();

    let mut subnets: Vec<Subnet> = netuids
        .iter()
        .map(|&netuid| {
            let registered_at = st::NetworkRegisteredAt::<Runtime>::get(netuid);
            let weights = SubtensorModule::get_subnet_emission_weights(netuid);
            let fraction = |w: u64| SubtensorModule::emission_weight_to_fixed(w).to_num::<f64>();
            let split = [0, 1, 2, 3, 4].map(|i| weights.get(i).copied().map(fraction).unwrap_or(0.0));
            let gamma = st::SubnetGammaEmission::<Runtime>::get(netuid).iter().map(|(_, s)| fraction(*s)).sum();
            Subnet {
                netuid: netuid.into(),
                name: st::SubnetIdentitiesV3::<Runtime>::get(netuid)
                    .map(|i| String::from_utf8_lossy(&i.subnet_name).trim().to_string())
                    .unwrap_or_default(),
                symbol: String::from_utf8_lossy(&st::TokenSymbol::<Runtime>::get(netuid)).to_string(),
                registered_at,
                price: Swap::current_price(netuid).to_num::<f64>(),
                moving_price: SubtensorModule::get_moving_alpha_price(netuid).to_num::<f64>(),
                tao_in: tao(st::SubnetTAO::<Runtime>::get(netuid)),
                alpha_in: tao(st::SubnetAlphaIn::<Runtime>::get(netuid)),
                alpha_out: tao(st::SubnetAlphaOut::<Runtime>::get(netuid)),
                alpha_staked: tao(st::TotalAlphaStaked::<Runtime>::get(netuid)),
                alpha_protocol: tao(st::SubnetProtocolAlpha::<Runtime>::get(netuid)),
                alpha_pending: pending.get(&netuid).copied().unwrap_or(0.0),
                w_quote: pallet_subtensor_swap::SwapBalancer::<Runtime>::get(netuid).get_quote_weight().deconstruct() as f64 / PERQUINTILL,
                root_prop: st::RootProp::<Runtime>::get(netuid).to_num::<f64>(),
                miner_burned: st::MinerBurned::<Runtime>::get(netuid).to_num::<f64>().min(1.0),
                split,
                root_share: SubtensorModule::get_root_emission_share(netuid).to_num::<f64>(),
                gamma_share: gamma,
                tao_emission: emissions.get(&netuid).map(|e| e.to_num::<f64>() / RAO).unwrap_or(0.0),
                chain_buy_tao: tao(st::SubnetExcessTao::<Runtime>::get(netuid)),
                alpha_out_emission: tao(st::SubnetAlphaOutEmission::<Runtime>::get(netuid)),
                dissolve_dilutes: registered_at > refund_block,
                immunity_left_blocks: (registered_at.saturating_add(immunity) as i64).saturating_sub(block as i64),
                dereg_rank: None,
            }
        })
        .collect();
    rank_dereg(&mut subnets);
    let network = Network { block, block_emission };
    (network, subnets)
}

/// α emitted to a subnet that has not reached a stake yet, per subnet.
fn pending_alpha() -> BTreeMap<NetUid, f64> {
    let mut pending: BTreeMap<NetUid, f64> = BTreeMap::new();
    let mut add = |netuid: NetUid, v: f64| *pending.entry(netuid).or_default() += v;
    for (netuid, v) in st::PendingServerEmission::<Runtime>::iter() {
        add(netuid, tao(v));
    }
    for (netuid, v) in st::PendingValidatorEmission::<Runtime>::iter() {
        add(netuid, tao(v));
    }
    for (netuid, v) in st::PendingRootAlphaDivs::<Runtime>::iter() {
        add(netuid, tao(v));
    }
    for (netuid, v) in st::PendingOwnerCut::<Runtime>::iter() {
        add(netuid, tao(v));
    }
    for (netuid, v) in st::PendingGammaEmission::<Runtime>::iter() {
        add(netuid, tao(v));
    }
    for (netuid, _target, v) in st::UnconvertedGammaEmission::<Runtime>::iter() {
        add(netuid, tao(v));
    }
    for (_hotkey, netuid, v) in st::PendingBasketDeposits::<Runtime>::iter() {
        add(netuid, tao(v));
    }
    pending
}

/// Position in the pruning order: subnets past immunity, lowest moving price first,
/// ties to the earliest registration (`get_network_to_prune`).
fn rank_dereg(subnets: &mut [Subnet]) {
    let mut order: Vec<usize> = (0..subnets.len()).filter(|&i| subnets[i].immunity_left_blocks <= 0).collect();
    order.sort_by(|&a, &b| {
        let (sa, sb) = (&subnets[a], &subnets[b]);
        sa.moving_price.total_cmp(&sb.moving_price).then(sa.registered_at.cmp(&sb.registered_at))
    });
    for (rank, i) in order.into_iter().enumerate() {
        subnets[i].dereg_rank = Some(u32::try_from(rank).unwrap_or(u32::MAX).saturating_add(1));
    }
}
