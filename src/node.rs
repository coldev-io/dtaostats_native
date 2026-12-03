//! Talking to a subtensor node: a blocking JSON-RPC client over one WebSocket, a recorder
//! and a replayer for offline fixtures, and the few typed calls the rest of the crate uses.
//!
//! Every state read names a block hash, so a run sees one consistent state.

use serde_json::{Value, json};
use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::net::TcpStream;
use std::time::{Duration, Instant};
use tungstenite::{Message, WebSocket, stream::MaybeTlsStream};

pub type Key = Vec<u8>;
pub type Val = Option<Vec<u8>>;

/// Anything that answers JSON-RPC calls: a live node, a recorder around one, or a fixture.
pub trait Node {
    fn call(&self, method: &str, params: Value) -> Result<Value, String>;
    /// Calls made and seconds spent waiting, since the start.
    fn usage(&self) -> (u64, f64) {
        (0, 0.0)
    }
}

/// Keys per `state_queryStorageAt` call.
const VALUES_PER_CALL: usize = 2000;
/// Keys per `state_getKeysPaged` page.
pub const PAGE: u32 = 1000;

pub fn tohex(b: &[u8]) -> String {
    format!("0x{}", hex::encode(b))
}

pub fn unhex(s: &str) -> Result<Vec<u8>, String> {
    hex::decode(s.trim_start_matches("0x")).map_err(|e| format!("bad hex from node: {e}"))
}

/// Values for `keys` at block `at`, in the same order (None: no value stored).
pub fn values(node: &dyn Node, keys: &[Key], at: &str) -> Result<Vec<Val>, String> {
    let mut out = Vec::with_capacity(keys.len());
    for chunk in keys.chunks(VALUES_PER_CALL) {
        let hexkeys: Vec<String> = chunk.iter().map(|k| tohex(k)).collect();
        let r = node.call("state_queryStorageAt", json!([hexkeys, at]))?;
        let mut got: BTreeMap<Vec<u8>, Val> = BTreeMap::new();
        for c in r[0]["changes"].as_array().ok_or("state_queryStorageAt: no changes")? {
            let k = unhex(c[0].as_str().ok_or("state_queryStorageAt: bad key")?)?;
            let v = match c[1].as_str() {
                Some(s) => Some(unhex(s)?),
                None => None,
            };
            got.insert(k, v);
        }
        out.extend(chunk.iter().map(|k| got.remove(k).flatten()));
    }
    Ok(out)
}

/// Up to `count` keys under `prefix`, strictly after `start`, at block `at`.
pub fn keys(node: &dyn Node, prefix: &[u8], count: u32, start: Option<&[u8]>, at: &str) -> Result<Vec<Key>, String> {
    let r = node.call("state_getKeysPaged", json!([tohex(prefix), count, start.map(tohex), at]))?;
    r.as_array().ok_or("state_getKeysPaged: not a list")?.iter().map(|k| unhex(k.as_str().unwrap_or(""))).collect()
}

pub fn block_hash(node: &dyn Node, number: u32) -> Result<String, String> {
    node.call("chain_getBlockHash", json!([number]))?
        .as_str()
        .map(str::to_string)
        .ok_or_else(|| format!("no block {number} on the node"))
}

pub fn finalized_head(node: &dyn Node) -> Result<String, String> {
    node.call("chain_getFinalizedHead", json!([]))?.as_str().map(str::to_string).ok_or("no finalised head".into())
}

pub fn header(node: &dyn Node, hash: &str) -> Result<Value, String> {
    let h = node.call("chain_getHeader", json!([hash]))?;
    if h.is_null() { Err(format!("no header for {hash}")) } else { Ok(h) }
}

pub fn header_number(h: &Value) -> Result<u32, String> {
    let s = h["number"].as_str().ok_or("header without a number")?;
    u32::from_str_radix(s.trim_start_matches("0x"), 16).map_err(|e| e.to_string())
}

/// The block's digest, as the runtime's `System::initialize` takes it.
pub fn digest(h: &Value) -> Result<sp_runtime::Digest, String> {
    use codec::Decode;
    let logs = h["digest"]["logs"].as_array().ok_or("header without digest")?;
    let logs = logs
        .iter()
        .map(|l| {
            let b = unhex(l.as_str().unwrap_or(""))?;
            sp_runtime::DigestItem::decode(&mut &b[..]).map_err(|e| e.to_string())
        })
        .collect::<Result<_, String>>()?;
    Ok(sp_runtime::Digest { logs })
}

