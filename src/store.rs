//! The chain state of one block, read from the node as the runtime asks for it.
//!
//! The runtime only says which key it wants, one at a time. Fetching each key with
//! its own request would take minutes per block, so reads are grouped:
//!
//! - `prefetch` loads a known set of keys in one request: the keys the previous
//!   block or run read, which are nearly always the keys the next one reads.
//! - On a miss, the storage item the key belongs to (its first 32 bytes: pallet
//!   and item hash) is listed. An item with at most `whole_item_limit` keys is
//!   loaded whole, so one miss serves every later read of that item. A bigger item
//!   (per-account maps) is read key by key, and iterated a page of keys and values
//!   at a time.
//! - Listings also answer `next_key`, which the runtime uses to iterate a map.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use crate::ext::FastMap;
use std::ops::Bound;

use crate::rpc::{Node, Result};

/// Length of a storage item's prefix: twox128(pallet) ++ twox128(item).
pub const ITEM_PREFIX: usize = 32;

const PAGE: u32 = 1000;

/// What reading one block's state took, for the logs.
#[derive(Clone, Copy, Debug, Default)]
pub struct StoreStats {
    pub values: u64,
    pub listed: u64,
    pub single_reads: u64,
    pub whole_items: u64,
}

#[derive(Clone)]
enum Listing {
    /// Every key of the item, sorted.
    Complete(BTreeSet<Vec<u8>>),
    /// A big item: the keys listed so far, and the stretches of it known to be listed
    /// completely, as start (exclusive) -> end (inclusive; `None` = the end of the item).
    Partial { keys: BTreeSet<Vec<u8>>, covered: BTreeMap<Vec<u8>, Option<Vec<u8>>> },
}

impl Listing {
    fn partial() -> Listing {
        Listing::Partial { keys: BTreeSet::new(), covered: BTreeMap::new() }
    }

    /// For a key in a listed stretch: `Some(next key in the item after it, if any)`.
    fn next_after(&self, key: &[u8]) -> Option<Option<Vec<u8>>> {
        let after = (Bound::Excluded(key), Bound::Unbounded);
        match self {
            Listing::Complete(keys) => Some(keys.range::<[u8], _>(after).next().cloned()),
            Listing::Partial { keys, covered } => {
                let (_, end) = covered.range::<[u8], _>((Bound::Unbounded, Bound::Included(key))).next_back()?;
                if end.as_deref().is_some_and(|e| key >= e) {
                    return None;
                }
                Some(keys.range::<[u8], _>(after).next().filter(|k| end.as_deref().is_none_or(|e| k.as_slice() <= e)).cloned())
            }
        }
    }

    /// Whether the listing proves `key` absent.
    fn lacks(&self, key: &[u8]) -> bool {
        match self {
            Listing::Complete(keys) => !keys.contains(key),
            Listing::Partial { keys, covered } => {
                !keys.contains(key)
                    && covered
                        .range::<[u8], _>((Bound::Unbounded, Bound::Excluded(key)))
                        .next_back()
                        .is_some_and(|(_, end)| end.as_deref().is_none_or(|e| key <= e))
            }
        }
    }
}

pub struct Store {
    pub node: Node,
    /// Hash of the block whose state this is.
    pub at: String,
    values: FastMap<Vec<u8>, Option<Vec<u8>>>,
    listings: HashMap<Vec<u8>, Listing>,
    /// Item prefixes known to be too big to load whole, kept from block to block.
    pub big_items: HashSet<Vec<u8>>,
    pub whole_item_limit: usize,
    pub stats: StoreStats,
}

pub fn item_prefix(key: &[u8]) -> &[u8] {
    &key[..key.len().min(ITEM_PREFIX)]
}

impl Store {
    pub fn new(node: Node, at: String, whole_item_limit: usize) -> Store {
        Store {
            node,
            at,
            values: FastMap::default(),
            listings: HashMap::new(),
            big_items: HashSet::new(),
            whole_item_limit,
            stats: StoreStats::default(),
        }
    }

