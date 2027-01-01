//! Cross-crate end-to-end tests that spawn the real `maiyulao-plc` binary.
//!
//! Every test drives the compiled CLI exactly like a user or an AI agent would
//! (`inspect` → `convert` → `render` → `lint` → `diff` → `export-st` → `sim-run`
//! → `sim-probe` → `mcp`), so the whole `plc-io` / `plc-ir` / `plc-render` /
//! `plc-lint` / `plc-sim` / `plc-cli` stack is exercised through its public
//! process boundary instead of library calls.

use serde_json::{json, Value};
use std::ffi::OsStr;
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{ChildStdin, Command, Output, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

const BIN: &str = env!("CARGO_BIN_EXE_maiyulao-plc");

/// The 10 MCP tools exposed by `maiyulao-plc mcp` (8 atomic + `plc_decompile` / `plc_eval`).
const MCP_TOOLS: [&str; 10] = [
    "plc_inspect",
    "plc_lint",
    "plc_diff",
    "plc_render",
    "plc_convert",
    "plc_sim_probe",
    "plc_export_st",
    "plc_sim_run",
    "plc_decompile",
    "plc_eval",
];

const PNG_MAGIC: &[u8] = b"\x89PNG\r\n\x1a\n";

fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/fixtures")
        .join(name)
}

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

fn code(out: &Output) -> i32 {
    out.status
        .code()
        .expect("maiyulao-plc terminated by a signal")
}

fn describe(out: &Output) -> String {
    format!(
        "status: {:?}\nstdout:\n{}\nstderr:\n{}",
        out.status,
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

fn assert_code(out: &Output, expected: i32) {
    assert_eq!(
        code(out),
        expected,
        "unexpected exit code\n{}",
        describe(out)
    );
}

fn parse_json(bytes: &[u8], out: &Output) -> Value {
    serde_json::from_slice(bytes)
        .unwrap_or_else(|e| panic!("output is not valid JSON ({e})\n{}", describe(out)))
}

fn stdout_json(out: &Output) -> Value {
    parse_json(&out.stdout, out)
}

fn inspect(path: &Path) -> Value {
    let out = run([OsStr::new("inspect"), path.as_os_str()]);
    assert_code(&out, 0);
    stdout_json(&out)
}

fn pou_names(summary: &Value) -> Vec<String> {
    summary["pous"]
        .as_array()
        .expect("`pous` must be an array")
        .iter()
        .map(|p| p["name"].as_str().expect("POU name").to_string())
        .collect()
}

fn pou<'a>(summary: &'a Value, name: &str) -> &'a Value {
    summary["pous"]
        .as_array()
        .expect("`pous` must be an array")
        .iter()
        .find(|p| p["name"] == name)
        .unwrap_or_else(|| panic!("POU {name} missing in {summary:#}"))
}

/// Structural invariants every `inspect` summary must satisfy.
fn assert_summary_shape(summary: &Value) {
    assert!(summary["name"].is_string(), "{summary:#}");
    assert!(summary["source_format"].is_string(), "{summary:#}");
    assert!(summary["global_tag_count"].is_u64(), "{summary:#}");
    let pous = summary["pous"].as_array().expect("pous array");
    assert_eq!(summary["pou_count"].as_u64(), Some(pous.len() as u64));
    for p in pous {
        for key in ["name", "kind", "language", "canonical_text"] {
            assert!(p[key].is_string(), "POU field {key} missing: {p:#}");
        }
        assert!(p["var_count"].is_u64(), "{p:#}");
    }
    let warnings = summary["warnings"].as_array().expect("warnings array");
    assert_eq!(
        summary["warning_count"].as_u64(),
        Some(warnings.len() as u64)
    );
    for w in warnings {
        assert!(w.is_object(), "warning must be an object: {w:#}");
    }
}

fn write_json(path: &Path, value: &Value) {
    fs::write(
        path,
        serde_json::to_string_pretty(value).expect("serialize"),
    )
    .expect("write json");
}

fn seal_in_ir() -> Value {
    let text = fs::read_to_string(fixture("motor_seal_in.plc.json")).expect("read fixture");
    serde_json::from_str(&text).expect("fixture is valid JSON")
}

// ---------------------------------------------------------------------------
// inspect
// ---------------------------------------------------------------------------

#[test]
fn inspect_every_fixture_format() {
    let l5x = inspect(&fixture("motor.L5X"));
    assert_summary_shape(&l5x);
    assert_eq!(l5x["source_format"], "L5x");
    assert_eq!(l5x["global_tag_count"], 3);
    let main = pou(&l5x, "MainProgram.MainRoutine");
    assert_eq!(main["language"], "Ld");
    assert_eq!(
        main["canonical_text"],
        "Rung 0: [XIC(Start_PB) , XIC(Motor_Run)] XIO(Stop_PB) OTE(Motor_Run)"
    );

    let ir = inspect(&fixture("motor_seal_in.plc.json"));
    assert_summary_shape(&ir);
    assert_eq!(ir["source_format"], "IrJson");
    assert_eq!(ir["name"], "motor_seal_in");
    assert_eq!(ir["global_tag_count"], 4);
    assert_eq!(pou_names(&ir), ["Main"]);
    assert_eq!(pou(&ir, "Main")["kind"], "Program");
    assert_eq!(pou(&ir, "Main")["language"], "Ld");
    assert_eq!(ir["warning_count"], 0);

    let tc6 = inspect(&fixture("plcopen_ld_fbd_sfc.xml"));
    assert_summary_shape(&tc6);
    assert_eq!(tc6["source_format"], "PlcopenXml");
    assert_eq!(pou(&tc6, "MotorLD")["language"], "Ld");
    assert_eq!(pou(&tc6, "CalcFBD")["language"], "Fbd");
    assert_eq!(pou(&tc6, "SeqSFC")["language"], "Sfc");

    let gvl = inspect(&fixture("sample.TcGVL"));
    assert_summary_shape(&gvl);
    assert_eq!(gvl["source_format"], "TwincatXml");
    assert_eq!(gvl["global_tag_count"], 8);

    let dut = inspect(&fixture("sample.TcDUT"));
    assert_summary_shape(&dut);
    assert_eq!(dut["source_format"], "TwincatXml");
    assert_eq!(dut["global_tag_count"], 0);
    assert_eq!(dut["pou_count"], 0);

    let st = inspect(&fixture("sample.st"));
    assert_summary_shape(&st);
    assert_eq!(st["source_format"], "StructuredText");
    let motor = pou(&st, "MotorControl");
    assert_eq!(motor["kind"], "Program");
    assert_eq!(motor["language"], "St");
    // ST import keeps the whole POU source (declarations included) as the body.
    let text = motor["canonical_text"].as_str().expect("canonical text");
    assert!(text.contains("VAR_INPUT"), "{text}");
    assert!(
        text.contains("Motor_Run := (Start_PB OR Motor_Run) AND NOT Stop_PB;"),
        "{text}"
    );
}

