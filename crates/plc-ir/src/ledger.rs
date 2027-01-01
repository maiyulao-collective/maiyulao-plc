//! `LossyLedger` (mutually exclusive three-bucket conservation), `FuelBudget`
//! step metering and content-addressed `SnapshotId` (§3.2 / §3.5).

use crate::dialect::DialectProfile;
use crate::errors::{PlcError, PlcErrorCode};
use crate::sha256;
use crate::Severity;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::fmt;

/// Kind of a non-exact conversion outcome.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum LossyKind {
    /// Converted, but with a dialect semantic deviation (e.g. Logix `TON.TT -> IN AND NOT Q`).
    CoercedWithWarning,
    /// Not converted, dropped.
    Dropped,
}

/// One degraded or dropped source item.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize, JsonSchema)]
pub struct DegradedEntry {
    pub kind: LossyKind,
    pub code: PlcErrorCode,
    pub path: String,
    pub reason: String,
    pub severity: Severity,
}

/// Conversion strictness.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum LedgerMode {
    /// Any `Warning` / `Error` degraded entry is refused with `LOSSY_REFUSED`.
    Strict,
    #[default]
    Permissive,
}

/// Mutually exclusive three-bucket ledger:
/// `exact_preserved + unknown_bagged + degraded_or_dropped.len() == source_items_total`.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize, JsonSchema)]
pub struct LossyLedger {
    pub source_items_total: usize,
    pub exact_preserved: usize,
    pub unknown_bagged: usize,
    pub degraded_or_dropped: Vec<DegradedEntry>,
}

impl LossyLedger {
    pub fn new() -> Self {
        Self::default()
    }

    /// One source item preserved exactly.
    pub fn record_exact(&mut self) {
        self.exact_preserved = self.exact_preserved.saturating_add(1);
        self.source_items_total = self.source_items_total.saturating_add(1);
    }

    /// One vendor-private source item copied verbatim into an `UnknownAttrBag`.
    pub fn record_bagged(&mut self) {
        self.unknown_bagged = self.unknown_bagged.saturating_add(1);
        self.source_items_total = self.source_items_total.saturating_add(1);
    }

    /// One source item degraded (`CoercedWithWarning`) or dropped.
    pub fn record_degraded(&mut self, entry: DegradedEntry) {
        self.degraded_or_dropped.push(entry);
        self.source_items_total = self.source_items_total.saturating_add(1);
    }

    /// Convenience for [`LossyLedger::record_degraded`].
    pub fn record(
        &mut self,
        kind: LossyKind,
        code: PlcErrorCode,
        severity: Severity,
        path: impl Into<String>,
        reason: impl Into<String>,
    ) {
        self.record_degraded(DegradedEntry {
            kind,
            code,
            path: path.into(),
            reason: reason.into(),
            severity,
        });
    }

    /// Whether the three buckets exactly account for every source item.
    pub fn is_conserved(&self) -> bool {
        self.exact_preserved
            .checked_add(self.unknown_bagged)
            .and_then(|s| s.checked_add(self.degraded_or_dropped.len()))
            == Some(self.source_items_total)
    }

    /// `VERIFY_FAILED` when the conservation invariant is broken (fake losslessness).
    pub fn check_conservation(&self) -> Result<(), PlcError> {
        if self.is_conserved() {
            Ok(())
        } else {
            Err(PlcError::verify_failed(format!(
                "LossyLedger not conserved: exact_preserved({}) + unknown_bagged({}) + degraded_or_dropped({}) != source_items_total({})",
                self.exact_preserved,
                self.unknown_bagged,
                self.degraded_or_dropped.len(),
                self.source_items_total
            )))
        }
    }

    /// Conservation check, then the `Strict` policy (`LOSSY_REFUSED` on any `Warning` / `Error` entry).
    pub fn enforce(&self, mode: LedgerMode) -> Result<(), PlcError> {
        self.check_conservation()?;
        if mode == LedgerMode::Strict {
            if let Some(e) = self
                .sorted_entries()
                .into_iter()
                .find(|e| e.severity >= Severity::Warning)
            {
                return Err(PlcError::lossy_refused(format!(
                    "strict mode refuses lossy item ({:?} {}): {}",
                    e.kind, e.code, e.reason
                ))
                .with_path(e.path.clone()));
            }
        }
        Ok(())
    }

    /// No degraded / dropped items.
    pub fn is_lossless(&self) -> bool {
        self.degraded_or_dropped.is_empty()
    }

    /// Fold `other` into `self` (all buckets added, saturating).
    pub fn merge(&mut self, other: &LossyLedger) {
        self.source_items_total = self
            .source_items_total
            .saturating_add(other.source_items_total);
        self.exact_preserved = self.exact_preserved.saturating_add(other.exact_preserved);
        self.unknown_bagged = self.unknown_bagged.saturating_add(other.unknown_bagged);
        self.degraded_or_dropped
            .extend(other.degraded_or_dropped.iter().cloned());
    }

