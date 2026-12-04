//! JSON-RPC over HTTP(S) to a subtensor node: batched calls, retries, usage counters.
//!
//! Substrate nodes answer HTTP POST on their RPC port, so `ws://` and `wss://` URLs
//! are accepted and mapped to `http://` and `https://`. A batch is one HTTP request.

use std::cell::Cell;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

thread_local! {
    /// Everything this thread asked the node, over all its connections.
    static THREAD_USAGE: Cell<Usage> = Cell::new(Usage::default());
}

/// What the calling thread has asked the node so far (a forecast's progress lines use it).
pub fn thread_usage() -> Usage {
    THREAD_USAGE.with(Cell::get)
}

/// What the node was asked, for the log line of each update.
#[derive(Clone, Copy, Debug, Default)]
pub struct Usage {
    pub requests: u64,
    pub calls: u64,
    pub bytes: u64,
    pub seconds: f64,
}

impl Usage {
    pub fn since(&self, earlier: &Usage) -> Usage {
        Usage {
            requests: self.requests - earlier.requests,
            calls: self.calls - earlier.calls,
            bytes: self.bytes - earlier.bytes,
            seconds: self.seconds - earlier.seconds,
        }
    }

    pub fn summary(&self) -> String {
        let plural = |n: u64, word: &str| if n == 1 { format!("{n} {word}") } else { format!("{n} {word}s") };
        format!(
            "{}, {}, {:.2} MB, {:.2}s",
            plural(self.requests, "request"),
            plural(self.calls, "call"),
            self.bytes as f64 / 1e6,
            self.seconds
        )
    }
}

pub struct Node {
    url: String,
    client: reqwest::blocking::Client,
    retries: u32,
    /// Least time between two requests, to stay within a shared node's rate limit.
    pub min_interval: Duration,
    last_request: Option<Instant>,
    pub usage: Usage,
}

#[derive(Debug)]
pub struct RpcError(pub String);

impl std::fmt::Display for RpcError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for RpcError {}

pub type Result<T> = std::result::Result<T, RpcError>;

/// The node URL without credentials or query, safe to log.
pub fn display_url(url: &str) -> String {
    match reqwest::Url::parse(url) {
        Ok(u) => format!("{}://{}{}", u.scheme(), u.host_str().unwrap_or("?"), u.port().map(|p| format!(":{p}")).unwrap_or_default()),
        Err(_) => "<invalid url>".into(),
    }
}

impl Node {
    pub fn new(url: &str) -> Result<Node> {
        let http = if let Some(rest) = url.strip_prefix("wss://") {
            format!("https://{rest}")
        } else if let Some(rest) = url.strip_prefix("ws://") {
            format!("http://{rest}")
        } else {
            url.to_string()
        };
        if !(http.starts_with("http://") || http.starts_with("https://")) {
            return Err(RpcError(format!("unsupported node URL {url:?}: use http(s):// or ws(s)://")));
        }
        let client = reqwest::blocking::Client::builder()
            .timeout(Duration::from_secs(120))
            .user_agent("dtaostats-native")
            .build()
            .map_err(|e| RpcError(format!("HTTP client: {e}")))?;
        Ok(Node { url: http, client, retries: 5, min_interval: Duration::ZERO, last_request: None, usage: Usage::default() })
    }

    pub fn url(&self) -> &str {
        &self.url
    }

    fn post(&mut self, body: &Value) -> Result<Value> {
        let mut delay = Duration::from_secs(1);
        let mut attempt = 0;
        loop {
            attempt += 1;
            if let Some(wait) = self.last_request.and_then(|t| self.min_interval.checked_sub(t.elapsed())) {
                std::thread::sleep(wait);
            }
            let started = Instant::now();
            self.last_request = Some(started);
            let outcome = self
                .client
                .post(&self.url)
                .json(body)
                .send()
                .and_then(|r| r.error_for_status())
                .and_then(|r| r.bytes());
            let seconds = started.elapsed().as_secs_f64();
            let bytes_read = outcome.as_ref().map_or(0, |b| b.len() as u64);
            self.usage.requests += 1;
            self.usage.seconds += seconds;
            self.usage.bytes += bytes_read;
            THREAD_USAGE.with(|u| {
                let mut t = u.get();
                t.requests += 1;
                t.seconds += seconds;
                t.bytes += bytes_read;
                u.set(t);
            });
            match outcome {
                Ok(bytes) => {
                    return serde_json::from_slice(&bytes).map_err(|e| RpcError(format!("node sent invalid JSON: {e}")));
                }
                Err(err) if attempt <= self.retries => {
                    log::warn!("node request failed ({err}), retry {attempt}/{} in {}s", self.retries, delay.as_secs());
                    std::thread::sleep(delay);
                    delay = (delay * 2).min(Duration::from_secs(30));
                }
                Err(err) => return Err(RpcError(format!("{}: {err}", display_url(&self.url)))),
            }
        }
    }

