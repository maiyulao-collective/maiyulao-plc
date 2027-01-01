//! End-to-end tests of `maiyulao-plc eval --batch` (issue #25): one resident
//! process streams many scripts, answers one flushed JSON line per script, and
//! never lets state, budget or fingerprints leak from one script to the next.

use serde_json::Value;
use std::ffi::OsStr;
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::path::Path;
#[cfg(feature = "js-vm")]
use std::path::PathBuf;
use std::process::{Child, ChildStdout, Command, Output, Stdio};

const BIN: &str = env!("CARGO_BIN_EXE_maiyulao-plc");

fn run<I, S>(args: I) -> Output
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    Command::new(BIN)
        .args(args)
        .output()
        .expect("failed to spawn maiyulao-plc")
}

fn describe(out: &Output) -> String {
    format!(
        "exit={:?}\nstdout={}\nstderr={}",
        out.status.code(),
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

fn records(out: &Output) -> Vec<Value> {
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .map(|l| serde_json::from_str(l).unwrap_or_else(|e| panic!("{e}: {l}")))
        .collect()
}

/// Resident worker driven line by line over stdin.
struct Worker {
    child: Child,
    stdout: BufReader<ChildStdout>,
}

impl Worker {
    fn spawn(extra: &[&OsStr]) -> Self {
        let mut child = Command::new(BIN)
            .arg("eval")
            .args(extra)
            .args(["--batch", "-"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("failed to spawn maiyulao-plc eval --batch -");
        let stdout = BufReader::new(child.stdout.take().expect("stdout"));
        Self { child, stdout }
    }

    /// Send one script and wait for ITS answer before sending the next one
    /// (proves every record is flushed while the process stays resident).
    fn eval(&mut self, script: &Path) -> Value {
        let stdin = self.child.stdin.as_mut().expect("stdin");
        writeln!(stdin, "{}", script.display()).expect("write script path");
        stdin.flush().expect("flush");
        let mut line = String::new();
        self.stdout.read_line(&mut line).expect("read record");
        serde_json::from_str(&line).unwrap_or_else(|e| panic!("{e}: {line:?}"))
    }

    fn finish(mut self) -> i32 {
        drop(self.child.stdin.take());
        let status = self.child.wait().expect("wait");
        status.code().expect("exit code")
    }
}

#[cfg(feature = "js-vm")]
fn fixtures() -> Vec<PathBuf> {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures");
    let mut all: Vec<PathBuf> = fs::read_dir(&dir)
        .expect("fixtures dir")
        .flatten()
        .map(|e| e.path())
        .filter(|p| !p.to_string_lossy().ends_with(".scenario.json"))
        .collect();
    all.sort();
    all
}

#[test]
fn batch_cli_contract_and_list_file() {
    let dir = tempfile::tempdir().expect("tempdir");
    // SCRIPT and --batch are exclusive; neither is an argument error.
    let both = run(["eval", "s.js", "--batch", "-"]);
    assert_eq!(both.status.code(), Some(2), "{}", describe(&both));
    let none = run(["eval"]);
    assert_eq!(none.status.code(), Some(2), "{}", describe(&none));
    // Unreadable list file: exit 2, nothing on stdout.
    let missing = run([
        OsStr::new("eval"),
        OsStr::new("--batch"),
        dir.path().join("nope.txt").as_os_str(),
    ]);
    assert_eq!(missing.status.code(), Some(2), "{}", describe(&missing));
    assert!(missing.stdout.is_empty());
    // Empty list: success, no records.
    let empty = dir.path().join("empty.txt");
    fs::write(&empty, "# nothing\n\n").expect("list");
    let out = run([OsStr::new("eval"), OsStr::new("--batch"), empty.as_os_str()]);
    assert_eq!(out.status.code(), Some(0), "{}", describe(&out));
    assert!(out.stdout.is_empty());
    // A list with a missing script reports it in-band and exits 2.
    let list = dir.path().join("list.txt");
    let ghost = dir.path().join("ghost.js");
    fs::write(&list, format!("{}\n", ghost.display())).expect("list");
    let out = run([OsStr::new("eval"), OsStr::new("--batch"), list.as_os_str()]);
    assert_eq!(out.status.code(), Some(2), "{}", describe(&out));
    let recs = records(&out);
    assert_eq!(recs.len(), 1, "{}", describe(&out));
    assert_eq!(recs[0]["seq"], 1);
    assert_eq!(recs[0]["exit_code"], 2);
    assert_eq!(recs[0]["script"], ghost.display().to_string());
}

#[cfg(not(feature = "js-vm"))]
#[test]
fn batch_without_js_vm_is_honest_per_script() {
    let dir = tempfile::tempdir().expect("tempdir");
    let script = dir.path().join("s.js");
    fs::write(&script, "return 1;").expect("script");
    let mut worker = Worker::spawn(&[]);
    for seq in 1..=3 {
        let rec = worker.eval(&script);
        assert_eq!(rec["seq"], seq);
        assert_eq!(rec["exit_code"], 2);
        assert_eq!(rec["error_code"], "TOOL_UNAVAILABLE", "{rec}");
        assert!(rec.get("report").is_none());
    }
    assert_eq!(worker.finish(), 2);
}

/// Decompile every fixture once (expected fingerprint, code file).
#[cfg(feature = "js-vm")]
fn decompiled(dir: &Path) -> Vec<(PathBuf, Value)> {
    fixtures()
        .iter()
        .enumerate()
        .map(|(i, path)| {
            let code = dir.join(format!("f{i}.js"));
            let out = run([
                OsStr::new("decompile"),
                path.as_os_str(),
                OsStr::new("-o"),
                code.as_os_str(),
            ]);
            assert_eq!(out.status.code(), Some(0), "{}", describe(&out));
            let rep: Value = serde_json::from_slice(&out.stdout).expect("decompile json");
            (code, rep["meta"]["semantic_fingerprint"].clone())
        })
        .collect()
}

#[cfg(feature = "js-vm")]
#[test]
fn batch_l5_is_order_independent_and_matches_single_eval() {
    let dir = tempfile::tempdir().expect("tempdir");
    let items = decompiled(dir.path());
    assert!(items.len() >= 8);
    // A runaway script between the fixtures must not poison later ones.
    let runaway = dir.path().join("runaway.js");
    fs::write(&runaway, "let i = 0; while (true) { i++; }").expect("script");
    let forward: Vec<usize> = (0..items.len()).collect();
    let reverse: Vec<usize> = (0..items.len()).rev().collect();
    let mut seen: Vec<Option<Value>> = vec![None; items.len()];
    for order in [forward, reverse] {
        let mut worker = Worker::spawn(&[]);
        let mut seq = 0;
        for (pos, &i) in order.iter().enumerate() {
            let (code, expected) = &items[i];
            seq += 1;
            let rec = worker.eval(code);
            assert_eq!(rec["seq"], seq);
            assert_eq!(rec["exit_code"], 0, "{rec}");
            let projects = rec["report"]["projects"].as_array().expect("projects");
            assert_eq!(
                projects.len(),
                1,
                "state leaked into {}: {rec}",
                code.display()
            );
            assert_eq!(projects[0]["id"], 1, "handle counter leaked");
            assert_eq!(
                &projects[0]["semantic_fingerprint"], expected,
                "L5 mismatch"
            );
            let report = rec["report"].clone();
            match &seen[i] {
                Some(prev) => assert_eq!(prev, &report, "order-dependent result"),
                None => seen[i] = Some(report),
            }
            if pos == 0 {
                seq += 1;
                let bad = worker.eval(&runaway);
                assert_eq!(bad["seq"], seq);
                assert_eq!(bad["error_code"], "BUDGET_EXCEEDED", "{bad}");
            }
        }
        assert_eq!(worker.finish(), 2, "a failed script makes the batch exit 2");
    }
    // Batch records equal a cold single `eval` of the same script.
    let (code, _) = &items[0];
    let single = run([OsStr::new("eval"), code.as_os_str()]);
    assert_eq!(single.status.code(), Some(0), "{}", describe(&single));
    let single: Value = serde_json::from_slice(&single.stdout).expect("eval json");
    assert_eq!(Some(single), seen[0]);
}

#[cfg(feature = "js-vm")]
#[test]
fn batch_honours_workspace_and_fuel_per_script() {
    let dir = tempfile::tempdir().expect("tempdir");
    let save = dir.path().join("save.js");
    fs::write(
        &save,
        "const p = new plc.Project({ name: 'Ws' });\n\
         p.pou({ name: 'Main' }).rung(plc.ld.xic('A'), plc.ld.ote('B'));\n\
         p.save('out.plc.json', { overwrite: true }); return p.info().name;",
    )
    .expect("script");
    let ws = dir.path().as_os_str();
    let mut worker = Worker::spawn(&[OsStr::new("--workspace"), ws]);
    for _ in 0..2 {
        let rec = worker.eval(&save);
        assert_eq!(rec["exit_code"], 0, "{rec}");
        assert_eq!(rec["report"]["value"], "Ws");
    }
    assert_eq!(worker.finish(), 0);
    assert!(dir.path().join("out.plc.json").exists());
    // Without --workspace every script is sandboxed.
    let mut worker = Worker::spawn(&[]);
    let rec = worker.eval(&save);
    assert_eq!(rec["error_code"], "SANDBOX_VIOLATION", "{rec}");
    assert_eq!(worker.finish(), 2);
    // --fuel-steps is a per-script budget, refilled for every script.
    let tiny = dir.path().join("tiny.js");
    fs::write(&tiny, "return 1;").expect("script");
    // EOF before any script: a clean, successful no-op.
    assert_eq!(Worker::spawn(&[]).finish(), 0);
    let list = dir.path().join("list.txt");
    fs::write(&list, format!("{0}\n{0}\n{0}\n", tiny.display())).expect("list");
    let out = run([
        OsStr::new("--fuel-steps"),
        OsStr::new("100000"),
        OsStr::new("eval"),
        OsStr::new("--batch"),
        list.as_os_str(),
    ]);
    assert_eq!(out.status.code(), Some(0), "{}", describe(&out));
    let recs = records(&out);
    assert_eq!(recs.len(), 3);
    for r in &recs {
        assert_eq!(r["report"]["value"], 1, "{r}");
    }
}
