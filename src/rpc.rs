//! Blocking JSON-RPC client for a subtensor node, over one WebSocket connection.
//!
//! Only what the simulator needs: a handful of `chain_*` / `state_*` calls and a
//! new-heads subscription. Storage reads are batched (`state_queryStorageAt`) so a
//! whole block's worth of state costs a few round trips, not thousands.
//!
//! A node that rations its clients says so, and usually for how long, either when the
//! connection is opened (HTTP 429) or in the error of a single call. Both are obeyed up
//! to the caller's patience and reported as [`RpcError::Busy`] beyond it.
//!
//! A projection can run for an hour between two requests. The node's pings are
//! answered meanwhile (`keep_alive`), and a connection that was closed anyway is
//! opened again by the next call.

use std::collections::VecDeque;
use std::io::ErrorKind;
use std::net::TcpStream;
use std::time::Duration;

use log::{Level, debug, log};
use serde_json::{Value, json};
use tungstenite::protocol::WebSocketConfig;
use tungstenite::stream::MaybeTlsStream;
use tungstenite::{Message, WebSocket};

/// Keys per `state_queryStorageAt` call. Keeps requests and responses far below the
/// node's default 15 MiB RPC limits even when values are large.
const VALUES_PER_CALL: usize = 1000;
/// `state_getKeysPaged` page size (the node caps it at 1000).
pub const KEYS_PER_PAGE: usize = 1000;
/// Largest WebSocket message we accept; above the node's default response cap.
const MAX_MESSAGE_BYTES: usize = 64 << 20;
/// Wait assumed when a node refuses a connection without saying for how long.
const DEFAULT_BUSY_WAIT: Duration = Duration::from_secs(60);
/// JSON-RPC error code with which a node refuses a call it rations, and the wait
/// assumed when that error does not say for how long.
const RATIONED: i64 = -32004;
const DEFAULT_CALL_WAIT: Duration = Duration::from_secs(10);
/// A single wait this long is worth a log line of its own; shorter ones are routine
/// on a rationing node and only show in the totals.
const NOTABLE_WAIT: Duration = Duration::from_secs(5);
/// Shortest pause before repeating a call the node asked to delay.
const MIN_PAUSE: Duration = Duration::from_millis(100);

pub type Result<T> = std::result::Result<T, RpcError>;

#[derive(Debug)]
pub enum RpcError {
    /// The connection failed or was lost; the caller may reconnect.
    Transport(String),
    /// No message arrived within the read timeout.
    Timeout,
    /// The node rations its clients and asks to come back after this long.
    Busy(Duration),
    /// The node answered with a JSON-RPC error.
    Node(String),
    /// The node answered with something we did not expect.
    Protocol(String),
}

impl std::fmt::Display for RpcError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            RpcError::Transport(e) => write!(f, "transport error: {e}"),
            RpcError::Timeout => write!(f, "timed out waiting for the node"),
            RpcError::Busy(wait) => write!(f, "the node asks to wait {:.1} s", wait.as_secs_f64()),
            RpcError::Node(e) => write!(f, "node returned an error: {e}"),
            RpcError::Protocol(e) => write!(f, "unexpected response: {e}"),
        }
    }
}

impl std::error::Error for RpcError {}

/// A block as far as we care: its number, its hash and its parent's hash.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Head {
    pub number: u64,
    pub hash: String,
    pub parent: String,
}

/// Counters for the "be gentle on the node" budget, reported in the logs.
#[derive(Clone, Copy, Debug, Default)]
pub struct RpcStats {
    pub calls: u64,
    /// Storage keys whose values were asked for.
    pub keys: u64,
    pub bytes_in: u64,
    /// Time spent waiting because the node asked to.
    pub waited: Duration,
}

/// What `RemoteState` needs from a node: `Rpc`, or a recorded state in tests.
pub trait Node {
    /// Values of `keys` at block `at`, in order.
    fn storage_many(&mut self, keys: &[Vec<u8>], at: &str) -> Result<Vec<Option<Vec<u8>>>>;
    /// Up to `KEYS_PER_PAGE` keys under `prefix` that sort after `start`, at block `at`.
    fn keys_paged(&mut self, prefix: &[u8], start: &[u8], at: &str) -> Result<Vec<Vec<u8>>>;
}

