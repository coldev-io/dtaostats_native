//! The alpha_yield_pct read-out (cm C0049 + C0050, the ruled formula). Integers in rao, sums u128.
//!
//! S0 at block B, per netuid n, from the seed of B:
//!   S0 = SubnetAlphaOut[n]
//!        - SubnetProtocolAlpha[n]
//!        - AlphaAssets.AlphaBurned[n]
//!        - PendingOwnerCut[n] - PendingServerEmission[n] - PendingGammaEmission[n]
//!          - PendingValidatorEmission[n] - PendingRootAlphaDivs[n]
//!        - the sum over targets of UnconvertedGammaEmission(n, target)
//! S0 <= 0 gives null with a named reason. An input the seed did not read is a named error, never
//! a silent 0 (an absent ValueQuery key reads as 0).
//!
//! A(h) = the sum of drained_rao over n's drains in blocks (B, B+h], from `run --drain-log`.
//! Pending alpha accrued but not drained by B+h is not in A; root, owner and miner pay are not in
//! A (the drain observer sees PendingValidatorEmission only).
//! alpha_yield_pct = 100 x A / S0, simple, not compounded.

use crate::drain::DrainRow;
use serde_json::{Map, Value};
use sp_io::hashing::{twox_64, twox_128};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Hasher {
    Identity,
    Twox64Concat,
}

/// A per-netuid MAP input of S0 (value: AlphaBalance, a SCALE u64).
#[derive(Clone, Copy, Debug)]
pub struct MapItem {
    pub pallet: &'static str,
    pub item: &'static str,
    pub hasher: Hasher,
}

const fn subtensor(item: &'static str) -> MapItem {
    MapItem { pallet: "SubtensorModule", item, hasher: Hasher::Identity }
}

pub const ALPHA_OUT: MapItem = subtensor("SubnetAlphaOut");

/// The MAP subtrahends of S0, in the order of the formula.
pub const SUBTRAHENDS: &[MapItem] = &[
    subtensor("SubnetProtocolAlpha"),
    MapItem { pallet: "AlphaAssets", item: "AlphaBurned", hasher: Hasher::Twox64Concat },
    subtensor("PendingOwnerCut"),
    subtensor("PendingServerEmission"),
    subtensor("PendingGammaEmission"),
    subtensor("PendingValidatorEmission"),
    subtensor("PendingRootAlphaDivs"),
];

/// The DMAP subtrahend: UnconvertedGammaEmission (source netuid, target netuid), Identity / Identity.
pub const UNCONVERTED_GAMMA: (&str, &str) = ("SubtensorModule", "UnconvertedGammaEmission");

pub fn item_prefix(pallet: &str, item: &str) -> Vec<u8> {
    [twox_128(pallet.as_bytes()).to_vec(), twox_128(item.as_bytes()).to_vec()].concat()
}

impl MapItem {
    pub fn key(&self, netuid: u16) -> Vec<u8> {
        let enc = netuid.to_le_bytes();
        let tail = match self.hasher {
            Hasher::Identity => enc.to_vec(),
            Hasher::Twox64Concat => [twox_64(&enc).to_vec(), enc.to_vec()].concat(),
        };
        [item_prefix(self.pallet, self.item), tail].concat()
    }
}

/// What a seed holds: every key it read (Some(raw) = present, None = read and absent) and the
/// prefixes whose keys it enumerated (the recorder pages every DMAP item of its manifest).
#[derive(Default)]
pub struct SeedView {
    pub kv: BTreeMap<Vec<u8>, Option<Vec<u8>>>,
    pub paged: BTreeSet<Vec<u8>>,
}

