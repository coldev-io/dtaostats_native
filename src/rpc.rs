//! Blocking JSON-RPC client for a subtensor node over HTTP(S).
//!
//! Only a few state queries are needed: keys under a prefix, values of many
//! keys at a block (batched, 1000 keys per call), block hashes and headers.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use serde_json::{Value as Json, json};

const KEYS_PER_CALL: usize = 1000;
/// Value queries can return large payloads: few per HTTP request.
const CALLS_PER_REQUEST: usize = 8;
/// Key listings are small (≤ 1000 keys each) but count against public
/// nodes' scan budget: a few more per request than value queries.
const LIST_CALLS_PER_REQUEST: usize = 16;
const ATTEMPTS: u32 = 8;
/// A call refused for the node's work limit only has to wait (about a second
/// each time), so it may be refused more often before giving up.
const WORK_LIMIT_ATTEMPTS: u32 = 30;
/// Longest pause between two requests after the node asked us to slow down.
const MAX_GAP: Duration = Duration::from_secs(10);

#[derive(Default, Debug, Clone, Copy)]
pub struct Stats {
    pub requests: u64,
    pub calls: u64,
    /// Requests in which the node refused calls for its work limit.
    pub refused: u64,
    pub bytes: u64,
    pub seconds: f64,
}

impl std::fmt::Display for Stats {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{} requests / {} calls, {:.2} MB, {:.1} s",
            self.requests,
            self.calls,
            self.bytes as f64 / 1e6,
            self.seconds
        )?;
        if self.refused > 0 {
            write!(f, ", {} slowed down by the node's work limit", self.refused)?;
        }
        Ok(())
    }
}

#[derive(Clone)]
pub struct Rpc {
    url: String,
    http: reqwest::blocking::Client,
    pub stats: Stats,
    /// Pause kept between requests. It grows when the node answers 429 and
    /// shrinks again while requests succeed, so a rate-limited public node
    /// sets the pace instead of being retried into a ban.
    gap: Duration,
    last_request: Option<Instant>,
    /// Calls per batched request, adapted to the node's work limit.
    batch_limit: usize,
}

fn http_url(url: &str) -> String {
    if let Some(rest) = url.strip_prefix("wss://") {
        format!("https://{rest}")
    } else if let Some(rest) = url.strip_prefix("ws://") {
        format!("http://{rest}")
    } else {
        url.to_string()
    }
}

/// Delay a node asks for when it refuses a call for its work budget
/// (JSON-RPC error -32004 with `data.retry_after_ms`).
fn work_limit_delay(err: &Json) -> Option<Duration> {
    if err.get("code").and_then(Json::as_i64) != Some(-32004) {
        return None;
    }
    let ms = err.pointer("/data/retry_after_ms").and_then(Json::as_u64).unwrap_or(1000);
    Some(Duration::from_millis(ms.clamp(100, 60_000)))
}

fn hex(bytes: &[u8]) -> String {
    format!("0x{}", ::hex::encode(bytes))
}

fn unhex(s: &str) -> Result<Vec<u8>> {
    ::hex::decode(s.trim_start_matches("0x")).with_context(|| format!("bad hex {s:.20}"))
}

impl Rpc {
    pub fn new(url: &str) -> Result<Self> {
        let http = reqwest::blocking::Client::builder()
            .timeout(Duration::from_secs(60))
            .user_agent("dtaostats-native")
            .build()?;
        Ok(Self {
            url: http_url(url),
            http,
            stats: Stats::default(),
            gap: Duration::ZERO,
            last_request: None,
            batch_limit: LIST_CALLS_PER_REQUEST,
        })
    }

    pub fn url(&self) -> &str {
        &self.url
    }

