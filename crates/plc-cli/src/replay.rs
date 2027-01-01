//! Read-only `doctor --replay` parser for the JSONL flight recorder
//! (`docs/OBSERVABILITY_AND_CI_SPEC_V1.md` §2.4).
//!
//! Two bounded passes over the file, nothing is executed or modified:
//! 1. validate every line (size, JSON, `v`, kind, per-request `seq` order,
//!    `trace.begin` first, nothing after `trace.end`) and aggregate per request;
//! 2. page the events of the matching requests (`--offset` / `--limit`).

use crate::trace::{JOURNAL_VERSION, MAX_JOURNAL_BYTES, MAX_RECORD_BYTES};
use plc_ir::{PlcError, PlcErrorCode};
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;
use std::fs::File;
use std::io::{BufRead, BufReader, Read};
use std::path::Path;

pub const REPLAY_SCHEMA_VERSION: u32 = 1;
/// Most requests scanned; later requests are ignored and `truncated` is set.
pub const MAX_REQUESTS: usize = 100_000;
/// Hard cap (and default) of `--limit`.
pub const MAX_PAGE_EVENTS: u64 = 1000;
/// Most serialized bytes of one page of events.
pub const MAX_PAGE_BYTES: usize = 8 * 1024 * 1024;

const KINDS: [&str; 4] = ["trace.begin", "trace.step", "trace.node", "trace.end"];

/// Replay filters and paging.
#[derive(Debug, Clone, Default)]
pub struct ReplayQuery {
    pub trace_id: Option<String>,
    /// `trace.node.pou`, ASCII case-insensitive (IEC identifiers).
    pub pou: Option<String>,
    /// `trace.node.node_id` or `trace.node.tag`, exact.
    pub node: Option<String>,
    pub offset: u64,
    pub limit: u64,
}

impl ReplayQuery {
    fn entity_filter(&self) -> bool {
        self.pou.is_some() || self.node.is_some()
    }

    fn node_matches(&self, rec: &Map<String, Value>) -> bool {
        let s = |k: &str| rec.get(k).and_then(Value::as_str);
        let pou_ok = self
            .pou
            .as_deref()
            .is_none_or(|p| s("pou").is_some_and(|v| v.eq_ignore_ascii_case(p)));
        let node_ok = self
            .node
            .as_deref()
            .is_none_or(|n| s("node_id") == Some(n) || s("tag") == Some(n));
        pou_ok && node_ok
    }

    fn event_selected(&self, rec: &Map<String, Value>) -> bool {
        match rec.get("kind").and_then(Value::as_str) {
            Some("trace.node") => self.node_matches(rec),
            Some("trace.step") => !self.entity_filter(),
            _ => true,
        }
    }
}

#[derive(Debug, Default)]
struct Request {
    next_seq: u64,
    ended: bool,
    entity_hit: bool,
    error: bool,
    suppressed: u64,
    suppressed_by_stage: BTreeMap<String, u64>,
    cache_hits: u64,
    cache_misses: u64,
    fuel_steps: u64,
}

fn fail(code: PlcErrorCode, line: usize, msg: impl std::fmt::Display) -> PlcError {
    PlcError::new(code, format!("line {line}: {msg}"))
}

/// Damaged record (`PARSE_ERROR`).
fn bad(line: usize, msg: impl std::fmt::Display) -> PlcError {
    fail(PlcErrorCode::ParseError, line, msg)
}

/// Inconsistent request sequence (`VERIFY_FAILED`).
fn broken(line: usize, id: &str, msg: impl std::fmt::Display) -> PlcError {
    fail(
        PlcErrorCode::VerifyFailed,
        line,
        format!("request {id}: {msg}"),
    )
}

