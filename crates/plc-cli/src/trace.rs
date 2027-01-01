//! Opt-in JSONL flight recorder (`docs/OBSERVABILITY_AND_CI_SPEC_V1.md` §2.3).
//!
//! * `MAIYULAO_PLC_TRACE_JSONL=<path>` turns it on. Unset, [`is_enabled`] is a
//!   single `AtomicBool::load(Relaxed)`: no allocation, no lock, no file.
//! * Every request ([`RequestTrace`]) writes `trace.begin`, `trace.step`*,
//!   `trace.node`*, `trace.end` with a strictly increasing per-request `seq`.
//! * `trace.node` is PLC lineage extracted from what `plc-cli` already holds
//!   (ledger entries, lint findings, view marks, decompile loss reports, ...);
//!   lower crates are not instrumented (Wave B). At most
//!   `MAIYULAO_PLC_TRACE_NODE_LIMIT` (default 256, `full` = unlimited) node
//!   events are written per request and stage; the rest are counted in
//!   `node_events_suppressed_by_stage`.
//! * A record never exceeds [`MAX_RECORD_BYTES`], the journal never exceeds
//!   [`MAX_JOURNAL_BYTES`]; an I/O failure is reported once and never fails the
//!   command.

use crate::logging;
use plc_ir::{FuelBudget, PlcError, PlcErrorCode, SemIR};
use serde::Serialize;
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;
use std::fs::{File, OpenOptions};
use std::hash::{BuildHasher, RandomState};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock, PoisonError};
use std::time::Instant;

pub const JOURNAL_VERSION: u32 = 1;
/// Hard cap of one JSONL record, newline included.
pub const MAX_RECORD_BYTES: u64 = 64 * 1024;
/// Hard cap of the whole journal file.
pub const MAX_JOURNAL_BYTES: u64 = 1024 * 1024 * 1024;
/// Default `trace.node` events per request and stage.
pub const DEFAULT_NODE_LIMIT: u64 = 256;
pub const ENV_TRACE_JSONL: &str = "MAIYULAO_PLC_TRACE_JSONL";
pub const ENV_NODE_LIMIT: &str = "MAIYULAO_PLC_TRACE_NODE_LIMIT";

static ENABLED: AtomicBool = AtomicBool::new(false);
static JOURNAL: OnceLock<Journal> = OnceLock::new();
static TRACE_COUNTER: AtomicU64 = AtomicU64::new(0);

struct JournalState {
    file: Option<File>,
    bytes: u64,
    full_warned: bool,
}

struct Journal {
    path: PathBuf,
    node_limit: Option<u64>,
    state: Mutex<JournalState>,
}

/// Zero-overhead gate: one relaxed atomic load.
#[inline]
pub fn is_enabled() -> bool {
    ENABLED.load(Ordering::Relaxed)
}

/// Journal path, when recording.
pub fn journal_path() -> Option<&'static Path> {
    JOURNAL.get().map(|j| j.path.as_path())
}

/// Per-request, per-stage node limit (`None` = `full`).
pub fn node_limit() -> Option<u64> {
    JOURNAL
        .get()
        .map_or(Some(DEFAULT_NODE_LIMIT), |j| j.node_limit)
}

/// Parse `MAIYULAO_PLC_TRACE_NODE_LIMIT`: `full`, or a positive integer.
/// `Err` carries the fallback for `0`, negative or invalid values.
pub fn parse_node_limit(raw: Option<&str>) -> Result<Option<u64>, Option<u64>> {
    match raw.map(str::trim) {
        None | Some("") => Ok(Some(DEFAULT_NODE_LIMIT)),
        Some(s) if s.eq_ignore_ascii_case("full") => Ok(None),
        Some(s) => match s.parse::<u64>() {
            Ok(n) if n > 0 => Ok(Some(n)),
            _ => Err(Some(DEFAULT_NODE_LIMIT)),
        },
    }
}