#[test]
fn inspect_missing_file_fails_with_exit_2() {
    let out = run([
        OsStr::new("inspect"),
        fixture("does_not_exist.L5X").as_os_str(),
    ]);
    assert_code(&out, 2);
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("error:"),
        "{}",
        describe(&out)
    );
    assert!(out.stdout.is_empty(), "{}", describe(&out));
}

// ---------------------------------------------------------------------------
// convert: L5X -> IR JSON -> PLCopen XML
// ---------------------------------------------------------------------------

#[test]
fn convert_chain_l5x_to_ir_json_to_plcopen_preserves_pou_names() {
    let dir = tempfile::tempdir().expect("tempdir");
    let source = fixture("motor.L5X");
    let original = inspect(&source);
    let names = pou_names(&original);
    assert_eq!(names, ["MainProgram.MainRoutine"]);

    let ir_path = dir.path().join("motor.ir.json");
    let out = run([
        OsStr::new("convert"),
        source.as_os_str(),
        OsStr::new("-o"),
        ir_path.as_os_str(),
        OsStr::new("--to"),
        OsStr::new("json"),
    ]);
    assert_code(&out, 0);
    let report = stdout_json(&out);
    assert_eq!(report["ok"], true);
    assert!(report["warnings"].is_array(), "{report:#}");
    let ir_text = fs::read_to_string(&ir_path).expect("IR JSON written");
    let ir_value: Value = serde_json::from_str(&ir_text).expect("IR JSON is valid JSON");
    assert!(ir_value["pous"].is_array(), "{ir_value:#}");
    let via_ir = inspect(&ir_path);
    assert_summary_shape(&via_ir);
    assert_eq!(pou_names(&via_ir), names);

    let xml_path = dir.path().join("motor.tc6.xml");
    let out = run([
        OsStr::new("convert"),
        ir_path.as_os_str(),
        OsStr::new("--output"),
        xml_path.as_os_str(),
        OsStr::new("--to"),
        OsStr::new("plcopen"),
    ]);
    assert_code(&out, 0);
    assert_eq!(stdout_json(&out)["ok"], true);
    let xml = fs::read_to_string(&xml_path).expect("PLCopen XML written");
    assert!(xml.contains("plcopen.org/xml/tc6"), "{xml}");

    let via_xml = inspect(&xml_path);
    assert_summary_shape(&via_xml);
    assert_eq!(via_xml["source_format"], "PlcopenXml");
    assert_eq!(pou_names(&via_xml), names);
    for name in &names {
        assert_eq!(
            pou(&via_xml, name)["language"],
            pou(&original, name)["language"]
        );
    }
}

// ---------------------------------------------------------------------------
// render
// ---------------------------------------------------------------------------

fn assert_render_outputs(input: &Path, expected_pous: &[&str]) {
    let dir = tempfile::tempdir().expect("tempdir");
    let out = run([
        OsStr::new("render"),
        input.as_os_str(),
        OsStr::new("--out-dir"),
        dir.path().as_os_str(),
        OsStr::new("--png"),
    ]);
    assert_code(&out, 0);
    let reports = stdout_json(&out);
    let reports = reports.as_array().expect("render prints an array");
    let rendered: Vec<&str> = reports
        .iter()
        .map(|r| r["pou"].as_str().expect("pou"))
        .collect();
    assert_eq!(rendered, expected_pous);

    for report in reports {
        let pou = report["pou"].as_str().expect("pou");
        let path = |key: &str| {
            PathBuf::from(
                report[key]
                    .as_str()
                    .unwrap_or_else(|| panic!("{key} missing for {pou}: {report:#}")),
            )
        };
        let svg_path = path("svg_path");
        let layout_path = path("layout_path");
        let text_path = path("text_path");
        let png_path = path("png_path");
        assert_eq!(svg_path.extension(), Some(OsStr::new("svg")));
        assert!(layout_path.to_string_lossy().ends_with(".layout.json"));
        assert_eq!(text_path.extension(), Some(OsStr::new("txt")));
        assert_eq!(png_path.extension(), Some(OsStr::new("png")));
        for p in [&svg_path, &layout_path, &text_path, &png_path] {
            assert!(p.starts_with(dir.path()), "{} outside out_dir", p.display());
        }

        let svg = fs::read_to_string(&svg_path).expect("svg written");
        assert!(svg.contains("<svg"), "{pou}: not an SVG document");
        assert!(svg.contains("data-id"), "{pou}: SVG lacks data-id anchors");

        let png = fs::read(&png_path).expect("png written");
        assert!(png.starts_with(PNG_MAGIC), "{pou}: bad PNG signature");

        let text = fs::read_to_string(&text_path).expect("canonical text written");
        assert!(!text.trim().is_empty(), "{pou}: empty canonical text");

        let layout: Value =
            serde_json::from_str(&fs::read_to_string(&layout_path).expect("layout written"))
                .expect("layout is valid JSON");
        assert_eq!(layout["pou"], pou);
        let width = layout["width"].as_f64().expect("width");
        let height = layout["height"].as_f64().expect("height");
        assert!(width > 0.0 && height > 0.0, "{pou}: empty canvas");
        let boxes = layout["boxes"].as_array().expect("boxes array");
        assert!(!boxes.is_empty(), "{pou}: no layout boxes");
        assert_eq!(report["box_count"].as_u64(), Some(boxes.len() as u64));
        for b in boxes {
            assert!(b["id"].as_str().is_some_and(|s| !s.is_empty()), "{b:#}");
            assert!(b["kind"].is_string(), "{b:#}");
            let f = |k: &str| {
                b[k].as_f64()
                    .unwrap_or_else(|| panic!("{k} missing: {b:#}"))
            };
            let (x, y, w, h) = (f("x"), f("y"), f("w"), f("h"));
            assert!([x, y, w, h].iter().all(|v| v.is_finite()), "{b:#}");
            assert!(x >= 0.0 && y >= 0.0, "{pou}: negative origin {b:#}");
            assert!(w > 0.0 && h > 0.0, "{pou}: empty box {b:#}");
            assert!(x + w <= width + 1e-6, "{pou}: box past width {b:#}");
            assert!(y + h <= height + 1e-6, "{pou}: box past height {b:#}");
        }
    }
}

#[test]
fn render_png_for_ir_json_ladder() {
    assert_render_outputs(&fixture("motor_seal_in.plc.json"), &["Main"]);
}

#[test]
fn render_png_for_tc6_ld_fbd_sfc() {
    assert_render_outputs(
        &fixture("plcopen_ld_fbd_sfc.xml"),
        &["MotorLD", "CalcFBD", "SeqSFC"],
    );
}

