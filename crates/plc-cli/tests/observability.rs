//! Observability end-to-end tests (`docs/OBSERVABILITY_AND_CI_SPEC_V1.md` §5):
//! stdout purity under `mcp`, the JSONL flight-recorder lifecycle, node
//! suppression reconciliation, `doctor --replay` validation, log redaction /
//! UTF-8 truncation and SEP-414 `traceparent` propagation.

use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

const BIN: &str = env!("CARGO_BIN_EXE_maiyulao-plc");
const TRACEPARENT: &str = "00-0af7651916cd43dd8448eb211c80319c-00f067aa0ba902b7-01";

fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/fixtures")
        .join(name)
}

/// A clean command: no inherited log / trace settings, optional journal.
fn cmd(journal: Option<&Path>) -> Command {
    let mut c = Command::new(BIN);
    for var in [
        "PLC_LOG",
        "RUST_LOG",
        "MAIYULAO_PLC_TRACE_JSONL",
        "MAIYULAO_PLC_TRACE_NODE_LIMIT",
    ] {
        c.env_remove(var);
    }
    if let Some(j) = journal {
        c.env("MAIYULAO_PLC_TRACE_JSONL", j);
    }
    c
}

fn run(c: &mut Command) -> Output {
    c.output().expect("spawn maiyulao-plc")
}

fn records(journal: &Path) -> Vec<Value> {
    fs::read_to_string(journal)
        .expect("journal")
        .lines()
        .map(|l| serde_json::from_str(l).expect("journal line is JSON"))
        .collect()
}

fn by_request(recs: &[Value]) -> BTreeMap<String, Vec<Value>> {
    let mut out: BTreeMap<String, Vec<Value>> = BTreeMap::new();
    for r in recs {
        let id = r["trace_id"].as_str().unwrap().to_string();
        out.entry(id).or_default().push(r.clone());
    }
    out
}

fn replay(journal: &Path, extra: &[&str]) -> (i32, Value) {
    let out = run(cmd(None)
        .args(["doctor", "--json", "--replay"])
        .arg(journal)
        .args(extra));
    let v = serde_json::from_slice(&out.stdout).unwrap_or(Value::Null);
    (out.status.code().unwrap_or(-1), v)
}

fn node_counts(recs: &[Value]) -> BTreeMap<String, u64> {
    let mut m = BTreeMap::new();
    for r in recs.iter().filter(|r| r["kind"] == "trace.node") {
        *m.entry(r["stage"].as_str().unwrap().to_string())
            .or_insert(0) += 1;
    }
    m
}