/// Read the environment once at startup and arm the recorder.
pub fn init_from_env() {
    let Some(path) = std::env::var_os(ENV_TRACE_JSONL).filter(|p| !p.is_empty()) else {
        return;
    };
    let raw = std::env::var(ENV_NODE_LIMIT).ok();
    let node_limit = parse_node_limit(raw.as_deref()).unwrap_or_else(|fallback| {
        let f = logging::fields([("value", Value::String(raw.clone().unwrap_or_default()))]);
        logging::warn(
            "trace",
            "invalid MAIYULAO_PLC_TRACE_NODE_LIMIT; using 256",
            f,
        );
        fallback
    });
    let path = PathBuf::from(path);
    let file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
        .map_err(|e| trace_failure(&e.to_string()))
        .ok();
    let bytes = file.as_ref().and_then(|f| f.metadata().ok());
    let armed = file.is_some();
    let state = JournalState {
        file,
        bytes: bytes.map_or(0, |m| m.len()),
        full_warned: false,
    };
    let journal = Journal {
        path,
        node_limit,
        state: Mutex::new(state),
    };
    if JOURNAL.set(journal).is_ok() && armed {
        ENABLED.store(true, Ordering::Relaxed);
    }
}

fn trace_failure(error: &str) {
    let f = logging::fields([("error", Value::String(error.to_string()))]);
    let msg = "trace_failure: flight recorder disabled; the command continues";
    logging::warn("trace", msg, f);
}

/// Serialize a record; an oversized one keeps only its envelope plus
/// `stage` and `record_truncated: true` (never a half line, `seq` unbroken).
fn fit_record(mut rec: Map<String, Value>) -> Option<String> {
    let line = serde_json::to_string(&rec).ok()?;
    if (line.len() as u64) < MAX_RECORD_BYTES {
        return Some(line);
    }
    let keep = ["v", "trace_id", "seq", "ts_unix_ms", "kind", "stage"];
    rec.retain(|k, _| keep.contains(&k.as_str()));
    rec.insert("record_truncated".into(), Value::Bool(true));
    serde_json::to_string(&rec).ok()
}

fn write_record(rec: Map<String, Value>) {
    let Some(journal) = JOURNAL.get() else { return };
    let Some(line) = fit_record(rec) else { return };
    let mut st = journal.state.lock().unwrap_or_else(PoisonError::into_inner);
    let len = line.len() as u64 + 1;
    if st.bytes + len > MAX_JOURNAL_BYTES {
        if !st.full_warned {
            st.full_warned = true;
            let msg = "trace journal reached MAX_JOURNAL_BYTES (1 GiB); recording stopped";
            logging::warn("trace", msg, logging::fields([]));
        }
        return;
    }
    let Some(file) = st.file.as_mut() else { return };
    let mut buf = line.into_bytes();
    buf.push(b'\n');
    if let Err(e) = file.write_all(&buf) {
        st.file = None;
        ENABLED.store(false, Ordering::Relaxed);
        drop(st);
        trace_failure(&e.to_string());
        return;
    }
    st.bytes += len;
}

fn micros(since: Instant) -> u64 {
    u64::try_from(since.elapsed().as_micros()).unwrap_or(u64::MAX)
}

/// Trace id of a valid W3C `traceparent` (`00-<32hex>-<16hex>-<2hex>`,
/// lowercase, non-zero trace and parent ids).
pub fn traceparent_trace_id(s: &str) -> Option<String> {
    let hex = |p: &str, n: usize| {
        p.len() == n
            && p.bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    };
    let nonzero = |p: &str| p.bytes().any(|b| b != b'0');
    match s.trim().split('-').collect::<Vec<_>>().as_slice() {
        ["00", t, p, f] if hex(t, 32) && hex(p, 16) && hex(f, 2) && nonzero(t) && nonzero(p) => {
            Some((*t).to_string())
        }
        _ => None,
    }
}

/// Fresh 32-hex local trace id (random keyed hash of time, pid and a counter).
pub fn mint_trace_id() -> String {
    let n = TRACE_COUNTER.fetch_add(1, Ordering::Relaxed);
    let seed = (logging::now_ms(), std::process::id(), n);
    let a = RandomState::new().hash_one(seed);
    let b = RandomState::new().hash_one((seed, a));
    format!("{a:016x}{b:016x}")
}

/// Canonical error code of a stage error.
pub trait TraceCode {
    fn trace_code(&self) -> Option<PlcErrorCode>;
}

impl TraceCode for PlcError {
    fn trace_code(&self) -> Option<PlcErrorCode> {
        Some(self.code)
    }
}

impl TraceCode for anyhow::Error {
    fn trace_code(&self) -> Option<PlcErrorCode> {
        self.chain()
            .find_map(|e| e.downcast_ref::<PlcError>())
            .map(|e| e.code)
    }
}

/// MCP tool errors are strings starting with `<CODE>:`.
impl TraceCode for String {
    fn trace_code(&self) -> Option<PlcErrorCode> {
        let head = self.split(':').next().unwrap_or_default().trim();
        PlcErrorCode::ALL.into_iter().find(|c| c.as_str() == head)
    }
}

