//! Chain state: loading it (snapshot file or node) and keeping it current.

use std::{collections::BTreeMap, path::PathBuf, time::Instant};

use frame_remote_externalities::{Builder, Mode, OfflineConfig, OnlineConfig, SnapshotConfig, Transport};
use node_subtensor_runtime::Block;
use sp_core::{H256, storage::StorageKey};
use sp_state_machine::Backend;
use jsonrpsee::http_client::HttpClient;
use substrate_rpc_client::{ChainApi, StateApi};

use crate::flat::FlatState;

/// Pallets whose storage the runtime reads while stepping blocks.
pub const PALLETS: &[&str] = &["SubtensorModule", "Swap", "AlphaAssets", "Balances", "System", "Drand", "Timestamp"];

/// Storage items with at most this many keys are refreshed every block in follow
/// mode: per-subnet maps and global values, i.e. everything that moves prices.
const HOT_ITEM_MAX_KEYS: usize = 2_000;

/// Where state comes from.
pub enum Source {
    /// A try-runtime state snapshot, e.g. from `try-runtime create-snapshot` or
    /// subtensor's nightly CI artifact.
    Snapshot(PathBuf),
    /// A node; the state is fetched at its finalized head (or `at`) and cached.
    Node { uri: String, at: Option<H256>, cache: Option<PathBuf> },
}

/// State at one block, flattened for fast simulation.
pub struct Loaded {
    pub state: FlatState,
    pub block: u32,
    pub hash: H256,
    /// Keys refreshed by `refresh_hot` (see `HOT_ITEM_MAX_KEYS`).
    pub hot_keys: Vec<Vec<u8>>,
}

/// Load full state for the pallets the runtime needs.
pub async fn load(source: &Source) -> Result<Loaded, String> {
    let started = Instant::now();
    let mode = match source {
        Source::Snapshot(path) => {
            log::info!("loading state snapshot {}", path.display());
            Mode::Offline(OfflineConfig { state_snapshot: SnapshotConfig::new(path.clone()) })
        }
        Source::Node { uri, at, cache } => {
            log::info!("fetching state from {} (pallets: {})", redact(uri), PALLETS.join(", "));
            Mode::Online(OnlineConfig {
                transport: Transport::from(uri.clone()),
                at: *at,
                pallets: PALLETS.iter().map(|p| (*p).to_string()).collect(),
                child_trie: false,
                state_snapshot: cache.clone().map(SnapshotConfig::new),
                ..Default::default()
            })
        }
    };
    let mut ext = Builder::<Block>::new().mode(mode).build().await.map_err(|e| format!("state load failed: {e}"))?;
    let block = ext.header.number;
    let hash = ext.header.hash();

    let mut pairs = BTreeMap::new();
    let mut item_sizes: BTreeMap<Vec<u8>, usize> = BTreeMap::new();
    for pair in ext.as_backend().pairs(Default::default()).map_err(|e| e.to_string())? {
        let (key, value) = pair.map_err(|e| e.to_string())?;
        *item_sizes.entry(key.get(..32).unwrap_or(&key).to_vec()).or_default() += 1;
        pairs.insert(key, value);
    }
    let hot_keys = pairs
        .keys()
        .filter(|k| k.len() >= 32 && item_sizes.get(&k[..32]).is_some_and(|n| *n <= HOT_ITEM_MAX_KEYS))
        .cloned()
        .collect::<Vec<_>>();
    log::info!(
        "state of block {block} ready: {} keys ({} refreshed per block) in {:.1}s",
        pairs.len(),
        hot_keys.len(),
        started.elapsed().as_secs_f64()
    );
    Ok(Loaded { state: FlatState::new(pairs), block, hash, hot_keys })
}

