//! End-to-end `plc_eval` tests through the pinned JS VM (`--features js-vm`).
#![cfg(feature = "js-vm")]

use plc_ir::{FuelBudget, PlcError, PlcErrorCode};
use plc_vm::{EvalOutput, PlcVmHost, VmConfig, DTS, HELP_MAX_BYTES};
use serde_json::{json, Value};
use std::path::Path;
use std::time::{Duration, Instant};

fn host(root: Option<&Path>) -> PlcVmHost {
    PlcVmHost::new(VmConfig {
        workspace_root: root.map(Path::to_path_buf),
        ..VmConfig::default()
    })
}

fn eval(h: &mut PlcVmHost, src: &str) -> Result<EvalOutput, PlcError> {
    let mut budget = FuelBudget::default();
    h.eval(src, &mut budget)
}

fn ok(h: &mut PlcVmHost, src: &str) -> Value {
    match eval(h, src) {
        Ok(out) => out.value,
        Err(e) => panic!("eval failed: {e} ({:?})", e.path),
    }
}

fn code(r: Result<EvalOutput, PlcError>) -> PlcErrorCode {
    match r {
        Ok(out) => panic!("eval unexpectedly succeeded: {:?}", out.value),
        Err(e) => e.code,
    }
}

const MOTOR: &str = r#"
const p = new plc.Project({ name: "Motor", dialect: "iec_strict" });
p.globalTag({ name: "Start", type: "BOOL", address: "%IX0.0" })
 .globalTag({ name: "Stop", type: "BOOL", address: "%IX0.1" })
 .globalTag({ name: "Motor", type: "BOOL", address: "%QX0.0" })
 .globalTag({ name: "Done", type: "BOOL" });
const main = p.pou({ name: "Main", kind: "program", lang: "ld" });
main.rungWithComment("seal-in", plc.ld.parallel(plc.ld.xic("Start"), plc.ld.xic("Motor")), plc.ld.xio("Stop"), plc.ld.ote("Motor"));
main.rung([plc.ld.xic("Motor"), plc.fb.ton("T1", { PT: "T#300ms", Q: "Done" })]);
const calc = p.pou({ name: "Calc", kind: "function_block", lang: "st", vars: [{ name: "x", type: "INT", scope: "input" }] });
calc.st("x := x + 1;");
"#;

#[test]
fn js_builds_project_and_exports_xml_st_json() {
    let dir = tempfile::tempdir().unwrap();
    let mut h = host(Some(dir.path()));
    let v = ok(
        &mut h,
        &format!(
            "{MOTOR}\nconst a = p.save('out/motor.xml');\nconst b = p.save('out/motor.st');\nconst c = p.save('out/motor.plc.json');\n\
             const q = plc.open('out/motor.plc.json');\nreturn {{ a, b, c, info: q.info(), d: plc.diff(p, q) }};"
        ),
    );
    assert_eq!(v["a"]["format"], json!("xml"));
    assert_eq!(v["b"]["format"], json!("st"));
    assert_eq!(v["info"]["pous"][0]["name"], json!("Main"));
    assert_eq!(v["d"]["changed"], json!(false), "{v}");
    let xml = std::fs::read_to_string(dir.path().join("out/motor.xml")).unwrap();
    assert!(xml.contains("plcopen.org/xml/tc6") && xml.contains("Motor"));
    let st = std::fs::read_to_string(dir.path().join("out/motor.st")).unwrap();
    assert!(
        st.contains("PROGRAM Main") && st.contains("T1 : TON"),
        "{st}"
    );
    assert!(st.contains("FUNCTION_BLOCK Calc"), "{st}");
    // The exported TC6 XML re-imports through plc-io, the only parser.
    let reopened = ok(&mut h, "return plc.open('out/motor.xml').info()");
    assert!(
        reopened["pous"].as_array().unwrap().len() >= 2,
        "{reopened}"
    );
}

#[test]
fn lint_sim_render_smt_run_through_semir_bridge() {
    let mut h = host(None);
    let v = ok(
        &mut h,
        &format!(
            "{MOTOR}\nconst sim = p.sim({{ pou: 'Main', scans: [\
             {{ inputs: {{ Start: true }}, expect: {{ Motor: true }} }},\
             {{ inputs: {{ Start: false }}, expect: {{ Motor: true }} }},\
             {{ inputs: {{ Stop: true }}, expect: {{ Motor: false }} }}] }});\n\
             const view = p.render({{ pou: 'Main' }});\n\
             return {{ lint: p.lint({{ naming: 'none' }}), passed: sim.passed, by: sim.verified_by, svg: view.svg.length > 0, \
             smt: p.exportSmt('Main').includes('(check-sat)'), iron: p.verifyIronPlc().available }};"
        ),
    );
    assert_eq!(v["lint"]["project"], json!("Motor"));
    assert_eq!(v["passed"], json!(true), "{v}");
    assert_eq!(v["by"], json!(["plc_sim"]));
    assert_eq!(v["svg"], json!(true));
    assert_eq!(v["smt"], json!(true));
    assert_eq!(v["iron"], json!(false));
}

