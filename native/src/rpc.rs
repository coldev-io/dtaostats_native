//! Minimal Substrate JSON-RPC client over HTTP, with batching.

use serde_json::{json, Value};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

pub struct Rpc {
    url: String,
    client: reqwest::blocking::Client,
    /// HTTP requests sent (a batch counts once).
    pub calls: AtomicU64,
}

pub type Result<T> = std::result::Result<T, String>;

/// Calls per HTTP request (nodes limit batch sizes).
const BATCH: usize = 50;

/// Errors that mean "too busy, try later" rather than a bad request.
fn is_overload(e: &Value) -> bool {
    let text = e.to_string();
    text.contains("limit exceeded") || text.contains("Too many requests") || e["code"].as_i64() == Some(-32004)
}

fn truncate(s: &str) -> &str {
    &s[..s.len().min(300)]
}

pub fn to_hex(b: &[u8]) -> String {
    format!("0x{}", hex::encode(b))
}

pub fn from_hex(s: &str) -> Result<Vec<u8>> {
    hex::decode(s.trim_start_matches("0x")).map_err(|e| e.to_string())
}

impl Rpc {
    pub fn new(url: &str) -> Self {
        // Substrate serves HTTP JSON-RPC on its websocket port.
        let url = url.replacen("wss://", "https://", 1).replacen("ws://", "http://", 1);
        let client = reqwest::blocking::Client::builder()
            .timeout(Duration::from_secs(120))
            .build()
            .expect("http client");
        Rpc {
            url,
            client,
            calls: AtomicU64::new(0),
        }
    }

    fn post(&self, body: &Value) -> Result<Value> {
        let mut last = String::new();
        for attempt in 0..6 {
            match self
                .client
                .post(&self.url)
                .json(body)
                .send()
                .and_then(|r| r.json::<Value>())
            {
                Ok(v) if v.to_string().contains("Too many requests") => {
                    last = "rate limited by the node".into();
                    log::warn!("{}: rate limited, waiting", self.url);
                    std::thread::sleep(Duration::from_secs(2 << attempt));
                }
                Ok(v) => {
                    self.calls.fetch_add(1, Ordering::Relaxed);
                    return Ok(v);
                }
                Err(e) => {
                    last = e.to_string();
                    log::warn!("rpc {} failed ({last}), retrying", self.url);
                    std::thread::sleep(Duration::from_secs(1 << attempt));
                }
            }
        }
        Err(format!("{}: {last}", self.url))
    }

    pub fn call(&self, method: &str, params: Value) -> Result<Value> {
        Ok(self.batch(&[(method, params)])?.remove(0))
    }

    /// Several calls in one HTTP request; results in order. Calls the node turns
    /// down for load (rate or work limits) are retried after the delay it asks for.
    pub fn batch(&self, calls: &[(&str, Value)]) -> Result<Vec<Value>> {
        let mut out = vec![Value::Null; calls.len()];
        let mut todo: Vec<usize> = (0..calls.len()).collect();
        for attempt in 0..30 {
            if todo.is_empty() {
                break;
            }
            let body: Vec<Value> = todo
                .iter()
                .map(|&i| json!({"id": i, "jsonrpc": "2.0", "method": calls[i].0, "params": calls[i].1}))
                .collect();
            let r = self.post(&Value::Array(body))?;
            let items = match r.as_array() {
                Some(a) => a,
                None => return Err(format!("batch: unexpected response {}", truncate(&r.to_string()))),
            };
            let mut retry = vec![];
            let mut wait_ms = 0u64;
            let mut answered = std::collections::HashSet::new();
            for item in items {
                let i = item["id"].as_u64().ok_or("batch: no id")? as usize;
                if !todo.contains(&i) || !answered.insert(i) {
                    return Err(format!("batch: unexpected or repeated reply id {i}"));
                }
                match item.get("error") {
                    None if item.get("result").is_some() => out[i] = item["result"].clone(),
                    None => return Err(format!("{}: reply without result", calls[i].0)),
                    Some(e) if is_overload(e) => {
                        wait_ms = wait_ms.max(e["data"]["retry_after_ms"].as_u64().unwrap_or(500));
                        retry.push(i);
                    }
                    Some(e) => return Err(format!("{}: {e}", calls[i].0)),
                }
            }
            // A reply the node left out is asked again, like a deferred one.
            retry.extend(todo.iter().filter(|i| !answered.contains(i)));
            wait_ms = wait_ms.max(if retry.is_empty() { 0 } else { 500 });
            if !retry.is_empty() {
                log::debug!(
                    "{} of {} calls deferred by the node, retrying in {wait_ms} ms",
                    retry.len(),
                    todo.len()
                );
                std::thread::sleep(Duration::from_millis((wait_ms << attempt.min(6)).min(30_000)));
            }
            todo = retry;
        }
        if todo.is_empty() {
            Ok(out)
        } else {
            Err(format!("{}: node keeps refusing for load", calls[todo[0]].0))
        }
    }