    /// Start over at another block, keeping the connection and what is known about item sizes.
    pub fn moved_to(self, at: String) -> Store {
        Store { values: FastMap::default(), listings: HashMap::new(), stats: StoreStats::default(), at, ..self }
    }

    /// A copy of everything read so far, with a connection of its own: a second run on the
    /// same block's state starts from it instead of reading the state again.
    pub fn fork(&self) -> Result<Store> {
        let mut node = Node::new(self.node.url())?;
        node.min_interval = self.node.min_interval;
        Ok(Store {
            node,
            at: self.at.clone(),
            values: self.values.clone(),
            listings: self.listings.clone(),
            big_items: self.big_items.clone(),
            whole_item_limit: self.whole_item_limit,
            stats: StoreStats::default(),
        })
    }

    /// Take in what a fork of this store read, so the next block prefetches the keys of both.
    pub fn absorb(&mut self, other: Store) {
        for (key, value) in other.values {
            self.values.entry(key).or_insert(value);
        }
        self.big_items.extend(other.big_items);
    }

    /// Every key read so far, to prefetch at the next block.
    pub fn read_keys(&self) -> Vec<Vec<u8>> {
        self.values.keys().cloned().collect()
    }

    /// Load the values of `keys` that are not loaded yet, in one request.
    pub fn prefetch(&mut self, keys: impl IntoIterator<Item = Vec<u8>>) -> Result<()> {
        let missing: Vec<Vec<u8>> = keys.into_iter().filter(|k| !self.values.contains_key(k)).collect();
        if missing.is_empty() {
            return Ok(());
        }
        let found = self.node.values(&missing, &self.at)?;
        self.stats.values += missing.len() as u64;
        for (key, value) in missing.into_iter().zip(found) {
            self.values.insert(key, value);
        }
        Ok(())
    }

    /// The value of `key` in this block's state.
    pub fn get(&mut self, key: &[u8]) -> Option<Vec<u8>> {
        if let Some(v) = self.values.get(key) {
            return v.clone();
        }
        let prefix = item_prefix(key).to_vec();
        if !self.listings.contains_key(&prefix) {
            self.or_fail(|s| s.load_whole(&prefix));
            if let Some(v) = self.values.get(key) {
                return v.clone();
            }
        }
        if self.listings.get(&prefix).is_some_and(|l| l.lacks(key)) {
            return None;
        }
        self.stats.single_reads += 1;
        let value = self.or_fail(|s| Ok(s.node.values(&[key.to_vec()], &s.at)?.remove(0)));
        self.stats.values += 1;
        self.values.insert(key.to_vec(), value.clone());
        value
    }

    /// The first key after `key` in this block's state, within `key`'s storage item.
    pub fn next_key(&mut self, key: &[u8]) -> Option<Vec<u8>> {
        let prefix = item_prefix(key).to_vec();
        if !self.listings.contains_key(&prefix) {
            self.or_fail(|s| s.load_whole(&prefix));
        }
        if let Some(answer) = self.listings.get(&prefix).and_then(|l| l.next_after(key)) {
            return answer.filter(|k| k.starts_with(&prefix));
        }
        // a big item, past what is listed: list the next page and load its values
        let page = self.or_fail(|s| s.node.keys_page(&prefix, PAGE, Some(key), &s.at));
        self.or_fail(|s| s.prefetch(page.iter().cloned()));
        self.stats.listed += page.len() as u64;
        let end = if page.len() < PAGE as usize { None } else { page.last().cloned() };
        if let Some(Listing::Partial { keys, covered }) = self.listings.get_mut(&prefix) {
            keys.extend(page);
            covered.insert(key.to_vec(), end);
        }
        self.listings.get(&prefix).and_then(|l| l.next_after(key)).flatten().filter(|k| k.starts_with(&prefix))
    }