#[test]
fn mcp_stdout_is_pure_json_rpc_with_debug_logs_and_trace() {
    let dir = tempfile::tempdir().unwrap();
    let journal = dir.path().join("trace.jsonl");
    let stderr_path = dir.path().join("stderr.log");
    let mut child = cmd(Some(&journal))
        .arg("mcp")
        .env("PLC_LOG", "debug")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::from(File::create(&stderr_path).unwrap()))
        .spawn()
        .expect("spawn mcp");
    let stdout = child.stdout.take().unwrap();
    let (tx, rx) = mpsc::channel::<String>();
    let reader = thread::spawn(move || {
        for line in BufReader::new(stdout).lines() {
            let Ok(line) = line else { break };
            if tx.send(line).is_err() {
                break;
            }
        }
    });
    let mut stdin = child.stdin.take().unwrap();
    let mut send = |msg: Value| {
        writeln!(stdin, "{msg}").unwrap();
        stdin.flush().unwrap();
    };
    let mut lines = Vec::new();
    let wait_for = |id: u64, lines: &mut Vec<String>| loop {
        let line = rx.recv_timeout(Duration::from_secs(30)).expect("response");
        lines.push(line.clone());
        let v: Value = serde_json::from_str(&line).unwrap_or(Value::Null);
        if v["id"] == id {
            return v;
        }
    };
    send(
        json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {
        "protocolVersion": "2025-03-26", "capabilities": {},
        "clientInfo": {"name": "obs-e2e", "version": "0"}}}),
    );
    wait_for(1, &mut lines);
    send(json!({"jsonrpc": "2.0", "method": "notifications/initialized"}));
    let motor = fixture("motor.L5X").display().to_string();
    let calls = [
        (2, "plc_inspect", Some(TRACEPARENT)),
        (3, "plc_lint", None),
        (4, "plc_inspect", Some("00-zzzz-bad-01")),
    ];
    for (id, tool, tp) in calls {
        let mut params = json!({"name": tool, "arguments": {"path": motor}});
        if let Some(tp) = tp {
            params["_meta"] = json!({ "traceparent": tp });
        }
        send(json!({"jsonrpc": "2.0", "id": id, "method": "tools/call", "params": params}));
        let resp = wait_for(id, &mut lines);
        assert!(resp["error"].is_null(), "{resp:#}");
    }
    send(json!({"jsonrpc": "2.0", "id": 5, "method": "tools/call",
        "params": {"name": "plc_inspect", "arguments": {"path": "/definitely/missing.L5X"}}}));
    wait_for(5, &mut lines);
    drop(send);
    drop(stdin); // closing stdin ends the stdio transport
    let status = child.wait().unwrap();
    reader.join().unwrap();
    lines.extend(rx.try_iter());
    assert!(status.success(), "{status:?}");

    // 1. Every non-empty stdout line is a JSON-RPC message.
    for line in lines.iter().filter(|l| !l.trim().is_empty()) {
        let v: Value = serde_json::from_str(line).unwrap_or_else(|e| panic!("{e}: {line}"));
        assert_eq!(v["jsonrpc"], "2.0", "{line}");
    }
    // 2. The debug logs went to stderr, as JSON lines.
    let stderr = fs::read_to_string(&stderr_path).unwrap();
    assert!(stderr.contains("\"level\":\"debug\""), "{stderr}");
    for line in stderr.lines().filter(|l| !l.trim().is_empty()) {
        let v: Value = serde_json::from_str(line).unwrap_or_else(|e| panic!("{e}: {line}"));
        assert!(
            v["level"].is_string() && v["trace_id"].is_string(),
            "{line}"
        );
    }
    assert!(!stderr.contains("notifications/message"));

    // 3. SEP-414: the valid traceparent's trace id is propagated, the bad one is not.
    let recs = records(&journal);
    let reqs = by_request(&recs);
    assert_eq!(reqs.len(), 4, "{recs:#?}");
    let tp_req = &reqs["0af7651916cd43dd8448eb211c80319c"];
    assert_eq!(tp_req[0]["traceparent"], TRACEPARENT);
    assert_eq!(tp_req[0]["transport"], "mcp_stdio");
    let begins: Vec<&Value> = recs.iter().filter(|r| r["kind"] == "trace.begin").collect();
    assert_eq!(begins[2]["command"], "plc_inspect");
    assert!(begins[2]["traceparent"].is_null());
    assert_eq!(begins[2]["trace_id"].as_str().unwrap().len(), 32);
    assert!(stderr.contains("ignoring malformed _meta.traceparent"));

    // 4. Replay: complete, cache hits of the shared snapshot cache, the failed call counted.
    let (code, report) = replay(&journal, &[]);
    assert_eq!(code, 0, "{report:#}");
    assert_eq!(report["complete"], true);
    assert_eq!(report["requests_matched"], 4);
    assert_eq!(report["requests_with_errors"], 1);
    assert_eq!(report["cache_misses"], 1);
    assert_eq!(report["cache_hits"], 2);
    assert!(report["total_fuel_steps_used"].as_u64().unwrap() > 0);
}

#[test]
fn cli_records_the_complete_four_event_lifecycle() {
    let dir = tempfile::tempdir().unwrap();
    let journal = dir.path().join("t.jsonl");
    let out = run(cmd(Some(&journal))
        .env("PLC_LOG", "debug")
        .args(["lint", "--fail-on", "never"])
        .arg(fixture("motor.L5X")));
    assert_eq!(out.status.code(), Some(0));
    serde_json::from_slice::<Value>(&out.stdout).expect("stdout stays pure JSON");
    let recs = records(&journal);
    let kinds: Vec<&str> = recs.iter().map(|r| r["kind"].as_str().unwrap()).collect();
    assert_eq!(kinds.first(), Some(&"trace.begin"));
    assert_eq!(kinds.last(), Some(&"trace.end"));
    for k in ["trace.step", "trace.node"] {
        assert!(kinds.contains(&k), "{kinds:?}");
    }
    for (i, r) in recs.iter().enumerate() {
        assert_eq!(r["v"], 1);
        assert_eq!(r["seq"], i as u64);
        assert!(r["ts_unix_ms"].is_u64());
    }
    assert_eq!(recs[0]["command"], "lint");
    let cache = recs.iter().find(|r| r["stage"] == "cache").unwrap();
    assert_eq!(cache["cache_hit"], false);
    assert!(cache["fuel_steps_used"].as_u64().unwrap() > 0);
    assert_eq!(cache["fuel_limit"], 10_000_000);
    let node = recs.iter().find(|r| r["kind"] == "trace.node").unwrap();
    assert_eq!(node["stage"], "lint");
    assert_eq!(node["disposition"], "flagged");
    let end = recs.last().unwrap();
    assert_eq!(end["outcome"], "ok");
    assert_eq!(end["exit_code"], 0);
    assert_eq!(end["semantic_fingerprint"].as_str().unwrap().len(), 64);
    let l = &end["ledger_summary"];
    let n = |k: &str| l[k].as_u64().unwrap();
    assert_eq!(
        n("exact_preserved") + n("unknown_bagged") + n("degraded_or_dropped"),
        n("source_items_total")
    );
    assert_eq!(end["node_events_suppressed"], 0);
    assert_eq!(end["node_events_suppressed_by_stage"], json!({}));
}