#[test]
fn render_unknown_pou_fails_with_exit_2() {
    let dir = tempfile::tempdir().expect("tempdir");
    let out = run([
        OsStr::new("render"),
        fixture("motor_seal_in.plc.json").as_os_str(),
        OsStr::new("--out-dir"),
        dir.path().as_os_str(),
        OsStr::new("--pou"),
        OsStr::new("NoSuchPou"),
    ]);
    assert_code(&out, 2);
    assert!(String::from_utf8_lossy(&out.stderr).contains("no matching POU"));
}

// ---------------------------------------------------------------------------
// lint
// ---------------------------------------------------------------------------

#[test]
fn lint_clean_fixture_passes_and_reports_metrics() {
    let out = run([
        OsStr::new("lint"),
        fixture("motor_seal_in.plc.json").as_os_str(),
        OsStr::new("--fail-on"),
        OsStr::new("error"),
    ]);
    assert_code(&out, 0);
    let report = stdout_json(&out);
    assert_eq!(report["project"], "motor_seal_in");
    assert_eq!(report["error_count"], 0);
    assert!(report["findings"].is_array(), "{report:#}");
    let metrics = report["metrics"].as_array().expect("metrics array");
    assert_eq!(metrics.len(), 1, "{report:#}");
    assert_eq!(metrics[0]["pou"], "Main");
    assert_eq!(metrics[0]["rung_count"], 1);
    assert!(metrics[0]["cyclomatic_complexity"].as_u64() >= Some(1));
}

#[test]
fn lint_double_coil_fails_on_error() {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut ir = seal_in_ir();
    let rungs = ir["pous"][0]["body"]["value"]
        .as_array_mut()
        .expect("ladder rungs");
    let mut dup = rungs[0].clone();
    dup["number"] = json!(1);
    rungs.push(dup);
    let path = dir.path().join("double_coil.plc.json");
    write_json(&path, &ir);

    let out = run([
        OsStr::new("lint"),
        path.as_os_str(),
        OsStr::new("--fail-on"),
        OsStr::new("error"),
    ]);
    assert_code(&out, 1);
    let report = stdout_json(&out);
    assert!(report["error_count"].as_u64() >= Some(1), "{report:#}");
    let findings = report["findings"].as_array().expect("findings");
    assert!(
        findings
            .iter()
            .any(|f| f["rule"] == "PLC001" && f["severity"] == "error"),
        "{report:#}"
    );

    let never = run([
        OsStr::new("lint"),
        path.as_os_str(),
        OsStr::new("--fail-on"),
        OsStr::new("never"),
    ]);
    assert_code(&never, 0);
}

// ---------------------------------------------------------------------------
// diff
// ---------------------------------------------------------------------------

#[test]
fn diff_same_file_is_unchanged_and_edit_is_detected() {
    let path = fixture("motor_seal_in.plc.json");
    let out = run([OsStr::new("diff"), path.as_os_str(), path.as_os_str()]);
    assert_code(&out, 0);
    let report = stdout_json(&out);
    assert_eq!(report["changed"], false);
    assert_eq!(report["rung_diffs"].as_array().map(Vec::len), Some(0));

    let dir = tempfile::tempdir().expect("tempdir");
    let mut ir = seal_in_ir();
    let items = ir["pous"][0]["body"]["value"][0]["root"]["items"]
        .as_array_mut()
        .expect("series items");
    let stop = items
        .iter_mut()
        .find(|n| n["id"] == "c_stop")
        .expect("c_stop contact");
    stop["contact_kind"] = json!("normal");
    let edited = dir.path().join("edited.plc.json");
    write_json(&edited, &ir);

    let out = run([OsStr::new("diff"), path.as_os_str(), edited.as_os_str()]);
    assert_code(&out, 1);
    let report = stdout_json(&out);
    assert_eq!(report["changed"], true);
    let rung_diffs = report["rung_diffs"].as_array().expect("rung_diffs");
    assert!(
        rung_diffs
            .iter()
            .any(|d| d["pou"] == "Main" && d["rung"] == 0),
        "{report:#}"
    );
}

// ---------------------------------------------------------------------------
// export-st
// ---------------------------------------------------------------------------

#[test]
fn export_st_to_stdout_and_file() {
    let input = fixture("motor_seal_in.plc.json");
    let out = run([OsStr::new("export-st"), input.as_os_str()]);
    assert_code(&out, 0);
    let st = String::from_utf8(out.stdout.clone()).expect("ST is UTF-8");
    assert!(st.contains("PROGRAM Main"), "{st}");
    assert!(st.contains("Motor_Run :="), "{st}");
    assert!(st.contains("END_PROGRAM"), "{st}");
    let report = parse_json(&out.stderr, &out);
    assert_eq!(report["ok"], true);
    assert!(report["output"].is_null(), "{report:#}");
    assert_eq!(report["warning_count"], 0);
    assert!(report["ironplc"].is_null(), "{report:#}");

    let dir = tempfile::tempdir().expect("tempdir");
    let st_path = dir.path().join("motor.st");
    let out = run([
        OsStr::new("export-st"),
        input.as_os_str(),
        OsStr::new("-o"),
        st_path.as_os_str(),
    ]);
    assert_code(&out, 0);
    let report = stdout_json(&out);
    assert_eq!(report["ok"], true);
    assert_eq!(report["output"], st_path.display().to_string());
    let written = fs::read_to_string(&st_path).expect("ST file written");
    assert_eq!(written, st);

    // The exported ST must itself be importable again (ST -> IR round trip).
    let back = inspect(&st_path);
    assert_eq!(back["source_format"], "StructuredText");
    assert!(pou_names(&back).iter().any(|n| n == "Main"), "{back:#}");
}

#[test]
fn export_st_marks_unsupported_bodies_as_warnings() {
    let out = run([
        OsStr::new("export-st"),
        fixture("plcopen_ld_fbd_sfc.xml").as_os_str(),
    ]);
    assert_code(&out, 0);
    let st = String::from_utf8(out.stdout.clone()).expect("ST is UTF-8");
    assert!(st.contains("TODO"), "{st}");
    let report = parse_json(&out.stderr, &out);
    assert!(report["warning_count"].as_u64() >= Some(1), "{report:#}");
}

// ---------------------------------------------------------------------------
// sim-run
// ---------------------------------------------------------------------------

#[test]
fn sim_run_fixture_scenario_passes() {
    let out = run([
        OsStr::new("sim-run"),
        fixture("motor_seal_in.plc.json").as_os_str(),
        OsStr::new("--scenario"),
        fixture("motor_seal_in.scenario.json").as_os_str(),
    ]);
    assert_code(&out, 0);
    let report = stdout_json(&out);
    assert_eq!(report["passed"], true, "{report:#}");
    assert_eq!(report["pou"], "Main");
    assert_eq!(report["scan_count"], 4);
    assert!(report["failed_scan"].is_null(), "{report:#}");
    assert_eq!(report["mismatches"].as_array().map(Vec::len), Some(0));
    let motor: Vec<Value> = report["traces"]
        .as_array()
        .expect("traces")
        .iter()
        .map(|t| t["state"]["Motor_Run"].clone())
        .collect();
    assert_eq!(
        motor,
        [json!(true), json!(true), json!(false), json!(false)]
    );
}