/// The trie-backed externalities a node itself would run on, from a snapshot (for
/// `--self-check`).
pub async fn load_trie(path: &std::path::Path) -> Result<frame_remote_externalities::RemoteExternalities<Block>, String> {
    let mode = Mode::Offline(OfflineConfig { state_snapshot: SnapshotConfig::new(path.to_path_buf()) });
    Builder::<Block>::new().mode(mode).build().await.map_err(|e| format!("state load failed: {e}"))
}

/// Same digest as `FlatState::digest`, over a trie-backed state.
pub fn trie_digest(ext: &mut frame_remote_externalities::RemoteExternalities<Block>) -> Result<[u8; 32], String> {
    ext.commit_all()?;
    let mut hasher = blake2b_simd::Params::new().hash_length(32).to_state();
    for pair in ext.as_backend().pairs(Default::default()).map_err(|e| e.to_string())? {
        let (key, value) = pair.map_err(|e| e.to_string())?;
        hasher.update(&(key.len() as u64).to_le_bytes());
        hasher.update(&key);
        hasher.update(&(value.len() as u64).to_le_bytes());
        hasher.update(&value);
    }
    let mut out = [0u8; 32];
    out.copy_from_slice(hasher.finalize().as_bytes());
    Ok(out)
}

/// Thin RPC client for the follow loop.
pub struct Node {
    client: HttpClient,
}

impl Node {
    pub async fn connect(uri: &str) -> Result<Self, String> {
        let http = uri.replacen("ws://", "http://", 1).replacen("wss://", "https://", 1);
        let client = HttpClient::builder()
            .max_request_size(u32::MAX)
            .max_response_size(u32::MAX)
            .build(http)
            .map_err(|e| format!("cannot reach node: {e}"))?;
        Ok(Self { client })
    }

    /// Number and hash of the finalized head.
    pub async fn finalized(&self) -> Result<(u32, H256), String> {
        let hash = ChainApi::<(), H256, node_subtensor_runtime::Header, ()>::finalized_head(&self.client)
            .await
            .map_err(|e| e.to_string())?;
        let header = ChainApi::<(), H256, node_subtensor_runtime::Header, ()>::header(&self.client, Some(hash))
            .await
            .map_err(|e| e.to_string())?
            .ok_or("finalized header missing")?;
        Ok((header.number, hash))
    }

    /// Runtime spec version at `hash`.
    pub async fn spec_version(&self, hash: H256) -> Result<u32, String> {
        StateApi::<H256>::runtime_version(&self.client, Some(hash))
            .await
            .map(|v| v.spec_version)
            .map_err(|e| e.to_string())
    }

    /// Overwrite `keys` in `state` with their values at `hash` (one batched call).
    pub async fn refresh_hot(&self, state: &mut FlatState, keys: &[Vec<u8>], hash: H256) -> Result<usize, String> {
        let request: Vec<StorageKey> = keys.iter().map(|k| StorageKey(k.clone())).collect();
        let sets = StateApi::<H256>::query_storage_at(&self.client, request, Some(hash))
            .await
            .map_err(|e| format!("storage refresh failed: {e}"))?;
        let mut changed = 0;
        for set in sets {
            for (key, value) in set.changes {
                changed += 1;
                state.put_committed(key.0, value.map(|v| v.0));
            }
        }
        Ok(changed)
    }
}

/// `scheme://host:port` only, so credentials in a node URL never reach the logs.
pub fn redact(uri: &str) -> String {
    let (scheme, rest) = uri.split_once("://").unwrap_or(("", uri));
    let host = rest.split('/').next().unwrap_or(rest);
    let host = host.rsplit('@').next().unwrap_or(host);
    if scheme.is_empty() { host.to_string() } else { format!("{scheme}://{host}") }
}

#[cfg(test)]
mod tests {
    use super::redact;

    #[test]
    fn redact_keeps_only_scheme_host_and_port() {
        assert_eq!(redact("wss://user:secret@node.example:443/path?key=1"), "wss://node.example:443");
        assert_eq!(redact("ws://127.0.0.1:9944"), "ws://127.0.0.1:9944");
    }
}