/// Bounded line reader: `Ok(None)` at EOF; errors on an over-long or
/// unterminated (truncated) line.
fn next_line(
    reader: &mut impl BufRead,
    buf: &mut Vec<u8>,
    line_no: usize,
) -> Result<Option<()>, PlcError> {
    buf.clear();
    let n = reader
        .by_ref()
        .take(MAX_RECORD_BYTES + 1)
        .read_until(b'\n', buf)
        .map_err(|e| fail(PlcErrorCode::IoError, line_no, e))?;
    if n == 0 {
        return Ok(None);
    }
    if buf.last() != Some(&b'\n') {
        let why = if n as u64 > MAX_RECORD_BYTES {
            "record exceeds MAX_RECORD_BYTES (64 KiB)"
        } else {
            "truncated record (no trailing newline)"
        };
        return Err(bad(line_no, why));
    }
    buf.pop();
    Ok(Some(()))
}

fn open(path: &Path) -> Result<BufReader<File>, PlcError> {
    let io = |e: std::io::Error| {
        PlcError::new(PlcErrorCode::IoError, format!("cannot read journal: {e}"))
            .with_path(path.display().to_string())
    };
    let file = File::open(path).map_err(io)?;
    let len = file.metadata().map_err(io)?.len();
    if len > MAX_JOURNAL_BYTES {
        return Err(PlcError::invalid_args(format!(
            "journal is {len} bytes, above MAX_JOURNAL_BYTES (1 GiB)"
        )));
    }
    Ok(BufReader::new(file))
}

/// Parse + validate one record.
fn parse_record(buf: &[u8], line: usize) -> Result<Option<Map<String, Value>>, PlcError> {
    if buf.iter().all(u8::is_ascii_whitespace) {
        return Ok(None);
    }
    let value: Value =
        serde_json::from_slice(buf).map_err(|e| bad(line, format!("invalid JSON: {e}")))?;
    let Value::Object(rec) = value else {
        return Err(bad(line, "record is not an object"));
    };
    let v = rec.get("v").and_then(Value::as_u64);
    if v != Some(u64::from(JOURNAL_VERSION)) {
        let msg = format!("unsupported journal version {v:?} (expected {JOURNAL_VERSION})");
        return Err(bad(line, msg));
    }
    let s = |k: &str| rec.get(k).and_then(Value::as_str).unwrap_or_default();
    let valid = KINDS.contains(&s("kind")) && !s("trace_id").is_empty();
    if !valid || rec.get("seq").and_then(Value::as_u64).is_none() {
        return Err(bad(line, "record lacks a valid kind / trace_id / seq"));
    }
    Ok(Some(rec))
}

fn str_of<'a>(rec: &'a Map<String, Value>, k: &str) -> &'a str {
    rec.get(k).and_then(Value::as_str).unwrap_or_default()
}

