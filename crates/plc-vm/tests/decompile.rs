//! Pure-Rust `decompile()` contract (no JS engine needed): deterministic
//! output, verbatim structure, honest loss report, strict mode, budgets.
//! The executed L5 round trip lives in `js_vm.rs` (`--features js-vm`).

mod common;

use common::{frozen, logix_mixed, s7_ladder, tag, with};
use plc_ir::{FuelBudget, PlcErrorCode, VarScope};
use plc_vm::{decompile, DecompileOpts, PlcVmHost, VmConfig, DECOMPILE_SNAPSHOT_VERSION};
use serde_json::json;

fn run(ir: &plc_ir::ProjIR, opts: &DecompileOpts) -> plc_vm::DecompileOutput {
    let sem = frozen(ir);
    match decompile(&sem, opts, &mut FuelBudget::default()) {
        Ok(o) => o,
        Err(e) => panic!("decompile failed: {e}"),
    }
}

#[test]
fn output_shape_and_determinism() {
    let ir = s7_ladder();
    let a = run(&ir, &DecompileOpts::default());
    let b = run(&ir, &DecompileOpts::default());
    assert_eq!(a, b, "decompile must be deterministic");
    assert_eq!(a.snapshot_version, DECOMPILE_SNAPSHOT_VERSION);
    assert_eq!(a.dialect, plc_ir::DialectProfile::SiemensS7);
    assert_eq!(a.meta.semantic_fingerprint.len(), 64);
    assert_eq!(a.meta.code_bytes, a.code.len());
    assert!(a.loss_report.fingerprint_exact, "{:?}", a.loss_report);
    assert!(a.loss_report.unsupported.is_empty());
    assert!(!a.loss_report.not_preserved.is_empty());
    // Tags in folded-name order, with address / init / retain.
    let names: Vec<&str> = a.tags.iter().map(|t| t.name.as_str()).collect();
    assert_eq!(
        names,
        ["Done", "Lamp", "Level", "Motor", "Parts", "Start", "Stop"]
    );
    let parts = &a.tags[4];
    assert_eq!(parts.address.as_deref(), Some("%MW10"));
    assert_eq!(parts.initial_value.as_deref(), Some("0"));
    assert!(parts.retain);
    // POU summary keeps dead rungs and FB instances.
    let main = &a.pous[0];
    assert_eq!(main.name, "Main");
    assert_eq!(main.builder, "rung");
    assert_eq!(main.rungs, 10);
    assert!(
        main.dead_rungs.contains(&5) && main.dead_rungs.contains(&7),
        "{main:?}"
    );
    let fbs: Vec<(&str, &str)> = main
        .fb_instances
        .iter()
        .map(|f| (f.name.as_str(), f.fb_type.as_str()))
        .collect();
    assert_eq!(fbs, [("C1", "CTU"), ("T1", "TON")]);
    assert_eq!(a.pous[1].builder, "rung");
    assert_eq!(a.pous[1].rungs, 0);
}