#[test]
fn sim_run_overload_trip_drops_running_motor() {
    let dir = tempfile::tempdir().expect("tempdir");
    let scenario = dir.path().join("overload.scenario.json");
    write_json(
        &scenario,
        &json!({
            "pou": "Main",
            "initial": {"Stop_PB": false, "Overload_OK": true},
            "scans": [
                {"inputs": {"Start_PB": true}, "expect": {"Motor_Run": true}},
                {"inputs": {"Start_PB": false}, "expect": {"Motor_Run": true}},
                {"inputs": {"Overload_OK": false}, "expect": {"Motor_Run": false}},
                {"inputs": {"Overload_OK": true}, "expect": {"Motor_Run": false}}
            ]
        }),
    );
    let out = run([
        OsStr::new("sim-run"),
        fixture("motor_seal_in.plc.json").as_os_str(),
        OsStr::new("--scenario"),
        scenario.as_os_str(),
    ]);
    assert_code(&out, 0);
    assert_eq!(stdout_json(&out)["passed"], true);
}

#[test]
fn sim_run_failed_expectation_exits_1_with_location() {
    let dir = tempfile::tempdir().expect("tempdir");
    let scenario = dir.path().join("wrong.scenario.json");
    write_json(
        &scenario,
        &json!({
            "pou": "Main",
            "initial": {"Overload_OK": true},
            "scans": [
                {"inputs": {"Start_PB": true}, "expect": {"Motor_Run": true}},
                {"inputs": {"Start_PB": false, "Stop_PB": true}, "expect": {"Motor_Run": true}}
            ]
        }),
    );
    let out = run([
        OsStr::new("sim-run"),
        fixture("motor_seal_in.plc.json").as_os_str(),
        OsStr::new("--scenario"),
        scenario.as_os_str(),
    ]);
    assert_code(&out, 1);
    let report = stdout_json(&out);
    assert_eq!(report["passed"], false);
    assert_eq!(report["failed_scan"], 2);
    assert_eq!(report["mismatches"][0]["tag"], "Motor_Run");
}

#[test]
fn sim_run_unknown_pou_is_an_error_not_a_failed_assertion() {
    let dir = tempfile::tempdir().expect("tempdir");
    let scenario = dir.path().join("missing_pou.scenario.json");
    write_json(&scenario, &json!({"pou": "Nope", "scans": []}));
    let out = run([
        OsStr::new("sim-run"),
        fixture("motor_seal_in.plc.json").as_os_str(),
        OsStr::new("--scenario"),
        scenario.as_os_str(),
    ]);
    assert_code(&out, 2);
    assert!(out.stdout.is_empty(), "{}", describe(&out));
}

// ---------------------------------------------------------------------------
// sim-probe
// ---------------------------------------------------------------------------

#[test]
fn sim_probe_reports_real_environment() {
    let out = run(["sim-probe"]);
    assert_code(&out, 0);
    let probe = stdout_json(&out);
    let available = probe["available"]
        .as_bool()
        .expect("`available` must be a bool");
    assert!(
        probe["detail"].as_str().is_some_and(|d| !d.is_empty()),
        "{probe:#}"
    );
    // `available` mirrors whether an `ironplcc` binary was really found.
    assert_eq!(probe["compiler_path"].is_string(), available, "{probe:#}");
    for key in ["compiler_version", "vm_path", "vm_version"] {
        let v = &probe[key];
        assert!(v.is_null() || v.is_string(), "{key}: {probe:#}");
    }
    if !available {
        assert!(probe["compiler_version"].is_null(), "{probe:#}");
    }
}

// ---------------------------------------------------------------------------
// MCP stdio smoke test
// ---------------------------------------------------------------------------

/// Write one newline-delimited JSON-RPC message to the MCP server.
fn send(stdin: &mut ChildStdin, msg: Value) {
    writeln!(stdin, "{msg}").expect("write to MCP stdin");
    stdin.flush().expect("flush MCP stdin");
}

#[test]
fn mcp_stdio_lists_all_tools() {
    let mut child = Command::new(BIN)
        .arg("mcp")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("failed to spawn maiyulao-plc mcp");

    let stdout = child.stdout.take().expect("child stdout");
    let (tx, rx) = mpsc::channel::<Value>();
    let reader = thread::spawn(move || {
        for line in BufReader::new(stdout).lines() {
            let Ok(line) = line else { break };
            if line.trim().is_empty() {
                continue;
            }
            if let Ok(msg) = serde_json::from_str::<Value>(&line) {
                if tx.send(msg).is_err() {
                    break;
                }
            }
        }
    });

    let mut stdin = child.stdin.take().expect("child stdin");
    let wait_for = |id: u64| -> Value {
        loop {
            let msg = rx
                .recv_timeout(Duration::from_secs(30))
                .unwrap_or_else(|e| panic!("no MCP response for id {id}: {e}"));
            if msg["id"] == id {
                return msg;
            }
        }
    };

    send(
        &mut stdin,
        json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": "2025-03-26",
                "capabilities": {},
                "clientInfo": {"name": "maiyulao-plc-e2e", "version": "0.0.0"}
            }
        }),
    );
    let init = wait_for(1);
    assert!(init["error"].is_null(), "initialize failed: {init:#}");
    assert!(init["result"]["protocolVersion"].is_string(), "{init:#}");
    assert!(
        init["result"]["capabilities"]["tools"].is_object(),
        "{init:#}"
    );
    assert!(init["result"]["serverInfo"]["name"].is_string(), "{init:#}");

    send(
        &mut stdin,
        json!({"jsonrpc": "2.0", "method": "notifications/initialized"}),
    );
    send(
        &mut stdin,
        json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list", "params": {}}),
    );
    let list = wait_for(2);
    assert!(list["error"].is_null(), "tools/list failed: {list:#}");
    let tools = list["result"]["tools"].as_array().expect("tools array");
    let mut names: Vec<&str> = tools
        .iter()
        .map(|t| t["name"].as_str().expect("tool name"))
        .collect();
    names.sort_unstable();
    let mut expected = MCP_TOOLS.to_vec();
    expected.sort_unstable();
    assert_eq!(names, expected);
    for tool in tools {
        assert!(tool["description"].is_string(), "{tool:#}");
        assert_eq!(tool["inputSchema"]["type"], "object", "{tool:#}");
    }

    // Closing stdin ends the stdio transport; the server must exit cleanly.
    drop(stdin);
    let status = child.wait().expect("wait for MCP server");
    assert!(status.success(), "MCP server exited with {status:?}");
    reader.join().expect("reader thread");
}

