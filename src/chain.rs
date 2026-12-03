//! Loading live chain state into an in-process externalities, try-runtime style.
//!
//! State is scraped from a subtensor node with `frame-remote-externalities` (the library
//! behind `try-runtime`) and can be cached in a snapshot file, so repeated runs at the
//! same block do not touch the node at all.

use std::path::{Path, PathBuf};

use frame_remote_externalities::{
    Builder, Mode, OfflineConfig, OnlineConfig, RemoteExternalities, SnapshotConfig,
};
use frame_support::traits::StorageInfoTrait;
use node_subtensor_runtime::{AllPalletsWithSystem, Block, Header, Runtime, VERSION};
use sp_core::H256;
use substrate_rpc_client::{ClientT, WsClient, rpc_params, ws_client};

pub type Ext = RemoteExternalities<Block>;

/// Storage items left out of the scrape. They are never read by block
/// initialisation/finalisation nor by the metrics, so they only cost node bandwidth.
/// Everything else (including items added by future runtimes) is fetched.
///
/// The per-coldkey stake shares (`SubtensorModule::AlphaV2`) are NOT skipped: the
/// per-block basket flush (`flush_pending_basket_deposits_block`) values and credits root
/// dividends through the basket escrow coldkey's stake
/// (`get_stake_for_hotkey_and_coldkey_on_subnet`). Without those rows every credit is
/// re-queued (logged at debug level only) and no root dividend ever reaches a basket.
/// (The legacy `Alpha` map is only a storage alias of a migration, read when
/// `LegacyAlphaCompatibility` is on, which the runtime sets to false.)
const SKIPPED: &[(&str, &str)] = &[
    // EVM / contracts code and storage.
    ("EVM", "AccountCodes"),
    ("EVM", "AccountCodesMetadata"),
    ("EVM", "AccountStorages"),
    ("Contracts", "CodeInfoOf"),
    ("Contracts", "PristineCode"),
    ("Contracts", "ContractInfoOf"),
    // History kept for RPC users only.
    ("System", "BlockHash"),
    ("Ethereum", "BlockHash"),
    ("Ethereum", "CurrentBlock"),
    ("Ethereum", "CurrentReceipts"),
    ("Ethereum", "CurrentTransactionStatuses"),
];

/// Where the state comes from.
#[derive(clap::Args, Clone, Debug)]
pub struct StateArgs {
    /// Subtensor node RPC endpoint.
    #[arg(long, env = "DTAOSTATS_RPC", default_value = "ws://127.0.0.1:9944")]
    pub rpc: String,
    /// Block number to load (default: latest finalized block).
    #[arg(long)]
    pub at: Option<u32>,
    /// Snapshot file to load instead of asking the node.
    #[arg(long)]
    pub snapshot: Option<PathBuf>,
    /// State written by `scripts/fetch_state.py` (for past blocks a lite node no longer
    /// keeps), instead of asking the node.
    #[arg(long, conflicts_with = "snapshot")]
    pub pairs: Option<PathBuf>,
    /// Fetch the complete state (every key) instead of the storage items the runtime
    /// declares minus the large ones it never reads during a block. Needed by `verify`.
    #[arg(long)]
    pub full: bool,
    /// Where fetched states are cached as `finney-<block>-{lean,full}.snap`.
    #[arg(long, env = "DTAOSTATS_CACHE", default_value = "data")]
    pub cache_dir: PathBuf,
}

/// What to fetch: map prefixes and single keys (storage values) of every storage item
/// the runtime declares, minus [`SKIPPED`]. Values must be fetched as keys: a prefix
/// scan starts *after* its prefix, so it would never return a value stored at exactly it.
pub fn scrape_plan() -> (Vec<Vec<u8>>, Vec<Vec<u8>>) {
    let (mut prefixes, mut keys) = (Vec::new(), vec![b":code".to_vec()]);
    for item in AllPalletsWithSystem::storage_info() {
        let (p, s) = (
            String::from_utf8_lossy(&item.pallet_name),
            String::from_utf8_lossy(&item.storage_name),
        );
        if SKIPPED.iter().any(|(sp, ss)| *sp == p && *ss == s) {
            continue;
        }
        if item.max_values == Some(1) { keys.push(item.prefix) } else { prefixes.push(item.prefix) }
    }
    (prefixes, keys)
}

/// Hash and number of block `number`, or of the latest finalized block.
pub async fn resolve_block(client: &WsClient, number: Option<u32>) -> Result<(H256, u32), String> {
    let err = |e: substrate_rpc_client::Error| e.to_string();
    let hash = match number {
        Some(n) => client
            .request::<Option<H256>, _>("chain_getBlockHash", rpc_params![n])
            .await
            .map_err(err)?
            .ok_or(format!("block {n} not found"))?,
        None => client.request::<H256, _>("chain_getFinalizedHead", rpc_params![]).await.map_err(err)?,
    };
    let header: Header =
        client.request("chain_getHeader", rpc_params![hash]).await.map_err(err)?;
    Ok((hash, header.number))
}