/// One lineage event (`trace.node`).
#[derive(Debug, Clone, Default)]
pub struct NodeEvent {
    pub pou: Option<String>,
    pub rung: Option<u32>,
    pub node_id: Option<String>,
    pub tag: Option<String>,
    pub disposition: &'static str,
    pub code: Option<String>,
    pub before_hash: Option<String>,
    pub after_hash: Option<String>,
    pub reason: Option<String>,
}

/// First `rung` number in `s` (`rung 3`, `rungs/3`, `Rung=3`).
fn parse_rung(s: &str) -> Option<u32> {
    let lower = s.to_ascii_lowercase();
    let at = lower.find("rung")?;
    let rest = lower.get(at + 4..)?;
    let rest = rest.trim_start_matches(|c: char| !c.is_ascii_digit() && c != '\n');
    let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
    digits.parse().ok()
}

fn pou_from_path(path: &str) -> Option<String> {
    let rest = path
        .strip_prefix("pous/")
        .or_else(|| path.strip_prefix("pou:"))?;
    let name = rest.split('/').next()?;
    (!name.is_empty()).then(|| name.to_string())
}

fn str_field(obj: &Map<String, Value>, keys: &[&str]) -> Option<String> {
    keys.iter()
        .find_map(|k| obj.get(*k).and_then(Value::as_str))
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

impl NodeEvent {
    /// Generic lineage extraction from a serialized CLI-visible item
    /// (`DegradedEntry`, `LintFinding`, `ViewMark`, `UnsupportedEntry`,
    /// `ConversionWarning`, `ScanMismatch`, ...).
    pub fn from_item(item: &Value, disposition: &'static str) -> Self {
        let Some(obj) = item.as_object() else {
            return Self {
                disposition,
                reason: item.as_str().map(str::to_string),
                ..Self::default()
            };
        };
        let path = str_field(obj, &["path", "location"]);
        let pou = str_field(obj, &["pou"]).or_else(|| path.as_deref().and_then(pou_from_path));
        let rung = obj
            .get("rung")
            .and_then(Value::as_u64)
            .and_then(|r| u32::try_from(r).ok())
            .or_else(|| path.as_deref().and_then(parse_rung));
        Self {
            pou,
            rung,
            node_id: str_field(obj, &["node_id"]).or(path),
            tag: str_field(obj, &["tag", "name"]),
            disposition,
            code: str_field(obj, &["code", "rule", "kind", "error_code"]),
            reason: str_field(obj, &["message", "reason", "detail"]),
            ..Self::default()
        }
    }
}

/// Ledger disposition of a `DegradedEntry` kind.
pub fn ledger_disposition(kind: &Value) -> &'static str {
    match kind.as_str() {
        Some(k) if k.to_ascii_lowercase().contains("coerced") => "coerced",
        _ => "dropped",
    }
}

/// Request-scoped trace + log context. Timing and the log summary are always
/// kept; JSONL records are written only while [`is_enabled`].
#[derive(Debug)]
pub struct RequestTrace {
    pub trace_id: String,
    command: String,
    component: &'static str,
    recording: bool,
    seq: u64,
    start: Instant,
    node_limit: Option<u64>,
    acc: Acc,
}

/// What a request accumulates for its `trace.end` and summary log line.
#[derive(Debug, Default)]
struct Acc {
    node_counts: BTreeMap<String, u64>,
    suppressed: BTreeMap<String, u64>,
    fuel_limit: Option<u64>,
    fuel_used: u64,
    cache_hit: Option<bool>,
    snapshot_id: Option<String>,
    dialect: Option<String>,
    fingerprint: Option<String>,
    ledger: Option<Value>,
}

impl RequestTrace {
    /// Start a request (`transport` is `cli` or `mcp_stdio`). A valid W3C
    /// `traceparent` propagates its trace id; otherwise a local id is minted.
    pub fn begin(command: &str, transport: &str, traceparent: Option<&str>) -> Self {
        Self::begin_with(command, transport, traceparent, true)
    }

