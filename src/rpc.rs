//! Minimal JSON-RPC client for a subtensor node over HTTP(S).
//!
//! Substrate serves HTTP and WebSocket on the same port, so `ws://host:9944` and
//! `http://host:9944` reach the same server; we always speak HTTP POST (with JSON-RPC batches),
//! which needs no connection state and is easy to retry.

use serde_json::{json, Value};
use sp_core::H256;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

/// Counters shared by every clone of a client (calls = HTTP posts).
#[derive(Default, Debug)]
pub struct RpcStats {
    pub posts: AtomicU64,
    pub requests: AtomicU64,
    pub bytes_in: AtomicU64,
    pub micros: AtomicU64,
}

impl RpcStats {
    pub fn snapshot(&self) -> (u64, u64, u64, u64) {
        (
            self.posts.load(Ordering::Relaxed),
            self.requests.load(Ordering::Relaxed),
            self.bytes_in.load(Ordering::Relaxed),
            self.micros.load(Ordering::Relaxed),
        )
    }
}

type Ws = tungstenite::WebSocket<tungstenite::stream::MaybeTlsStream<std::net::TcpStream>>;

#[derive(Clone)]
pub struct Rpc {
    url: String,
    agent: ureq::Agent,
    /// One persistent WebSocket connection for ws:// and wss:// URLs (None: HTTP POST).
    ws: Option<Arc<std::sync::Mutex<Option<Ws>>>>,
    ws_url: String,
    pub stats: Arc<RpcStats>,
    /// Largest number of requests put in one JSON-RPC batch.
    pub max_batch: usize,
    /// Largest number of key-page requests in one batch.
    pub max_scan_batch: usize,
}

pub type Result<T> = std::result::Result<T, String>;

/// `ws://` -> `http://`, `wss://` -> `https://`; anything else is used as is.
pub fn http_url(url: &str) -> String {
    if let Some(rest) = url.strip_prefix("ws://") {
        format!("http://{rest}")
    } else if let Some(rest) = url.strip_prefix("wss://") {
        format!("https://{rest}")
    } else {
        url.to_string()
    }
}

/// The node URL without credentials or path, for logs.
pub fn redact(url: &str) -> String {
    let u = http_url(url);
    let (scheme, rest) = u.split_once("://").unwrap_or(("", &u));
    let host = rest.split('/').next().unwrap_or("");
    let host = host.rsplit('@').next().unwrap_or(host);
    format!("{scheme}://{host}")
}

impl Rpc {
    pub fn new(url: &str) -> Self {
        let agent = ureq::AgentBuilder::new()
            .timeout_connect(Duration::from_secs(10))
            .timeout(Duration::from_secs(300))
            .max_idle_connections_per_host(8)
            .build();
        let ws = (url.starts_with("ws://") || url.starts_with("wss://"))
            .then(|| Arc::new(std::sync::Mutex::new(None)));
        Rpc {
            url: http_url(url),
            agent,
            ws,
            ws_url: url.to_string(),
            stats: Arc::new(RpcStats::default()),
            max_batch: std::env::var("RPC_MAX_BATCH").ok().and_then(|v| v.parse().ok()).unwrap_or(32),
            max_scan_batch: std::env::var("RPC_MAX_SCAN_BATCH").ok().and_then(|v| v.parse().ok()).unwrap_or(8),
        }
    }


    fn post(&self, body: &Value) -> Result<Value> {
        let text = body.to_string();
        if let Some(r) = replay() {
            self.stats.posts.fetch_add(1, Ordering::Relaxed);
            if let Some(s) = r.get(&text) {
                return serde_json::from_str(s).map_err(|e| format!("bad recorded JSON: {e}"));
            }
            if let Some(v) = replay_by_key(body) {
                return Ok(v);
            }
            return Err(format!("offline: request not in the recording: {}", text.chars().take(160).collect::<String>()));
        }
        let res = self.post_live(&text);
        if let (Ok(v), Some(rec)) = (&res, RECORDER.get()) {
            if let Ok(mut m) = rec.lock() {
                m.insert(text, v.to_string());
            }
        }
        res
    }

