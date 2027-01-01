//! `SnapshotId`-keyed, byte-budgeted LRU of frozen `Arc<SemIR>` snapshots
//! (`docs/ARCHITECTURE_SPEC_V1.md` §3.2).
//!
//! A resident MCP / CLI session calling `inspect → lint → sim → render → diff`
//! on the same source parses and freezes it once. Contract:
//!
//! * the key is [`SnapshotId::compute`]`(raw_bytes, dialect, LoadOpts)`;
//! * only successful `load → freeze` results are inserted: any `Err`
//!   (notably `BUDGET_EXCEEDED` from a small request budget) is returned
//!   without touching the cache, so a later call with a larger budget retries;
//! * a hit still charges a fixed light read cost to the caller's `FuelBudget`,
//!   so a large cached project cannot bypass the request budget;
//! * entries are charged an estimated resident size and evicted least recently
//!   used first until the total fits `max_bytes`; an entry larger than the whole
//!   budget is returned but never cached.
//!
//! All bookkeeping uses `BTreeMap` (deterministic, no unordered `HashMap`).

use crate::load::{load_project_with_budget, LoadOpts, LoadSource};
use plc_ir::{freeze, FreezeOpts, FuelBudget, PlcError, SemIR, SnapshotId};
use std::collections::BTreeMap;
use std::sync::Arc;

/// Fixed step cost charged to the caller's budget on a cache hit.
pub const CACHE_HIT_STEPS: u64 = 1;

/// Default cache budget: 64 MiB of estimated resident snapshot size.
pub const DEFAULT_CACHE_BYTES: usize = 64 * 1024 * 1024;

#[derive(Debug, Clone)]
struct Entry {
    sem: Arc<SemIR>,
    bytes: usize,
    tick: u64,
}

/// Hit / miss / eviction counters.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct CacheStats {
    pub hits: u64,
    pub misses: u64,
    pub evictions: u64,
    /// Successful loads too large to be cached at all.
    pub oversized: u64,
}

/// Byte-budgeted LRU of frozen snapshots keyed by [`SnapshotId`].
#[derive(Debug, Clone)]
pub struct SemIrCache {
    max_bytes: usize,
    used_bytes: usize,
    tick: u64,
    entries: BTreeMap<SnapshotId, Entry>,
    /// `tick -> key`, oldest first (ticks are unique and strictly increasing).
    lru: BTreeMap<u64, SnapshotId>,
    stats: CacheStats,
}

impl Default for SemIrCache {
    fn default() -> Self {
        Self::new(DEFAULT_CACHE_BYTES)
    }
}

impl SemIrCache {
    /// Empty cache holding at most `max_bytes` of estimated snapshot size
    /// (`0` disables caching; every call then loads and freezes afresh).
    pub fn new(max_bytes: usize) -> Self {
        Self {
            max_bytes,
            used_bytes: 0,
            tick: 0,
            entries: BTreeMap::new(),
            lru: BTreeMap::new(),
            stats: CacheStats::default(),
        }
    }

    pub fn max_bytes(&self) -> usize {
        self.max_bytes
    }