    fn post(&mut self, body: &Json) -> Result<Json> {
        let mut delay = Duration::from_secs(2);
        for attempt in 1..=ATTEMPTS {
            if let Some(last) = self.last_request {
                std::thread::sleep(self.gap.saturating_sub(last.elapsed()));
            }
            let started = Instant::now();
            self.last_request = Some(started);
            let wait = match self.http.post(&self.url).json(body).send() {
                Ok(resp) if resp.status().is_success() => {
                    let bytes = resp.bytes()?;
                    self.stats.requests += 1;
                    self.stats.bytes += bytes.len() as u64;
                    self.stats.seconds += started.elapsed().as_secs_f64();
                    self.gap = self.gap * 3 / 4;
                    return Ok(serde_json::from_slice(&bytes)?);
                }
                Ok(resp) if resp.status().as_u16() == 429 => {
                    self.gap = (self.gap * 2).clamp(Duration::from_millis(250), MAX_GAP);
                    let asked = resp
                        .headers()
                        .get(reqwest::header::RETRY_AFTER)
                        .and_then(|v| v.to_str().ok())
                        .and_then(|v| v.trim().parse::<u64>().ok())
                        .map(Duration::from_secs);
                    let wait = asked.unwrap_or(delay);
                    log::debug!("rpc: rate limited, waiting {wait:?}, request gap now {:?}", self.gap);
                    wait
                }
                Ok(resp) if resp.status().is_server_error() => {
                    log::warn!("rpc attempt {attempt}/{ATTEMPTS}: HTTP {}, retrying in {delay:?}", resp.status());
                    delay
                }
                Ok(resp) => bail!("{}: HTTP {}", self.url, resp.status()),
                Err(err) => {
                    log::warn!("rpc attempt {attempt}/{ATTEMPTS}: {err}, retrying in {delay:?}");
                    if attempt == 1 && self.stats.requests == 0 {
                        log::warn!("{}", crate::node_hint(&self.url));
                    }
                    delay
                }
            };
            std::thread::sleep(wait);
            delay = (delay * 2).min(Duration::from_secs(60));
        }
        bail!("{}: giving up after {ATTEMPTS} attempts", self.url)
    }

    pub fn call(&mut self, method: &str, params: Json) -> Result<Json> {
        let mut results = self.batch_sized(&[(method, params)], 1)?;
        results.pop().ok_or_else(|| anyhow!("{method}: no result"))
    }

    /// Several calls per HTTP request; results in call order.
    pub fn batch(&mut self, calls: &[(&str, Json)]) -> Result<Vec<Json>> {
        self.batch_sized(calls, CALLS_PER_REQUEST)
    }

    /// Calls the node refuses for its work budget ("RPC work limit
    /// exceeded", as public endpoints answer heavy storage scans) are queued
    /// again and sent after the delay the node asks for; each refusal halves
    /// the number of calls per request, each accepted request adds one.
    fn batch_sized(&mut self, calls: &[(&str, Json)], per_request: usize) -> Result<Vec<Json>> {
        let mut out: Vec<Option<Json>> = vec![None; calls.len()];
        let mut refusals = vec![0u32; calls.len()];
        let mut queue: VecDeque<usize> = (0..calls.len()).collect();
        while !queue.is_empty() {
            let size = self.batch_limit.clamp(1, per_request).min(queue.len());
            let chunk: Vec<usize> = queue.drain(..size).collect();
            self.stats.calls += chunk.len() as u64;
            let body: Vec<Json> = chunk
                .iter()
                .map(|&i| json!({"jsonrpc": "2.0", "id": i, "method": calls[i].0, "params": calls[i].1}))
                .collect();
            let reply = self.post(&Json::Array(body))?;
            let mut wait: Option<Duration> = None;
            for r in reply.as_array().ok_or_else(|| anyhow!("batch reply is not an array"))? {
                let id = r.get("id").and_then(Json::as_u64).ok_or_else(|| anyhow!("batch reply without id"))?;
                let i = usize::try_from(id).ok().filter(|i| *i < calls.len()).ok_or_else(|| anyhow!("bad id {id}"))?;
                match r.get("error") {
                    None => out[i] = Some(r.get("result").cloned().unwrap_or(Json::Null)),
                    Some(err) => {
                        let delay = work_limit_delay(err).ok_or_else(|| anyhow!("{}: {err}", calls[i].0))?;
                        refusals[i] += 1;
                        if refusals[i] >= WORK_LIMIT_ATTEMPTS {
                            bail!("{}: refused {WORK_LIMIT_ATTEMPTS} times for the node's work limit", calls[i].0);
                        }
                        queue.push_back(i);
                        wait = Some(wait.unwrap_or_default().max(delay));
                    }
                }
            }
            match wait {
                Some(delay) => {
                    self.batch_limit = (size / 2).max(1);
                    self.stats.refused += 1;
                    log::debug!(
                        "rpc: over the node's work limit, {} calls per request, waiting {delay:?}",
                        self.batch_limit
                    );
                    std::thread::sleep(delay);
                }
                None => self.batch_limit = size + 1,
            }
        }
        out.into_iter().enumerate().map(|(i, r)| r.ok_or_else(|| anyhow!("{}: no reply", calls[i].0))).collect()
    }

    pub fn finalized_head(&mut self) -> Result<String> {
        Ok(self.call("chain_getFinalizedHead", json!([]))?.as_str().unwrap_or_default().to_string())
    }

