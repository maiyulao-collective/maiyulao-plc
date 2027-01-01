//! `eval --batch`: resident multi-script `eval` (issue #25).
//!
//! The L5 gate used to cold-start one process per decompiled file. Batch mode
//! keeps ONE process (and its one-time JS engine / host-hook setup) alive and
//! streams script paths through it, one per line. Isolation is by
//! construction, never by clean-up: every script gets
//!
//! * a brand-new `PlcVmHost` through [`vm::eval_source`] (no project handle,
//!   document or handle counter survives the previous script; the engine
//!   itself builds a fresh runtime for every `eval`);
//! * a brand-new `FuelBudget` from [`LoadConfig::budget`] (a script that
//!   drained its budget cannot starve the next one);
//! * its own [`RequestTrace`] (own `trace_id`, `trace.step` / `trace.node` /
//!   `trace.end`, exactly like a single `eval` request).
//!
//! Each script answers with exactly one JSON line on stdout, flushed at once,
//! so a harness can drive the process as a resident worker over stdin. Logs
//! stay on stderr. Script sources are never logged or echoed.

use crate::engine::LoadConfig;
use crate::trace::{RequestTrace, TraceCode};
use crate::vm::{self, EvalReport};
use anyhow::{Context, Result};
use serde::Serialize;
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::path::Path;

/// Exit code of a failed script (same contract as a single `eval`).
const SCRIPT_FAILED: u8 = 2;

/// One stdout line of `eval --batch`.
#[derive(Debug, Serialize)]
pub struct BatchRecord {
    /// 1-based position of the script in the batch.
    pub seq: u64,
    /// The script path exactly as listed.
    pub script: String,
    /// What a single `eval` of this script would have exited with.
    pub exit_code: u8,
    /// The `eval` report (success only).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub report: Option<EvalReport>,
    /// Canonical error code (failure only; `null` when the error carries none).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error_code: Option<&'static str>,
    /// Full error chain (failure only).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
}

/// Totals of one batch run.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct BatchSummary {
    pub scripts: u64,
    pub failed: u64,
}

impl BatchSummary {
    /// Process exit code: `0` when every script succeeded, else `2`.
    pub fn exit_code(&self) -> u8 {
        if self.failed == 0 {
            0
        } else {
            SCRIPT_FAILED
        }
    }
}

/// `eval --batch LIST`: `-` streams script paths from stdin, anything else is
/// a list file. Records go to stdout.
pub fn run(list: &Path, workspace: Option<&Path>, cfg: &LoadConfig) -> Result<BatchSummary> {
    let stdout = std::io::stdout();
    let mut out = stdout.lock();
    if list.as_os_str() == "-" {
        let stdin = std::io::stdin();
        run_lines(stdin.lock(), &mut out, workspace, cfg)
    } else {
        let file = fs::File::open(list)
            .with_context(|| format!("failed to open batch list {}", list.display()))?;
        run_lines(BufReader::new(file), &mut out, workspace, cfg)
    }
}

/// Evaluate every listed script in order (blank lines and `#` comments are
/// skipped; surrounding whitespace is trimmed) and write one JSON line per
/// script to `out`, flushing after each.
pub fn run_lines(
    input: impl BufRead,
    out: &mut impl Write,
    workspace: Option<&Path>,
    cfg: &LoadConfig,
) -> Result<BatchSummary> {
    let mut summary = BatchSummary::default();
    for line in input.lines() {
        let line = line.context("failed to read the batch list")?;
        let entry = line.trim();
        if entry.is_empty() || entry.starts_with('#') {
            continue;
        }
        summary.scripts += 1;
        let record = eval_one(summary.scripts, entry, workspace, cfg);
        if record.exit_code != 0 {
            summary.failed += 1;
        }
        serde_json::to_writer(&mut *out, &record).context("failed to encode a batch record")?;
        out.write_all(b"\n")
            .and_then(|()| out.flush())
            .context("failed to write a batch record")?;
    }
    Ok(summary)
}