#[test]
fn code_uses_builders_and_keeps_structure_verbatim() {
    let out = run(&s7_ladder(), &DecompileOpts::default());
    let code = &out.code;
    for needle in [
        "new plc.Project({ name: \"S7Line\", dialect: \"siemens_s7\" })",
        "p.globalTag({ name: \"Parts\", type: \"INT\", scope: \"global\", address: \"%MW10\", init: \"0\", retain: true })",
        "p.globalTag({ name: \"Level\", type: \"REAL\", scope: \"global\", init: \"1.5\" })",
        "lang: \"ld\"",
        "u0.rungWith({ number: 1, comment: \"seal-in\" }, plc.ld.series(plc.ld.parallel(plc.ld.xic(\"Start\", \"c1\")",
        "plc.fb.ton(\"T1\", { \"PT\": \"T#2s\", \"Q\": \"Done\" }, \"b1\")",
        "plc.fb.ctu(\"C1\", { \"R\": \"Stop\", \"PV\": \"Limit\", \"CV\": \"Parts\", \"Q\": \"Lamp\" }, \"b2\")",
        "plc.ld.xicp(\"Start\", \"c5\")",
        "{ kind: \"series\", items: [plc.ld.xicn(\"Lamp\", \"c6\")] }",
        "plc.ld.otl(\"Lamp\", \"q3\")",
        "plc.ld.otu(\"Lamp\", \"q4\")",
        "plc.ld.otn(\"Done\", \"q5\")",
        "u0.rungWith({ number: 7 }, plc.ld.empty());",
        "autoDeclare: false",
        "plc.fb.ton(\"Ghost\", { \"IN\": \"Start\", \"PT\": \"T#1s\", \"Q\": \"Lamp\" }, \"b3\")",
        "{ kind: \"block\", id: \"b4\", name: \"TON\", instance: \"T1\"",
        "{ kind: \"block\", id: \"b6\", name: \"ton\", instance: \"T1\", inputs: [], outputs: [] }",
        "{ kind: \"block\", id: \"b5\", name: \"MOVE\", inputs: [{ pin: \"IN\", operand: \"Limit\" }]",
        "{ kind: \"series\", items: [] }",
        "plc.ld.parallel()",
        "return { id: p.id, name: p.name, dialect: p.dialect };",
    ] {
        assert!(code.contains(needle), "missing `{needle}` in:\n{code}");
    }
    // Rung comments are optional (not part of the fingerprint).
    let bare = run(
        &s7_ladder(),
        &DecompileOpts {
            emit_comments: false,
            strict: false,
        },
    );
    assert!(!bare.code.contains("seal-in"));
    assert!(bare.code.contains("u0.rungWith({ number: 1 }, "));
}

#[test]
fn fbd_sfc_st_il_and_verbatim_bodies() {
    let out = run(&logix_mixed(), &DecompileOpts::default());
    assert!(out.loss_report.fingerprint_exact, "{:?}", out.loss_report);
    let code = &out.code;
    assert!(code.contains("p.dataType({\"name\":\"Axis_UDT\""), "{code}");
    assert!(
        code.contains("\"to_node\":\"99\""),
        "dangling edge kept: {code}"
    );
    assert!(code.contains(".sfc({\"steps\":["), "{code}");
    assert!(
        code.contains(".st(\"Scale := x * k; // \\\"quoted\\\" \\\\ back\\u2028line\\n\")"),
        "{code}"
    );
    assert!(code.contains(".il(\"LD Run\\nST Out\")"), "{code}");
    assert!(code.contains("returnType: \"REAL\""), "{code}");
    assert!(code.contains(".body({\"type\":\"empty\"})"), "{code}");
    assert!(
        code.contains(".body({\"type\":\"fbd\",\"value\":{\"nodes\":[],\"edges\":[]}})"),
        "{code}"
    );
    let builders: Vec<(&str, &str)> = out
        .pous
        .iter()
        .map(|p| (p.name.as_str(), p.builder.as_str()))
        .collect();
    assert_eq!(
        builders,
        [
            ("Logic", "fbd"),
            ("Seq", "sfc"),
            ("Scale", "st"),
            ("Counter", "st"),
            ("Legacy", "il"),
            ("Blank", "body"),
            ("Odd", "body"),
            ("Void", "none"),
        ]
    );
    assert!(out.pous[0].dangling_pins >= 3, "{:?}", out.pous[0]);
    // A user FB type counts as an FB instance too.
    assert_eq!(out.pous[4].fb_instances[0].fb_type, "Counter");
    assert_eq!(out.pous[3].fb_instances[0].fb_type, "TON");
}

#[test]
fn whitespace_names_are_reported_not_faked() {
    let mut ir = s7_ladder();
    ir.global_tags
        .push(tag(" Padded ", "BOOL", VarScope::Global));
    let out = run(&ir, &DecompileOpts::default());
    assert!(!out.loss_report.fingerprint_exact);
    assert_eq!(out.loss_report.unsupported.len(), 1);
    let entry = &out.loss_report.unsupported[0];
    assert_eq!(entry.code, PlcErrorCode::UnsupportedConstruct);
    assert_eq!(entry.path, "globals/ Padded ");
    let sem = frozen(&ir);
    let strict = decompile(
        &sem,
        &DecompileOpts {
            emit_comments: true,
            strict: true,
        },
        &mut FuelBudget::default(),
    );
    assert_eq!(
        strict.err().map(|e| e.code),
        Some(PlcErrorCode::UnsupportedConstruct)
    );
}