    /// Several calls in one HTTP request; the results in call order.
    pub fn batch(&mut self, calls: &[(&str, Value)]) -> Result<Vec<Value>> {
        if calls.is_empty() {
            return Ok(vec![]);
        }
        let body: Vec<Value> = calls
            .iter()
            .enumerate()
            .map(|(id, (method, params))| json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}))
            .collect();
        let reply = self.post(&Value::Array(body))?;
        self.usage.calls += calls.len() as u64;
        THREAD_USAGE.with(|u| u.set(Usage { calls: u.get().calls + calls.len() as u64, ..u.get() }));
        let replies = reply.as_array().ok_or_else(|| RpcError(format!("batch rejected: {reply}")))?;
        let mut results = vec![Value::Null; calls.len()];
        for r in replies {
            let id = r["id"].as_u64().unwrap_or(u64::MAX) as usize;
            if id >= calls.len() {
                continue;
            }
            if let Some(err) = r.get("error") {
                return Err(RpcError(format!("{}: {}", calls[id].0, err)));
            }
            results[id] = r["result"].clone();
        }
        Ok(results)
    }

    pub fn call(&mut self, method: &str, params: Value) -> Result<Value> {
        Ok(self.batch(&[(method, params)])?.remove(0))
    }

    pub fn finalized_head(&mut self) -> Result<String> {
        self.call("chain_getFinalizedHead", json!([]))?
            .as_str()
            .map(str::to_string)
            .ok_or_else(|| RpcError("chain_getFinalizedHead: no hash".into()))
    }

    pub fn block_hash(&mut self, number: u64) -> Result<String> {
        self.call("chain_getBlockHash", json!([number]))?
            .as_str()
            .map(str::to_string)
            .ok_or_else(|| RpcError(format!("block {number} not found")))
    }

    pub fn header(&mut self, hash: &str) -> Result<Value> {
        let header = self.call("chain_getHeader", json!([hash]))?;
        if header.is_null() {
            return Err(RpcError(format!("no header for {hash}")));
        }
        Ok(header)
    }

    /// Values of `keys` at block `at`, `None` for absent keys: calls of 2,000 keys, up to
    /// 25 calls (50,000 keys) in one request, so a request stays far below the node's size
    /// limits.
    pub fn values(&mut self, keys: &[Vec<u8>], at: &str) -> Result<Vec<Option<Vec<u8>>>> {
        const KEYS_PER_CALL: usize = 2000;
        const CALLS_PER_REQUEST: usize = 25;
        let calls: Vec<(&str, Value)> = keys
            .chunks(KEYS_PER_CALL)
            .map(|chunk| ("state_queryStorageAt", json!([chunk.iter().map(|k| to_hex(k)).collect::<Vec<_>>(), at])))
            .collect();
        let mut results = Vec::with_capacity(calls.len());
        for request in calls.chunks(CALLS_PER_REQUEST) {
            results.extend(self.batch(request)?);
        }
        let mut found = std::collections::HashMap::with_capacity(keys.len());
        for result in results {
            for change_set in result.as_array().into_iter().flatten() {
                for change in change_set["changes"].as_array().into_iter().flatten() {
                    let key = from_hex(change[0].as_str().unwrap_or_default())?;
                    let value = match change[1].as_str() {
                        Some(v) => Some(from_hex(v)?),
                        None => None,
                    };
                    found.insert(key, value);
                }
            }
        }
        Ok(keys.iter().map(|k| found.remove(k).flatten()).collect())
    }

    /// Up to `count` keys under `prefix` after `start` (exclusive), at block `at`.
    pub fn keys_page(&mut self, prefix: &[u8], count: u32, start: Option<&[u8]>, at: &str) -> Result<Vec<Vec<u8>>> {
        let start = start.map(to_hex);
        let page = self.call("state_getKeysPaged", json!([to_hex(prefix), count, start, at]))?;
        page.as_array()
            .into_iter()
            .flatten()
            .map(|k| from_hex(k.as_str().unwrap_or_default()))
            .collect()
    }
}

pub fn to_hex(bytes: impl AsRef<[u8]>) -> String {
    format!("0x{}", hex::encode(bytes))
}

pub fn from_hex(text: &str) -> Result<Vec<u8>> {
    hex::decode(text.trim_start_matches("0x")).map_err(|e| RpcError(format!("bad hex from the node: {e}")))
}