// ---------------------------------------------------------------------------
// M12a: Wave 2 options (--dialect / --strict-lossy / --naming-profile /
// --dt-ms / --fuel-steps), export-smt, verify-ironplc, MCP SemIrCache reuse
// ---------------------------------------------------------------------------

fn stderr_text(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

#[test]
fn strict_lossy_refuses_lossy_import_with_exit_2() {
    let lossy = fixture("plcopen_fbd_sfc_edge.xml");
    let permissive = inspect(&lossy);
    assert!(
        permissive["warning_count"].as_u64() >= Some(1),
        "{permissive:#}"
    );
    let ledger = &permissive["ledger"];
    assert_eq!(
        ledger["exact_preserved"].as_u64().unwrap_or(0)
            + ledger["unknown_bagged"].as_u64().unwrap_or(0)
            + ledger["degraded_or_dropped"].as_u64().unwrap_or(0),
        ledger["source_items_total"].as_u64().unwrap_or(u64::MAX),
        "three-bucket conservation: {ledger:#}"
    );
    for w in permissive["warnings"].as_array().expect("warnings") {
        for key in ["code", "severity", "path", "message", "kind", "error_code"] {
            assert!(w[key].is_string(), "warning field {key} missing: {w:#}");
        }
    }

    for args in [
        vec![
            OsStr::new("--strict-lossy"),
            OsStr::new("inspect"),
            lossy.as_os_str(),
        ],
        // Global flag after the subcommand; lint must exit 2 (refused), never 1 (gate).
        vec![
            OsStr::new("lint"),
            lossy.as_os_str(),
            OsStr::new("--strict-lossy"),
        ],
        vec![
            OsStr::new("export-st"),
            lossy.as_os_str(),
            OsStr::new("--strict-lossy"),
        ],
    ] {
        let out = run(&args);
        assert_code(&out, 2);
        assert!(
            stderr_text(&out).contains("LOSSY_REFUSED"),
            "{}",
            describe(&out)
        );
        assert!(out.stdout.is_empty(), "{}", describe(&out));
    }

    // A lossless source is unaffected by --strict-lossy.
    let clean = fixture("motor_seal_in.plc.json");
    let out = run([
        OsStr::new("inspect"),
        clean.as_os_str(),
        OsStr::new("--strict-lossy"),
    ]);
    assert_code(&out, 0);
    assert_eq!(stdout_json(&out)["warning_count"], 0);
}

#[test]
fn dialect_flag_is_explicit_recorded_and_validated() {
    let l5x = fixture("motor.L5X");
    assert_eq!(inspect(&l5x)["dialect"], "rockwell_logix");

    let out = run([
        OsStr::new("inspect"),
        l5x.as_os_str(),
        OsStr::new("--dialect"),
        OsStr::new("siemens_s7"),
    ]);
    assert_code(&out, 0);
    let s7 = stdout_json(&out);
    assert_eq!(s7["dialect"], "siemens_s7");
    let divergences = s7["warnings"]
        .as_array()
        .expect("warnings")
        .iter()
        .filter(|w| w["error_code"] == "DIALECT_SEMANTICS_DIVERGENCE")
        .count();
    assert!(
        divergences >= 1,
        "cross-dialect override must be recorded: {s7:#}"
    );
    assert_ne!(s7["snapshot_id"], inspect(&l5x)["snapshot_id"]);

    // The recorded divergence is a Warning: strict mode refuses it.
    let out = run([
        OsStr::new("--dialect"),
        OsStr::new("s7"),
        OsStr::new("--strict-lossy"),
        OsStr::new("inspect"),
        l5x.as_os_str(),
    ]);
    assert_code(&out, 2);
    assert!(
        stderr_text(&out).contains("LOSSY_REFUSED"),
        "{}",
        describe(&out)
    );

    // Unknown dialect is an argument error.
    let out = run([
        OsStr::new("inspect"),
        l5x.as_os_str(),
        OsStr::new("--dialect"),
        OsStr::new("codesys"),
    ]);
    assert_code(&out, 2);
    assert!(out.stdout.is_empty(), "{}", describe(&out));
}

#[test]
fn sim_run_uses_dialect_engine_and_dt_ms() {
    let input = fixture("motor_seal_in.plc.json");
    let scenario = fixture("motor_seal_in.scenario.json");
    let out = run([
        OsStr::new("sim-run"),
        input.as_os_str(),
        OsStr::new("--scenario"),
        scenario.as_os_str(),
        OsStr::new("--dialect"),
        OsStr::new("rockwell_logix"),
        OsStr::new("--dt-ms"),
        OsStr::new("20"),
    ]);
    assert_code(&out, 0);
    let report = stdout_json(&out);
    assert_eq!(report["passed"], true, "{report:#}");
    assert_eq!(report["dialect"], "rockwell_logix");
    assert!(report["prescan"].is_object(), "{report:#}");
    assert_eq!(report["verified_by"], json!(["plc_sim"]));
    assert_eq!(report["vendor_ide_tested"], false);
    let traces = report["traces"].as_array().expect("traces");
    assert_eq!(traces[0]["dt_ms"], 20);
    assert_eq!(traces[1]["time_ms"], 40);

    for bad in ["0", "86400001", "-5", "fast"] {
        let out = run([
            OsStr::new("sim-run"),
            input.as_os_str(),
            OsStr::new("--scenario"),
            scenario.as_os_str(),
            OsStr::new("--dt-ms"),
            OsStr::new(bad),
        ]);
        assert_code(&out, 2);
        assert!(out.stdout.is_empty(), "{bad}: {}", describe(&out));
    }
}

#[test]
fn fuel_budget_exhaustion_exits_2() {
    let out = run([
        OsStr::new("--fuel-steps"),
        OsStr::new("3"),
        OsStr::new("lint"),
        fixture("motor_seal_in.plc.json").as_os_str(),
    ]);
    assert_code(&out, 2);
    assert!(
        stderr_text(&out).contains("BUDGET_EXCEEDED"),
        "{}",
        describe(&out)
    );
    assert!(out.stdout.is_empty(), "{}", describe(&out));
}

#[test]
fn lint_naming_profile_is_opt_in() {
    let input = fixture("motor_seal_in.plc.json");
    let plc018 = |report: &Value| {
        report["findings"]
            .as_array()
            .expect("findings")
            .iter()
            .filter(|f| f["rule"] == "PLC018")
            .count()
    };
    let out = run([OsStr::new("lint"), input.as_os_str()]);
    assert_code(&out, 0);
    assert_eq!(plc018(&stdout_json(&out)), 0);
    let out = run([
        OsStr::new("lint"),
        input.as_os_str(),
        OsStr::new("--naming-profile"),
        OsStr::new("plcopen"),
    ]);
    assert_code(&out, 0);
    assert!(plc018(&stdout_json(&out)) >= 1);
    let out = run([
        OsStr::new("lint"),
        input.as_os_str(),
        OsStr::new("--naming-profile"),
        OsStr::new("hungarian"),
    ]);
    assert_code(&out, 2);
}

fn balanced(smt: &str) -> bool {
    let mut depth: i64 = 0;
    for line in smt.lines() {
        let code = line.split(';').next().unwrap_or("");
        for c in code.chars() {
            match c {
                '(' => depth += 1,
                ')' => depth -= 1,
                _ => {}
            }
            if depth < 0 {
                return false;
            }
        }
    }
    depth == 0
}

#[test]
fn export_smt_to_stdout_and_file() {
    let input = fixture("motor_seal_in.plc.json");
    let out = run([OsStr::new("export-smt"), input.as_os_str()]);
    assert_code(&out, 0);
    let smt = String::from_utf8_lossy(&out.stdout).into_owned();
    assert!(smt.contains("(set-logic"), "{smt}");
    assert!(smt.contains("; dialect: iec_strict"), "{smt}");
    assert!(smt.contains("(check-sat)"), "{smt}");
    assert!(balanced(&smt), "{smt}");
    let report = parse_json(&out.stderr, &out);
    assert_eq!(report["pou"], "Main");
    assert_eq!(report["verified_by"], json!([]));
    assert_eq!(report["vendor_ide_tested"], false);

    // Deterministic across processes.
    let again = run([OsStr::new("export-smt"), input.as_os_str()]);
    assert_eq!(again.stdout, out.stdout);

    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("main.smt2");
    let out = run([
        OsStr::new("export-smt"),
        input.as_os_str(),
        OsStr::new("--pou"),
        OsStr::new("Main"),
        OsStr::new("--dialect"),
        OsStr::new("siemens_s7"),
        OsStr::new("-o"),
        path.as_os_str(),
    ]);
    assert_code(&out, 0);
    let report = stdout_json(&out);
    assert_eq!(report["output"], path.display().to_string());
    assert_eq!(report["dialect"], "siemens_s7");
    let written = fs::read_to_string(&path).expect("read smt2");
    assert!(written.contains("; dialect: siemens_s7"), "{written}");
    assert_eq!(report["bytes"].as_u64(), Some(written.len() as u64));

    // Unknown POU and a project without any Ladder POU are argument errors.
    let out = run([
        OsStr::new("export-smt"),
        input.as_os_str(),
        OsStr::new("--pou"),
        OsStr::new("Nope"),
    ]);
    assert_code(&out, 2);
    assert!(
        stderr_text(&out).contains("INVALID_ARGS"),
        "{}",
        describe(&out)
    );
    let out = run([OsStr::new("export-smt"), fixture("sample.st").as_os_str()]);
    assert_code(&out, 2);
    assert!(out.stdout.is_empty(), "{}", describe(&out));
}

#[test]
fn verify_ironplc_reports_honestly() {
    let out = run([
        OsStr::new("verify-ironplc"),
        fixture("motor_seal_in.plc.json").as_os_str(),
    ]);
    let report = stdout_json(&out);
    assert_eq!(report["vendor_ide_tested"], false, "{report:#}");
    let available = report["available"].as_bool().expect("available");
    match report["passed"].as_bool() {
        Some(true) => {
            assert_code(&out, 0);
            assert_eq!(report["verified_by"], json!(["ironplcc"]));
        }
        Some(false) => {
            assert_code(&out, 1);
            assert_eq!(report["error_code"], "VERIFY_FAILED");
        }
        None => {
            // Nothing was verified: never claimed as success.
            assert_code(&out, 2);
            assert_eq!(report["verified_by"], json!([]));
            assert_eq!(report["error_code"], "TOOL_UNAVAILABLE");
            assert_eq!(report["ok"], false);
            if !available {
                assert!(report["ironplc"]["detail"]
                    .as_str()
                    .is_some_and(|d| d.contains("NOT verified")));
            }
        }
    }

    // export-st --verify-ironplc keeps exit 0 when IronPLC is absent, and reports honestly.
    let out = run([
        OsStr::new("export-st"),
        fixture("motor_seal_in.plc.json").as_os_str(),
        OsStr::new("--verify-ironplc"),
    ]);
    let report = parse_json(&out.stderr, &out);
    assert_eq!(report["vendor_ide_tested"], false, "{report:#}");
    if report["ironplc"]["passed"].is_null() {
        assert_code(&out, 0);
        assert_eq!(report["verified_by"], json!([]));
    }
}

#[test]
fn mcp_stdio_reuses_semir_cache_across_tool_calls() {
    let mut child = Command::new(BIN)
        .arg("mcp")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("failed to spawn maiyulao-plc mcp");
    let stdout = child.stdout.take().expect("child stdout");
    let (tx, rx) = mpsc::channel::<Value>();
    let reader = thread::spawn(move || {
        for line in BufReader::new(stdout).lines() {
            let Ok(line) = line else { break };
            if let Ok(msg) = serde_json::from_str::<Value>(&line) {
                if tx.send(msg).is_err() {
                    break;
                }
            }
        }
    });
    let mut stdin = child.stdin.take().expect("child stdin");
    let wait_for = |id: u64| -> Value {
        loop {
            let msg = rx
                .recv_timeout(Duration::from_secs(30))
                .unwrap_or_else(|e| panic!("no MCP response for id {id}: {e}"));
            if msg["id"] == id {
                return msg;
            }
        }
    };
    send(
        &mut stdin,
        json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {
            "protocolVersion": "2025-03-26", "capabilities": {},
            "clientInfo": {"name": "maiyulao-plc-e2e", "version": "0.0.0"}}}),
    );
    assert!(wait_for(1)["error"].is_null());
    send(
        &mut stdin,
        json!({"jsonrpc": "2.0", "method": "notifications/initialized"}),
    );

    // New optional parameters are advertised, old ones are still accepted.
    send(
        &mut stdin,
        json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list", "params": {}}),
    );
    let list = wait_for(2);
    let tools = list["result"]["tools"].as_array().expect("tools");
    assert_eq!(tools.len(), MCP_TOOLS.len());
    let schema = |name: &str| -> Value {
        tools
            .iter()
            .find(|t| t["name"] == name)
            .map(|t| t["inputSchema"].clone())
            .unwrap_or(Value::Null)
    };
    let lint_props = &schema("plc_lint")["properties"];
    for key in ["path", "naming_profile", "dialect", "strict_lossy"] {
        assert!(
            lint_props[key].is_object(),
            "plc_lint.{key}: {lint_props:#}"
        );
    }
    assert!(schema("plc_sim_run")["properties"]["dt_ms"].is_object());

    let dir = tempfile::tempdir().expect("tempdir");
    let input = fixture("motor_seal_in.plc.json").display().to_string();
    let scenario = fixture("motor_seal_in.scenario.json").display().to_string();
    let calls = [
        ("plc_inspect", json!({"path": input})),
        (
            "plc_lint",
            json!({"path": input, "naming_profile": "plcopen"}),
        ),
        (
            "plc_render",
            json!({"input": input, "out_dir": dir.path().display().to_string()}),
        ),
        (
            "plc_sim_run",
            json!({"input": input, "scenario_path": scenario, "dt_ms": 50}),
        ),
        (
            "plc_inspect",
            json!({"path": input, "dialect": "rockwell_logix"}),
        ),
    ];
    let mut results = Vec::new();
    for (i, (name, args)) in calls.iter().enumerate() {
        let id = 10 + i as u64;
        send(
            &mut stdin,
            json!({"jsonrpc": "2.0", "id": id, "method": "tools/call",
                   "params": {"name": name, "arguments": args}}),
        );
        let resp = wait_for(id);
        assert!(resp["error"].is_null(), "{name}: {resp:#}");
        assert_ne!(resp["result"]["isError"], true, "{name}: {resp:#}");
        let structured = &resp["result"]["structuredContent"];
        let value = if structured.is_null() {
            // Non-object results (e.g. the render list) arrive as JSON text content.
            resp["result"]["content"][0]["text"]
                .as_str()
                .and_then(|t| serde_json::from_str(t).ok())
                .unwrap_or(Value::Null)
        } else {
            structured.clone()
        };
        results.push(value);
    }
    // plc_decompile always works; plc_eval is honest about the JS VM.
    send(
        &mut stdin,
        json!({"jsonrpc": "2.0", "id": 50, "method": "tools/call", "params": {
            "name": "plc_decompile", "arguments": {"path": input, "dialect": "siemens_s7"}}}),
    );
    let dec = wait_for(50);
    assert_ne!(dec["result"]["isError"], true, "{dec:#}");
    let dec = &dec["result"]["structuredContent"];
    assert_eq!(dec["dialect"], "siemens_s7", "{dec:#}");
    assert_eq!(dec["loss_report"]["fingerprint_exact"], true, "{dec:#}");
    let code_text = dec["code"].as_str().expect("code").to_string();
    send(
        &mut stdin,
        json!({"jsonrpc": "2.0", "id": 51, "method": "tools/call", "params": {
            "name": "plc_eval", "arguments": {"source": code_text}}}),
    );
    let ev = wait_for(51);
    if cfg!(feature = "js-vm") {
        assert_ne!(ev["result"]["isError"], true, "{ev:#}");
        assert_eq!(
            ev["result"]["structuredContent"]["projects"][0]["semantic_fingerprint"],
            dec["meta"]["semantic_fingerprint"],
            "{ev:#}"
        );
    } else {
        assert!(
            ev["result"]["isError"] == true || !ev["error"].is_null(),
            "{ev:#}"
        );
        assert!(ev.to_string().contains("TOOL_UNAVAILABLE"), "{ev:#}");
    }

    let first = &results[0];
    assert_eq!(first["dialect"], "iec_strict");
    assert_eq!(results[1]["project"], "motor_seal_in");
    assert_eq!(results[2][0]["pou"], "Main", "{:#}", results[2]);
    assert_eq!(results[3]["passed"], true, "{:#}", results[3]);
    assert_eq!(results[3]["traces"][0]["dt_ms"], 50);
    assert_eq!(results[4]["dialect"], "rockwell_logix");
    assert_ne!(results[4]["snapshot_id"], first["snapshot_id"]);

    // Strict mode through MCP is a tool error, not a silent pass.
    send(
        &mut stdin,
        json!({"jsonrpc": "2.0", "id": 99, "method": "tools/call", "params": {
            "name": "plc_inspect",
            "arguments": {"path": fixture("plcopen_fbd_sfc_edge.xml").display().to_string(),
                          "strict_lossy": true}}}),
    );
    let refused = wait_for(99);
    let text = refused.to_string();
    assert!(
        refused["result"]["isError"] == true || !refused["error"].is_null(),
        "{refused:#}"
    );
    assert!(text.contains("LOSSY_REFUSED"), "{refused:#}");

    drop(stdin);
    let status = child.wait().expect("wait for MCP server");
    assert!(status.success(), "MCP server exited with {status:?}");
    reader.join().expect("reader thread");
}