impl SeedView {
    /// From a seed's kv (0x-hex key -> 0x-hex value or null) and its manifest of declared items
    /// (decls.txt lines `pallet item kind ...`; a DMAP item's prefix is enumerated, record_seed.py
    /// build_keys + page_all).
    pub fn from_seed(kv: &Map<String, Value>, decls: &str) -> Result<SeedView, String> {
        let unhex = |s: &str| hex::decode(s.strip_prefix("0x").unwrap_or(s)).map_err(|e| format!("hex: {e}"));
        let mut view = SeedView::default();
        for (k, v) in kv {
            let val = match v {
                Value::Null => None,
                Value::String(s) => Some(unhex(s)?),
                other => return Err(format!("kv value not hex or null: {other}")),
            };
            view.kv.insert(unhex(k)?, val);
        }
        for line in decls.lines() {
            let t: Vec<&str> = line.split('#').next().unwrap_or("").split_whitespace().collect();
            if t.len() >= 3 && t[2] == "DMAP" {
                view.paged.insert(item_prefix(t[0], t[1]));
            }
        }
        Ok(view)
    }
}

/// Why S0 cannot be computed from a seed.
#[derive(Debug, PartialEq, Eq)]
pub enum ReadError {
    /// The key of `item` for `netuid` was not read into the seed.
    ItemNotRead { item: &'static str, netuid: u16 },
    /// The DMAP prefix of `item` was not enumerated (not a DMAP of the seed's manifest).
    PrefixNotRead { item: &'static str },
    /// A value that is not a SCALE u64 (8 bytes).
    BadValue { item: &'static str, netuid: u16, len: usize },
    /// A key under the DMAP prefix that is not prefix ++ source (2 bytes) ++ target (2 bytes).
    BadKey { item: &'static str, len: usize },
}

#[derive(Debug, PartialEq, Eq)]
pub enum NullReason {
    /// The subtrahends reach or exceed SubnetAlphaOut, so S0 <= 0.
    S0NotPositive,
}

#[derive(Debug, PartialEq, Eq)]
pub enum S0 {
    Rao(u128),
    Null { reason: NullReason, alpha_out: u128, subtracted: u128 },
}

fn read_map(seed: &SeedView, it: &MapItem, netuid: u16) -> Result<u128, ReadError> {
    match seed.kv.get(&it.key(netuid)) {
        None => Err(ReadError::ItemNotRead { item: it.item, netuid }),
        Some(None) => Ok(0),
        Some(Some(raw)) => <[u8; 8]>::try_from(raw.as_slice())
            .map(|b| u128::from(u64::from_le_bytes(b)))
            .map_err(|_| ReadError::BadValue { item: it.item, netuid, len: raw.len() }),
    }
}

/// The sum over targets of UnconvertedGammaEmission(netuid, target).
pub fn unconverted_gamma_sum(seed: &SeedView, netuid: u16) -> Result<u128, ReadError> {
    let item = UNCONVERTED_GAMMA.1;
    let pfx = item_prefix(UNCONVERTED_GAMMA.0, item);
    if !seed.paged.contains(&pfx) {
        return Err(ReadError::PrefixNotRead { item });
    }
    let src = [pfx, netuid.to_le_bytes().to_vec()].concat();
    let mut sum = 0u128;
    for (k, v) in seed.kv.range(src.clone()..).take_while(|(k, _)| k.starts_with(&src)) {
        if k.len() != src.len() + 2 {
            return Err(ReadError::BadKey { item, len: k.len() });
        }
        sum += match v {
            None => 0,
            Some(raw) => <[u8; 8]>::try_from(raw.as_slice())
                .map(|b| u128::from(u64::from_le_bytes(b)))
                .map_err(|_| ReadError::BadValue { item, netuid, len: raw.len() })?,
        };
    }
    Ok(sum)
}

/// S0 of `netuid` at the seed's block B.
pub fn s0_at_b(seed: &SeedView, netuid: u16) -> Result<S0, ReadError> {
    let alpha_out = read_map(seed, &ALPHA_OUT, netuid)?;
    let mut subtracted = 0u128;
    for it in SUBTRAHENDS {
        subtracted += read_map(seed, it, netuid)?;
    }
    subtracted += unconverted_gamma_sum(seed, netuid)?;
    if subtracted >= alpha_out {
        return Ok(S0::Null { reason: NullReason::S0NotPositive, alpha_out, subtracted });
    }
    Ok(S0::Rao(alpha_out - subtracted))
}

/// A(h): the validator alpha drained to `netuid` in blocks (b, b + h].
pub fn a_over_horizon(drains: &[DrainRow], netuid: u16, b: u32, h: u32) -> u128 {
    let end = u64::from(b) + u64::from(h);
    drains
        .iter()
        .filter(|d| d.netuid == netuid)
        .filter(|d| u64::from(d.block) > u64::from(b))
        .filter(|d| u64::from(d.block) <= end)
        .map(|d| u128::from(d.drained_rao))
        .sum()
}

/// 100 x A / S0, simple, not compounded. S0 must be positive (s0_at_b gives null otherwise).
pub fn alpha_yield_pct(a_rao: u128, s0_rao: u128) -> f64 {
    assert!(s0_rao > 0, "alpha_yield_pct needs S0 > 0");
    100.0 * a_rao as f64 / s0_rao as f64
}

/// The rows of a `run --drain-log` file (header `block,netuid,drained_rao`).
pub fn parse_drain_log(text: &str) -> Result<Vec<DrainRow>, String> {
    let mut lines = text.lines();
    if lines.next() != Some(crate::drain::CSV_HEADER) {
        return Err("drain log header".into());
    }
    lines
        .map(|l| {
            let t: Vec<&str> = l.split(',').collect();
            match t[..] {
                [b, n, d] => Ok(DrainRow {
                    block: b.parse().map_err(|e| format!("block {b}: {e}"))?,
                    netuid: n.parse().map_err(|e| format!("netuid {n}: {e}"))?,
                    drained_rao: d.parse().map_err(|e| format!("drained_rao {d}: {e}"))?,
                }),
                _ => Err(format!("drain log row: {l}")),
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::drain::{Ev, analyze_block, csv_row};

    const N: u16 = 93;

    /// The S0 inputs of netuid 93, written out by hand (rao). Two UnconvertedGammaEmission
    /// targets (93 -> 28 has the shape of pair 3's SN93 -> 28 entry, 539,999,846 rao), plus
    /// entries of other sources that must not count (28 -> 93, and 349 -> 28: 349 = 0x015d shares
    /// its first byte with 93 = 0x005d).
    fn inputs() -> Vec<(Vec<u8>, Option<u64>)> {
        let id = |item: &str, n: u16| [item_prefix("SubtensorModule", item), n.to_le_bytes().to_vec()].concat();
        let uge = |s: u16, t: u16| {
            [item_prefix("SubtensorModule", "UnconvertedGammaEmission"), s.to_le_bytes().to_vec(), t.to_le_bytes().to_vec()]
                .concat()
        };
        let burned = [item_prefix("AlphaAssets", "AlphaBurned"), twox_64(&N.to_le_bytes()).to_vec(), N.to_le_bytes().to_vec()].concat();
        vec![
            (id("SubnetAlphaOut", N), Some(4_515_600_000_000)),
            (id("SubnetProtocolAlpha", N), Some(400_000_000_000)),
            (burned, Some(100_000_000_000)),
            (id("PendingOwnerCut", N), Some(1_000_000_000)),
            (id("PendingServerEmission", N), Some(2_000_000_000)),
            (id("PendingGammaEmission", N), Some(3_000_000_000)),
            (id("PendingValidatorEmission", N), Some(4_000_000_000)),
            (id("PendingRootAlphaDivs", N), Some(5_000_000_000)),
            (uge(93, 28), Some(539_999_846)),
            (uge(93, 64), Some(60_000_154)),
            (uge(28, 93), Some(777_777)),
            (uge(349, 28), Some(888_888)),
        ]
    }

    fn view(entries: &[(Vec<u8>, Option<u64>)], paged: bool) -> SeedView {
        let mut v = SeedView::default();
        for (k, val) in entries {
            v.kv.insert(k.clone(), val.map(|x| x.to_le_bytes().to_vec()));
        }
        if paged {
            v.paged.insert(item_prefix("SubtensorModule", "UnconvertedGammaEmission"));
        }
        v
    }

    fn with(entries: &[(Vec<u8>, Option<u64>)], i: usize, val: Option<u64>) -> Vec<(Vec<u8>, Option<u64>)> {
        let mut e = entries.to_vec();
        e[i].1 = val;
        e
    }

    /// The test vector: S0, A and pct over 2 epochs, the expected numbers written by hand.
    #[test]
    fn test_vector_two_epochs() {
        // S0 = 4,515,600,000,000 - (400,000,000,000 + 100,000,000,000 + 1,000,000,000
        //      + 2,000,000,000 + 3,000,000,000 + 4,000,000,000 + 5,000,000,000
        //      + 539,999,846 + 60,000,154) = 4,515,600,000,000 - 515,600,000,000
        //    = 4,000,000,000,000 rao.
        let s0 = s0_at_b(&view(&inputs(), true), N).unwrap();
        assert_eq!(s0, S0::Rao(4_000_000_000_000));

        // The drain trail (PendingValidatorEmission writes), B = 1000, h = 360:
        //   1000 = B:     0 -> 7,000, drain 7,000            (at B: not in (B, B+h])
        //   1001:         0 -> 1,000,000,000
        //   1180:         1,000,000,000 -> 2,000,000,000, drain 2,000,000,000     (epoch 1)
        //   1181:         0 -> 300,000,000
        //   1200:         netuid 28: 0 -> 55,555, drain 55,555 (another subnet)
        //   1340:         300,000,000 -> 1,000,000,000, drain 1,000,000,000       (epoch 2)
        //   1350:         0 -> 888,888,888 (accrued after the last drain, not drained by B+h)
        //   1361 = B+h+1: 888,888,888 -> 999,999,999, drain 999,999,999 (after B+h)
        let w = |n: u16, old: u64, new: u64| Ev::Write { item: crate::drain::VALIDATOR, netuid: n, old, new, removed: false };
        let m = Ev::PhaseMark;
        let blocks: Vec<(u32, Vec<Ev>, Vec<u16>)> = vec![
            (1000, vec![w(N, 0, 7_000), m.clone(), w(N, 7_000, 0)], vec![N]),
            (1001, vec![w(N, 0, 1_000_000_000), m.clone()], vec![]),
            (1180, vec![w(N, 1_000_000_000, 2_000_000_000), m.clone(), w(N, 2_000_000_000, 0)], vec![N]),
            (1181, vec![w(N, 0, 300_000_000), m.clone()], vec![]),
            (1200, vec![w(28, 0, 55_555), m.clone(), w(28, 55_555, 0)], vec![28]),
            (1340, vec![w(N, 300_000_000, 1_000_000_000), m.clone(), w(N, 1_000_000_000, 0)], vec![N]),
            (1350, vec![w(N, 0, 888_888_888), m.clone()], vec![]),
            (1361, vec![w(N, 888_888_888, 999_999_999), m.clone(), w(N, 999_999_999, 0)], vec![N]),
        ];
        let mut csv = format!("{}\n", crate::drain::CSV_HEADER);
        for (t, evs, stepped) in &blocks {
            let r = analyze_block(*t, evs, stepped);
            assert!(r.errors.is_empty(), "{:?}", r.errors);
            for d in &r.drains {
                csv.push_str(&csv_row(d));
                csv.push('\n');
            }
        }
        let rows = parse_drain_log(&csv).unwrap();
        assert_eq!(rows.len(), 5);
        // A = 2,000,000,000 + 1,000,000,000 = 3,000,000,000 rao.
        let a = a_over_horizon(&rows, N, 1000, 360);
        assert_eq!(a, 3_000_000_000);
        // pct = 100 x 3,000,000,000 / 4,000,000,000,000 = 0.075.
        let pct = alpha_yield_pct(a, 4_000_000_000_000);
        assert!((pct - 0.075).abs() < 1e-15, "pct {pct}");
    }

    #[test]
    fn horizon_edges() {
        // Drains of netuid 5 at B, B+1, B+h, B+h+1: only B+1 and B+h are in (B, B+h].
        let d = |block: u32, drained_rao: u64| DrainRow { block, netuid: 5, drained_rao };
        let rows = [d(1000, 1), d(1001, 10), d(1360, 100), d(1361, 1_000)];
        assert_eq!(a_over_horizon(&rows, 5, 1000, 360), 110);
        assert_eq!(a_over_horizon(&rows, 6, 1000, 360), 0);
    }

    #[test]
    fn refuses_an_item_not_read() {
        // Drop each MAP input in turn: the error names it.
        let all = inputs();
        let names = ["SubnetAlphaOut", "SubnetProtocolAlpha", "AlphaBurned", "PendingOwnerCut", "PendingServerEmission",
            "PendingGammaEmission", "PendingValidatorEmission", "PendingRootAlphaDivs"];
        for (i, name) in names.iter().enumerate() {
            let mut e = all.clone();
            e.remove(i);
            assert_eq!(s0_at_b(&view(&e, true), N), Err(ReadError::ItemNotRead { item: *name, netuid: N }), "{name}");
        }
        // The UnconvertedGammaEmission prefix was not enumerated.
        assert_eq!(
            s0_at_b(&view(&all, false), N),
            Err(ReadError::PrefixNotRead { item: "UnconvertedGammaEmission" })
        );
        // A key read and absent (null) is a real 0: SubnetProtocolAlpha null adds 400,000,000,000.
        assert_eq!(s0_at_b(&view(&with(&all, 1, None), true), N), Ok(S0::Rao(4_400_000_000_000)));
    }

    #[test]
    fn s0_not_positive_is_null() {
        let all = inputs();
        // SubnetAlphaOut = the subtrahends exactly: S0 = 0.
        assert_eq!(
            s0_at_b(&view(&with(&all, 0, Some(515_600_000_000)), true), N),
            Ok(S0::Null { reason: NullReason::S0NotPositive, alpha_out: 515_600_000_000, subtracted: 515_600_000_000 })
        );
        // SubnetAlphaOut below them.
        assert_eq!(
            s0_at_b(&view(&with(&all, 0, Some(1)), true), N),
            Ok(S0::Null { reason: NullReason::S0NotPositive, alpha_out: 1, subtracted: 515_600_000_000 })
        );
    }

    #[test]
    fn keys_match_the_runtime() {
        use node_subtensor_runtime::Runtime;
        use subtensor_runtime_common::NetUid;
        let n = NetUid::from(N);
        let typed = [
            pallet_subtensor::SubnetProtocolAlpha::<Runtime>::hashed_key_for(n),
            pallet_alpha_assets::AlphaBurned::<Runtime>::hashed_key_for(n),
            pallet_subtensor::PendingOwnerCut::<Runtime>::hashed_key_for(n),
            pallet_subtensor::PendingServerEmission::<Runtime>::hashed_key_for(n),
            pallet_subtensor::PendingGammaEmission::<Runtime>::hashed_key_for(n),
            pallet_subtensor::PendingValidatorEmission::<Runtime>::hashed_key_for(n),
            pallet_subtensor::PendingRootAlphaDivs::<Runtime>::hashed_key_for(n),
        ];
        assert_eq!(ALPHA_OUT.key(N), pallet_subtensor::SubnetAlphaOut::<Runtime>::hashed_key_for(n));
        assert_eq!(SUBTRAHENDS.len(), typed.len());
        for (it, k) in SUBTRAHENDS.iter().zip(typed.iter()) {
            assert_eq!(&it.key(N), k, "{}", it.item);
        }
        assert_eq!(
            [item_prefix(UNCONVERTED_GAMMA.0, UNCONVERTED_GAMMA.1), N.to_le_bytes().to_vec(), 28u16.to_le_bytes().to_vec()]
                .concat(),
            pallet_subtensor::UnconvertedGammaEmission::<Runtime>::hashed_key_for(n, NetUid::from(28u16))
        );
        // The test vector's hand-built keys are the runtime's keys too.
        let e = inputs();
        assert_eq!(e[0].0, ALPHA_OUT.key(N));
        for (i, it) in SUBTRAHENDS.iter().enumerate() {
            assert_eq!(e[i + 1].0, it.key(N), "{}", it.item);
        }
    }

    #[test]
    fn view_from_seed_and_manifest() {
        let mut kv = Map::new();
        let k = |b: &[u8]| format!("0x{}", hex::encode(b));
        kv.insert(k(&ALPHA_OUT.key(1)), Value::String(k(&9u64.to_le_bytes())));
        kv.insert(k(&SUBTRAHENDS[0].key(1)), Value::Null);
        let decls = "SubtensorModule SubnetAlphaOut MAP Identity NetUid x\nSubtensorModule UnconvertedGammaEmission DMAP Identity,Identity NetUid,NetUid x\n";
        let v = SeedView::from_seed(&kv, decls).unwrap();
        assert_eq!(v.kv.len(), 2);
        assert_eq!(v.kv.get(&SUBTRAHENDS[0].key(1)), Some(&None));
        assert_eq!(v.paged.len(), 1);
        assert!(v.paged.contains(&item_prefix("SubtensorModule", "UnconvertedGammaEmission")));
        assert_eq!(unconverted_gamma_sum(&v, 1), Ok(0));
        assert!(SeedView::from_seed(&kv, "").unwrap().paged.is_empty());
    }

    #[test]
    fn unconverted_gamma_bad_key_is_refused() {
        // A key under netuid 93 source prefix that is not prefix ++ source ++ target (2 bytes).
        let mut e = inputs();
        let bad = [item_prefix("SubtensorModule", "UnconvertedGammaEmission"), N.to_le_bytes().to_vec(), vec![1, 2, 3]].concat();
        e.push((bad, Some(5)));
        assert_eq!(s0_at_b(&view(&e, true), N), Err(ReadError::BadKey { item: "UnconvertedGammaEmission", len: 37 }));
    }

    #[test]
    #[should_panic(expected = "alpha_yield_pct needs S0 > 0")]
    fn alpha_yield_pct_refuses_a_zero_base() {
        let _ = alpha_yield_pct(1, 0);
    }

    /// The opening pending at B is carried over, not drained at B: the first drain in the horizon
    /// pays it together with the accruals after B (the trail starts at the seed's 4,000,000,000).
    #[test]
    fn opening_pending_carried_over_counts() {
        let s0 = s0_at_b(&view(&inputs(), true), N).unwrap();
        assert_eq!(s0, S0::Rao(4_000_000_000_000));
        let w = |old: u64, new: u64| Ev::Write { item: crate::drain::VALIDATOR, netuid: N, old, new, removed: false };
        let m = Ev::PhaseMark;
        // B = 1000. PendingValidatorEmission[93] at B = 4,000,000,000 (the seed value above).
        //   1001: 4,000,000,000 -> 4,100,000,000
        //   1002: 4,100,000,000 -> 4,200,000,000, drain 4,200,000,000 (the opening 4e9 + 2e8)
        //   1003: 0 -> 100,000,000 (not drained by B + h = 1003)
        let blocks: Vec<(u32, Vec<Ev>, Vec<u16>)> = vec![
            (1001, vec![w(4_000_000_000, 4_100_000_000), m.clone()], vec![]),
            (1002, vec![w(4_100_000_000, 4_200_000_000), m.clone(), w(4_200_000_000, 0)], vec![N]),
            (1003, vec![w(0, 100_000_000), m.clone()], vec![]),
        ];
        let mut rows = Vec::new();
        for (t, evs, stepped) in &blocks {
            let r = analyze_block(*t, evs, stepped);
            assert!(r.errors.is_empty(), "{:?}", r.errors);
            rows.extend(r.drains);
        }
        // A = 4,200,000,000 rao; pct = 100 x 4.2e9 / 4e12 = 0.105.
        let a = a_over_horizon(&rows, N, 1000, 3);
        assert_eq!(a, 4_200_000_000);
        assert!((alpha_yield_pct(a, 4_000_000_000_000) - 0.105).abs() < 1e-15);
    }
}