    /// Entries in deterministic order (path, code, kind, severity, reason) for text output.
    pub fn sorted_entries(&self) -> Vec<&DegradedEntry> {
        let mut v: Vec<&DegradedEntry> = self.degraded_or_dropped.iter().collect();
        v.sort_by(|a, b| {
            (&a.path, a.code, a.kind, a.severity, &a.reason)
                .cmp(&(&b.path, b.code, b.kind, b.severity, &b.reason))
        });
        v
    }
}

/// Step / depth / byte metering carried as `&mut FuelBudget` by every expansion,
/// traversal, recursion and simulation entry point.
///
/// * `remaining_steps`: steps left; each unit of work consumes some;
/// * `max_depth`: deepest allowed recursion level;
/// * `max_bytes`: remaining byte quota for allocations driven by untrusted input.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct FuelBudget {
    pub remaining_steps: u64,
    pub max_depth: usize,
    pub max_bytes: usize,
}

impl Default for FuelBudget {
    fn default() -> Self {
        Self::new(10_000_000, 512, 256 * 1024 * 1024)
    }
}

impl FuelBudget {
    pub fn new(remaining_steps: u64, max_depth: usize, max_bytes: usize) -> Self {
        Self {
            remaining_steps,
            max_depth,
            max_bytes,
        }
    }

    /// Consume `steps`; never underflows. On exhaustion the budget is drained to
    /// zero and `BUDGET_EXCEEDED` is returned.
    pub fn consume(&mut self, steps: u64, what: &str) -> Result<(), PlcError> {
        match self.remaining_steps.checked_sub(steps) {
            Some(rest) => {
                self.remaining_steps = rest;
                Ok(())
            }
            None => {
                let had = self.remaining_steps;
                self.remaining_steps = 0;
                Err(PlcError::budget_exceeded(format!(
                    "{what}: needs {steps} step(s), only {had} left"
                )))
            }
        }
    }

    /// `BUDGET_EXCEEDED` when `depth` exceeds `max_depth`.
    pub fn check_depth(&self, depth: usize, what: &str) -> Result<(), PlcError> {
        if depth > self.max_depth {
            Err(PlcError::budget_exceeded(format!(
                "{what}: depth {depth} exceeds max_depth {}",
                self.max_depth
            )))
        } else {
            Ok(())
        }
    }

    /// Consume `bytes` of the byte quota; never underflows.
    pub fn consume_bytes(&mut self, bytes: usize, what: &str) -> Result<(), PlcError> {
        match self.max_bytes.checked_sub(bytes) {
            Some(rest) => {
                self.max_bytes = rest;
                Ok(())
            }
            None => Err(PlcError::budget_exceeded(format!(
                "{what}: needs {bytes} byte(s), only {} left",
                self.max_bytes
            ))),
        }
    }

    pub fn is_exhausted(&self) -> bool {
        self.remaining_steps == 0
    }
}

/// Content-addressed snapshot identity (SHA-256, see `sha256.rs` for why not `blake3`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct SnapshotId(pub [u8; 32]);

impl SnapshotId {
    /// `H("maiyulao-plc/snapshot/v1" ‖ raw_bytes ‖ dialect ‖ load_opts)`, length-framed.
    /// `load_opts` must be a canonical (deterministic) encoding of the load options.
    pub fn compute(raw_bytes: &[u8], dialect: DialectProfile, load_opts: &[u8]) -> Self {
        let mut h = sha256::Sha256::default();
        h.update_framed(b"maiyulao-plc/snapshot/v1");
        h.update_framed(raw_bytes);
        h.update_framed(dialect.as_str().as_bytes());
        h.update_framed(load_opts);
        Self(h.finalize())
    }

    /// Identity of an in-memory project built from normalized content (no raw source bytes).
    pub fn from_normalized_content(content: &[u8], dialect: DialectProfile) -> Self {
        Self::compute(content, dialect, b"in-memory")
    }

    pub fn to_hex(&self) -> String {
        sha256::to_hex(&self.0)
    }
}

impl fmt::Display for SnapshotId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.to_hex())
    }
}

impl Serialize for SnapshotId {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&self.to_hex())
    }
}

impl<'de> Deserialize<'de> for SnapshotId {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let s = String::deserialize(d)?;
        let bytes = s.as_bytes();
        if bytes.len() != 64 {
            return Err(serde::de::Error::custom("SnapshotId must be 64 hex chars"));
        }
        let mut out = [0u8; 32];
        for (i, pair) in bytes.chunks(2).enumerate() {
            let hi = hex_val(pair[0]);
            let lo = hex_val(pair[1]);
            match (hi, lo) {
                (Some(h), Some(l)) => out[i] = (h << 4) | l,
                _ => return Err(serde::de::Error::custom("SnapshotId: invalid hex digit")),
            }
        }
        Ok(Self(out))
    }
}