// ---------------------------------------------------------------------------
// M12b: decompile / eval / sdk-dts / sdk-help (L5 round trip through the binary)
// ---------------------------------------------------------------------------

/// Every fixture the L5 gate replays (scenario files are not projects).
fn project_fixtures() -> Vec<PathBuf> {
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
fn decompile_cli_reports_code_and_honest_loss_report() {
    let dir = tempfile::tempdir().expect("tempdir");
    let code_path = dir.path().join("motor.js");
    let out = run([
        OsStr::new("decompile"),
        fixture("motor_seal_in.plc.json").as_os_str(),
        OsStr::new("-o"),
        code_path.as_os_str(),
    ]);
    assert_code(&out, 0);
    let report = stdout_json(&out);
    for key in [
        "snapshot_version",
        "dialect",
        "meta",
        "pous",
        "tags",
        "code",
        "loss_report",
    ] {
        assert!(!report[key].is_null(), "missing {key}: {report:#}");
    }
    assert_eq!(report["loss_report"]["fingerprint_exact"], true);
    let code_text = fs::read_to_string(&code_path).expect("code file");
    assert_eq!(report["code"].as_str(), Some(code_text.as_str()));
    assert!(code_text.contains("new plc.Project("), "{code_text}");
    // Deterministic across processes.
    let again = run([
        OsStr::new("decompile"),
        fixture("motor_seal_in.plc.json").as_os_str(),
    ]);
    assert_code(&again, 0);
    assert_eq!(stdout_json(&again), report);
    // --dialect is honoured, --no-comments accepted.
    let s7 = run([
        OsStr::new("--dialect"),
        OsStr::new("siemens_s7"),
        OsStr::new("decompile"),
        OsStr::new("--no-comments"),
        fixture("motor_seal_in.plc.json").as_os_str(),
    ]);
    assert_code(&s7, 0);
    assert_eq!(stdout_json(&s7)["dialect"], "siemens_s7");
    // Every repo fixture decompiles exactly (pure Rust, no js-vm needed).
    for path in project_fixtures() {
        let out = run([OsStr::new("decompile"), path.as_os_str()]);
        assert_code(&out, 0);
        let rep = stdout_json(&out);
        assert_eq!(
            rep["loss_report"]["fingerprint_exact"],
            true,
            "{}",
            path.display()
        );
    }
    // Errors keep the exit-code contract.
    let missing = run([OsStr::new("decompile"), OsStr::new("/nonexistent/x.json")]);
    assert_code(&missing, 2);
    let starved = run([
        OsStr::new("--fuel-steps"),
        OsStr::new("3"),
        OsStr::new("decompile"),
        fixture("motor_seal_in.plc.json").as_os_str(),
    ]);
    assert_code(&starved, 2);
    assert!(String::from_utf8_lossy(&starved.stderr).contains("BUDGET_EXCEEDED"));
}

#[test]
fn sdk_dts_and_help_print_single_sources() {
    let dts = run(["sdk-dts"]);
    assert_code(&dts, 0);
    let text = String::from_utf8_lossy(&dts.stdout);
    assert!(
        text.contains("declare class Project")
            && text.contains("decompile(opts?: DecompileOpts): DecompileOutput;")
    );
    let help = run(["sdk-help"]);
    assert_code(&help, 0);
    assert!(help.stdout.len() <= 2048, "plc.help() must stay <= 2 KiB");
    assert!(String::from_utf8_lossy(&help.stdout).contains("view:"));
}

#[cfg(not(feature = "js-vm"))]
#[test]
fn eval_without_js_vm_is_honest_tool_unavailable() {
    let dir = tempfile::tempdir().expect("tempdir");
    let script = dir.path().join("s.js");
    fs::write(&script, "return 1;").expect("script");
    let out = run([OsStr::new("eval"), script.as_os_str()]);
    assert_code(&out, 2);
    assert!(out.stdout.is_empty(), "{}", describe(&out));
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("TOOL_UNAVAILABLE"),
        "{}",
        describe(&out)
    );
}