#[test]
fn node_suppression_reconciles_with_the_full_run() {
    let dir = tempfile::tempdir().unwrap();
    let input = fixture("plcopen_fbd_sfc_edge.xml");
    let full = dir.path().join("full.jsonl");
    let limited = dir.path().join("limited.jsonl");
    for (journal, limit) in [(&full, "full"), (&limited, "1")] {
        let out = run(cmd(Some(journal))
            .env("MAIYULAO_PLC_TRACE_NODE_LIMIT", limit)
            .arg("inspect")
            .arg(&input));
        assert_eq!(out.status.code(), Some(0));
    }
    let all = node_counts(&records(&full));
    assert!(
        all.values().any(|n| *n > 1),
        "needs >1 node in a stage: {all:?}"
    );
    let recs = records(&limited);
    let written = node_counts(&recs);
    let end = recs.last().unwrap();
    assert_eq!(recs[0]["node_limit"], 1);
    assert!(records(&full)[0]["node_limit"].is_null());
    let mut expect_total = 0;
    for (stage, n) in &all {
        let w = written.get(stage).copied().unwrap_or(0);
        assert_eq!(w, (*n).min(1), "{stage}");
        let s = end["node_events_suppressed_by_stage"][stage]
            .as_u64()
            .unwrap_or(0);
        assert_eq!(w + s, *n, "{stage}");
        expect_total += n - w;
    }
    assert!(expect_total > 0);
    assert_eq!(end["node_events_suppressed"], expect_total);
    let (code, report) = replay(&limited, &[]);
    assert_eq!(code, 0);
    assert_eq!(report["entity_events_suppressed"], expect_total);
    assert_eq!(
        report["entity_events_suppressed_by_stage"],
        end["node_events_suppressed_by_stage"]
    );

    // An invalid limit falls back to 256 with one stderr warning.
    let bad = dir.path().join("bad.jsonl");
    let out = run(cmd(Some(&bad))
        .env("MAIYULAO_PLC_TRACE_NODE_LIMIT", "0")
        .arg("inspect")
        .arg(&input));
    assert!(String::from_utf8_lossy(&out.stderr).contains("MAIYULAO_PLC_TRACE_NODE_LIMIT"));
    assert_eq!(records(&bad)[0]["node_limit"], 256);
}

fn good_journal(dir: &Path) -> (PathBuf, Vec<String>) {
    let journal = dir.join("good.jsonl");
    let ok = run(cmd(Some(&journal))
        .args(["lint", "--fail-on", "never"])
        .arg(fixture("motor.L5X")));
    assert_eq!(ok.status.code(), Some(0));
    let bad = run(cmd(Some(&journal)).args(["inspect", "/definitely/missing.L5X"]));
    assert_eq!(bad.status.code(), Some(2));
    let text = fs::read_to_string(&journal).unwrap();
    (journal, text.lines().map(str::to_string).collect())
}

fn kinds_of(report: &Value) -> Vec<String> {
    let events = report["events"].as_array().unwrap();
    events
        .iter()
        .map(|e| e["kind"].as_str().unwrap().to_string())
        .collect()
}