    fn post_live(&self, text: &str) -> Result<Value> {
        let text = text.to_string();
        if std::env::var_os("RPC_TRACE").is_some() {
            eprintln!("rpc> {}", text.chars().take(300).collect::<String>());
        }
        let t0 = std::time::Instant::now();
        let mut last_err = String::new();
        for attempt in 0..5u32 {
            if attempt > 0 {
                std::thread::sleep(Duration::from_millis(500 * (1 << attempt.min(4))));
            }
            if let Some(ws) = &self.ws {
                match self.ws_roundtrip(ws, &text) {
                    Ok(s) => {
                        if std::env::var_os("RPC_TRACE").is_some() {
                            eprintln!("rpc< {} bytes in {:?}", s.len(), t0.elapsed());
                        }
                        self.stats.posts.fetch_add(1, Ordering::Relaxed);
                        self.stats.bytes_in.fetch_add(s.len() as u64, Ordering::Relaxed);
                        return serde_json::from_str(&s).map_err(|e| format!("bad JSON from node: {e}"));
                    }
                    Err(e) => {
                        last_err = e;
                        continue;
                    }
                }
            }
            match self
                .agent
                .post(&self.url)
                .set("Content-Type", "application/json")
                .send_string(&text)
            {
                Ok(resp) => match resp.into_string() {
                    Ok(s) => {
                        if std::env::var_os("RPC_TRACE").is_some() {
                            eprintln!("rpc< {} bytes in {:?}", s.len(), t0.elapsed());
                        }
                        self.stats.posts.fetch_add(1, Ordering::Relaxed);
                        self.stats.bytes_in.fetch_add(s.len() as u64, Ordering::Relaxed);
                        return serde_json::from_str(&s).map_err(|e| format!("bad JSON from node: {e}"));
                    }
                    Err(e) => last_err = format!("reading answer: {e}"),
                },
                Err(ureq::Error::Status(code, resp)) => {
                    let body = resp.into_string().unwrap_or_default();
                    last_err = format!("HTTP {code}: {}", body.chars().take(200).collect::<String>());
                    if code != 429 && code < 500 {
                        break;
                    }
                }
                Err(e) => last_err = format!("{e}"),
            }
        }
        Err(format!("node {}: {last_err}", redact(&self.url)))
    }

    fn ws_roundtrip(&self, ws: &std::sync::Mutex<Option<Ws>>, text: &str) -> Result<String> {
        use tungstenite::Message;
        let mut guard = ws.lock().map_err(|_| "ws lock poisoned".to_string())?;
        if guard.is_none() {
            let (sock, _) = tungstenite::connect(self.ws_url.as_str()).map_err(|e| format!("connect: {e}"))?;
            let tcp = match sock.get_ref() {
                tungstenite::stream::MaybeTlsStream::Plain(s) => Some(s),
                tungstenite::stream::MaybeTlsStream::Rustls(s) => Some(s.get_ref()),
                _ => None,
            };
            if let Some(t) = tcp {
                let _ = t.set_read_timeout(Some(Duration::from_secs(300)));
                let _ = t.set_nodelay(true);
            }
            *guard = Some(sock);
        }
        let sock = guard.as_mut().expect("connected above");
        let res = (|| -> Result<String> {
            sock.send(Message::text(text.to_string())).map_err(|e| format!("send: {e}"))?;
            loop {
                match sock.read().map_err(|e| format!("read: {e}"))? {
                    Message::Text(t) => return Ok(t.to_string()),
                    Message::Binary(b) => return String::from_utf8(b.to_vec()).map_err(|e| e.to_string()),
                    Message::Close(_) => return Err("connection closed by node".into()),
                    _ => continue,
                }
            }
        })();
        if res.is_err() {
            *guard = None;
        }
        res
    }

    /// One call.
    pub fn call(&self, method: &str, params: Value) -> Result<Value> {
        Ok(self.batch_once(&[(method, params)], true)?.pop().unwrap_or(Value::Null))
    }

    /// Many calls, sent as JSON-RPC batches of at most `max_batch`; answers in call order.
    pub fn batch(&self, calls: &[(&str, Value)]) -> Result<Vec<Value>> {
        let mut out = Vec::with_capacity(calls.len());
        for chunk in calls.chunks(self.max_batch.max(1)) {
            out.extend(self.batch_once(chunk, chunk.len() == 1)?);
        }
        Ok(out)
    }