pub struct Rpc {
    url: String,
    socket: WebSocket<MaybeTlsStream<TcpStream>>,
    /// Longest silence accepted while waiting for an answer.
    timeout: Duration,
    /// Longest time one call may be held up by the node asking to wait.
    patience: Duration,
    next_id: u64,
    /// Subscription notifications that arrived while waiting for a call's answer.
    heads: VecDeque<u64>,
    /// Whether heads are subscribed to. Such a connection is not reopened behind the
    /// caller's back, because the subscription would be lost with it.
    subscribed: bool,
    stats: RpcStats,
    /// Set once the connection failed.
    broken: bool,
}

impl Rpc {
    /// Opens a connection. `timeout` is the longest silence accepted while waiting for an
    /// answer, `patience` the longest one call may be held up by the node asking to wait.
    pub fn connect(url: &str, timeout: Duration, patience: Duration) -> Result<Self> {
        // `ws://` and `wss://` are native; accept `http(s)://` too since nodes serve both
        // on the same port and people copy whichever URL they have at hand.
        let url = url
            .strip_prefix("http://")
            .map(|rest| format!("ws://{rest}"))
            .or_else(|| url.strip_prefix("https://").map(|rest| format!("wss://{rest}")))
            .unwrap_or_else(|| url.to_string());
        let config = WebSocketConfig::default()
            .max_message_size(Some(MAX_MESSAGE_BYTES))
            .max_frame_size(Some(MAX_MESSAGE_BYTES));
        let (socket, _response) =
            tungstenite::client::connect_with_config(url.as_str(), Some(config), 3).map_err(|error| match error {
                tungstenite::Error::Http(refusal) if refusal.status().as_u16() == 429 => {
                    let header = refusal.headers().get("retry-after").and_then(|value| value.to_str().ok());
                    RpcError::Busy(retry_after(header, refusal.body().as_deref()))
                }
                other => RpcError::Transport(format!("connecting to {url}: {other}")),
            })?;
        let rpc = Self {
            url,
            socket,
            timeout,
            patience,
            next_id: 0,
            heads: VecDeque::new(),
            subscribed: false,
            stats: RpcStats::default(),
            broken: false,
        };
        rpc.set_read_timeout(timeout)?;
        Ok(rpc)
    }

    /// Answers the node's pings. A node closes a connection that stays silent, so this
    /// is called every few seconds while a simulation runs and nothing is asked.
    pub fn keep_alive(&mut self) {
        if self.broken || self.set_read_timeout(Duration::from_millis(1)).is_err() {
            return;
        }
        loop {
            match self.read_frame() {
                Ok(message) => {
                    self.stash_notification(&message);
                }
                Err(RpcError::Timeout) => break,
                Err(_) => {
                    self.broken = true;
                    return;
                }
            }
        }
        // Reading a ping queues the pong; this sends it.
        self.broken |= self.socket.flush().is_err() || self.set_read_timeout(self.timeout).is_err();
    }

    pub fn stats(&self) -> RpcStats {
        self.stats
    }

    /// True once the connection failed. Without a subscription the next call opens it again.
    pub fn is_broken(&self) -> bool {
        self.broken
    }

    fn reconnect(&mut self) -> Result<()> {
        debug!("connecting to {} again", self.url);
        let stats = self.stats;
        *self = Self::connect(&self.url, self.timeout, self.patience)?;
        self.stats = stats;
        Ok(())
    }

    fn set_read_timeout(&self, timeout: Duration) -> Result<()> {
        let tcp = match self.socket.get_ref() {
            MaybeTlsStream::Plain(tcp) => tcp,
            MaybeTlsStream::Rustls(tls) => tls.get_ref(),
            _ => return Ok(()),
        };
        tcp.set_read_timeout(Some(timeout)).map_err(|e| RpcError::Transport(e.to_string()))
    }

    /// Reads the next text frame as JSON.
    fn read_json(&mut self) -> Result<Value> {
        let result = self.read_frame();
        self.broken |= matches!(result, Err(RpcError::Transport(_) | RpcError::Timeout));
        result
    }

