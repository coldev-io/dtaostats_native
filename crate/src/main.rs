//! Part 3: run the real subtensor v498 runtime's block_step() over the node's state, fetched lazily
//! (on access) via JSON-RPC at a fixed block hash - the ~9400 keys a block actually touches, not the
//! whole chain. Exact by construction (the runtime's own code). See DESIGN.md.
use std::any::{Any, TypeId};
use std::cell::RefCell;
use std::collections::{BTreeSet, HashMap};
use node_subtensor_runtime::Runtime;
use sp_externalities::{Extension, Externalities, ExtensionStore, MultiRemovalResults};
use sp_storage::{ChildInfo, StateVersion, TrackedStorageKey};

// ---------------- JSON-RPC (sync, ureq) ----------------
struct Rpc { url: String, at: String }
impl Rpc {
    fn call(&self, method: &str, params: String) -> serde_json::Value {
        let body = format!(r#"{{"jsonrpc":"2.0","id":1,"method":"{}","params":{}}}"#, method, params);
        let mut backoff = 300u64;
        for _ in 0..40 {
            match ureq::post(&self.url).set("Content-Type", "application/json").send_string(&body) {
                Ok(resp) => {
                    let v: serde_json::Value = serde_json::from_str(&resp.into_string().unwrap()).unwrap();
                    return v.get("result").cloned().unwrap_or(serde_json::Value::Null);
                }
                Err(_) => {
                    std::thread::sleep(std::time::Duration::from_millis(backoff));
                    backoff = (backoff * 2).min(20000);
                }
            }
        }
        panic!("rpc {} failed", method);
    }
    fn get_storage(&self, key: &[u8]) -> Option<Vec<u8>> {
        let r = self.call("state_getStorage", format!(r#"["0x{}","{}"]"#, hex(key), self.at));
        r.as_str().map(|s| unhex(s))
    }
    fn query_values(&self, keys: &[Vec<u8>]) -> Vec<(Vec<u8>, Option<Vec<u8>>)> {
        if keys.is_empty() { return vec![]; }
        let arr: Vec<String> = keys.iter().map(|k| format!("\"0x{}\"", hex(k))).collect();
        let r = self.call("state_queryStorageAt", format!("[[{}],\"{}\"]", arr.join(","), self.at));
        let mut out = Vec::new();
        if let Some(changes) = r.get(0).and_then(|x| x.get("changes")).and_then(|c| c.as_array()) {
            for pair in changes {
                if let Some(p) = pair.as_array() {
                    let k = p[0].as_str().map(unhex).unwrap_or_default();
                    let v = p.get(1).and_then(|x| x.as_str()).map(unhex);
                    out.push((k, v));
                }
            }
        }
        out
    }
    fn get_keys_paged(&self, prefix: &[u8], count: u32, start: Option<&[u8]>) -> Vec<Vec<u8>> {
        let start_s = match start { Some(s) => format!(r#""0x{}""#, hex(s)), None => "null".into() };
        let r = self.call("state_getKeysPaged",
            format!(r#"["0x{}",{},{},"{}"]"#, hex(prefix), count, start_s, self.at));
        r.as_array().map(|a| a.iter().filter_map(|x| x.as_str().map(unhex)).collect()).unwrap_or_default()
    }
}
fn hex(b: &[u8]) -> String { b.iter().map(|x| format!("{:02x}", x)).collect() }
fn unhex(s: &str) -> Vec<u8> {
    let s = s.strip_prefix("0x").unwrap_or(s);
    (0..s.len()).step_by(2).map(|i| u8::from_str_radix(&s[i..i+2], 16).unwrap()).collect()
}

// ---------------- Lazy externalities ----------------
struct Lazy {
    rpc: Rpc,
    base: RefCell<HashMap<Vec<u8>, Option<Vec<u8>>>>, // fetched point values (None = absent on chain)
    known: RefCell<BTreeSet<Vec<u8>>>,                // keys known to exist at `at`
    scanned_to: RefCell<Vec<u8>>,                     // forward-scan high-water mark for iteration
    layers: Vec<HashMap<Vec<u8>, Option<Vec<u8>>>>,   // txn stack; Some=set, None=cleared. layers[0] committed.
}
impl Lazy {
    fn new(url: String, at: String) -> Self {
        Lazy { rpc: Rpc { url, at }, base: RefCell::new(HashMap::new()),
               known: RefCell::new(BTreeSet::new()), scanned_to: RefCell::new(Vec::new()),
               layers: vec![HashMap::new()] }
    }
    fn base_get(&self, key: &[u8]) -> Option<Vec<u8>> {
        if let Some(v) = self.base.borrow().get(key) { return v.clone(); }
        eprintln!("MISS {}", hex(key));
        let v = self.rpc.get_storage(key);
        if v.is_some() { self.known.borrow_mut().insert(key.to_vec()); }
        self.base.borrow_mut().insert(key.to_vec(), v.clone());
        v
    }
    fn effective(&self, key: &[u8]) -> Option<Vec<u8>> {
        for layer in self.layers.iter().rev() {
            if let Some(v) = layer.get(key) { return v.clone(); }
        }
        self.base_get(key)
    }
    fn put(&mut self, key: Vec<u8>, val: Option<Vec<u8>>) {
        self.layers.last_mut().unwrap().insert(key, val);
    }
    // Make sure known-key set covers forward from `key` by one page.
    fn scan_from(&self, key: &[u8]) {
        if !self.scanned_to.borrow().is_empty() && key < self.scanned_to.borrow().as_slice() {
            return;
        }
        let page = self.rpc.get_keys_paged(&[], 512, Some(key));
        if let Some(last) = page.last().cloned() { *self.scanned_to.borrow_mut() = last; }
        else { *self.scanned_to.borrow_mut() = vec![0xff; 48]; }
        // Batch-fetch the page's values (1 request for up to 512 values) to avoid per-key 429s.
        let need: Vec<Vec<u8>> = { let base = self.base.borrow(); page.iter().filter(|k| !base.contains_key(*k)).cloned().collect() };
        let vals = self.rpc.query_values(&need);
        { let mut base = self.base.borrow_mut(); let mut known = self.known.borrow_mut();
          for (k, v) in vals { if v.is_some() { known.insert(k.clone()); } base.insert(k, v); } }
        let mut known = self.known.borrow_mut();
        for k in page { known.insert(k); }
    }
}

impl ExtensionStore for Lazy {
    fn extension_by_type_id(&mut self, _t: TypeId) -> Option<&mut dyn Any> { None }
    fn register_extension_with_type_id(&mut self, _t: TypeId, _e: Box<dyn Extension>) -> Result<(), sp_externalities::Error> { Ok(()) }
    fn deregister_extension_by_type_id(&mut self, _t: TypeId) -> Result<(), sp_externalities::Error> { Ok(()) }
}

impl Externalities for Lazy {
    fn set_offchain_storage(&mut self, _k: &[u8], _v: Option<&[u8]>) {}
    fn storage(&mut self, key: &[u8]) -> Option<Vec<u8>> { self.effective(key) }
    fn storage_hash(&mut self, key: &[u8]) -> Option<Vec<u8>> {
        self.effective(key).map(|v| sp_core::hashing::blake2_256(&v).to_vec())
    }
    fn child_storage_hash(&mut self, _c: &ChildInfo, _k: &[u8]) -> Option<Vec<u8>> { None }
    fn child_storage(&mut self, _c: &ChildInfo, _k: &[u8]) -> Option<Vec<u8>> { None }
    fn set_storage(&mut self, key: Vec<u8>, value: Vec<u8>) { self.put(key, Some(value)); }
    fn set_child_storage(&mut self, _c: &ChildInfo, _k: Vec<u8>, _v: Vec<u8>) {}
    fn clear_storage(&mut self, key: &[u8]) { self.put(key.to_vec(), None); }
    fn clear_child_storage(&mut self, _c: &ChildInfo, _k: &[u8]) {}
    fn exists_storage(&mut self, key: &[u8]) -> bool { self.effective(key).is_some() }
    fn exists_child_storage(&mut self, _c: &ChildInfo, _k: &[u8]) -> bool { false }
    fn next_storage_key(&mut self, key: &[u8]) -> Option<Vec<u8>> {
        self.scan_from(key);
        // candidate from known base keys
        let base_next = self.known.borrow().range(key.to_vec()..)
            .find(|k| k.as_slice() > key).cloned();
        // candidate from overlay sets (keys written this run)
        let mut ov_next: Option<Vec<u8>> = None;
        for layer in &self.layers {
            for (k, v) in layer {
                if v.is_some() && k.as_slice() > key {
                    if ov_next.as_ref().map_or(true, |c| k < c) { ov_next = Some(k.clone()); }
                }
            }
        }
        let mut cand = match (base_next, ov_next) {
            (Some(a), Some(b)) => Some(if a < b { a } else { b }),
            (Some(a), None) => Some(a), (None, Some(b)) => Some(b), (None, None) => None,
        };
        // skip keys cleared in an overlay
        while let Some(c) = cand.clone() {
            if self.effective(&c).is_some() { return Some(c); }
            self.scan_from(&c);
            let bn = self.known.borrow().range(c.clone()..).find(|k| k.as_slice() > &c[..]).cloned();
            cand = bn;
        }
        None
    }
    fn next_child_storage_key(&mut self, _c: &ChildInfo, _k: &[u8]) -> Option<Vec<u8>> { None }
    fn place_storage(&mut self, key: Vec<u8>, value: Option<Vec<u8>>) { self.put(key, value); }
    fn place_child_storage(&mut self, _c: &ChildInfo, _k: Vec<u8>, _v: Option<Vec<u8>>) {}
    fn storage_root(&mut self, _v: StateVersion) -> Vec<u8> { vec![0u8; 32] }
    fn child_storage_root(&mut self, _c: &ChildInfo, _v: StateVersion) -> Vec<u8> { vec![0u8; 32] }
    fn storage_append(&mut self, key: Vec<u8>, value: Vec<u8>) {
        // SCALE Vec append: compact(len)++items. Increment len, append item bytes.
        let cur = self.effective(&key).unwrap_or_default();
        let appended = scale_append(cur, value);
        self.put(key, Some(appended));
    }
    fn storage_start_transaction(&mut self) { self.layers.push(HashMap::new()); }
    fn storage_rollback_transaction(&mut self) -> Result<(), ()> {
        if self.layers.len() <= 1 { return Err(()); }
        self.layers.pop(); Ok(())
    }
    fn storage_commit_transaction(&mut self) -> Result<(), ()> {
        if self.layers.len() <= 1 { return Err(()); }
        let top = self.layers.pop().unwrap();
        self.layers.last_mut().unwrap().extend(top); Ok(())
    }
    fn storage_index_transaction(&mut self, _i: u32, _h: &[u8], _s: u32) {}
    fn storage_renew_transaction_index(&mut self, _i: u32, _h: &[u8]) {}
    fn wipe(&mut self) {}
    fn commit(&mut self) {}
    fn read_write_count(&self) -> (u32, u32, u32, u32) { (0, 0, 0, 0) }
    fn reset_read_write_count(&mut self) {}
    fn get_whitelist(&self) -> Vec<TrackedStorageKey> { vec![] }
    fn set_whitelist(&mut self, _n: Vec<TrackedStorageKey>) {}
    fn proof_size(&self) -> Option<u32> { None }
    fn get_read_and_written_keys(&self) -> Vec<(Vec<u8>, u32, u32, bool)> { vec![] }
    fn clear_prefix(&mut self, prefix: &[u8], _limit: Option<u32>, _cursor: Option<&[u8]>) -> MultiRemovalResults {
        // enumerate all keys under prefix (from the complete seed if present, else paged RPC) + overlay.
        let mut all: BTreeSet<Vec<u8>> = BTreeSet::new();
        let seed_complete = self.scanned_to.borrow().len() >= 64;
        if seed_complete {
            for k in self.known.borrow().range(prefix.to_vec()..) {
                if k.starts_with(prefix) { all.insert(k.clone()); } else { break; }
            }
        } else {
            let mut start: Option<Vec<u8>> = None;
            loop {
                let page = self.rpc.get_keys_paged(prefix, 512, start.as_deref());
                if page.is_empty() { break; }
                start = page.last().cloned();
                let n = page.len();
                for k in page { all.insert(k); }
                if n < 512 { break; }
            }
        }
        for layer in &self.layers {
            for (k, v) in layer { if v.is_some() && k.starts_with(prefix) { all.insert(k.clone()); } }
        }
        let count = all.len() as u32;
        for k in all { self.put(k, None); }
        MultiRemovalResults { maybe_cursor: None, backend: count, unique: count, loops: count }
    }
    fn kill_child_storage(&mut self, _c: &ChildInfo, _l: Option<u32>, _cu: Option<&[u8]>) -> MultiRemovalResults {
        MultiRemovalResults { maybe_cursor: None, backend: 0, unique: 0, loops: 0 }
    }
    fn clear_child_prefix(&mut self, _c: &ChildInfo, _p: &[u8], _l: Option<u32>, _cu: Option<&[u8]>) -> MultiRemovalResults {
        MultiRemovalResults { maybe_cursor: None, backend: 0, unique: 0, loops: 0 }
    }
}

fn scale_append(mut cur: Vec<u8>, item: Vec<u8>) -> Vec<u8> {
    use codec::{Compact, Decode, Encode};
    if cur.is_empty() {
        let mut out = Compact(1u32).encode();
        out.extend(item);
        return out;
    }
    let mut input = &cur[..];
    let len = Compact::<u32>::decode(&mut input).map(|c| c.0).unwrap_or(0);
    let rest_off = cur.len() - input.len();
    let new_prefix = Compact(len + 1).encode();
    let mut out = new_prefix;
    out.extend_from_slice(&cur[rest_off..]);
    out.extend(item);
    let _ = &mut cur;
    out
}

// ---------------- main ----------------
fn main() {
    let a: Vec<String> = std::env::args().collect();
    let rpc_url = a[1].clone();
    let at_hash = a[2].clone();      // block hash of N-1 (hex)
    let sim_block: u32 = a[3].parse().unwrap();

    let mut ext = Lazy::new(rpc_url, at_hash);
    // Optional seed file (fullkeyhex 	 valuehex per line): prefetched known maps, so block_step
    // only lazy-fetches the rest (epoch weights/bonds for the <=2 firing subnets).
    if let Some(seed) = a.get(4) {
        use std::io::BufRead;
        let f = std::fs::File::open(seed).unwrap();
        let mut n = 0;
        for line in std::io::BufReader::new(f).lines() {
            let line = line.unwrap();
            if line.is_empty() { continue; }
            let mut it = line.split('\t');
            let k = unhex(it.next().unwrap());
            let v = it.next().filter(|x| !x.is_empty()).map(unhex);
            if v.is_some() { ext.known.borrow_mut().insert(k.clone()); }
            ext.base.borrow_mut().insert(k, v);
            n += 1;
        }
        eprintln!("seeded {} keys", n);
        // Seed is a full pallet dump: trust it as complete for iteration.
        // Max out the forward-scan high-water mark so scan_from never hits the RPC.
        *ext.scanned_to.borrow_mut() = vec![0xffu8; 64];
    }
    // Optional forecast horizons (comma-separated block counts, e.g. "7200,50400,201600" = 1d,1w,4w).
    let horizons: Vec<u32> = a.get(5)
        .map(|s| s.split(',').filter_map(|x| x.trim().parse().ok()).collect())
        .unwrap_or_default();
    let out = sp_externalities::set_and_run_with_externalities(&mut ext, || {
        use std::collections::BTreeMap;
        frame_system::Pallet::<Runtime>::set_block_number(sim_block);
        pallet_subtensor::Pallet::<Runtime>::block_step().expect("block_step failed");
        let mut rows = Vec::new();
        for (nu, _) in pallet_subtensor::SubnetAlphaOut::<Runtime>::iter() {
            // per-block emission that block_step produced (exact rao)
            let te = u64::from(pallet_subtensor::SubnetTaoInEmission::<Runtime>::get(nu));
            let aie = u64::from(pallet_subtensor::SubnetAlphaInEmission::<Runtime>::get(nu));
            let aoe = u64::from(pallet_subtensor::SubnetAlphaOutEmission::<Runtime>::get(nu));
            let ex = u64::from(pallet_subtensor::SubnetExcessTao::<Runtime>::get(nu));
            // post-step pool state
            let tao = u64::from(pallet_subtensor::SubnetTAO::<Runtime>::get(nu));
            let ai = u64::from(pallet_subtensor::SubnetAlphaIn::<Runtime>::get(nu));
            let ao = u64::from(pallet_subtensor::SubnetAlphaOut::<Runtime>::get(nu));
            let mv = pallet_subtensor::SubnetMovingPrice::<Runtime>::get(nu);
            let mv_bits = mv.to_bits();
            let mv_f = { let x = mv.to_num::<f64>(); if x < 0.0 { 0.0 } else { x } };
            // spot price via the swap pallet's own getter (native, exact)
            let price = pallet_subtensor_swap::Pallet::<Runtime>::current_price(nu);
            let px_bits = price.to_bits();
            let px_f = price.to_num::<f64>();
            let mech = pallet_subtensor::SubnetMechanism::<Runtime>::get(nu);
            let elig = pallet_subtensor::FirstEmissionBlockNumber::<Runtime>::get(nu).is_some()
                && pallet_subtensor::SubtokenEnabled::<Runtime>::get(nu)
                && pallet_subtensor::NetworkRegistrationAllowed::<Runtime>::get(nu);
            rows.push(format!(
                r#"{{"nu":{},"price":{},"moving_price":{},"tao_in":{},"alpha_in":{},"alpha_out":{},"tao_in_emission":{},"alpha_in_emission":{},"alpha_out_emission":{},"chain_buy":{},"mechanism":{},"eligible":{},"raw":{{"te":{},"aie":{},"aoe":{},"ex":{},"mv_bits":{},"px_bits":{}}}}}"#,
                u16::from(nu), px_f, mv_f,
                tao as f64 / 1e9, ai as f64 / 1e9, ao as f64 / 1e9,
                te as f64 / 1e9, aie as f64 / 1e9, aoe as f64 / 1e9, ex as f64 / 1e9,
                mech, elig,
                te, aie, aoe, ex, mv_bits, px_bits));
        }
        // ---- forecast: iterate block_step forward (no trading; the runtime's own evolution) ----
        if horizons.is_empty() { return rows; }
        let max_h = *horizons.iter().max().unwrap();
        // base alpha_out per subnet (post block N)
        let mut base_ao: BTreeMap<u16, u128> = BTreeMap::new();
        for (nu, ao) in pallet_subtensor::SubnetAlphaOut::<Runtime>::iter() {
            base_ao.insert(u16::from(nu), u64::from(ao) as u128);
        }
        // snapshots at each horizon: (nu -> (alpha_out rao, price f64))
        let hset: std::collections::BTreeSet<u32> = horizons.iter().cloned().collect();
        let mut snaps: BTreeMap<u32, BTreeMap<u16, (u128, f64)>> = BTreeMap::new();
        for d in 1..=max_h {
            frame_system::Pallet::<Runtime>::set_block_number(sim_block + d);
            if pallet_subtensor::Pallet::<Runtime>::block_step().is_err() { break; }
            if hset.contains(&d) {
                let mut m: BTreeMap<u16, (u128, f64)> = BTreeMap::new();
                for (nu, ao) in pallet_subtensor::SubnetAlphaOut::<Runtime>::iter() {
                    let nuu = u16::from(nu);
                    let px = pallet_subtensor_swap::Pallet::<Runtime>::current_price(nu).to_num::<f64>();
                    m.insert(nuu, (u64::from(ao) as u128, px));
                }
                snaps.insert(d, m);
            }
        }
        // attach yields to each row by splicing before the closing brace
        let labels = ["1d", "1w", "4w"];
        let sorted_h: Vec<u32> = hset.iter().cloned().collect();
        let mut out2 = Vec::new();
        for row in rows {
            // recover nu from the row prefix {"nu":N,
            let nu: u16 = row[6..].split(',').next().unwrap().trim_end_matches(|c:char| !c.is_ascii_digit()).parse().unwrap_or(0);
            let b = *base_ao.get(&nu).unwrap_or(&0);
            let mut ext_fields = String::new();
            for (i, h) in sorted_h.iter().enumerate() {
                let lbl = labels.get(i).map(|s| s.to_string()).unwrap_or(format!("h{}", h));
                if let Some((ao, px)) = snaps.get(h).and_then(|m| m.get(&nu)) {
                    if b > 0 {
                        let y = (*ao as f64 - b as f64) / b as f64 * 100.0;
                        ext_fields.push_str(&format!(r#","yield_{}pct":{},"price_{}":{}"#, lbl, y, lbl, px));
                    } else {
                        ext_fields.push_str(&format!(r#","yield_{}pct":null,"price_{}":null"#, lbl, lbl));
                    }
                } else {
                    ext_fields.push_str(&format!(r#","yield_{}pct":null,"price_{}":null"#, lbl, lbl));
                }
            }
            // insert ext_fields just before the final '}'
            let cut = row.rfind('}').unwrap();
            out2.push(format!("{}{}{}", &row[..cut], ext_fields, &row[cut..]));
        }
        out2
    });
    println!("[{}]", out.join(","));
    eprintln!("fetched {} base keys", ext.base.borrow().len());
}