    /// One post (a single request or a batch). A node that says it is busy (rate limits of
    /// public endpoints: JSON-RPC error -32004/-32005/-32029, or a batch-level error) is asked
    /// again after the delay it suggests, with backoff.
    fn batch_once(&self, chunk: &[(&str, Value)], single: bool) -> Result<Vec<Value>> {
        // Time waiting for the node, retries and back-off included.
        let t0 = std::time::Instant::now();
        let r = self.batch_once_inner(chunk, single);
        self.stats.micros.fetch_add(t0.elapsed().as_micros() as u64, Ordering::Relaxed);
        r
    }

    fn batch_once_inner(&self, chunk: &[(&str, Value)], single: bool) -> Result<Vec<Value>> {
        let mut delay_ms = 250u64;
        let mut attempt = 0;
        loop {
            attempt += 1;
            self.stats.requests.fetch_add(chunk.len() as u64, Ordering::Relaxed);
            let body = if single {
                json!({"jsonrpc":"2.0","id":0,"method":chunk[0].0,"params":chunk[0].1})
            } else {
                Value::Array(
                    chunk
                        .iter()
                        .enumerate()
                        .map(|(i, (m, p))| json!({"jsonrpc":"2.0","id":i,"method":m,"params":p}))
                        .collect(),
                )
            };
            let v = self.post(&body)?;
            let items: Vec<Value> = match v {
                Value::Array(a) => a,
                other => vec![other],
            };
            let mut res = vec![Value::Null; chunk.len()];
            let mut busy: Option<(String, u64)> = None;
            let mut fatal: Option<String> = None;
            for item in &items {
                if let Some(err) = item.get("error") {
                    let code = err.get("code").and_then(|c| c.as_i64()).unwrap_or(0);
                    let retry = err
                        .get("data")
                        .and_then(|d| d.get("retry_after_ms"))
                        .and_then(|r| r.as_u64());
                    let msg = err.to_string();
                    let is_busy = matches!(code, -32004 | -32005 | -32029 | -32010)
                        || msg.contains("limit")
                        || msg.contains("Too many");
                    let name = item
                        .get("id")
                        .and_then(|x| x.as_u64())
                        .and_then(|i| chunk.get(i as usize))
                        .map(|c| c.0)
                        .unwrap_or("?");
                    if is_busy {
                        busy = Some((format!("{name}: {msg}"), retry.unwrap_or(delay_ms)));
                    } else {
                        fatal = Some(format!("{name}: {msg}"));
                    }
                    continue;
                }
                let id = item.get("id").and_then(|x| x.as_u64()).unwrap_or(u64::MAX) as usize;
                if id < res.len() {
                    res[id] = item.get("result").cloned().unwrap_or(Value::Null);
                }
            }
            if let Some(f) = fatal {
                return Err(f);
            }
            match busy {
                None => return Ok(res),
                Some((msg, wait)) => {
                    if attempt >= 40 {
                        return Err(format!("node stayed busy: {msg}"));
                    }
                    if msg.contains("too large") || msg.contains("max limit") {
                        // Batch too large for this node: split it.
                        if chunk.len() > 1 {
                            let mid = chunk.len() / 2;
                            let mut a = self.batch_once_inner(&chunk[..mid], mid == 1)?;
                            a.extend(self.batch_once_inner(&chunk[mid..], chunk.len() - mid == 1)?);
                            return Ok(a);
                        }
                    }
                    std::thread::sleep(Duration::from_millis(wait.max(delay_ms)));
                    delay_ms = (delay_ms * 2).min(10_000);
                }
            }
        }
    }

    // ---- typed helpers -------------------------------------------------------------------

    pub fn finalized_head(&self) -> Result<H256> {
        parse_h256(&self.call("chain_getFinalizedHead", json!([]))?)
    }

    pub fn block_hash(&self, number: u64) -> Result<Option<H256>> {
        let v = self.call("chain_getBlockHash", json!([number]))?;
        if v.is_null() {
            return Ok(None);
        }
        parse_h256(&v).map(Some)
    }

    /// The SCALE-decoded header of a block.
    pub fn header(&self, hash: H256) -> Result<node_subtensor_runtime::Header> {
        let v = self.call("chain_getHeader", json!([hex_h256(&hash)]))?;
        header_from_json(&v)
    }