    fn read_frame(&mut self) -> Result<Value> {
        loop {
            match self.socket.read() {
                Ok(Message::Text(text)) => {
                    self.stats.bytes_in += text.len() as u64;
                    return serde_json::from_str(text.as_str())
                        .map_err(|e| RpcError::Protocol(format!("invalid JSON from node: {e}")));
                }
                Ok(Message::Close(_)) => return Err(RpcError::Transport("node closed the connection".into())),
                // Pings are answered by tungstenite itself; nothing else is expected.
                Ok(_) => continue,
                Err(tungstenite::Error::Io(e)) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
                    return Err(RpcError::Timeout);
                }
                Err(e) => return Err(RpcError::Transport(e.to_string())),
            }
        }
    }

    /// Stashes a subscription notification; returns false if `msg` is not one.
    fn stash_notification(&mut self, msg: &Value) -> bool {
        if msg.get("method").is_none() {
            return false;
        }
        if let Some(number) = msg.pointer("/params/result/number").and_then(Value::as_str).and_then(parse_hex_u64) {
            self.heads.push_back(number);
        }
        true
    }

    /// Makes one call. A node that rations expensive calls answers with an error saying
    /// how long to wait. That is obeyed while the waits add up to no more than `patience`.
    /// A connection found closed is opened again, once: every call is a read and can be
    /// repeated.
    fn call(&mut self, method: &str, params: Value) -> Result<Value> {
        let mut waited = Duration::ZERO;
        let mut may_reconnect = !self.subscribed;
        loop {
            if self.broken && may_reconnect {
                may_reconnect = false;
                self.reconnect()?;
            }
            let error = match self.request(method, &params) {
                Ok(Ok(result)) => return Ok(result),
                Ok(Err(error)) => error,
                Err(RpcError::Transport(_)) if may_reconnect => continue,
                Err(failure) => return Err(failure),
            };
            let Some(pause) = retry_after_ms(&error) else {
                return Err(RpcError::Node(format!("{method}: {error}")));
            };
            let pause = pause.max(MIN_PAUSE);
            if waited + pause > self.patience {
                return Err(RpcError::Busy(pause));
            }
            let level = if pause < NOTABLE_WAIT { Level::Debug } else { Level::Info };
            log!(level, "the node asks to wait {:.1} s before {method}", pause.as_secs_f64());
            std::thread::sleep(pause);
            waited += pause;
            self.stats.waited += pause;
        }
    }

    /// Sends one request and waits for its answer: the result, or the node's error object.
    fn request(&mut self, method: &str, params: &Value) -> Result<std::result::Result<Value, Value>> {
        self.next_id += 1;
        let id = self.next_id;
        let request = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
        if let Err(e) = self.socket.send(Message::Text(request.to_string().into())) {
            self.broken = true;
            return Err(RpcError::Transport(e.to_string()));
        }
        self.stats.calls += 1;
        loop {
            let mut msg = self.read_json()?;
            if self.stash_notification(&msg) || msg.get("id").and_then(Value::as_u64) != Some(id) {
                continue;
            }
            if let Some(error) = msg.get_mut("error") {
                return Ok(Err(error.take()));
            }
            return Ok(Ok(msg.get_mut("result").map(Value::take).unwrap_or(Value::Null)));
        }
    }

    /// Hash of block `number`, if the node has it.
    pub fn block_hash(&mut self, number: u64) -> Result<Option<String>> {
        Ok(self.call("chain_getBlockHash", json!([number]))?.as_str().map(str::to_string))
    }

    /// The best block, or the last finalized one.
    pub fn head(&mut self, finalized: bool) -> Result<Head> {
        let method = if finalized { "chain_getFinalizedHead" } else { "chain_getBlockHash" };
        let hash = self.call(method, json!([]))?;
        let hash = hash.as_str().ok_or_else(|| RpcError::Protocol(format!("{method} returned no hash")))?;
        self.block(hash)
    }

    /// The block with the given hash.
    pub fn block(&mut self, hash: &str) -> Result<Head> {
        let header = self.call("chain_getHeader", json!([hash]))?;
        let number = header.get("number").and_then(Value::as_str).and_then(parse_hex_u64);
        let parent = header.get("parentHash").and_then(Value::as_str);
        match (number, parent) {
            (Some(number), Some(parent)) => Ok(Head { number, hash: hash.to_string(), parent: parent.to_string() }),
            _ => Err(RpcError::Node(format!("no header for block {hash}"))),
        }
    }

    /// The block with the given number on the node's best chain.
    pub fn block_at(&mut self, number: u64) -> Result<Head> {
        match self.block_hash(number)? {
            Some(hash) => self.block(&hash),
            None => Err(RpcError::Node(format!("block {number} is not known to the node"))),
        }
    }

    pub fn spec_version(&mut self, at: &str) -> Result<u32> {
        let version = self.call("state_getRuntimeVersion", json!([at]))?;
        version
            .get("specVersion")
            .and_then(Value::as_u64)
            .map(|v| v as u32)
            .ok_or_else(|| RpcError::Protocol("runtime version without specVersion".into()))
    }

    /// Subscribes to best (or finalized) heads. Notifications are picked up by `next_head`.
    pub fn subscribe_heads(&mut self, finalized: bool) -> Result<()> {
        let method = if finalized { "chain_subscribeFinalizedHeads" } else { "chain_subscribeNewHeads" };
        self.call(method, json!([]))?;
        self.subscribed = true;
        Ok(())
    }

    /// Blocks until at least one head notification is available, then returns the newest
    /// block number and how many older notifications were dropped in its favour.
    pub fn next_head(&mut self) -> Result<(u64, usize)> {
        while self.heads.is_empty() {
            let msg = self.read_json()?;
            self.stash_notification(&msg);
        }
        let newest = self.heads.pop_back().ok_or(RpcError::Protocol("head queue emptied unexpectedly".into()))?;
        let skipped = self.heads.len();
        self.heads.clear();
        Ok((newest, skipped))
    }
}

