//! Native `PlcVmHost` bridge (no JS engine needed): build → SemIR lint / sim /
//! render / SMT, export, sandbox gate and M12 decompile.

use plc_ir::{FuelBudget, PlcErrorCode};
use plc_vm::{PlcVmHost, VmConfig};
use serde_json::{json, Value};

fn host(root: Option<&std::path::Path>) -> PlcVmHost {
    PlcVmHost::new(VmConfig {
        workspace_root: root.map(|p| p.to_path_buf()),
        ..VmConfig::default()
    })
}

fn call(h: &mut PlcVmHost, m: &str, args: Value) -> Value {
    let mut b = FuelBudget::default();
    match h.call(m, &args, &mut b) {
        Ok(v) => v,
        Err(e) => panic!("{m}: {e}"),
    }
}

fn err(h: &mut PlcVmHost, m: &str, args: Value) -> PlcErrorCode {
    let mut b = FuelBudget::default();
    match h.call(m, &args, &mut b) {
        Ok(v) => panic!("{m} unexpectedly succeeded: {v}"),
        Err(e) => e.code,
    }
}

/// Start/Stop seal-in motor + TON, built only through host calls.
fn motor(h: &mut PlcVmHost) -> u64 {
    let id = call(
        h,
        "project_new",
        json!({"name": "Motor", "dialect": "iec_strict"}),
    )["id"]
        .as_u64()
        .unwrap();
    for t in ["Start", "Stop", "Motor", "Done"] {
        call(
            h,
            "global_tag",
            json!({"id": id, "tag": {"name": t, "type": "BOOL"}}),
        );
    }
    call(h, "pou_add", json!({"id": id, "pou": {"name": "Main"}}));
    let contact = |t: &str, k: &str| json!({"kind": "contact", "operand": t, "contact_kind": k});
    let coil = |t: &str| json!({"kind": "coil", "operand": t, "coil_kind": "normal"});
    let seal = json!({"kind": "series", "items": [
        {"kind": "parallel", "branches": [contact("Start", "normal"), contact("Motor", "normal")]},
        contact("Stop", "negated"), coil("Motor")]});
    call(
        h,
        "pou_rung",
        json!({"id": id, "pou": "Main", "root": seal}),
    );
    let timer = json!({"kind": "series", "items": [contact("Motor", "normal"),
        {"kind": "block", "name": "TON", "instance": "T1",
         "inputs": [{"pin": "PT", "operand": "T#300ms"}], "outputs": [{"pin": "Q", "operand": "Done"}]}]});
    call(
        h,
        "pou_rung",
        json!({"id": id, "pou": "Main", "root": timer}),
    );
    id
}

#[test]
fn build_and_analyse_through_semir_bridge() {
    let mut h = host(None);
    let id = motor(&mut h);
    let info = call(&mut h, "project_info", json!({"id": id}));
    assert_eq!(info["pous"][0]["revision"], json!(2));

    let lint = call(&mut h, "project_lint", json!({"id": id}));
    assert_eq!(lint["project"], json!("Motor"));
    assert!(lint["findings"].is_array());

    let scenario = json!({"pou": "Main", "scans": [
        {"inputs": {"Start": true}, "expect": {"Motor": true}},
        {"inputs": {"Start": false}, "expect": {"Motor": true}},
        {"inputs": {"Stop": true}, "expect": {"Motor": false}}]});
    let sim = call(
        &mut h,
        "project_sim",
        json!({"id": id, "scenario": scenario}),
    );
    assert_eq!(sim["passed"], json!(true), "{sim}");
    assert_eq!(sim["verified_by"], json!(["plc_sim"]));

    let view = call(&mut h, "project_render", json!({"id": id, "opts": {}}));
    assert!(view["pous"][0]["svg"].as_str().unwrap().contains("<svg"));
    let one = call(
        &mut h,
        "project_render",
        json!({"id": id, "opts": {"pou": "Main"}}),
    );
    assert_eq!(one["name"], json!("Main"));

    let smt = call(&mut h, "project_smt", json!({"id": id, "pou": "Main"}));
    assert!(smt.as_str().unwrap().contains("(check-sat)"));

    let b = call(&mut h, "project_new", json!({"name": "Empty"}))["id"].clone();
    let diff = call(&mut h, "project_diff", json!({"a": id, "b": b}));
    assert_eq!(diff["changed"], json!(true));

    let v = call(&mut h, "project_verify_ironplc", json!({"id": id}));
    assert_eq!(v["available"], json!(false));
    assert_eq!(v["passed"], Value::Null);
}

#[test]
fn fb_instance_auto_declared_and_exports() {
    let mut h = host(None);
    let id = motor(&mut h);
    let st = call(&mut h, "project_export", json!({"id": id, "format": "st"}));
    let text = st["text"].as_str().unwrap();
    assert!(text.contains("T1 : TON"), "{text}");
    let xml = call(&mut h, "project_export", json!({"id": id, "format": "xml"}));
    assert!(xml["text"]
        .as_str()
        .unwrap()
        .contains("plcopen.org/xml/tc6"));
    assert_eq!(
        err(&mut h, "project_export", json!({"id": id, "format": "pdf"})),
        PlcErrorCode::InvalidArgs
    );
}