    /// Header and the extrinsics (opaque bytes) of a block.
    pub fn block(&self, hash: H256) -> Result<(node_subtensor_runtime::Header, Vec<Vec<u8>>)> {
        let v = self.call("chain_getBlock", json!([hex_h256(&hash)]))?;
        let b = v.get("block").ok_or("chain_getBlock: no block (pruned or unknown hash?)")?;
        let header = header_from_json(b.get("header").ok_or("no header")?)?;
        let mut xts = Vec::new();
        for x in b.get("extrinsics").and_then(|x| x.as_array()).ok_or("no extrinsics")? {
            xts.push(from_hex(x.as_str().ok_or("extrinsic not a string")?)?);
        }
        Ok((header, xts))
    }

    pub fn runtime_version(&self, at: H256) -> Result<(String, u32)> {
        let v = self.call("state_getRuntimeVersion", json!([hex_h256(&at)]))?;
        Ok((
            v.get("specName").and_then(|x| x.as_str()).unwrap_or("").to_string(),
            v.get("specVersion").and_then(|x| x.as_u64()).unwrap_or(0) as u32,
        ))
    }

    /// Values of many keys at one block, in key order. Keys are batched into
    /// `state_queryStorageAt` calls of `per_call` keys each.
    pub fn storage_many(&self, keys: &[Vec<u8>], at: H256, per_call: usize) -> Result<Vec<Option<Vec<u8>>>> {
        if keys.is_empty() {
            return Ok(Vec::new());
        }
        let at_s = hex_h256(&at);
        let calls: Vec<(&str, Value)> = keys
            .chunks(per_call.max(1))
            .map(|c| {
                let ks: Vec<String> = c.iter().map(|k| to_hex(k)).collect();
                ("state_queryStorageAt", json!([ks, at_s]))
            })
            .collect();
        let answers = self.batch(&calls)?;
        let mut map = std::collections::HashMap::with_capacity(keys.len());
        for a in answers {
            for set in a.as_array().ok_or("queryStorageAt: not a list")? {
                for ch in set.get("changes").and_then(|c| c.as_array()).ok_or("no changes")? {
                    let k = from_hex(ch[0].as_str().ok_or("key")?)?;
                    let v = match ch[1].as_str() {
                        Some(s) => Some(from_hex(s)?),
                        None => None,
                    };
                    map.insert(k, v);
                }
            }
        }
        Ok(keys.iter().map(|k| map.get(k).cloned().flatten()).collect())
    }

    /// Up to `count` keys after `start` (exclusive) that begin with `prefix`, in order.
    pub fn keys_paged(&self, prefix: &[u8], count: u32, start: &[u8], at: H256) -> Result<Vec<Vec<u8>>> {
        let v = self.call(
            "state_getKeysPaged",
            json!([to_hex(prefix), count, to_hex(start), hex_h256(&at)]),
        )?;
        parse_keys(&v)
    }

    /// Several `keys_paged` requests in one batch.
    pub fn keys_paged_many(
        &self,
        reqs: &[(Vec<u8>, u32, Vec<u8>)],
        at: H256,
    ) -> Result<Vec<Vec<Vec<u8>>>> {
        let at_s = hex_h256(&at);
        let calls: Vec<(&str, Value)> = reqs
            .iter()
            .map(|(p, c, s)| ("state_getKeysPaged", json!([to_hex(p), c, to_hex(s), at_s])))
            .collect();
        // Key scans are the expensive requests for a node: smaller batches.
        let mut out = Vec::with_capacity(calls.len());
        for chunk in calls.chunks(self.max_scan_batch.max(1)) {
            for v in self.batch(chunk)? {
                out.push(parse_keys(&v)?);
            }
        }
        Ok(out)
    }

    /// Storage proof (trie nodes) for `keys` at a block.
    pub fn read_proof(&self, keys: &[Vec<u8>], at: H256) -> Result<Vec<Vec<u8>>> {
        let ks: Vec<String> = keys.iter().map(|k| to_hex(k)).collect();
        let v = self.call("state_getReadProof", json!([ks, hex_h256(&at)]))?;
        v.get("proof")
            .and_then(|p| p.as_array())
            .ok_or("read proof: no proof")?
            .iter()
            .map(|n| from_hex(n.as_str().unwrap_or("")))
            .collect()
    }
}

// ---- recording and offline replay (tests) ------------------------------------------------