impl Node for Rpc {
    /// One round trip per `VALUES_PER_CALL` keys.
    fn storage_many(&mut self, keys: &[Vec<u8>], at: &str) -> Result<Vec<Option<Vec<u8>>>> {
        let mut values = Vec::with_capacity(keys.len());
        self.stats.keys += keys.len() as u64;
        for chunk in keys.chunks(VALUES_PER_CALL) {
            let hex_keys: Vec<String> = chunk.iter().map(|k| to_hex(k)).collect();
            let result = self.call("state_queryStorageAt", json!([hex_keys, at]))?;
            let changes = result
                .pointer("/0/changes")
                .and_then(Value::as_array)
                .ok_or_else(|| RpcError::Protocol("state_queryStorageAt returned no change set".into()))?;
            if changes.len() != chunk.len() {
                return Err(RpcError::Protocol(format!(
                    "asked for {} keys, node answered {}",
                    chunk.len(),
                    changes.len()
                )));
            }
            for (key, change) in chunk.iter().zip(changes) {
                let returned = change.get(0).and_then(Value::as_str).and_then(from_hex);
                if returned.as_deref() != Some(key.as_slice()) {
                    return Err(RpcError::Protocol("state_queryStorageAt answered out of order".into()));
                }
                values.push(match change.get(1) {
                    Some(Value::String(hex)) => {
                        Some(from_hex(hex).ok_or_else(|| RpcError::Protocol("invalid hex value".into()))?)
                    }
                    _ => None,
                });
            }
        }
        Ok(values)
    }

    fn keys_paged(&mut self, prefix: &[u8], start: &[u8], at: &str) -> Result<Vec<Vec<u8>>> {
        let result = self.call("state_getKeysPaged", json!([to_hex(prefix), KEYS_PER_PAGE, to_hex(start), at]))?;
        result
            .as_array()
            .ok_or_else(|| RpcError::Protocol("state_getKeysPaged did not return a list".into()))?
            .iter()
            .map(|k| k.as_str().and_then(from_hex).ok_or_else(|| RpcError::Protocol("invalid hex key".into())))
            .collect()
    }
}

/// The wait a JSON-RPC error asks for, if it is the answer of a node rationing calls.
fn retry_after_ms(error: &Value) -> Option<Duration> {
    let asked = error.pointer("/data/retry_after_ms").and_then(Value::as_u64).map(Duration::from_millis);
    let rationed = error.get("code").and_then(Value::as_i64) == Some(RATIONED);
    asked.or(rationed.then_some(DEFAULT_CALL_WAIT))
}

/// The wait an HTTP 429 answer asks for: its `Retry-After` header, else
/// `retry_after_seconds` in its JSON body, else a minute.
fn retry_after(header: Option<&str>, body: Option<&[u8]>) -> Duration {
    let from_header = header.and_then(|seconds| seconds.trim().parse::<u64>().ok());
    let from_body = || {
        let body: Value = serde_json::from_slice(body?).ok()?;
        body.get("retry_after_seconds")?.as_u64()
    };
    from_header.or_else(from_body).map_or(DEFAULT_BUSY_WAIT, Duration::from_secs)
}