fn hex_val(c: u8) -> Option<u8> {
    match c {
        b'0'..=b'9' => Some(c - b'0'),
        b'a'..=b'f' => Some(c - b'a' + 10),
        b'A'..=b'F' => Some(c - b'A' + 10),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(severity: Severity, kind: LossyKind) -> DegradedEntry {
        DegradedEntry {
            kind,
            code: PlcErrorCode::DialectSemanticsDivergence,
            path: "pous/Main/rung/0".into(),
            reason: "Logix TON.TT -> IN AND NOT Q".into(),
            severity,
        }
    }

    #[test]
    fn three_bucket_conservation_holds_by_construction() {
        let mut l = LossyLedger::new();
        l.record_exact();
        l.record_exact();
        l.record_bagged();
        l.record_degraded(entry(Severity::Info, LossyKind::CoercedWithWarning));
        l.record_degraded(entry(Severity::Warning, LossyKind::Dropped));
        assert_eq!(l.source_items_total, 5);
        assert!(l.is_conserved());
        assert!(l.check_conservation().is_ok());
        let mut other = LossyLedger::new();
        other.record_bagged();
        l.merge(&other);
        assert_eq!(l.source_items_total, 6);
        assert!(l.is_conserved());
    }

    #[test]
    fn fake_losslessness_is_rejected() {
        let mut l = LossyLedger {
            source_items_total: 3,
            exact_preserved: 3,
            unknown_bagged: 0,
            degraded_or_dropped: Vec::new(),
        };
        assert!(l.check_conservation().is_ok());
        l.degraded_or_dropped
            .push(entry(Severity::Info, LossyKind::Dropped));
        let err = l.check_conservation().err();
        assert!(matches!(err, Some(ref e) if e.code == PlcErrorCode::VerifyFailed));
        let overflow = LossyLedger {
            source_items_total: usize::MAX,
            exact_preserved: usize::MAX,
            unknown_bagged: 1,
            degraded_or_dropped: Vec::new(),
        };
        assert!(!overflow.is_conserved());
    }

    #[test]
    fn strict_mode_refuses_warn_and_error_but_not_info() {
        let mut l = LossyLedger::new();
        l.record_exact();
        l.record_degraded(entry(Severity::Info, LossyKind::CoercedWithWarning));
        assert!(l.enforce(LedgerMode::Strict).is_ok());
        l.record_degraded(entry(Severity::Warning, LossyKind::CoercedWithWarning));
        let err = l.enforce(LedgerMode::Strict).err();
        assert!(matches!(err, Some(ref e) if e.code == PlcErrorCode::LossyRefused));
        assert!(l.enforce(LedgerMode::Permissive).is_ok());
        let mut d = LossyLedger::new();
        d.record_degraded(entry(Severity::Error, LossyKind::Dropped));
        assert!(matches!(
            d.enforce(LedgerMode::Strict),
            Err(ref e) if e.code == PlcErrorCode::LossyRefused
        ));
    }

    #[test]
    fn fuel_budget_never_underflows() {
        let mut b = FuelBudget::new(5, 2, 10);
        assert!(b.consume(5, "t").is_ok());
        assert_eq!(b.remaining_steps, 0);
        let e = b.consume(1, "t").err();
        assert!(matches!(e, Some(ref e) if e.code == PlcErrorCode::BudgetExceeded));
        assert_eq!(b.remaining_steps, 0);
        let mut b = FuelBudget::new(3, 2, 10);
        assert!(b.consume(u64::MAX, "t").is_err());
        assert_eq!(b.remaining_steps, 0);
        assert!(b.check_depth(2, "t").is_ok());
        assert!(b.check_depth(3, "t").is_err());
        assert!(b.consume_bytes(10, "t").is_ok());
        assert!(b.consume_bytes(1, "t").is_err());
        assert_eq!(b.max_bytes, 0);
    }

    #[test]
    fn snapshot_id_is_deterministic_and_sensitive() {
        let a = SnapshotId::compute(b"<xml/>", DialectProfile::SiemensS7, b"{}");
        let b = SnapshotId::compute(b"<xml/>", DialectProfile::SiemensS7, b"{}");
        assert_eq!(a, b);
        assert_ne!(
            a,
            SnapshotId::compute(b"<xml/>", DialectProfile::TwinCat3, b"{}")
        );
        assert_ne!(
            a,
            SnapshotId::compute(b"<xml/>", DialectProfile::SiemensS7, b"{ }")
        );
        // Framing: moving bytes between fields changes the id.
        assert_ne!(
            SnapshotId::compute(b"ab", DialectProfile::IecStrict, b"c"),
            SnapshotId::compute(b"a", DialectProfile::IecStrict, b"bc")
        );
        let json = serde_json::to_string(&a).unwrap_or_default();
        let back: Result<SnapshotId, _> = serde_json::from_str(&json);
        assert!(matches!(back, Ok(ref x) if *x == a));
        assert!(serde_json::from_str::<SnapshotId>("\"zz\"").is_err());
    }
}