/// The registration counters (`RAORecycledForRegistration`) of every subnet
/// [`crate::sim::REGISTRATION_HISTORY_BLOCKS`] blocks before the state's block, from the
/// node: the registrations actor prices recent registrations with them (DESIGN.md,
/// "Actors in the forecast"). A lite node keeps the state of its last 2000 blocks; for
/// an older block the node must be an archive.
pub async fn registration_history(client: &WsClient, ext: &mut Ext) -> Result<crate::sim::RegistrationHistory, String> {
    use codec::Decode;
    use sp_core::storage::{StorageChangeSet, StorageKey};
    let head = ext.header.number;
    let block = head.checked_sub(crate::sim::REGISTRATION_HISTORY_BLOCKS).ok_or("chain too short")?;
    let (hash, _) = resolve_block(client, Some(block)).await?;
    let netuids: Vec<u16> = ext.execute_with(|| {
        pallet_subtensor::Pallet::<Runtime>::get_all_subnet_netuids().into_iter().map(u16::from).collect()
    });
    let keys: Vec<StorageKey> = netuids
        .iter()
        .map(|&n| {
            StorageKey(pallet_subtensor::RAORecycledForRegistration::<Runtime>::hashed_key_for(
                subtensor_runtime_common::NetUid::from(n),
            ))
        })
        .collect();
    let sets: Vec<StorageChangeSet<H256>> = client
        .request("state_queryStorageAt", rpc_params![keys.clone(), hash])
        .await
        .map_err(|e| format!("registration counters at #{block}: {e}"))?;
    let values: std::collections::BTreeMap<Vec<u8>, Vec<u8>> = sets
        .into_iter()
        .flat_map(|set| set.changes)
        .filter_map(|(key, data)| Some((key.0, data?.0)))
        .collect();
    let recycled = netuids
        .iter()
        .zip(&keys)
        .map(|(&n, key)| {
            let value = values.get(&key.0).map_or(Ok(0), |v| u64::decode(&mut &v[..]));
            value.map(|v| (n, v)).map_err(|e| format!("registration counter of sn{n}: {e}"))
        })
        .collect::<Result<_, _>>()?;
    Ok(crate::sim::RegistrationHistory { block: u64::from(block), recycled })
}

/// [`registration_history`] for the actors that need it; on failure the actors run
/// without it (and say so).
pub async fn add_registration_history(actors: &mut crate::sim::Actors, client: &WsClient, ext: &mut Ext) {
    if !actors.registrations {
        return;
    }
    match registration_history(client, ext).await {
        Ok(h) => {
            log::info!("registration counters read at #{} for {} subnets", h.block, h.recycled.len());
            actors.history = Some(std::sync::Arc::new(h));
        }
        Err(e) => {
            log::warn!("{e}");
            actors.history = None;
        }
    }
}

/// [`add_registration_history`] from the node at `rpc`.
pub async fn add_registration_history_from(actors: &mut crate::sim::Actors, rpc: &str, ext: &mut Ext) {
    if !actors.registrations {
        return;
    }
    match ws_client(rpc).await {
        Ok(client) => add_registration_history(actors, &client, ext).await,
        Err(e) => log::warn!("registration counters: node at {rpc} not reachable ({e})"),
    }
}

async fn load_snapshot(path: &Path) -> Result<Ext, String> {
    log::info!("loading state from snapshot {}", path.display());
    let ext = Builder::<Block>::new()
        .mode(Mode::Offline(OfflineConfig { state_snapshot: SnapshotConfig::new(path) }))
        .build()
        .await?;
    Ok(at_block(ext))
}