/// Replay `path` under `q`. `Err` is a damaged / unreadable journal (exit 2);
/// historical request errors are reported, not failed.
pub fn replay(path: &Path, q: &ReplayQuery) -> Result<Value, PlcError> {
    let limit = q.limit.clamp(1, MAX_PAGE_EVENTS);
    // Pass 1: validate + aggregate.
    let mut reader = open(path)?;
    let mut buf = Vec::new();
    let mut requests: BTreeMap<String, Request> = BTreeMap::new();
    let (mut line, mut truncated) = (0usize, false);
    while next_line(&mut reader, &mut buf, line + 1)?.is_some() {
        line += 1;
        let Some(rec) = parse_record(&buf, line)? else {
            continue;
        };
        let id = str_of(&rec, "trace_id").to_string();
        let kind = str_of(&rec, "kind");
        let seq = rec.get("seq").and_then(Value::as_u64).unwrap_or_default();
        if !requests.contains_key(&id) && requests.len() >= MAX_REQUESTS {
            truncated = true;
            continue;
        }
        let r = requests.entry(id.clone()).or_default();
        if r.ended {
            return Err(broken(line, &id, "record after trace.end"));
        }
        if seq != r.next_seq {
            let what = if seq < r.next_seq { "duplicate" } else { "gap" };
            let msg = format!("seq {what} (expected {}, got {seq})", r.next_seq);
            return Err(broken(line, &id, msg));
        }
        if (seq == 0) != (kind == "trace.begin") {
            return Err(broken(line, &id, "trace.begin must be exactly seq 0"));
        }
        r.next_seq += 1;
        match kind {
            "trace.step" => {
                match rec.get("cache_hit").and_then(Value::as_bool) {
                    Some(true) => r.cache_hits += 1,
                    Some(false) => r.cache_misses += 1,
                    None => {}
                }
                let used = rec.get("fuel_steps_used").and_then(Value::as_u64);
                r.fuel_steps = r.fuel_steps.saturating_add(used.unwrap_or_default());
            }
            "trace.node" => r.entity_hit |= q.node_matches(&rec),
            "trace.end" => {
                r.ended = true;
                r.error = str_of(&rec, "outcome") == "error";
                r.suppressed = rec
                    .get("node_events_suppressed")
                    .and_then(Value::as_u64)
                    .unwrap_or_default();
                if let Some(Value::Object(by)) = rec.get("node_events_suppressed_by_stage") {
                    for (stage, n) in by {
                        let n = n.as_u64().unwrap_or_default();
                        *r.suppressed_by_stage.entry(stage.clone()).or_insert(0) += n;
                    }
                }
            }
            _ => {}
        }
    }
    let matched: BTreeMap<&String, &Request> = requests
        .iter()
        .filter(|(id, r)| {
            q.trace_id.as_deref().is_none_or(|t| t == id.as_str())
                && (!q.entity_filter() || r.entity_hit)
        })
        .collect();

    // Pass 2: page the selected events of the matched requests, in file order.
    let mut reader = open(path)?;
    let (mut events, mut page_bytes, mut index) = (Vec::new(), 0usize, 0u64);
    let mut next_offset = None;
    let mut line2 = 0usize;
    while next_line(&mut reader, &mut buf, line2 + 1)?.is_some() {
        line2 += 1;
        let Some(rec) = parse_record(&buf, line2)? else {
            continue;
        };
        let id = str_of(&rec, "trace_id").to_string();
        if !matched.contains_key(&id) || !q.event_selected(&rec) {
            continue;
        }
        if index >= q.offset {
            if events.len() as u64 >= limit || page_bytes + buf.len() > MAX_PAGE_BYTES {
                next_offset = Some(index);
                truncated = true;
                break;
            }
            page_bytes += buf.len();
            events.push(Value::Object(rec));
        }
        index += 1;
    }

    let mut by_stage: BTreeMap<String, u64> = BTreeMap::new();
    for r in matched.values() {
        for (stage, n) in &r.suppressed_by_stage {
            *by_stage.entry(stage.clone()).or_insert(0) += n;
        }
    }
    let sum = |f: fn(&Request) -> u64| matched.values().map(|r| f(r)).sum::<u64>();
    Ok(json!({
        "schema_version": REPLAY_SCHEMA_VERSION,
        "ok": true,
        "complete": matched.values().all(|r| r.ended),
        "truncated": truncated,
        "next_offset": next_offset,
        "requests_scanned": requests.len(),
        "requests_matched": matched.len(),
        "requests_with_errors": matched.values().filter(|r| r.error).count(),
        "events": events,
        "entity_events_suppressed": sum(|r| r.suppressed),
        "entity_events_suppressed_by_stage": by_stage,
        "cache_hits": sum(|r| r.cache_hits),
        "cache_misses": sum(|r| r.cache_misses),
        "total_fuel_steps_used": sum(|r| r.fuel_steps),
        "pou_match": "ascii_case_insensitive",
        "node_match": "exact node_id or tag",
    }))
}

/// Short human summary of a replay report: the aggregates, then one compact
/// JSON line per event.
pub fn human_summary(report: &Value) -> String {
    #[rustfmt::skip]
    const KEYS: [&str; 8] = [
        "requests_matched", "complete", "requests_with_errors", "cache_hits", "cache_misses",
        "total_fuel_steps_used", "entity_events_suppressed", "entity_events_suppressed_by_stage",
    ];
    let mut out: String = KEYS
        .iter()
        .map(|k| format!("{}: {}\n", k.replace('_', " "), report[*k]))
        .collect();
    for ev in report["events"].as_array().into_iter().flatten() {
        out.push_str(&format!("{ev}\n"));
    }
    if let Some(n) = report["next_offset"].as_u64() {
        out.push_str(&format!("(more: --offset {n})\n"));
    }
    out
}