#[cfg(feature = "js-vm")]
#[test]
fn l5_roundtrip_decompile_eval_fingerprint_for_every_fixture() {
    let dir = tempfile::tempdir().expect("tempdir");
    let fixtures = project_fixtures();
    assert!(fixtures.len() >= 8);
    for (i, path) in fixtures.iter().enumerate() {
        let code_path = dir.path().join(format!("f{i}.js"));
        let dec = run([
            OsStr::new("decompile"),
            path.as_os_str(),
            OsStr::new("-o"),
            code_path.as_os_str(),
        ]);
        assert_code(&dec, 0);
        let dec = stdout_json(&dec);
        assert_eq!(
            dec["loss_report"]["fingerprint_exact"],
            true,
            "{}",
            path.display()
        );
        let ev = run([OsStr::new("eval"), code_path.as_os_str()]);
        assert_code(&ev, 0);
        let ev = stdout_json(&ev);
        assert_eq!(
            ev["projects"][0]["semantic_fingerprint"],
            dec["meta"]["semantic_fingerprint"],
            "L5 mismatch for {}",
            path.display()
        );
        assert_eq!(ev["value"]["dialect"], dec["dialect"]);
    }
}

#[cfg(feature = "js-vm")]
#[test]
fn eval_cli_sandbox_workspace_and_errors() {
    let dir = tempfile::tempdir().expect("tempdir");
    let script = dir.path().join("build.js");
    fs::write(
        &script,
        "const p = new plc.Project({ name: 'Cli', dialect: 'rockwell_logix' });\n\
         p.globalTag({ name: 'Run', type: 'BOOL', retain: true });\n\
         p.pou({ name: 'Main' }).rung(plc.ld.xic('Run'), plc.fb.ctu('C1', { PV: '10' }));\n\
         p.save('out.plc.json'); return p.info().name;",
    )
    .expect("script");
    let out = run([
        OsStr::new("eval"),
        script.as_os_str(),
        OsStr::new("--workspace"),
        dir.path().as_os_str(),
    ]);
    assert_code(&out, 0);
    let report = stdout_json(&out);
    assert_eq!(report["value"], "Cli");
    assert_eq!(report["projects"][0]["dialect"], "rockwell_logix");
    assert!(dir.path().join("out.plc.json").exists());
    // Without --workspace there is no file access.
    let out = run([OsStr::new("eval"), script.as_os_str()]);
    assert_code(&out, 2);
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("SANDBOX_VIOLATION"),
        "{}",
        describe(&out)
    );
    fs::write(&script, "throw new Error('boom');").expect("script");
    let out = run([OsStr::new("eval"), script.as_os_str()]);
    assert_code(&out, 2);
}