    pub fn block_hash(&mut self, number: u64) -> Result<String> {
        let h = self.call("chain_getBlockHash", json!([number]))?;
        h.as_str().map(str::to_string).ok_or_else(|| anyhow!("no hash for block {number}"))
    }

    pub fn block_number(&mut self, hash: &str) -> Result<u64> {
        let header = self.call("chain_getHeader", json!([hash]))?;
        let n = header["number"].as_str().ok_or_else(|| anyhow!("header without number"))?;
        Ok(u64::from_str_radix(n.trim_start_matches("0x"), 16)?)
    }

    /// All keys under each of `prefixes` at `at`, in the same order.
    pub fn keys_under(&mut self, prefixes: &[Vec<u8>], at: &str) -> Result<Vec<Vec<Vec<u8>>>> {
        let capped: Vec<(Vec<u8>, usize)> = prefixes.iter().map(|p| (p.clone(), usize::MAX)).collect();
        Ok(self.keys_under_capped(&capped, at)?.into_iter().map(Option::unwrap_or_default).collect())
    }

    /// Keys under each prefix, or `None` where listing them would take more
    /// than the given number of calls (pages). The first page of every
    /// prefix goes out in shared batches; only full pages are paged further.
    pub fn keys_under_capped(&mut self, prefixes: &[(Vec<u8>, usize)], at: &str) -> Result<Vec<Option<Vec<Vec<u8>>>>> {
        let mut keys: Vec<Option<Vec<Vec<u8>>>> = vec![Some(Vec::new()); prefixes.len()];
        let mut pages = vec![0usize; prefixes.len()];
        let mut pending: Vec<(usize, Option<String>)> = (0..prefixes.len()).map(|i| (i, None)).collect();
        while !pending.is_empty() {
            let calls: Vec<(&str, Json)> = pending
                .iter()
                .map(|(i, start)| ("state_getKeysPaged", json!([hex(&prefixes[*i].0), KEYS_PER_CALL, start, at])))
                .collect();
            let replies = self.batch_sized(&calls, LIST_CALLS_PER_REQUEST)?;
            let mut next = Vec::new();
            for ((i, _), page) in pending.iter().zip(replies) {
                let page = page.as_array().cloned().unwrap_or_default();
                let full = page.len() == KEYS_PER_CALL;
                pages[*i] += 1;
                let Some(list) = keys[*i].as_mut() else { continue };
                for k in page {
                    list.push(unhex(k.as_str().unwrap_or_default())?);
                }
                if full && pages[*i] >= prefixes[*i].1 {
                    keys[*i] = None;
                } else if full {
                    next.push((*i, list.last().map(|k| hex(k))));
                }
            }
            pending = next;
        }
        Ok(keys)
    }

    /// Values of `keys` at `at` (None = absent), in key order.
    pub fn values(&mut self, keys: &[Vec<u8>], at: &str) -> Result<Vec<Option<Vec<u8>>>> {
        let calls: Vec<(&str, Json)> = keys
            .chunks(KEYS_PER_CALL)
            .map(|chunk| {
                let hexed: Vec<String> = chunk.iter().map(|k| hex(k)).collect();
                ("state_queryStorageAt", json!([hexed, at]))
            })
            .collect();
        let results = self.batch(&calls)?;
        let mut found = std::collections::HashMap::with_capacity(keys.len());
        for result in results {
            for change_set in result.as_array().into_iter().flatten() {
                for pair in change_set["changes"].as_array().into_iter().flatten() {
                    let k = unhex(pair[0].as_str().unwrap_or_default())?;
                    let v = pair[1].as_str().map(unhex).transpose()?;
                    found.insert(k, v);
                }
            }
        }
        Ok(keys.iter().map(|k| found.remove(k).flatten()).collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn work_limit_errors_are_retryable() {
        let refused = json!({"code": -32004, "message": "RPC work limit exceeded",
            "data": {"budget": "storage_scan_paged", "retry_after_ms": 1050}});
        assert_eq!(work_limit_delay(&refused), Some(Duration::from_millis(1050)));
        assert_eq!(work_limit_delay(&json!({"code": -32000, "message": "other"})), None);
    }

    #[test]
    fn websocket_urls_become_http() {
        assert_eq!(http_url("wss://node:443"), "https://node:443");
        assert_eq!(http_url("ws://127.0.0.1:9944"), "http://127.0.0.1:9944");
        assert_eq!(http_url("http://x"), "http://x");
    }
}