    /// List the item under `prefix`; when it is small enough, load all its values.
    fn load_whole(&mut self, prefix: &[u8]) -> Result<()> {
        let started = std::time::Instant::now();
        if prefix.len() == ITEM_PREFIX && self.looks_big(prefix)? {
            log::debug!("item {} looks bigger than {} keys: read key by key", hex::encode(prefix), self.whole_item_limit);
            self.big_items.insert(prefix.to_vec());
            self.listings.insert(prefix.to_vec(), Listing::partial());
            return Ok(());
        }
        if self.big_items.contains(prefix) {
            self.listings.insert(prefix.to_vec(), Listing::partial());
            return Ok(());
        }
        let mut keys: Vec<Vec<u8>> = Vec::new();
        let mut start: Option<Vec<u8>> = None;
        loop {
            let page = self.node.keys_page(prefix, PAGE, start.as_deref(), &self.at)?;
            let full = page.len() == PAGE as usize;
            start = page.last().cloned();
            keys.extend(page);
            if keys.len() > self.whole_item_limit {
                log::debug!("item {} has more than {} keys: read key by key ({:.1}s)", hex::encode(prefix), self.whole_item_limit, started.elapsed().as_secs_f64());
                self.big_items.insert(prefix.to_vec());
                self.listings.insert(prefix.to_vec(), Listing::partial());
                self.stats.listed += keys.len() as u64;
                return Ok(());
            }
            if !full {
                break;
            }
        }
        self.stats.listed += keys.len() as u64;
        self.stats.whole_items += 1;
        self.prefetch(keys.iter().cloned())?;
        log::debug!("item {} loaded whole: {} keys in {:.1}s", hex::encode(prefix), keys.len(), started.elapsed().as_secs_f64());
        self.listings.insert(prefix.to_vec(), Listing::Complete(keys.into_iter().collect()));
        Ok(())
    }

    /// Whether an item has more keys than `whole_item_limit`, from one page: keys are
    /// spread evenly over their first hashed byte, so the keys starting with byte 0 are
    /// about 1/256 of all (maps keyed by a plain subnet number are small anyway).
    fn looks_big(&mut self, prefix: &[u8]) -> Result<bool> {
        let mut sample = prefix.to_vec();
        sample.push(0);
        let page = self.node.keys_page(&sample, PAGE, None, &self.at)?;
        Ok(page.len() == PAGE as usize || page.len() * 256 > self.whole_item_limit)
    }

    /// The runtime cannot handle a failed read, so a node that stays unreachable through the
    /// retries ends the computation; the caller starts again with the next block.
    fn or_fail<T>(&mut self, f: impl FnOnce(&mut Store) -> Result<T>) -> T {
        match f(self) {
            Ok(v) => v,
            Err(e) => std::panic::panic_any(NodeUnavailable(e.0)),
        }
    }
}

/// Raised (as a panic payload) when a read from the node fails inside the runtime.
#[derive(Debug)]
pub struct NodeUnavailable(pub String);

#[cfg(test)]
mod tests {
    use super::*;

    fn k(b: u8) -> Vec<u8> {
        vec![b]
    }

    #[test]
    fn partial_listing_answers_only_inside_listed_stretches() {
        let mut covered = BTreeMap::new();
        covered.insert(k(10), Some(k(20))); // keys in (10, 20] are all known
        let listing = Listing::Partial { keys: [k(12), k(15), k(20)].into_iter().collect(), covered };
        assert_eq!(listing.next_after(&k(10)), Some(Some(k(12))));
        assert_eq!(listing.next_after(&k(15)), Some(Some(k(20))));
        assert_eq!(listing.next_after(&k(20)), None); // past the stretch: ask the node
        assert_eq!(listing.next_after(&k(5)), None);
        assert!(listing.lacks(&k(13)));
        assert!(!listing.lacks(&k(15)));
        assert!(!listing.lacks(&k(25))); // unknown, not absent
    }

    #[test]
    fn listing_to_the_end_of_the_item() {
        let mut covered = BTreeMap::new();
        covered.insert(k(30), None);
        let listing = Listing::Partial { keys: [k(31)].into_iter().collect(), covered };
        assert_eq!(listing.next_after(&k(31)), Some(None));
        assert!(listing.lacks(&k(40)));
    }
}