// ---------------------------------------------------------------------------
// L3 round trip of SimaticML blocks whose graphical / STL body is not lowered
// ---------------------------------------------------------------------------

fn simatic_block(block_lang: &str, network: &str) -> String {
    format!(
        r#"<?xml version="1.0" encoding="utf-8"?>
<Document><SW.Blocks.FB ID="0"><AttributeList><Name>Net</Name>
<ProgrammingLanguage>{block_lang}</ProgrammingLanguage></AttributeList>
<ObjectList><SW.Blocks.CompileUnit ID="10" CompositionName="CompileUnits"><AttributeList>
<NetworkSource>{network}</NetworkSource><ProgrammingLanguage>{block_lang}</ProgrammingLanguage>
</AttributeList></SW.Blocks.CompileUnit></ObjectList></SW.Blocks.FB></Document>"#
    )
}

fn warning_codes(summary: &Value) -> Vec<String> {
    summary["warnings"]
        .as_array()
        .expect("`warnings` must be an array")
        .iter()
        .map(|w| w["code"].as_str().unwrap_or_default().to_string())
        .collect()
}

#[test]
fn simaticml_unlowered_bodies_survive_plcopen_l3_roundtrip() {
    let dir = tempfile::tempdir().expect("tempdir");
    let cases = [
        (
            "GRAPH",
            "<Graph><Sequence /></Graph>",
            "Sfc",
            "SIMATICML_NETWORK_UNSUPPORTED",
        ),
        (
            "FBD",
            "<FBD><Part /></FBD>",
            "Fbd",
            "SIMATICML_NETWORK_UNSUPPORTED",
        ),
        (
            "STL",
            "<StatementList><StlStatement /></StatementList>",
            "Il",
            "SIMATICML_STL_UNSUPPORTED",
        ),
    ];
    for (block_lang, network, language, warning) in cases {
        let source = dir.path().join(format!("{block_lang}.xml"));
        fs::write(&source, simatic_block(block_lang, network)).expect("write SimaticML");
        let original = inspect(&source);
        // The importer stays honest: the body is not invented, the loss is reported.
        assert!(
            warning_codes(&original).iter().any(|c| c == warning),
            "{original:#}"
        );
        let src = pou(&original, "Net");
        assert_eq!(src["language"], language, "{original:#}");
        assert_eq!(src["canonical_text"], "(empty POU)", "{original:#}");

        let xml_path = dir.path().join(format!("{block_lang}.tc6.xml"));
        let out = run([
            OsStr::new("convert"),
            source.as_os_str(),
            OsStr::new("--output"),
            xml_path.as_os_str(),
            OsStr::new("--to"),
            OsStr::new("plcopen"),
        ]);
        assert_code(&out, 0);
        let back = inspect(&xml_path);
        let rt = pou(&back, "Net");
        for key in ["kind", "language", "var_count", "canonical_text"] {
            assert_eq!(rt[key], src[key], "{block_lang}: {key} differs\n{back:#}");
        }
    }
}