#[test]
fn decompile_emits_builder_code_and_raw_builders_replay_natively() {
    let mut h = host(None);
    let id = motor(&mut h);
    let out = call(&mut h, "project_decompile", json!({"id": id}));
    let code = out["code"].as_str().unwrap();
    assert!(code.contains("plc.fb.ton(\"T1\""), "{code}");
    assert_eq!(out["loss_report"]["fingerprint_exact"], json!(true));
    assert_eq!(
        err(&mut h, "project_decompile", json!({"id": 999})),
        PlcErrorCode::InvalidArgs
    );
    // The new host surface behind rungWith / il / body / dataType / empty().
    let p2 = call(&mut h, "project_new", json!({"name": "Raw"}))["id"]
        .as_u64()
        .unwrap();
    call(&mut h, "pou_add", json!({"id": p2, "pou": {"name": "L"}}));
    call(
        &mut h,
        "pou_rung",
        json!({"id": p2, "pou": "L", "number": 7, "autoDeclare": false, "root":
            {"kind": "series", "items": [{"kind": "empty"},
             {"kind": "block", "name": "TON", "instance": "Ghost", "inputs": [], "outputs": []}]}}),
    );
    call(
        &mut h,
        "pou_add",
        json!({"id": p2, "pou": {"name": "I", "lang": "il"}}),
    );
    call(
        &mut h,
        "pou_il",
        json!({"id": p2, "pou": "I", "source": "LD A"}),
    );
    call(
        &mut h,
        "pou_raw_body",
        json!({"id": p2, "pou": "L", "body": {"type": "empty"}}),
    );
    call(
        &mut h,
        "data_type",
        json!({"id": p2, "def": {"name": "U", "base_type": "STRUCT"}}),
    );
    assert_eq!(
        err(
            &mut h,
            "data_type",
            json!({"id": p2, "def": {"name": "u", "base_type": "STRUCT"}})
        ),
        PlcErrorCode::InvalidArgs
    );
    assert_eq!(
        err(
            &mut h,
            "pou_rung",
            json!({"id": p2, "pou": "I", "root": {"kind": "empty"}})
        ),
        PlcErrorCode::UnsupportedConstruct
    );
    let doc = h.document(p2).unwrap();
    assert_eq!(doc.data_types.len(), 1);
    assert!(matches!(doc.pous[0].body, plc_ir::PouBody::Empty));
    assert_eq!(doc.pous[0].language, plc_ir::PouLanguage::Ld);
    assert!(
        doc.pous[0].variables.is_empty(),
        "autoDeclare: false declares nothing"
    );
    assert!(matches!(&doc.pous[1].body, plc_ir::PouBody::InstructionList(s) if s == "LD A"));
    assert_eq!(h.documents().count(), 2);
}

#[test]
fn explicit_rung_number_and_ids_are_kept() {
    let mut h = host(None);
    let id = call(&mut h, "project_new", json!({"name": "N"}))["id"]
        .as_u64()
        .unwrap();
    call(&mut h, "pou_add", json!({"id": id, "pou": {"name": "M"}}));
    call(
        &mut h,
        "pou_rung",
        json!({"id": id, "pou": "M", "number": 4, "root":
            {"kind": "series", "items": [{"kind": "contact", "operand": "A", "contact_kind": "normal", "id": "keep"},
             {"kind": "block", "name": "TON", "instance": "T9", "inputs": [], "outputs": []}]}}),
    );
    assert_eq!(
        err(
            &mut h,
            "pou_rung",
            json!({"id": id, "pou": "M", "number": -1, "root": {"kind": "empty"}})
        ),
        PlcErrorCode::InvalidArgs
    );
    let doc = h.document(id).unwrap();
    let plc_ir::PouBody::Ladder(rungs) = &doc.pous[0].body else {
        panic!("not ladder")
    };
    assert_eq!(rungs[0].number, 4);
    let text = serde_json::to_string(&rungs[0].root).unwrap();
    assert!(
        text.contains("\"keep\"") && text.contains("\"r4_1\""),
        "{text}"
    );
    assert_eq!(doc.pous[0].variables[0].name, "T9", "default autoDeclare");
}

#[test]
fn unknown_methods_and_file_escapes_are_sandbox_violations() {
    let dir = tempfile::tempdir().unwrap();
    let mut h = host(Some(dir.path()));
    let id = motor(&mut h);
    assert_eq!(
        err(&mut h, "exec_command", json!({})),
        PlcErrorCode::SandboxViolation
    );
    for path in ["../escape.st", "/tmp/escape.st", "a/../../escape.st"] {
        let code = err(&mut h, "project_save", json!({"id": id, "path": path}));
        assert_eq!(code, PlcErrorCode::SandboxViolation, "{path}");
    }
    let saved = call(
        &mut h,
        "project_save",
        json!({"id": id, "path": "out/m.plc.json"}),
    );
    assert_eq!(saved["format"], json!("plc.json"));
    assert_eq!(
        err(
            &mut h,
            "project_save",
            json!({"id": id, "path": "out/m.plc.json"})
        ),
        PlcErrorCode::InvalidArgs
    );
    let back = call(&mut h, "project_open", json!({"path": "out/m.plc.json"}));
    let info = call(&mut h, "project_info", json!({"id": back["id"]}));
    assert_eq!(info["pous"][0]["name"], json!("Main"));

    let mut no_root = host(None);
    let id = motor(&mut no_root);
    assert_eq!(
        err(
            &mut no_root,
            "project_save",
            json!({"id": id, "path": "m.st"})
        ),
        PlcErrorCode::SandboxViolation
    );
}

#[test]
fn host_calls_are_metered() {
    let mut h = host(None);
    let id = motor(&mut h);
    let mut tiny = FuelBudget::new(3, 64, 1 << 20);
    let e = h
        .call("project_lint", &json!({"id": id}), &mut tiny)
        .err()
        .map(|e| e.code);
    assert_eq!(e, Some(PlcErrorCode::BudgetExceeded));
}