/// A blocking JSON-RPC client over one WebSocket (ws:// or wss://). It reconnects on error.
pub struct Rpc {
    url: String,
    ws: RefCell<Option<WebSocket<MaybeTlsStream<TcpStream>>>>,
    next_id: Cell<u64>,
    calls: Cell<u64>,
    micros: Cell<u64>,
}

impl Rpc {
    pub fn new(url: &str) -> Self {
        Self { url: url.to_string(), ws: RefCell::new(None), next_id: Cell::new(1), calls: Cell::new(0), micros: Cell::new(0) }
    }

    fn connect(&self) -> Result<WebSocket<MaybeTlsStream<TcpStream>>, String> {
        let mut req = tungstenite::client::IntoClientRequest::into_client_request(self.url.as_str()).map_err(|e| e.to_string())?;
        req.headers_mut().insert("User-Agent", "dtaostats-native".parse().expect("static header"));
        let cfg = tungstenite::protocol::WebSocketConfig::default().max_message_size(Some(1 << 30)).max_frame_size(Some(1 << 30));
        let (ws, _) = tungstenite::client::connect_with_config(req, Some(cfg), 3).map_err(|e| e.to_string())?;
        let timeout = Some(Duration::from_secs(60));
        match ws.get_ref() {
            MaybeTlsStream::Plain(s) => s.set_read_timeout(timeout),
            MaybeTlsStream::Rustls(s) => s.sock.set_read_timeout(timeout),
            _ => Ok(()),
        }
        .map_err(|e| e.to_string())?;
        Ok(ws)
    }

    fn roundtrip(&self, body: &str, id: u64) -> Result<Value, String> {
        let mut slot = self.ws.borrow_mut();
        if slot.is_none() {
            *slot = Some(self.connect()?);
        }
        let ws = slot.as_mut().expect("just connected");
        let r = (|| {
            ws.send(Message::text(body)).map_err(|e| e.to_string())?;
            loop {
                let text = match ws.read().map_err(|e| e.to_string())? {
                    Message::Text(t) => t.to_string(),
                    Message::Binary(b) => String::from_utf8_lossy(&b).to_string(),
                    _ => continue,
                };
                let v: Value = serde_json::from_str(&text).map_err(|e| e.to_string())?;
                if v["id"].as_u64() == Some(id) {
                    return Ok(v);
                }
            }
        })();
        if r.is_err() {
            *slot = None;
        }
        r
    }
}

impl Node for Rpc {
    /// One call, retried up to 4 times on a network error or a rate limit.
    fn call(&self, method: &str, params: Value) -> Result<Value, String> {
        let id = self.next_id.get();
        self.next_id.set(id + 1);
        let body = json!({"id": id, "jsonrpc": "2.0", "method": method, "params": params}).to_string();
        let mut last = String::new();
        for attempt in 0..5u32 {
            if attempt > 0 {
                std::thread::sleep(Duration::from_millis(250 << attempt));
            }
            let t = Instant::now();
            let r = self.roundtrip(&body, id);
            self.micros.set(self.micros.get() + t.elapsed().as_micros() as u64);
            self.calls.set(self.calls.get() + 1);
            match r {
                Ok(v) => match v.get("error") {
                    // -32004 / -32029: rate limited by a public endpoint; wait and retry.
                    Some(err) if matches!(err["code"].as_i64(), Some(-32004 | -32029)) => last = format!("{method}: {err}"),
                    Some(err) => return Err(format!("{method}: {err}")),
                    None => return Ok(v["result"].clone()),
                },
                Err(e) => last = format!("{method}: {e}"),
            }
        }
        Err(last)
    }

    fn usage(&self) -> (u64, f64) {
        (self.calls.get(), self.micros.get() as f64 / 1e6)
    }
}

/// Records every call and its answer, to save as an offline fixture.
pub struct Recorder<'a> {
    pub inner: &'a dyn Node,
    pub log: RefCell<BTreeMap<String, Value>>,
}

fn request_key(method: &str, params: &Value) -> String {
    format!("{method} {params}")
}

impl Node for Recorder<'_> {
    fn call(&self, method: &str, params: Value) -> Result<Value, String> {
        let key = request_key(method, &params);
        let v = self.inner.call(method, params)?;
        self.log.borrow_mut().insert(key, v.clone());
        Ok(v)
    }
    fn usage(&self) -> (u64, f64) {
        self.inner.usage()
    }
}