    /// [`RequestTrace::begin`]; `record = false` keeps this request out of the
    /// journal (e.g. `doctor --replay` of the live journal).
    pub fn begin_with(
        command: &str,
        transport: &str,
        traceparent: Option<&str>,
        record: bool,
    ) -> Self {
        let parent = traceparent.and_then(traceparent_trace_id);
        let mut t = Self {
            trace_id: parent.clone().unwrap_or_else(mint_trace_id),
            command: command.to_string(),
            component: if transport == "cli" { "cli" } else { "mcp" },
            recording: record && is_enabled(),
            seq: 0,
            start: Instant::now(),
            node_limit: node_limit(),
            acc: Acc::default(),
        };
        if traceparent.is_some() && parent.is_none() {
            let msg = "ignoring malformed _meta.traceparent";
            t.log(logging::Level::Warn, msg, BTreeMap::new());
        }
        let limit = t.node_limit.map_or(Value::Null, Value::from);
        t.record(
            "trace.begin",
            json!({
                "command": command,
                "transport": transport,
                "traceparent": parent.is_some().then_some(traceparent).flatten(),
                "node_limit": limit,
            }),
        );
        t.log(logging::Level::Debug, "request started", BTreeMap::new());
        t
    }

    /// A trace that never records (unit tests).
    #[cfg(test)]
    pub fn disabled(command: &str) -> Self {
        Self::begin_with(command, "cli", None, false)
    }

    /// `true` when node extraction is worth doing.
    pub fn records_nodes(&self) -> bool {
        self.recording
    }

    fn record(&mut self, kind: &str, body: Value) {
        if !self.recording {
            return;
        }
        let mut rec = match body {
            Value::Object(m) => m,
            _ => Map::new(),
        };
        rec.insert("v".into(), Value::from(JOURNAL_VERSION));
        rec.insert("trace_id".into(), Value::String(self.trace_id.clone()));
        rec.insert("seq".into(), Value::from(self.seq));
        rec.insert("ts_unix_ms".into(), Value::from(logging::now_ms()));
        rec.insert("kind".into(), Value::String(kind.to_string()));
        self.seq += 1;
        write_record(rec);
    }

    fn log(&self, level: logging::Level, message: &str, mut extra: BTreeMap<String, Value>) {
        if !logging::enabled(level) {
            return;
        }
        extra.insert("trace_id".into(), Value::String(self.trace_id.clone()));
        extra.insert("tool".into(), Value::String(self.command.clone()));
        extra.insert("snapshot_id".into(), json!(self.acc.snapshot_id));
        extra.insert("dialect".into(), json!(self.acc.dialect));
        logging::emit(level, self.component, message, extra);
    }

    /// Time one pipeline stage on `budget`, recording `trace.step`.
    pub fn stage<T, E: TraceCode>(
        &mut self,
        stage: &str,
        budget: &mut FuelBudget,
        f: impl FnOnce(&mut FuelBudget) -> Result<T, E>,
    ) -> Result<T, E> {
        self.stage_detail(stage, Value::Null, budget, f)
    }

    /// [`RequestTrace::stage`] for an infallible stage.
    pub fn stage_ok<T>(
        &mut self,
        stage: &str,
        detail: Value,
        budget: &FuelBudget,
        f: impl FnOnce() -> T,
    ) -> T {
        let (before, start) = ((budget.remaining_steps, budget.max_bytes), Instant::now());
        let out = f();
        self.record_step(stage, start, None, before, budget, None, detail);
        out
    }

    /// [`RequestTrace::stage`] with a compact `detail` summary.
    pub fn stage_detail<T, E: TraceCode>(
        &mut self,
        stage: &str,
        detail: Value,
        budget: &mut FuelBudget,
        f: impl FnOnce(&mut FuelBudget) -> Result<T, E>,
    ) -> Result<T, E> {
        let (steps, bytes, start) = (budget.remaining_steps, budget.max_bytes, Instant::now());
        let out = f(budget);
        let err = match &out {
            Ok(_) => None,
            Err(e) => Some(e.trace_code().unwrap_or(PlcErrorCode::InvalidArgs)),
        };
        self.record_step(stage, start, None, (steps, bytes), budget, err, detail);
        out
    }