    pub fn used_bytes(&self) -> usize {
        self.used_bytes
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn stats(&self) -> CacheStats {
        self.stats
    }

    pub fn contains(&self, id: &SnapshotId) -> bool {
        self.entries.contains_key(id)
    }

    /// Cached snapshot ids, least recently used first.
    pub fn keys_lru(&self) -> Vec<SnapshotId> {
        self.lru.values().copied().collect()
    }

    pub fn clear(&mut self) {
        self.entries.clear();
        self.lru.clear();
        self.used_bytes = 0;
    }

    /// The cache key `raw_bytes` would get under `opts`.
    pub fn snapshot_id(raw_bytes: &[u8], opts: &LoadOpts) -> Result<SnapshotId, PlcError> {
        opts.snapshot_id(raw_bytes)
    }

    /// Load (`plc_io::load::load_project`) and `freeze` `raw_bytes`, or return the
    /// cached snapshot. Errors are never cached.
    pub fn load_and_freeze(
        &mut self,
        raw_bytes: &[u8],
        opts: &LoadOpts,
        budget: &mut FuelBudget,
    ) -> Result<Arc<SemIR>, PlcError> {
        let id = opts.snapshot_id(raw_bytes)?;
        if self.entries.contains_key(&id) {
            budget.consume(CACHE_HIT_STEPS, "SemIrCache hit")?;
            if let Some(sem) = self.touch(id) {
                self.stats.hits = self.stats.hits.saturating_add(1);
                return Ok(sem);
            }
        }
        self.stats.misses = self.stats.misses.saturating_add(1);
        let proj = load_project_with_budget(LoadSource::bytes(raw_bytes), opts, budget)?;
        let freeze_opts = FreezeOpts {
            ledger_mode: opts.ledger_mode(),
        };
        let sem = Arc::new(freeze(&proj, &freeze_opts, budget)?);
        let bytes = estimate_bytes(raw_bytes.len(), &sem);
        self.insert(id, Arc::clone(&sem), bytes);
        Ok(sem)
    }

    /// Cached snapshot for `id` (marks it most recently used), without loading.
    pub fn get(&mut self, id: &SnapshotId) -> Option<Arc<SemIR>> {
        self.touch(*id)
    }

    fn next_tick(&mut self) -> u64 {
        self.tick = self.tick.saturating_add(1);
        self.tick
    }

    /// Mark `id` most recently used; `None` when it is not cached.
    fn touch(&mut self, id: SnapshotId) -> Option<Arc<SemIR>> {
        if !self.entries.contains_key(&id) {
            return None;
        }
        let tick = self.next_tick();
        let e = self.entries.get_mut(&id)?;
        self.lru.remove(&e.tick);
        e.tick = tick;
        self.lru.insert(tick, id);
        Some(Arc::clone(&e.sem))
    }

    fn insert(&mut self, id: SnapshotId, sem: Arc<SemIR>, bytes: usize) {
        if bytes > self.max_bytes {
            self.stats.oversized = self.stats.oversized.saturating_add(1);
            return;
        }
        while self.used_bytes.saturating_add(bytes) > self.max_bytes {
            if !self.evict_oldest() {
                break;
            }
        }
        let tick = self.next_tick();
        self.used_bytes = self.used_bytes.saturating_add(bytes);
        self.lru.insert(tick, id);
        self.entries.insert(id, Entry { sem, bytes, tick });
    }

    fn evict_oldest(&mut self) -> bool {
        let Some((&tick, &id)) = self.lru.iter().next() else {
            return false;
        };
        self.lru.remove(&tick);
        if let Some(e) = self.entries.remove(&id) {
            self.used_bytes = self.used_bytes.saturating_sub(e.bytes);
        }
        self.stats.evictions = self.stats.evictions.saturating_add(1);
        true
    }
}

/// Estimated resident size of a frozen snapshot: source length (kept as the
/// lower bound) plus a per-item estimate of the normalized symbol tables and
/// bodies (`serde_json` length of each POU body).
pub fn estimate_bytes(source_len: usize, sem: &SemIR) -> usize {
    const BASE: usize = 512;
    const PER_TAG: usize = 96;
    const PER_POU: usize = 256;
    let mut total = BASE.saturating_add(sem.name().len());
    for t in sem.globals() {
        total = total
            .saturating_add(PER_TAG)
            .saturating_add(t.name.len().saturating_mul(2))
            .saturating_add(t.data_type.len());
    }
    for p in sem.pous() {
        let body = serde_json::to_vec(p.body()).map_or(0, |v| v.len());
        total = total
            .saturating_add(PER_POU)
            .saturating_add(p.name().len().saturating_mul(2))
            .saturating_add(body);
        for t in p.locals() {
            total = total
                .saturating_add(PER_TAG)
                .saturating_add(t.name.len().saturating_mul(2))
                .saturating_add(t.data_type.len());
        }
    }
    total.max(source_len)
}

#[cfg(test)]
mod tests {
    use super::*;
    use plc_ir::{DialectProfile, PlcErrorCode};

    fn st(n: usize) -> Vec<u8> {
        format!("PROGRAM P{n}\nVAR x : BOOL; END_VAR\nx := NOT x;\nEND_PROGRAM\n").into_bytes()
    }

    fn entry_size(src: &[u8]) -> usize {
        let mut probe = SemIrCache::new(usize::MAX);
        let mut b = FuelBudget::default();
        assert!(probe
            .load_and_freeze(src, &LoadOpts::default(), &mut b)
            .is_ok());
        probe.used_bytes()
    }

    #[test]
    fn hit_reuses_the_same_arc_and_charges_a_light_cost() {
        let mut cache = SemIrCache::default();
        let src = st(1);
        let opts = LoadOpts::default();
        let mut b = FuelBudget::default();
        let first = cache.load_and_freeze(&src, &opts, &mut b);
        let first = first.unwrap_or_else(|e| panic!("{e}"));
        let after_miss = b.remaining_steps;
        let second = cache
            .load_and_freeze(&src, &opts, &mut b)
            .unwrap_or_else(|e| panic!("{e}"));
        assert!(Arc::ptr_eq(&first, &second));
        assert_eq!(b.remaining_steps, after_miss - CACHE_HIT_STEPS);
        assert_eq!(cache.stats().hits, 1);
        assert_eq!(cache.stats().misses, 1);
        assert_eq!(cache.len(), 1);
        let id = SemIrCache::snapshot_id(&src, &opts).unwrap_or_else(|e| panic!("{e}"));
        assert!(cache.contains(&id));
        assert!(matches!(cache.get(&id), Some(ref s) if Arc::ptr_eq(s, &first)));

        // A hit with an exhausted budget is refused but keeps the entry.
        let mut empty = FuelBudget::new(0, 8, usize::MAX);
        let err = cache.load_and_freeze(&src, &opts, &mut empty).err();
        assert!(matches!(err, Some(ref e) if e.code == PlcErrorCode::BudgetExceeded));
        assert!(cache.contains(&id));

        // Different options are a different snapshot.
        let s7 = LoadOpts {
            dialect: Some(DialectProfile::SiemensS7),
            ..LoadOpts::default()
        };
        let other = cache
            .load_and_freeze(&src, &s7, &mut b)
            .unwrap_or_else(|e| panic!("{e}"));
        assert!(!Arc::ptr_eq(&first, &other));
        assert_eq!(other.dialect(), DialectProfile::SiemensS7);
        assert_eq!(cache.len(), 2);
    }