#[test]
fn doctor_replay_validates_and_filters() {
    let dir = tempfile::tempdir().unwrap();
    let (journal, lines) = good_journal(dir.path());

    // Valid log with a historical error request: exit 0.
    let (code, report) = replay(&journal, &[]);
    assert_eq!(code, 0, "{report:#}");
    assert_eq!(report["schema_version"], 1);
    assert_eq!(report["complete"], true);
    assert_eq!(report["requests_with_errors"], 1);
    assert_eq!(kinds_of(&report).len(), lines.len());

    // --trace-id / --pou / --node / paging.
    let first: Value = serde_json::from_str(&lines[0]).unwrap();
    let id = first["trace_id"].as_str().unwrap();
    let (_, r) = replay(&journal, &["--trace-id", id]);
    assert_eq!(r["requests_matched"], 1);
    let node: Value = lines
        .iter()
        .map(|l| serde_json::from_str::<Value>(l).unwrap())
        .find(|v| v["kind"] == "trace.node")
        .unwrap();
    let pou = node["pou"].as_str().unwrap().to_ascii_uppercase();
    let (_, r) = replay(&journal, &["--pou", &pou]);
    assert_eq!(r["requests_matched"], 1);
    let kinds = kinds_of(&r);
    assert!(kinds.contains(&"trace.begin".to_string()));
    assert!(kinds.contains(&"trace.end".to_string()));
    assert!(!kinds.contains(&"trace.step".to_string()));
    let (_, r) = replay(&journal, &["--node", node["node_id"].as_str().unwrap()]);
    assert_eq!(r["requests_matched"], 1);
    let (_, r) = replay(&journal, &["--node", "no-such-node"]);
    assert_eq!(r["requests_matched"], 0);
    let (_, r) = replay(&journal, &["--limit", "2"]);
    assert_eq!(kinds_of(&r).len(), 2);
    assert_eq!(r["truncated"], true);
    assert_eq!(r["next_offset"], 2);
    let (_, r) = replay(&journal, &["--offset", "2", "--limit", "1000"]);
    assert_eq!(kinds_of(&r).len(), lines.len() - 2);
    assert_eq!(replay(&journal, &["--limit", "1001"]).0, 2);
    assert_eq!(replay(&journal, &["--limit", "0"]).0, 2);
    // Filters need --replay.
    let out = run(cmd(None).args(["doctor", "--pou", "Main"]));
    assert_eq!(out.status.code(), Some(2));

    // Human output stays on stdout and never executes anything.
    let out = run(cmd(None).arg("doctor").arg("--replay").arg(&journal));
    assert_eq!(out.status.code(), Some(0));
    assert!(String::from_utf8_lossy(&out.stdout).contains("requests matched: 2"));
}

#[test]
fn doctor_replay_rejects_damaged_journals_with_exit_2() {
    let dir = tempfile::tempdir().unwrap();
    let (_, lines) = good_journal(dir.path());
    let write = |name: &str, body: String| {
        let p = dir.path().join(name);
        fs::write(&p, body).unwrap();
        p
    };
    let joined = |ls: &[String]| ls.iter().map(|l| format!("{l}\n")).collect::<String>();
    let all = joined(&lines);
    let mut bumped: Value = serde_json::from_str(&lines[1]).unwrap();
    bumped["v"] = json!(2);
    let mut bad_version = lines.clone();
    bad_version[1] = bumped.to_string();
    let mut gap = lines.clone();
    gap.remove(1);
    let mut dup = lines.clone();
    dup.insert(1, lines[1].clone());
    let mut corrupt = lines.clone();
    corrupt[2] = "{not json".into();
    let cases = [
        (
            "truncated",
            write("t.jsonl", all[..all.len() - 1].to_string()),
            "PARSE_ERROR",
        ),
        (
            "half line",
            write("h.jsonl", all[..all.len() - 20].to_string()),
            "PARSE_ERROR",
        ),
        (
            "version",
            write("v.jsonl", joined(&bad_version)),
            "PARSE_ERROR",
        ),
        ("gap", write("g.jsonl", joined(&gap)), "VERIFY_FAILED"),
        ("duplicate", write("d.jsonl", joined(&dup)), "VERIFY_FAILED"),
        ("corrupt", write("c.jsonl", joined(&corrupt)), "PARSE_ERROR"),
        (
            "oversized",
            write("b.jsonl", format!("{}\n", "x".repeat(70 * 1024))),
            "PARSE_ERROR",
        ),
        ("missing", dir.path().join("missing.jsonl"), "IO_ERROR"),
    ];
    for (what, path, code) in cases {
        let (exit, v) = replay(&path, &[]);
        assert_eq!(exit, 2, "{what}: {v:#}");
        assert_eq!(v["ok"], false, "{what}");
        assert_eq!(v["error_code"], code, "{what}: {v:#}");
    }
    // An unfinished request (no trace.end) is readable but not complete.
    let (exit, v) = replay(&write("open.jsonl", joined(&lines[..2])), &[]);
    assert_eq!(exit, 0);
    assert_eq!(v["complete"], false);
}