impl Recorder<'_> {
    /// One JSON object per line: {"q": request, "r": result}, sorted by request.
    pub fn save(&self, path: &str) -> Result<(), String> {
        let mut text = String::new();
        for (q, r) in self.log.borrow().iter() {
            text.push_str(&json!({"q": q, "r": r}).to_string());
            text.push('\n');
        }
        std::fs::write(path, text).map_err(|e| format!("{path}: {e}"))
    }
}

/// Answers calls from a recorded fixture. A call that was not recorded is an error, so a
/// replay can never quietly read something it did not have when recorded.
pub struct Replay {
    answers: BTreeMap<String, Value>,
    calls: Cell<u64>,
}

impl Replay {
    /// A `.gz` file is read through the system's `gzip`.
    pub fn load(path: &str) -> Result<Self, String> {
        let text = if path.ends_with(".gz") {
            let out = std::process::Command::new("gzip").args(["-dc", path]).output().map_err(|e| format!("gzip: {e}"))?;
            if !out.status.success() {
                return Err(format!("gzip -dc {path}: {}", String::from_utf8_lossy(&out.stderr).trim()));
            }
            String::from_utf8(out.stdout).map_err(|e| format!("{path}: {e}"))?
        } else {
            std::fs::read_to_string(path).map_err(|e| format!("{path}: {e}"))?
        };
        let mut answers = BTreeMap::new();
        for line in text.lines().filter(|l| !l.is_empty()) {
            let v: Value = serde_json::from_str(line).map_err(|e| format!("{path}: {e}"))?;
            answers.insert(v["q"].as_str().unwrap_or_default().to_string(), v["r"].clone());
        }
        Ok(Self { answers, calls: Cell::new(0) })
    }
}

impl Replay {
    /// This recording, then `inner` for anything it lacks.
    pub fn or<'a>(self, inner: &'a dyn Node) -> ReplayOr<'a> {
        ReplayOr { replay: self, inner }
    }
}

/// A recording first, then a live node.
pub struct ReplayOr<'a> {
    replay: Replay,
    inner: &'a dyn Node,
}

impl Node for ReplayOr<'_> {
    fn call(&self, method: &str, params: Value) -> Result<Value, String> {
        match self.replay.answers.get(&request_key(method, &params)) {
            Some(v) => Ok(v.clone()),
            None => self.inner.call(method, params),
        }
    }
    fn usage(&self) -> (u64, f64) {
        self.inner.usage()
    }
}

impl Node for Replay {
    fn call(&self, method: &str, params: Value) -> Result<Value, String> {
        self.calls.set(self.calls.get() + 1);
        let key = request_key(method, &params);
        self.answers.get(&key).cloned().ok_or_else(|| format!("not in the fixture: {key}"))
    }
    fn usage(&self) -> (u64, f64) {
        (self.calls.get(), 0.0)
    }
}

/// Waits for new heads on a connection of its own (subscription messages would otherwise mix
/// with call replies). Yields block numbers. `best`: each new best (newest imported) head;
/// otherwise each newly finalised head.
pub struct Heads {
    url: String,
    method: &'static str,
    ws: Option<WebSocket<MaybeTlsStream<TcpStream>>>,
}

impl Heads {
    pub fn new(url: &str, best: bool) -> Self {
        let method = if best { "chain_subscribeNewHeads" } else { "chain_subscribeFinalizedHeads" };
        Self { url: url.to_string(), method, ws: None }
    }

    /// The next head's block number. Reconnects (and resubscribes) after an error.
    pub fn next(&mut self) -> Result<u32, String> {
        if self.ws.is_none() {
            let rpc = Rpc::new(&self.url);
            let mut ws = rpc.connect()?;
            let sub = json!({"id": 1, "jsonrpc": "2.0", "method": self.method, "params": []});
            ws.send(Message::text(sub.to_string())).map_err(|e| e.to_string())?;
            self.ws = Some(ws);
        }
        let ws = self.ws.as_mut().expect("connected");
        loop {
            let msg = match ws.read() {
                Ok(m) => m,
                Err(e) => {
                    self.ws = None;
                    return Err(format!("{}: {e}", self.method));
                }
            };
            let Message::Text(t) = msg else { continue };
            let v: Value = serde_json::from_str(&t).map_err(|e| e.to_string())?;
            if let Some(err) = v.get("error") {
                self.ws = None;
                return Err(format!("{}: {err}", self.method));
            }
            let h = &v["params"]["result"];
            if h.is_object() {
                return header_number(h);
            }
        }
    }
}