#[test]
fn host_errors_are_catchable_plc_errors_and_decompile_is_honest() {
    let mut h = host(None);
    let v = ok(
        &mut h,
        &format!(
            "{MOTOR}\nlet a, b; try {{ p.decompile(); }} catch (e) {{ a = e.code; }}\n\
             try {{ p.exportSmt('Nope'); }} catch (e) {{ b = e.code; }}\nreturn [a, b];"
        ),
    );
    assert_eq!(v, json!(["TOOL_UNAVAILABLE", "INVALID_ARGS"]));
    assert_eq!(
        code(eval(&mut h, "p.decompile()")),
        PlcErrorCode::ParseError
    );
    assert_eq!(
        code(eval(&mut h, "throw new Error('boom')")),
        PlcErrorCode::InvalidArgs
    );
}

#[test]
fn help_and_dts_are_served_from_single_sources() {
    let mut h = host(None);
    let v = ok(&mut h, "return { help: plc.help(), dts: plc.dts() }");
    let help = v["help"].as_str().unwrap();
    assert!(help.len() <= HELP_MAX_BYTES && help.contains("view:"));
    assert_eq!(v["dts"].as_str(), Some(DTS));
}

#[test]
fn sandbox_exposes_only_plc() {
    let dir = tempfile::tempdir().unwrap();
    let mut h = host(Some(dir.path()));
    // Upstream host libraries are not bound at all.
    for src in [
        "return io.read({ path: '/etc/passwd' })",
        "return process.exec_command({ cmd: 'id' })",
        "return http.request({ url: 'http://example.com' })",
        "return fetch('http://example.com')",
    ] {
        assert_eq!(code(eval(&mut h, src)), PlcErrorCode::ParseError, "{src}");
    }
    assert_eq!(
        code(eval(&mut h, "const io = require('io'); return 1")),
        PlcErrorCode::SandboxViolation
    );
    let save = |path: &str| format!("{MOTOR}\np.save('{path}'); return 1;");
    for path in ["../escape.st", "/etc/escape.st", "a/../../escape.st"] {
        assert_eq!(
            code(eval(&mut h, &save(path))),
            PlcErrorCode::SandboxViolation,
            "{path}"
        );
    }
    assert_eq!(
        code(eval(&mut h, "return plc.open('../../etc/passwd')")),
        PlcErrorCode::SandboxViolation
    );
}

#[cfg(unix)]
#[test]
fn symlink_escape_is_refused() {
    let outside = tempfile::tempdir().unwrap();
    let dir = tempfile::tempdir().unwrap();
    std::os::unix::fs::symlink(outside.path(), dir.path().join("link")).unwrap();
    let mut h = host(Some(dir.path()));
    let src = format!("{MOTOR}\np.save('link/escape.st'); return 1;");
    assert_eq!(code(eval(&mut h, &src)), PlcErrorCode::SandboxViolation);
    assert!(!outside.path().join("escape.st").exists());
}

#[test]
fn fuel_budget_exhaustion_is_budget_exceeded() {
    let mut h = host(None);
    // Host calls drain the caller's budget.
    let mut small = FuelBudget::new(500, 64, 1 << 20);
    let r = h.eval("for (;;) { plc.help(); }", &mut small);
    assert_eq!(code(r), PlcErrorCode::BudgetExceeded);
    // Pure JS work is capped by the same budget (instruction segment = remaining steps).
    let mut small = FuelBudget::new(10_000, 64, 1 << 20);
    let r = h.eval("let i = 0; while (true) { i++; }", &mut small);
    assert_eq!(code(r), PlcErrorCode::BudgetExceeded);
    // Successful scripts are charged for their instructions too.
    let mut budget = FuelBudget::default();
    let before = budget.remaining_steps;
    let out = h.eval(
        "let s = 0; for (let i = 0; i < 1000; i++) { s += i; } return s;",
        &mut budget,
    );
    assert_eq!(out.map(|o| o.value).ok(), Some(json!(499500)));
    assert!(before - budget.remaining_steps > 1000);
}

#[test]
fn wall_clock_timeout_is_enforced() {
    let mut h = PlcVmHost::new(VmConfig {
        timeout: Duration::from_millis(200),
        ..VmConfig::default()
    });
    for src in [
        "for (;;) { plc.help(); }",
        "let i = 0; while (true) { i++; }",
    ] {
        let start = Instant::now();
        let mut budget = FuelBudget::new(u64::MAX, 64, usize::MAX);
        let e = h.eval(src, &mut budget).err();
        assert_eq!(
            e.as_ref().map(|e| e.code),
            Some(PlcErrorCode::BudgetExceeded),
            "{src}"
        );
        assert!(
            e.map(|e| e.message).unwrap_or_default().contains("timeout"),
            "{src}"
        );
        assert!(start.elapsed() < Duration::from_secs(5), "{src}");
    }
}

#[test]
fn return_body_is_capped() {
    let mut h = PlcVmHost::new(VmConfig {
        max_return_bytes: 256,
        ..VmConfig::default()
    });
    assert_eq!(
        code(eval(&mut h, "return 'x'.repeat(1000)")),
        PlcErrorCode::BudgetExceeded
    );
    assert_eq!(
        code(eval(&mut h, "console.log('y'.repeat(1000)); return 1")),
        PlcErrorCode::BudgetExceeded
    );
    let out = eval(&mut h, "return 'x'.repeat(10)").unwrap();
    assert!(out.return_bytes <= 256);
}