#[test]
fn logs_redact_secrets_and_truncate_on_utf8_boundaries() {
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("plc.log");
    let missing = dir
        .path()
        .join("工程".repeat(40))
        .join("token=SUPERSECRET123")
        .join("x.L5X");
    let out = run(cmd(None)
        .env("API_KEY", "sk-live-NEVER")
        .args(["--log-format", "json", "--log-level", "debug", "--log-file"])
        .arg(&log)
        .arg("inspect")
        .arg(&missing));
    assert_eq!(out.status.code(), Some(2));
    let stderr = String::from_utf8(out.stderr).expect("stderr is valid UTF-8");
    let file = fs::read_to_string(&log).expect("log file is valid UTF-8");
    for text in [&stderr, &file] {
        assert!(!text.contains("SUPERSECRET123"), "{text}");
        assert!(!text.contains("sk-live-NEVER"));
        assert!(text.contains("[REDACTED]"));
        let line = text
            .lines()
            .find(|l| l.contains("\"level\":\"error\""))
            .expect("error record");
        let v: Value = serde_json::from_str(line).unwrap();
        let msg = v["message"].as_str().unwrap();
        assert!(msg.starts_with("error: failed to load"), "{msg}");
        assert_eq!(msg.chars().count(), 140 + 1 + 32, "{msg}");
        assert!(msg.contains('…'));
        assert_eq!(v["error_code"], "IO_ERROR");
    }
    // The pretty format is plain text on stderr, still never on stdout.
    let out = run(cmd(None).args([
        "--log-format",
        "pretty",
        "inspect",
        "/definitely/missing.L5X",
    ]));
    assert!(out.stdout.is_empty());
    assert!(String::from_utf8_lossy(&out.stderr).starts_with("ERROR cli: error:"));
}

#[test]
fn doctor_reports_runtime_honestly_without_leaking_paths() {
    let dir = tempfile::tempdir().unwrap();
    let journal = dir.path().join("secret-location.jsonl");
    let out = run(cmd(Some(&journal)).args(["doctor", "--json"]));
    assert_eq!(out.status.code(), Some(0));
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["trace_enabled"], true);
    assert_eq!(v["trace_path_set"], true);
    assert_eq!(v["vendor_ide_tested"], false);
    assert_eq!(v["log_level"], "warn");
    assert!(v["js_vm_available"].is_boolean() && v["ironplcc_available"].is_boolean());
    assert!(!String::from_utf8_lossy(&out.stdout).contains("secret-location"));
    // Replaying the live journal never appends to it.
    let before = fs::read_to_string(&journal).unwrap();
    let out = run(cmd(Some(&journal))
        .args(["doctor", "--json", "--replay"])
        .arg(&journal));
    assert_eq!(out.status.code(), Some(0));
    assert_eq!(fs::read_to_string(&journal).unwrap(), before);
}

#[test]
fn decompile_and_eval_are_traced() {
    let dir = tempfile::tempdir().unwrap();
    let journal = dir.path().join("t.jsonl");
    let js = dir.path().join("motor.js");
    let out = run(cmd(Some(&journal))
        .arg("decompile")
        .arg(fixture("motor_seal_in.plc.json"))
        .arg("-o")
        .arg(&js));
    assert_eq!(out.status.code(), Some(0));
    let dec: Value = serde_json::from_slice(&out.stdout).unwrap();
    let out = run(cmd(Some(&journal)).arg("eval").arg(&js));
    let recs = records(&journal);
    let reqs = by_request(&recs);
    assert_eq!(reqs.len(), 2);
    let eval = reqs.values().find(|r| r[0]["command"] == "eval").unwrap();
    let step = eval.iter().find(|r| r["stage"] == "eval").unwrap();
    let end = eval.last().unwrap();
    let fingerprint = &dec["meta"]["semantic_fingerprint"];
    if out.status.code() == Some(0) {
        assert_eq!(step["outcome"], "ok");
        let preserved = |r: &&Value| r["kind"] == "trace.node" && r["disposition"] == "preserved";
        assert!(eval.iter().any(|r| preserved(&r)));
        assert_eq!(&end["semantic_fingerprint"], fingerprint);
    } else {
        assert_eq!(step["error_code"], "TOOL_UNAVAILABLE");
        assert_eq!(end["error_code"], "TOOL_UNAVAILABLE");
        assert_eq!(end["exit_code"], 2);
    }
    let decompile = reqs
        .values()
        .find(|r| r[0]["command"] == "decompile")
        .unwrap();
    assert!(decompile.iter().any(|r| r["stage"] == "decompile"));
    assert_eq!(
        &decompile.last().unwrap()["semantic_fingerprint"],
        fingerprint
    );
}