static RECORDER: std::sync::OnceLock<std::sync::Mutex<std::collections::BTreeMap<String, String>>> =
    std::sync::OnceLock::new();
static REPLAY: std::sync::OnceLock<Option<std::collections::HashMap<String, String>>> = std::sync::OnceLock::new();

fn replay() -> Option<&'static std::collections::HashMap<String, String>> {
    REPLAY
        .get_or_init(|| {
            let path = std::env::var("RPC_REPLAY").ok()?;
            match load_recording(&path) {
                Ok(m) => Some(m),
                Err(e) => {
                    eprintln!("RPC_REPLAY={path}: {e}");
                    std::process::exit(2);
                }
            }
        })
        .as_ref()
}

/// Values of every key in the recording's `state_queryStorageAt` answers (any block).
static REPLAY_KEYS: std::sync::OnceLock<std::collections::BTreeSet<String>> = std::sync::OnceLock::new();
static REPLAY_VALUES: std::sync::OnceLock<std::collections::HashMap<String, Value>> = std::sync::OnceLock::new();

/// Answer a `state_queryStorageAt` request (single or batched) from recorded values of its keys,
/// when the exact request was not recorded (requests are batched differently).
fn replay_by_key(body: &Value) -> Option<Value> {
    let values = REPLAY_VALUES.get_or_init(|| {
        let mut m = std::collections::HashMap::new();
        for resp in replay().map(|r| r.values()).into_iter().flatten() {
            let Ok(v) = serde_json::from_str::<Value>(resp) else { continue };
            let items = match v {
                Value::Array(a) => a,
                o => vec![o],
            };
            for it in items {
                if let Some(sets) = it.get("result").and_then(|r| r.as_array()) {
                    for set in sets {
                        for ch in set.get("changes").and_then(|c| c.as_array()).into_iter().flatten() {
                            if let Some(k) = ch.get(0).and_then(|k| k.as_str()) {
                                m.insert(k.to_string(), ch.get(1).cloned().unwrap_or(Value::Null));
                            }
                        }
                    }
                }
            }
        }
        m
    });
    let keyset = REPLAY_KEYS.get_or_init(|| {
        let mut set = std::collections::BTreeSet::new();
        for (k, v) in values.iter() {
            if !v.is_null() {
                set.insert(k.clone());
            }
        }
        for resp in replay().map(|r| r.values()).into_iter().flatten() {
            let Ok(v) = serde_json::from_str::<Value>(resp) else { continue };
            let items = match v {
                Value::Array(a) => a,
                o => vec![o],
            };
            for it in items {
                if let Some(ks) = it.get("result").and_then(|r| r.as_array()) {
                    for k in ks {
                        if let Some(k) = k.as_str() {
                            set.insert(k.to_string());
                        }
                    }
                }
            }
        }
        set
    });
    let answer = |req: &Value| -> Option<Value> {
        let method = req.get("method")?.as_str()?;
        if method == "state_getKeysPaged" && std::env::var_os("REPLAY_LOOSE").is_some() {
            // Only for development replays (`bench`): pages from every key seen in the recording.
            let p = req.get("params")?;
            let prefix = p.get(0)?.as_str()?;
            let count = p.get(1)?.as_u64()? as usize;
            let start = p.get(2)?.as_str()?.to_string();
            let keys: Vec<Value> = keyset
                .range::<String, _>((std::ops::Bound::Excluded(&start), std::ops::Bound::Unbounded))
                .take_while(|k| k.starts_with(prefix) || prefix.len() <= 2)
                .take(count)
                .map(|k| json!(k))
                .collect();
            return Some(json!({"jsonrpc":"2.0","id":req.get("id").cloned().unwrap_or(json!(0)),"result":keys}));
        }
        if method != "state_queryStorageAt" {
            return None;
        }
        let p = req.get("params")?;
        let keys = p.get(0)?.as_array()?;
        let block = p.get(1).cloned().unwrap_or(Value::Null);
        let mut changes = Vec::new();
        for k in keys {
            let k = k.as_str()?;
            let v = match values.get(k) {
                Some(v) => v.clone(),
                // Development replays only: keys never recorded are taken as absent.
                None if std::env::var_os("REPLAY_LOOSE").is_some() => Value::Null,
                None => return None,
            };
            changes.push(json!([k, v]));
        }
        Some(json!({"jsonrpc":"2.0","id":req.get("id").cloned().unwrap_or(json!(0)),"result":[{"block":block,"changes":changes}]}))
    };
    match body {
        Value::Array(reqs) => Some(Value::Array(reqs.iter().map(answer).collect::<Option<Vec<_>>>()?)),
        r => answer(r),
    }
}