#[test]
fn budget_is_charged_and_enforced() {
    let sem = frozen(&s7_ladder());
    let mut tiny = FuelBudget::new(5, 64, 1 << 20);
    let e = decompile(&sem, &DecompileOpts::default(), &mut tiny).err();
    assert_eq!(e.map(|e| e.code), Some(PlcErrorCode::BudgetExceeded));
    let mut shallow = FuelBudget::new(1_000_000, 1, 1 << 20);
    let e = decompile(&sem, &DecompileOpts::default(), &mut shallow).err();
    assert_eq!(e.map(|e| e.code), Some(PlcErrorCode::BudgetExceeded));
    let mut few_bytes = FuelBudget::new(1_000_000, 64, 64);
    let e = decompile(&sem, &DecompileOpts::default(), &mut few_bytes).err();
    assert_eq!(e.map(|e| e.code), Some(PlcErrorCode::BudgetExceeded));
    let mut ok = FuelBudget::default();
    let before = ok.remaining_steps;
    assert!(decompile(&sem, &DecompileOpts::default(), &mut ok).is_ok());
    assert!(before - ok.remaining_steps > 20);
}

#[test]
fn empty_project_and_retain_flags() {
    let mut ir = plc_ir::ProjIR::new(
        "Empty",
        plc_ir::SourceFormat::IrJson,
        plc_ir::DialectProfile::IecStrict,
    );
    let out = run(&ir, &DecompileOpts::default());
    assert!(out.pous.is_empty() && out.tags.is_empty());
    assert!(out.loss_report.fingerprint_exact);
    // Explicit `retain: false` and inherited retain freeze identically, so only `true` is emitted.
    ir.global_tags.push(with(
        tag("A", "BOOL", VarScope::Global),
        None,
        None,
        Some(false),
    ));
    ir.global_tags.push(with(
        tag("B", "BOOL", VarScope::Global),
        None,
        None,
        Some(true),
    ));
    let out = run(&ir, &DecompileOpts::default());
    assert!(out
        .code
        .contains("{ name: \"A\", type: \"BOOL\", scope: \"global\" }"));
    assert!(out
        .code
        .contains("{ name: \"B\", type: \"BOOL\", scope: \"global\", retain: true }"));
    // Empty project name: replaced, and reported.
    let nameless = plc_ir::ProjIR::new(
        "",
        plc_ir::SourceFormat::IrJson,
        plc_ir::DialectProfile::IecStrict,
    );
    let out = run(&nameless, &DecompileOpts::default());
    assert!(!out.loss_report.fingerprint_exact);
    assert_eq!(out.loss_report.unsupported[0].path, "project");
}

#[test]
fn host_project_decompile_replaces_the_m11_placeholder() {
    let mut h = PlcVmHost::new(VmConfig::default());
    let mut b = FuelBudget::default();
    let id = h
        .call(
            "project_new",
            &json!({"name": "M", "dialect": "rockwell_logix"}),
            &mut b,
        )
        .ok()
        .and_then(|v| v["id"].as_u64());
    let Some(id) = id else {
        panic!("project_new failed")
    };
    let out = h
        .call(
            "project_decompile",
            &json!({"id": id, "opts": {"emitComments": false}}),
            &mut b,
        )
        .unwrap_or_else(|e| panic!("{e}"));
    assert_eq!(out["dialect"], json!("rockwell_logix"));
    assert!(out["code"]
        .as_str()
        .is_some_and(|c| c.contains("rockwell_logix")));
    assert_eq!(out["loss_report"]["fingerprint_exact"], json!(true));
    let bad = h.call(
        "project_decompile",
        &json!({"id": id, "opts": {"nope": 1}}),
        &mut b,
    );
    assert_eq!(bad.err().map(|e| e.code), Some(PlcErrorCode::InvalidArgs));
}