    #[test]
    fn byte_budget_evicts_least_recently_used() {
        let (a, b_src, c) = (st(1), st(2), st(3));
        let size = entry_size(&a);
        assert_eq!(size, entry_size(&b_src));
        // Room for exactly two entries.
        let mut cache = SemIrCache::new(size * 2 + size / 2);
        let opts = LoadOpts::default();
        let mut b = FuelBudget::default();
        let id = |s: &[u8]| SemIrCache::snapshot_id(s, &opts).unwrap_or_else(|e| panic!("{e}"));
        for s in [&a, &b_src] {
            assert!(cache.load_and_freeze(s, &opts, &mut b).is_ok());
        }
        assert_eq!(cache.keys_lru(), vec![id(&a), id(&b_src)]);
        // Touch `a`: `b` becomes the LRU victim.
        assert!(cache.load_and_freeze(&a, &opts, &mut b).is_ok());
        assert!(cache.load_and_freeze(&c, &opts, &mut b).is_ok());
        assert!(cache.contains(&id(&a)) && cache.contains(&id(&c)));
        assert!(!cache.contains(&id(&b_src)));
        assert_eq!(cache.stats().evictions, 1);
        assert!(cache.used_bytes() <= cache.max_bytes());
        assert_eq!(cache.used_bytes(), size * 2);
        cache.clear();
        assert!(cache.is_empty() && cache.used_bytes() == 0);
    }

    #[test]
    fn oversized_or_disabled_cache_never_stores() {
        let src = st(7);
        let mut cache = SemIrCache::new(0);
        let mut b = FuelBudget::default();
        let x = cache.load_and_freeze(&src, &LoadOpts::default(), &mut b);
        let y = cache.load_and_freeze(&src, &LoadOpts::default(), &mut b);
        assert!(matches!((x, y), (Ok(ref x), Ok(ref y)) if !Arc::ptr_eq(x, y)));
        assert!(cache.is_empty());
        assert_eq!(cache.stats().oversized, 2);
        assert_eq!(cache.stats().misses, 2);
    }

    #[test]
    fn budget_exceeded_never_poisons_the_cache() {
        let src = st(9);
        let opts = LoadOpts::default();
        let mut cache = SemIrCache::default();
        // Steps needed by the load alone: a budget that covers loading but not
        // freezing fails inside `freeze`, after the project was parsed.
        let mut probe = FuelBudget::default();
        let start = probe.remaining_steps;
        assert!(crate::load::load_project_with_budget(src.as_slice(), &opts, &mut probe).is_ok());
        let load_cost = start - probe.remaining_steps;
        for steps in [0u64, 2, load_cost, load_cost + 1] {
            let mut small = FuelBudget::new(steps, 64, usize::MAX);
            let err = cache.load_and_freeze(&src, &opts, &mut small).err();
            assert!(matches!(err, Some(ref e) if e.code == PlcErrorCode::BudgetExceeded));
            assert!(cache.is_empty(), "failed load must not be cached");
            assert_eq!(cache.used_bytes(), 0);
        }
        let mut big = FuelBudget::default();
        let ok = cache.load_and_freeze(&src, &opts, &mut big);
        assert!(ok.is_ok());
        assert_eq!(cache.len(), 1);
        assert_eq!(cache.stats().hits, 0);

        // Other errors (strict refusal) are not cached either.
        let lossy = include_bytes!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../tests/fixtures/simatic_lad_v5.xml"
        ));
        let strict = LoadOpts {
            strict_lossy: true,
            ..LoadOpts::default()
        };
        let err = cache.load_and_freeze(lossy, &strict, &mut big).err();
        assert!(matches!(err, Some(ref e) if e.code == PlcErrorCode::LossyRefused));
        assert_eq!(cache.len(), 1);
    }

    #[test]
    fn estimate_is_at_least_the_source_length() {
        let src = st(1);
        let mut b = FuelBudget::default();
        let mut cache = SemIrCache::new(usize::MAX);
        let sem = cache
            .load_and_freeze(&src, &LoadOpts::default(), &mut b)
            .unwrap_or_else(|e| panic!("{e}"));
        assert!(estimate_bytes(src.len(), &sem) >= src.len());
        assert!(estimate_bytes(10_000_000, &sem) == 10_000_000);
    }
}