    /// Record a `trace.step` that started at `start` with `before` =
    /// `(remaining_steps, max_bytes)` of `budget`.
    #[allow(clippy::too_many_arguments)]
    pub fn record_step(
        &mut self,
        stage: &str,
        start: Instant,
        cache_hit: Option<bool>,
        before: (u64, usize),
        budget: &FuelBudget,
        error: Option<PlcErrorCode>,
        detail: Value,
    ) {
        let limit = *self.acc.fuel_limit.get_or_insert(before.0);
        let steps_used = before.0.saturating_sub(budget.remaining_steps);
        let bytes_used = before.1.saturating_sub(budget.max_bytes);
        self.acc.fuel_used = self.acc.fuel_used.saturating_add(steps_used);
        if cache_hit.is_some() {
            self.acc.cache_hit = cache_hit;
        }
        let duration_us = micros(start);
        let code = error.map(PlcErrorCode::as_str);
        let detail = if detail.is_null() {
            Value::Object(Map::new())
        } else {
            logging::sanitize_value(detail, 0)
        };
        self.record(
            "trace.step",
            json!({
                "stage": stage,
                "duration_us": duration_us,
                "cache_hit": cache_hit,
                "fuel_steps_used": steps_used,
                "fuel_bytes_used": bytes_used,
                "fuel_limit": limit,
                "outcome": if error.is_some() { "error" } else { "ok" },
                "error_code": code,
                "detail": detail,
            }),
        );
        let f = logging::fields([
            ("stage", json!(stage)),
            ("fuel_used", json!(steps_used)),
            ("duration_ms", json!(duration_us / 1000)),
            ("cache_hit", json!(cache_hit)),
            ("error_code", json!(code)),
        ]);
        self.log(logging::Level::Debug, "stage finished", f);
    }

    /// Record one `trace.node`, honouring the per-stage node limit.
    pub fn node(&mut self, stage: &str, ev: NodeEvent) {
        if !self.recording {
            return;
        }
        let count = self.acc.node_counts.entry(stage.to_string()).or_insert(0);
        if self.node_limit.is_some_and(|limit| *count >= limit) {
            *self.acc.suppressed.entry(stage.to_string()).or_insert(0) += 1;
            return;
        }
        *count += 1;
        let reason = ev.reason.as_deref().map(logging::truncate_str);
        self.record(
            "trace.node",
            json!({
                "stage": stage,
                "pou": ev.pou,
                "rung": ev.rung,
                "node_id": ev.node_id,
                "tag": ev.tag,
                "disposition": ev.disposition,
                "code": ev.code,
                "before_hash": ev.before_hash,
                "after_hash": ev.after_hash,
                "reason": reason,
            }),
        );
    }

    /// Node events for every item of a serializable list (serialized only
    /// while recording).
    pub fn nodes_of(&mut self, stage: &str, items: &impl Serialize, disposition: &'static str) {
        if !self.recording {
            return;
        }
        let items = serde_json::to_value(items).unwrap_or_default();
        for item in items.as_array().into_iter().flatten() {
            self.node(stage, NodeEvent::from_item(item, disposition));
        }
    }

    /// Remember the frozen snapshot (ids, fingerprint, ledger) and emit its
    /// degraded / dropped ledger entries as `load` lineage.
    pub fn snapshot(&mut self, sem: &SemIR) {
        self.acc.snapshot_id = Some(sem.snapshot_id().to_hex());
        self.acc.dialect = Some(sem.dialect().as_str().to_string());
        self.acc.fingerprint = Some(plc_vm::decompiler::hex(&sem.semantic_fingerprint()));
        let ledger = sem.ledger();
        self.acc.ledger = Some(json!({
            "exact_preserved": ledger.exact_preserved,
            "unknown_bagged": ledger.unknown_bagged,
            "degraded_or_dropped": ledger.degraded_or_dropped.len(),
            "source_items_total": ledger.source_items_total,
        }));
        if self.recording {
            for entry in &ledger.degraded_or_dropped {
                let v = serde_json::to_value(entry).unwrap_or(Value::Null);
                let disposition = ledger_disposition(&v["kind"]);
                self.node("load", NodeEvent::from_item(&v, disposition));
            }
        }
    }

    /// Override the fingerprint (e.g. from a decompile / eval result).
    pub fn fingerprint(&mut self, hex: &str) {
        self.acc.fingerprint = Some(hex.to_string());
    }