/// One fully isolated `eval` request (fresh host, budget and trace).
fn eval_one(seq: u64, script: &str, workspace: Option<&Path>, cfg: &LoadConfig) -> BatchRecord {
    let mut trace = RequestTrace::begin("eval", "cli", None);
    let mut budget = cfg.budget();
    let path = Path::new(script);
    let result = fs::read_to_string(path)
        .with_context(|| format!("failed to read script {script}"))
        .and_then(|source| {
            trace
                .stage("eval", &mut budget, |b| {
                    vm::eval_source(&source, workspace.map(Path::to_path_buf), b)
                })
                .with_context(|| format!("failed to evaluate {script}"))
        });
    match result {
        Ok(report) => {
            vm::trace_eval(&mut trace, &report);
            trace.end(0, None, None);
            BatchRecord {
                seq,
                script: script.to_string(),
                exit_code: 0,
                report: Some(report),
                error_code: None,
                message: None,
            }
        }
        Err(err) => {
            let code = err.trace_code();
            let message = format!("{err:#}");
            trace.end(SCRIPT_FAILED, code, Some(&format!("error: {message}")));
            BatchRecord {
                seq,
                script: script.to_string(),
                exit_code: SCRIPT_FAILED,
                report: None,
                error_code: code.map(|c| c.as_str()),
                message: Some(message),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;
    use std::io::Cursor;

    fn run_batch(list: &str, workspace: Option<&Path>) -> (BatchSummary, Vec<Value>) {
        let mut out = Vec::new();
        let summary = run_lines(
            Cursor::new(list),
            &mut out,
            workspace,
            &LoadConfig::default(),
        )
        .unwrap();
        let text = String::from_utf8(out).unwrap();
        let records = text
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        (summary, records)
    }

    /// The record minus its batch position (what must not depend on order).
    fn strip_seq(mut v: Value) -> Value {
        if let Some(m) = v.as_object_mut() {
            m.remove("seq");
        }
        v
    }

    #[test]
    fn skips_blank_and_comment_lines_and_reports_missing_scripts() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("missing.js");
        let list = format!("\n# comment\n  {}  \n\n", missing.display());
        let (summary, records) = run_batch(&list, None);
        assert_eq!(
            summary,
            BatchSummary {
                scripts: 1,
                failed: 1
            }
        );
        assert_eq!(summary.exit_code(), 2);
        assert_eq!(records.len(), 1);
        assert_eq!(records[0]["seq"], 1);
        assert_eq!(records[0]["exit_code"], 2);
        assert_eq!(records[0]["script"], missing.display().to_string());
        assert!(records[0].get("report").is_none());
        let msg = records[0]["message"].as_str().unwrap();
        assert!(msg.contains("failed to read script"), "{msg}");
        // An empty list is a successful no-op.
        let (summary, records) = run_batch("\n# nothing\n", None);
        assert_eq!(summary, BatchSummary::default());
        assert_eq!(summary.exit_code(), 0);
        assert!(records.is_empty());
    }

    #[test]
    fn every_script_is_isolated_and_order_independent() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a.js");
        let b = dir.path().join("b.js");
        let c = dir.path().join("c.js");
        fs::write(
            &a,
            "const p = new plc.Project({ name: 'A', dialect: 'rockwell_logix' });\n\
             p.globalTag({ name: 'Run', type: 'BOOL' });\n\
             p.pou({ name: 'Main' }).rung(plc.ld.xic('Run'), plc.ld.ote('Out'));\n\
             return p.info().name;",
        )
        .unwrap();
        // Would see A's project (handle 1) if host state leaked across scripts.
        fs::write(
            &b,
            "const p = new plc.Project({ name: 'B' });\n\
             p.pou({ name: 'Other' });\n\
             return p.id;",
        )
        .unwrap();
        // Burns its budget; the next script must still get a full one.
        fs::write(&c, "let i = 0; while (true) { i++; }").unwrap();
        let (a, b, c) = (a.display(), b.display(), c.display());
        let (s1, fwd) = run_batch(&format!("{a}\n{b}\n{c}\n{a}\n"), None);
        let (s2, rev) = run_batch(&format!("{c}\n{b}\n{a}\n{b}\n"), None);
        assert_eq!((s1.scripts, s2.scripts), (4, 4));
        let seqs: Vec<_> = fwd.iter().map(|r| r["seq"].as_u64().unwrap()).collect();
        assert_eq!(seqs, [1, 2, 3, 4]);
        // Same script -> identical record, whatever ran before it.
        assert_eq!(strip_seq(fwd[0].clone()), strip_seq(fwd[3].clone()));
        assert_eq!(strip_seq(fwd[0].clone()), strip_seq(rev[2].clone()));
        assert_eq!(strip_seq(fwd[1].clone()), strip_seq(rev[1].clone()));
        assert_eq!(strip_seq(rev[1].clone()), strip_seq(rev[3].clone()));
        // The runaway script fails the same way in both orders (its message may
        // carry timing, so only the verdict is compared).
        for key in ["exit_code", "error_code"] {
            assert_eq!(fwd[2][key], rev[0][key], "{key}");
        }
        if plc_vm::js_vm_available() {
            assert_eq!((s1.failed, s2.failed), (1, 1));
            let a_rec = &fwd[0]["report"];
            assert_eq!(a_rec["value"], "A");
            assert_eq!(a_rec["projects"].as_array().unwrap().len(), 1);
            assert_eq!(a_rec["projects"][0]["id"], 1);
            assert!(a_rec["projects"][0]["semantic_fingerprint"].is_string());
            let b_rec = &fwd[1]["report"];
            assert_eq!(b_rec["value"], 1, "handle counter leaked: {b_rec}");
            assert_eq!(b_rec["projects"].as_array().unwrap().len(), 1);
            assert_eq!(b_rec["projects"][0]["name"], "B");
            assert_ne!(
                a_rec["projects"][0]["semantic_fingerprint"],
                b_rec["projects"][0]["semantic_fingerprint"]
            );
            assert_eq!(fwd[2]["exit_code"], 2);
            assert_eq!(fwd[2]["error_code"], "BUDGET_EXCEEDED");
        } else {
            assert_eq!((s1.failed, s2.failed), (4, 4));
            for r in fwd.iter().chain(&rev) {
                assert_eq!(r["error_code"], "TOOL_UNAVAILABLE", "{r}");
            }
        }
    }
}