/// A state written by `scripts/fetch_state.py` (an archive node fetched one request at
/// a time): length-prefixed key/value pairs, the header in `<path>.header.json`.
pub fn load_pairs(path: &Path) -> Result<Ext, String> {
    log::info!("loading state from {}", path.display());
    let bytes = std::fs::read(path).map_err(|e| format!("reading {}: {e}", path.display()))?;
    fn take(rest: &mut &[u8]) -> Option<Vec<u8>> {
        let (len, tail) = rest.split_first_chunk::<4>()?;
        let len = u32::from_le_bytes(*len) as usize;
        let item = tail.get(..len)?.to_vec();
        *rest = &tail[len..];
        Some(item)
    }
    let mut rest = bytes.as_slice();
    let mut top = std::collections::BTreeMap::new();
    while !rest.is_empty() {
        let pair = take(&mut rest).zip(take(&mut rest));
        let (key, value) = pair.ok_or_else(|| format!("{} is truncated", path.display()))?;
        // Child trie roots (contracts) are listed among the top keys; the child tries
        // themselves are not fetched (as in a snapshot without `child_trie`).
        if !key.starts_with(sp_core::storage::well_known_keys::CHILD_STORAGE_KEY_PREFIX) {
            top.insert(key, value);
        }
    }
    let header_path = format!("{}.header.json", path.display());
    let header: Header = serde_json::from_str(
        &std::fs::read_to_string(&header_path).map_err(|e| format!("reading {header_path}: {e}"))?,
    )
    .map_err(|e| format!("parsing {header_path}: {e}"))?;
    log::info!("{} keys of block #{}", top.len(), header.number);
    let storage = sp_core::storage::Storage { top, children_default: Default::default() };
    let inner_ext = sp_state_machine::TestExternalities::new_with_state_version(
        storage,
        sp_core::storage::StateVersion::V1,
    );
    Ok(at_block(RemoteExternalities { inner_ext, header }))
}

/// The stored state is the post-state of `header`, where `System::Number` is no longer
/// set. Put it back so pallet code sees the block it is reading.
fn at_block(mut ext: Ext) -> Ext {
    let number = ext.header.number;
    ext.execute_with(|| frame_system::Pallet::<Runtime>::set_block_number(number));
    ext
}

/// Load the state at the requested block: from `--snapshot`, else from the cache, else
/// from the node (and cache it). Returns the state and the snapshot file holding it.
pub async fn load(args: &StateArgs) -> Result<(Ext, PathBuf), String> {
    if let Some(path) = &args.snapshot {
        return Ok((load_snapshot(path).await?, path.clone()));
    }
    if let Some(path) = &args.pairs {
        return Ok((load_pairs(path)?, path.clone()));
    }

    let client = ws_client(&args.rpc).await?;
    let (at, number) = resolve_block(&client, args.at).await?;
    let kind = if args.full { "full" } else { "lean" };
    let path = args.cache_dir.join(format!("finney-{number}-{kind}.snap"));
    if path.exists() {
        return Ok((load_snapshot(&path).await?, path));
    }
    let version: serde_json::Value = client
        .request("state_getRuntimeVersion", rpc_params![at])
        .await
        .map_err(|e| e.to_string())?;
    check_spec_version(version["specVersion"].as_u64().unwrap_or_default())?;

    std::fs::create_dir_all(&args.cache_dir).map_err(|e| e.to_string())?;
    let (prefixes, keys) = if args.full {
        (vec![vec![]], vec![])
    } else {
        scrape_plan()
    };
    log::info!(
        "fetching state of block #{number} from {} ({} maps, {} values)",
        args.rpc,
        prefixes.len(),
        keys.len()
    );
    let ext = Builder::<Block>::new()
        .mode(Mode::Online(OnlineConfig {
            transport: args.rpc.clone().into(),
            at: Some(at),
            hashed_prefixes: prefixes,
            hashed_keys: keys,
            child_trie: false,
            state_snapshot: Some(SnapshotConfig::new(&path)),
            pallets: vec![],
        }))
        .build()
        .await?;
    prune_cache(&args.cache_dir, &path, kind);
    Ok((at_block(ext), path))
}

/// Keep only the newest snapshot of each kind: a full state is about 1 GB.
fn prune_cache(dir: &Path, keep: &Path, kind: &str) {
    let suffix = format!("-{kind}.snap");
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    for entry in entries.flatten() {
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().into_owned();
        if path != keep && name.starts_with("finney-") && name.ends_with(&suffix) {
            match std::fs::remove_file(&path) {
                Ok(()) => log::info!("removed old snapshot {}", path.display()),
                Err(e) => log::warn!("cannot remove {}: {e}", path.display()),
            }
        }
    }
}

/// The native runtime must be the one deployed on chain, otherwise "exact chain logic"
/// is not what we run.
pub fn check_spec_version(on_chain: u64) -> Result<(), String> {
    if on_chain == native_spec() {
        Ok(())
    } else {
        Err(format!("{}: run {}", spec_mismatch(on_chain), bump_command(on_chain)))
    }
}

pub fn native_spec() -> u64 {
    VERSION.spec_version as u64
}

pub fn spec_mismatch(on_chain: u64) -> String {
    format!("chain runs spec_version {on_chain}, this build embeds {}", native_spec())
}

/// What an operator runs to follow a new runtime.
pub fn bump_command(on_chain: u64) -> String {
    format!("`python3 scripts/bump_subtensor.py v{on_chain}`, then rebuild (`docker compose up -d --build`)")
}