    /// Finish the request: `trace.end` + one summary log line (`error`
    /// level when `message` is given, `info` otherwise).
    pub fn end(mut self, exit_code: u8, error: Option<PlcErrorCode>, message: Option<&str>) {
        let duration_us = micros(self.start);
        let suppressed: u64 = self.acc.suppressed.values().sum();
        let code = error.map(PlcErrorCode::as_str);
        let by_stage = std::mem::take(&mut self.acc.suppressed);
        let body = json!({
            "outcome": if exit_code == 0 { "ok" } else { "error" },
            "error_code": code,
            "exit_code": exit_code,
            "duration_us": duration_us,
            "semantic_fingerprint": self.acc.fingerprint,
            "ledger_summary": self.acc.ledger,
            "snapshot_id": self.acc.snapshot_id,
            "dialect": self.acc.dialect,
            "fuel_steps_used": self.acc.fuel_used,
            "node_events_suppressed": suppressed,
            "node_events_suppressed_by_stage": by_stage,
        });
        self.record("trace.end", body);
        let f = logging::fields([
            ("duration_ms", json!(duration_us / 1000)),
            ("fuel_used", json!(self.acc.fuel_used)),
            ("exit_code", json!(exit_code)),
            ("cache_hit", json!(self.acc.cache_hit)),
            ("error_code", json!(code)),
        ]);
        match message {
            Some(m) => self.log(logging::Level::Error, m, f),
            None => self.log(logging::Level::Info, "request finished", f),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn traceparent_is_validated() {
        let ok = traceparent_trace_id("00-0af7651916cd43dd8448eb211c80319c-00f067aa0ba902b7-01");
        assert_eq!(ok.as_deref(), Some("0af7651916cd43dd8448eb211c80319c"));
        for bad in [
            "",
            "01-0af7651916cd43dd8448eb211c80319c-00f067aa0ba902b7-01",
            "00-0AF7651916CD43DD8448EB211C80319C-00f067aa0ba902b7-01",
            "00-00000000000000000000000000000000-00f067aa0ba902b7-01",
            "00-0af7651916cd43dd8448eb211c80319c-0000000000000000-01",
            "00-0af7651916cd43dd8448eb211c8031-00f067aa0ba902b7-01",
            "00-0af7651916cd43dd8448eb211c80319c-00f067aa0ba902b7-01-x",
        ] {
            assert!(traceparent_trace_id(bad).is_none(), "{bad}");
        }
        let a = mint_trace_id();
        assert_eq!(a.len(), 32);
        assert_ne!(a, mint_trace_id());
    }

    #[test]
    fn node_limit_parsing() {
        assert_eq!(parse_node_limit(None), Ok(Some(256)));
        assert_eq!(parse_node_limit(Some("FULL")), Ok(None));
        assert_eq!(parse_node_limit(Some("1")), Ok(Some(1)));
        for bad in ["0", "-3", "abc", "1.5"] {
            assert_eq!(parse_node_limit(Some(bad)), Err(Some(256)), "{bad}");
        }
    }

    #[test]
    fn node_items_and_codes() {
        let ev = NodeEvent::from_item(
            &json!({"kind": "dropped", "code": "UNSUPPORTED_CONSTRUCT",
                    "path": "pous/Main/rungs/3", "reason": "edge"}),
            "dropped",
        );
        assert_eq!(ev.pou.as_deref(), Some("Main"));
        assert_eq!(ev.rung, Some(3));
        assert_eq!(ev.code.as_deref(), Some("UNSUPPORTED_CONSTRUCT"));
        let lint = NodeEvent::from_item(
            &json!({"rule": "PLC001", "pou": "P", "location": "rung 7", "message": "m"}),
            "flagged",
        );
        assert_eq!((lint.rung, lint.code.as_deref()), (Some(7), Some("PLC001")));
        let by_id = NodeEvent::from_item(&json!({"path": "pou:EdgeFBD"}), "coerced");
        assert_eq!(by_id.pou.as_deref(), Some("EdgeFBD"));
        assert_eq!(
            ledger_disposition(&json!("coerced_with_warning")),
            "coerced"
        );
        assert_eq!(
            "LOSSY_REFUSED: x".to_string().trace_code(),
            Some(PlcErrorCode::LossyRefused)
        );
        assert_eq!("nope: x".to_string().trace_code(), None);
        let rec = fit_record(
            json!({"v": 1, "trace_id": "t", "seq": 0, "ts_unix_ms": 0, "kind": "trace.step",
                   "stage": "lint", "detail": "x".repeat(70_000)})
            .as_object()
            .cloned()
            .unwrap(),
        )
        .unwrap();
        assert!((rec.len() as u64) < MAX_RECORD_BYTES);
        assert!(rec.contains("\"record_truncated\":true") && rec.contains("\"seq\":0"));
    }

    #[test]
    fn disabled_trace_counts_nothing() {
        let mut t = RequestTrace::disabled("x");
        t.node("lint", NodeEvent::default());
        assert!(t.acc.suppressed.is_empty() && t.acc.node_counts.is_empty());
        t.recording = true; // counting only; no journal is installed in unit tests
        t.node_limit = Some(1);
        for _ in 0..3 {
            t.node("lint", NodeEvent::default());
        }
        assert_eq!(t.acc.suppressed.get("lint"), Some(&2));
    }
}