pub fn to_hex(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(2 + bytes.len() * 2);
    out.push_str("0x");
    for b in bytes {
        out.push(DIGITS[(b >> 4) as usize] as char);
        out.push(DIGITS[(b & 15) as usize] as char);
    }
    out
}

pub fn from_hex(text: &str) -> Option<Vec<u8>> {
    let digits = text.strip_prefix("0x").unwrap_or(text).as_bytes();
    if digits.len() % 2 != 0 {
        return None;
    }
    let nibble = |c: u8| (c as char).to_digit(16).map(|d| d as u8);
    digits.chunks(2).map(|pair| Some(nibble(pair[0])? << 4 | nibble(pair[1])?)).collect()
}

fn parse_hex_u64(text: &str) -> Option<u64> {
    u64::from_str_radix(text.strip_prefix("0x").unwrap_or(text), 16).ok()
}

/// A node that holds a fixed set of keys and counts what it is asked, for tests.
#[cfg(test)]
pub mod fake {
    use std::collections::BTreeMap;
    use std::ops::Bound::{Excluded, Unbounded};

    use super::{KEYS_PER_PAGE, Node, Result, RpcError};

    #[derive(Default)]
    pub struct FakeNode {
        pub values: BTreeMap<Vec<u8>, Vec<u8>>,
        /// Keys whose values were asked for, and key listings made.
        pub reads: usize,
        pub listings: usize,
        /// Whether every request fails, as on a node that no longer has the block.
        pub down: bool,
    }

    impl FakeNode {
        fn answer<T>(&self, value: T) -> Result<T> {
            if self.down { Err(RpcError::Node("State already discarded".into())) } else { Ok(value) }
        }
    }

    impl Node for FakeNode {
        fn storage_many(&mut self, keys: &[Vec<u8>], _at: &str) -> Result<Vec<Option<Vec<u8>>>> {
            self.reads += keys.len();
            self.answer(keys.iter().map(|key| self.values.get(key).cloned()).collect())
        }

        fn keys_paged(&mut self, prefix: &[u8], start: &[u8], _at: &str) -> Result<Vec<Vec<u8>>> {
            self.listings += 1;
            let after = self.values.range::<[u8], _>((Excluded(start), Unbounded)).map(|(key, _)| key);
            self.answer(after.filter(|key| key.starts_with(prefix)).take(KEYS_PER_PAGE).cloned().collect())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hex_round_trip() {
        let bytes = vec![0x00, 0x0f, 0xa5, 0xff];
        assert_eq!(to_hex(&bytes), "0x000fa5ff");
        assert_eq!(from_hex("0x000fa5ff"), Some(bytes));
        assert_eq!(from_hex("0x0"), None);
        assert_eq!(from_hex("0xzz"), None);
        assert_eq!(parse_hex_u64("0x931a4a"), Some(9_640_522));
    }

    #[test]
    fn waits_asked_by_the_node_are_understood() {
        // The two answers of a public endpoint that rations its clients.
        let refusal = br#"{"policy":"http_60s","retry_after_seconds":45}"#;
        assert_eq!(retry_after(None, Some(refusal)), Duration::from_secs(45));
        assert_eq!(retry_after(Some(" 7 "), Some(refusal)), Duration::from_secs(7));
        assert_eq!(retry_after(None, Some(b"<html>")), DEFAULT_BUSY_WAIT);
        assert_eq!(retry_after(None, None), DEFAULT_BUSY_WAIT);

        let rationed = json!({"code": -32004, "message": "RPC work limit exceeded",
                              "data": {"budget": "storage_scan_paged", "retry_after_ms": 416}});
        assert_eq!(retry_after_ms(&rationed), Some(Duration::from_millis(416)));
        let no_time = json!({"code": -32004, "message": "Historical work rate limit exceeded",
                             "data": {"budget": "historical_references", "reason": "budget_exhausted"}});
        assert_eq!(retry_after_ms(&no_time), Some(DEFAULT_CALL_WAIT));
        assert_eq!(retry_after_ms(&json!({"code": -32000, "message": "State already discarded"})), None);
    }
}