/// Start recording every node answer (RPC_RECORD=<file.json.gz>); `save_recording` writes it.
pub fn start_recording() {
    if std::env::var_os("RPC_RECORD").is_some() {
        let _ = RECORDER.set(std::sync::Mutex::new(Default::default()));
    }
}

pub fn save_recording() {
    let (Some(rec), Ok(path)) = (RECORDER.get(), std::env::var("RPC_RECORD")) else { return };
    let m = rec.lock().map(|m| m.clone()).unwrap_or_default();
    let lines: Vec<Value> = m.into_iter().map(|(k, v)| json!([k, v])).collect();
    let data = serde_json::to_vec(&lines).unwrap_or_default();
    let f = match std::fs::File::create(&path) {
        Ok(f) => f,
        Err(e) => {
            eprintln!("RPC_RECORD={path}: {e}");
            return;
        }
    };
    let mut gz = flate2::write::GzEncoder::new(f, flate2::Compression::best());
    use std::io::Write;
    if gz.write_all(&data).and_then(|_| gz.finish().map(|_| ())).is_err() {
        eprintln!("RPC_RECORD={path}: write failed");
    }
}

fn load_recording(path: &str) -> Result<std::collections::HashMap<String, String>> {
    use std::io::Read;
    let f = std::fs::File::open(path).map_err(|e| e.to_string())?;
    let mut s = String::new();
    flate2::read::GzDecoder::new(f).read_to_string(&mut s).map_err(|e| e.to_string())?;
    let lines: Vec<(String, String)> = serde_json::from_str(&s).map_err(|e| e.to_string())?;
    Ok(lines.into_iter().collect())
}

fn parse_keys(v: &Value) -> Result<Vec<Vec<u8>>> {
    v.as_array()
        .ok_or("getKeysPaged: not a list")?
        .iter()
        .map(|k| from_hex(k.as_str().unwrap_or("")))
        .collect()
}

pub fn to_hex(b: &[u8]) -> String {
    format!("0x{}", hex::encode(b))
}

pub fn from_hex(s: &str) -> Result<Vec<u8>> {
    hex::decode(s.trim_start_matches("0x")).map_err(|e| format!("bad hex: {e}"))
}

pub fn hex_h256(h: &H256) -> String {
    to_hex(h.as_bytes())
}

pub fn parse_h256(v: &Value) -> Result<H256> {
    let b = from_hex(v.as_str().ok_or_else(|| format!("expected hash, got {v}"))?)?;
    if b.len() != 32 {
        return Err(format!("hash of {} bytes", b.len()));
    }
    Ok(H256::from_slice(&b))
}

fn header_from_json(v: &Value) -> Result<node_subtensor_runtime::Header> {
    use codec::Decode;
    let num = v.get("number").and_then(|x| x.as_str()).ok_or("header: no number")?;
    let number = u32::from_str_radix(num.trim_start_matches("0x"), 16).map_err(|e| e.to_string())?;
    let parent_hash = parse_h256(v.get("parentHash").ok_or("no parentHash")?)?;
    let state_root = parse_h256(v.get("stateRoot").ok_or("no stateRoot")?)?;
    let extrinsics_root = parse_h256(v.get("extrinsicsRoot").ok_or("no extrinsicsRoot")?)?;
    let mut logs = Vec::new();
    if let Some(ls) = v.get("digest").and_then(|d| d.get("logs")).and_then(|l| l.as_array()) {
        for l in ls {
            let bytes = from_hex(l.as_str().ok_or("digest log")?)?;
            logs.push(
                sp_runtime::generic::DigestItem::decode(&mut &bytes[..])
                    .map_err(|e| format!("digest item: {e}"))?,
            );
        }
    }
    Ok(node_subtensor_runtime::Header {
        parent_hash,
        number,
        state_root,
        extrinsics_root,
        digest: sp_runtime::generic::Digest { logs },
    })
}