    /// Values of `keys` at block `at` (None if absent), 1000 keys per call, one request.
    pub fn storage(&self, keys: &[Vec<u8>], at: &str) -> Result<Vec<Option<Vec<u8>>>> {
        let chunks: Vec<(&str, Value)> = keys
            .chunks(1000)
            .map(|c| {
                (
                    "state_queryStorageAt",
                    json!([c.iter().map(|k| to_hex(k)).collect::<Vec<_>>(), at]),
                )
            })
            .collect();
        let mut found = std::collections::HashMap::new();
        let mut results = vec![];
        for calls in chunks.chunks(BATCH) {
            results.extend(self.batch(calls)?);
        }
        for result in results {
            for set in result.as_array().ok_or("queryStorageAt: not an array")? {
                for change in set["changes"].as_array().ok_or("queryStorageAt: no changes")? {
                    let k = from_hex(change[0].as_str().ok_or("bad key")?)?;
                    let v = match change[1].as_str() {
                        Some(s) => Some(from_hex(s)?),
                        None => None,
                    };
                    found.insert(k, v);
                }
            }
        }
        Ok(keys.iter().map(|k| found.get(k).cloned().flatten()).collect())
    }

    /// For each (prefix, start, count): up to `count` keys with `prefix` that sort after
    /// `start` (an empty prefix searches the whole state). Batched.
    pub fn keys_after_many(&self, queries: &[(Vec<u8>, Vec<u8>, u32)], at: &str) -> Result<Vec<Vec<Vec<u8>>>> {
        let mut out = vec![];
        for chunk in queries.chunks(BATCH) {
            let calls: Vec<(&str, Value)> = chunk
                .iter()
                .map(|(p, s, n)| ("state_getKeysPaged", json!([to_hex(p), n, to_hex(s), at])))
                .collect();
            for r in self.batch(&calls)? {
                out.push(
                    r.as_array()
                        .ok_or("getKeysPaged: not an array")?
                        .iter()
                        .map(|k| from_hex(k.as_str().unwrap_or_default()))
                        .collect::<Result<Vec<_>>>()?,
                );
            }
        }
        Ok(out)
    }

    pub fn finalized_head(&self) -> Result<(u64, String)> {
        let hash = self
            .call("chain_getFinalizedHead", json!([]))?
            .as_str()
            .unwrap_or_default()
            .to_string();
        Ok((self.block_number(&hash)?, hash))
    }

    pub fn block_number(&self, hash: &str) -> Result<u64> {
        let header = self.call("chain_getHeader", json!([hash]))?;
        let n = header["number"].as_str().ok_or("header: no number")?;
        u64::from_str_radix(n.trim_start_matches("0x"), 16).map_err(|e| e.to_string())
    }

    pub fn block_hash(&self, number: u64) -> Result<String> {
        Ok(self
            .call("chain_getBlockHash", json!([number]))?
            .as_str()
            .ok_or("no such block")?
            .to_string())
    }

    pub fn spec_version(&self, at: &str) -> Result<u32> {
        Ok(self.call("state_getRuntimeVersion", json!([at]))?["specVersion"]
            .as_u64()
            .unwrap_or(0) as u32)
    }
}
