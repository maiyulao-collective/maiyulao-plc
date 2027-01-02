use super::*;
use crate::engine::{check_dt_ms, MAX_DT_MS};
use crate::mcp::{LintParam, LoadParams, PathParam, PlcMcpServer, SimRunParam};
use plc_ir::{CoilKind, ContactKind, LdNode, Pou, PouBody, PouKind, PouLanguage, Rung};
use plc_ir::{PlcErrorCode, Project, SourceFormat};
use plc_sim::export_project_st_with_warnings;
use rmcp::handler::server::wrapper::Parameters;
use rmcp::model::RequestMetaObject;
use std::sync::Arc;

fn seal_in_project() -> Project {
    let mut proj = Project::new("Motor", SourceFormat::IrJson);
    proj.pous.push(Pou {
        name: "Main".into(),
        kind: PouKind::Program,
        language: PouLanguage::Ld,
        return_type: None,
        variables: Vec::new(),
        body: PouBody::Ladder(vec![Rung {
            number: 0,
            comment: None,
            raw_text: None,
            root: LdNode::Series {
                items: vec![
                    LdNode::Parallel {
                        branches: vec![
                            LdNode::Contact {
                                id: "c1".into(),
                                operand: "Start".into(),
                                contact_kind: ContactKind::Normal,
                            },
                            LdNode::Contact {
                                id: "c2".into(),
                                operand: "Motor".into(),
                                contact_kind: ContactKind::Normal,
                            },
                        ],
                    },
                    LdNode::Contact {
                        id: "c3".into(),
                        operand: "Stop".into(),
                        contact_kind: ContactKind::Negated,
                    },
                    LdNode::Coil {
                        id: "q1".into(),
                        operand: "Motor".into(),
                        coil_kind: CoilKind::Normal,
                    },
                ],
            },
        }]),
        span: None,
    });
    proj
}

fn write_project(dir: &Path) -> PathBuf {
    let path = dir.join("motor.json");
    fs::write(&path, seal_in_project().to_canonical_json().unwrap()).unwrap();
    path
}

fn write_scenario(dir: &Path, body: &str) -> PathBuf {
    let path = dir.join("scenario.json");
    fs::write(&path, body).unwrap();
    path
}

fn simulate(project: &Path, sc: &Scenario) -> Result<ScenarioReport> {
    let cfg = LoadConfig::default();
    simulate_scenario(
        &mut Engine::default(),
        project,
        sc,
        &cfg,
        &mut cfg.budget(),
        &mut RequestTrace::disabled("test"),
    )
}

#[test]
fn sim_run_passing_scenario_exits_zero() {
    let dir = tempfile::tempdir().unwrap();
    let project = write_project(dir.path());
    let scenario = write_scenario(
        dir.path(),
        r#"{"pou":"Main","initial":{"Stop":false},"scans":[
            {"inputs":{"Start":true},"expect":{"Motor":true}},
            {"inputs":{"Start":false},"expect":{"Motor":true}},
            {"inputs":{"Stop":true},"expect":{"Motor":false}}
        ]}"#,
    );
    let sc = load_scenario_file(&scenario).unwrap();
    let report = simulate(&project, &sc).unwrap();
    assert!(report.passed, "{report:?}");
    assert_eq!(scenario_exit_code(&report), 0);
    assert_eq!(report.verified_by, ["plc_sim"]);
    assert!(!report.vendor_ide_tested);
    assert_eq!(report.dialect, Some(DialectProfile::IecStrict));
}

#[test]
fn sim_run_failing_scenario_exits_one_with_location() {
    let dir = tempfile::tempdir().unwrap();
    let project = write_project(dir.path());
    let scenario = write_scenario(
        dir.path(),
        r#"{"pou":"Main","scans":[
            {"inputs":{"Start":true},"expect":{"Motor":true}},
            {"inputs":{"Start":false,"Stop":true},"expect":{"Motor":true}}
        ]}"#,
    );
    let sc = load_scenario_file(&scenario).unwrap();
    let report = simulate(&project, &sc).unwrap();
    assert_eq!(scenario_exit_code(&report), 1);
    assert_eq!(report.failed_scan, Some(2));
    assert_eq!(report.mismatches[0].tag, "Motor");
}

#[test]
fn sim_run_errors_are_not_reported_as_assertion_results() {
    let dir = tempfile::tempdir().unwrap();
    let project = write_project(dir.path());
    let missing_pou = Scenario::from_json(r#"{"pou":"Nope"}"#).unwrap();
    let err = simulate(&project, &missing_pou).unwrap_err();
    let plc = err.downcast_ref::<plc_ir::PlcError>().unwrap();
    assert_eq!(plc.code, PlcErrorCode::InvalidArgs);
    let bad = write_scenario(dir.path(), r#"{"scans":[]}"#);
    assert!(load_scenario_file(&bad).is_err());
}

#[test]
fn budget_exhaustion_is_budget_exceeded_and_not_cached() {
    let dir = tempfile::tempdir().unwrap();
    let project = write_project(dir.path());
    let mut engine = Engine::default();
    let tiny = LoadConfig {
        fuel_steps: Some(1),
        ..LoadConfig::default()
    };
    let err = engine
        .semir(&project, &tiny, &mut tiny.budget())
        .unwrap_err();
    assert_eq!(err.code, PlcErrorCode::BudgetExceeded);
    assert_eq!(engine.cached_snapshots(), 0);
    let cfg = LoadConfig::default();
    assert!(engine.semir(&project, &cfg, &mut cfg.budget()).is_ok());
    assert_eq!(engine.cached_snapshots(), 1);
}

#[test]
fn engine_cache_is_keyed_by_bytes_and_options() {
    let dir = tempfile::tempdir().unwrap();
    let project = write_project(dir.path());
    let mut engine = Engine::default();
    let cfg = LoadConfig::default();
    let a = engine.semir(&project, &cfg, &mut cfg.budget()).unwrap();
    let b = engine.semir(&project, &cfg, &mut cfg.budget()).unwrap();
    assert!(Arc::ptr_eq(&a, &b));
    assert_eq!(engine.stats().hits, 1);
    assert_eq!(engine.stats().misses, 1);
    assert_eq!(a.name(), "Motor");

    // Another dialect is another snapshot.
    let logix = LoadConfig {
        dialect: Some(DialectProfile::RockwellLogix),
        ..cfg
    };
    let c = engine.semir(&project, &logix, &mut logix.budget()).unwrap();
    assert_eq!(c.dialect(), DialectProfile::RockwellLogix);
    assert_eq!(engine.stats().misses, 2);

    // Editing the file changes the key: never served stale.
    let mut edited = seal_in_project();
    edited.name = "Edited".into();
    fs::write(&project, edited.to_canonical_json().unwrap()).unwrap();
    let d = engine.semir(&project, &cfg, &mut cfg.budget()).unwrap();
    assert_eq!(d.name(), "Edited");
    assert_eq!(engine.stats().misses, 3);

    // Disabled cache keeps working, never stores.
    let mut off = Engine::new(0);
    assert!(off.semir(&project, &cfg, &mut cfg.budget()).is_ok());
    assert_eq!(off.cached_snapshots(), 0);
    assert_eq!(off.max_bytes(), 0);
}

#[test]
fn missing_file_is_io_error_with_path() {
    let mut engine = Engine::default();
    let cfg = LoadConfig::default();
    let err = engine
        .semir(
            Path::new("/definitely/missing.L5X"),
            &cfg,
            &mut cfg.budget(),
        )
        .unwrap_err();
    assert_eq!(err.code, PlcErrorCode::IoError);
    assert_eq!(err.path.as_deref(), Some("/definitely/missing.L5X"));
}

#[test]
fn mcp_server_reuses_semir_cache_across_tool_calls() {
    let dir = tempfile::tempdir().unwrap();
    let project = write_project(dir.path());
    let path = project.display().to_string();
    let server = PlcMcpServer::new(LoadConfig::default());

    let summary = server
        .plc_inspect(
            Parameters(PathParam {
                path: path.clone(),
                load: LoadParams::default(),
            }),
            RequestMetaObject::default(),
        )
        .unwrap();
    assert_eq!(summary.0.dialect, "iec_strict");
    let lint = server
        .plc_lint(
            Parameters(LintParam {
                path: path.clone(),
                naming_profile: Some("plcopen".into()),
                load: LoadParams::default(),
            }),
            RequestMetaObject::default(),
        )
        .unwrap();
    assert_eq!(lint.0["project"], "Motor");
    let sim = server
        .plc_sim_run(
            Parameters(SimRunParam {
                input: path.clone(),
                scenario_path: None,
                scenario: Some(serde_json::json!({
                    "pou": "Main",
                    "scans": [{"inputs": {"Start": true}, "expect": {"Motor": true}}]
                })),
                dt_ms: Some(50),
                load: LoadParams::default(),
            }),
            RequestMetaObject::default(),
        )
        .unwrap();
    assert_eq!(sim.0["passed"], true);
    assert_eq!(sim.0["traces"][0]["dt_ms"], 50);

    let (stats, entries) = server.cache_stats();
    assert_eq!(stats.misses, 1, "{stats:?}");
    assert_eq!(stats.hits, 2, "{stats:?}");
    assert_eq!(entries, 1);

    // Per-call options override the defaults and form their own snapshot.
    let s7 = server
        .plc_inspect(
            Parameters(PathParam {
                path: path.clone(),
                load: LoadParams {
                    dialect: Some("s7".into()),
                    strict_lossy: None,
                },
            }),
            RequestMetaObject::default(),
        )
        .unwrap();
    assert_eq!(s7.0.dialect, "siemens_s7");
    assert_eq!(server.cache_stats().1, 2);

    // Bad option values are INVALID_ARGS, not silent defaults.
    let bad = server.plc_lint(
        Parameters(LintParam {
            path: path.clone(),
            naming_profile: Some("hungarian".into()),
            load: LoadParams::default(),
        }),
        RequestMetaObject::default(),
    );
    assert!(matches!(bad, Err(e) if e.starts_with("INVALID_ARGS")));
    let bad = server.plc_sim_run(
        Parameters(SimRunParam {
            input: path,
            scenario_path: None,
            scenario: Some(serde_json::json!({"pou": "Main"})),
            dt_ms: Some(0),
            load: LoadParams::default(),
        }),
        RequestMetaObject::default(),
    );
    assert!(matches!(bad, Err(e) if e.starts_with("INVALID_ARGS")));
}

#[test]
fn export_st_report_and_exit_code() {
    let export = export_project_st_with_warnings(&seal_in_project());
    assert!(export
        .source
        .contains("Motor := (Start OR Motor) AND NOT Stop;"));
    let report = export_st_report(&export, Some(Path::new("out.st")), None);
    assert_eq!(report["output"], "out.st");
    assert_eq!(report["warning_count"], 0);
    assert!(report["ironplc"].is_null());
    assert_eq!(report["verified_by"], serde_json::json!([]));
    assert_eq!(report["vendor_ide_tested"], false);
    assert_eq!(export_exit_code(None), 0);
    let mut verify = verify_st_with_ironplc(&export.source);
    assert!(!verify.vendor_ide_tested);
    let vr = verify_report(&export, &verify);
    assert_eq!(vr["vendor_ide_tested"], false);
    if !verify.available {
        assert_eq!(verify.passed, None);
        assert!(verify.verified_by.is_empty());
        assert_eq!(export_exit_code(Some(&verify)), 0);
        assert_eq!(verify_exit_code(&verify), 2);
        assert_eq!(vr["error_code"], "TOOL_UNAVAILABLE");
        assert_eq!(vr["ok"], false);
    }
    verify.passed = Some(false);
    assert_eq!(export_exit_code(Some(&verify)), 1);
    assert_eq!(verify_exit_code(&verify), 1);
    assert_eq!(
        verify_report(&export, &verify)["error_code"],
        "VERIFY_FAILED"
    );
    verify.passed = Some(true);
    assert_eq!(verify_exit_code(&verify), 0);
    assert!(verify_report(&export, &verify)["error_code"].is_null());
}

#[test]
fn dialect_and_naming_parsers() {
    for d in DialectProfile::ALL {
        assert_eq!(parse_dialect(d.as_str()), Ok(d));
        assert_eq!(parse_dialect(&d.as_str().to_ascii_uppercase()), Ok(d));
    }
    assert_eq!(parse_dialect("S7"), Ok(DialectProfile::SiemensS7));
    assert_eq!(parse_dialect(" twin-cat-3 "), Ok(DialectProfile::TwinCat3));
    assert_eq!(parse_dialect("Logix"), Ok(DialectProfile::RockwellLogix));
    assert!(parse_dialect("").is_err());
    assert!(parse_dialect("codesys").is_err());
    assert_eq!(parse_naming_profile("PLCopen"), Ok(NamingProfile::PlcOpen));
    assert_eq!(parse_naming_profile("twin_cat"), Ok(NamingProfile::TwinCat));
    assert!(parse_naming_profile("hungarian").is_err());
}

#[test]
fn view_body_text_extracts_body_section() {
    use crate::engine::view_body_text;
    let text = "POU Main (Ld) id=MAIN\nRung 0: XIC(A) OTE(B)\n-- nodes --\n[n0] XIC \"A\" rung=0\n-- marks --\n";
    assert_eq!(view_body_text(text), "Rung 0: XIC(A) OTE(B)");
    let multi =
        "POU P (St) id=P\nPROGRAM P\n-- nodes -- x\nEND_PROGRAM\n-- nodes --\n-- marks --\n";
    assert_eq!(
        view_body_text(multi),
        "PROGRAM P\n-- nodes -- x\nEND_PROGRAM"
    );
    let empty = "POU E (St) id=E\n\n-- nodes --\n-- marks --\n";
    assert_eq!(view_body_text(empty), "");
    assert_eq!(view_body_text("legacy text"), "legacy text");
    assert_eq!(view_body_text(""), "");
}

#[test]
fn ledger_warning_keeps_legacy_shape() {
    use crate::engine::warning_value;
    use plc_ir::{DegradedEntry, LossyKind};
    let entry = |reason: &str| DegradedEntry {
        kind: LossyKind::Dropped,
        code: PlcErrorCode::UnsupportedConstruct,
        path: "pous/Main".into(),
        reason: reason.into(),
        severity: Severity::Warning,
    };
    let w = warning_value(&entry("[L5X_EDGE_DROPPED] edge memory dropped"));
    assert_eq!(w["code"], "L5X_EDGE_DROPPED");
    assert_eq!(w["message"], "edge memory dropped");
    assert_eq!(w["error_code"], "UNSUPPORTED_CONSTRUCT");
    assert_eq!(w["path"], "pous/Main");
    assert_eq!(
        w["severity"],
        serde_json::to_value(Severity::Warning).unwrap()
    );
    for plain in [
        "dialect override",
        "[] empty",
        "[a b] spaced",
        "[UNCLOSED reason",
        "",
    ] {
        let w = warning_value(&entry(plain));
        assert_eq!(w["code"], "UNSUPPORTED_CONSTRUCT", "{plain}");
        assert_eq!(w["message"], plain);
    }
}

#[test]
fn dt_ms_bounds() {
    assert!(check_dt_ms(0).is_err());
    assert_eq!(check_dt_ms(1).ok(), Some(1));
    assert_eq!(check_dt_ms(MAX_DT_MS).ok(), Some(MAX_DT_MS));
    assert!(check_dt_ms(MAX_DT_MS + 1).is_err());
    assert!(parse_dt_ms("-1").is_err());
    assert!(parse_dt_ms("abc").is_err());
    let mut sc = Scenario::default();
    apply_dt_ms(&mut sc, None).unwrap();
    assert_eq!(sc.dt_ms, None);
    apply_dt_ms(&mut sc, Some(250)).unwrap();
    assert_eq!(sc.dt_ms, Some(250));
    assert_eq!(
        apply_dt_ms(&mut sc, Some(0)).unwrap_err().code,
        PlcErrorCode::InvalidArgs
    );
}

#[test]
fn cli_parses_m12b_vm_subcommands() {
    let cli = Cli::try_parse_from([
        "maiyulao-plc",
        "decompile",
        "in.L5X",
        "-o",
        "out.js",
        "--strict",
        "--no-comments",
    ])
    .unwrap();
    assert!(matches!(
        cli.command,
        Commands::Decompile {
            strict: true,
            no_comments: true,
            output: Some(_),
            ..
        }
    ));
    let cli = Cli::try_parse_from(["maiyulao-plc", "eval", "s.js", "--workspace", "ws"]).unwrap();
    assert!(matches!(
        cli.command,
        Commands::Eval {
            workspace: Some(_),
            ..
        }
    ));
    assert!(matches!(
        Cli::try_parse_from(["maiyulao-plc", "sdk-dts"])
            .unwrap()
            .command,
        Commands::SdkDts
    ));
    assert!(matches!(
        Cli::try_parse_from(["maiyulao-plc", "sdk-help"])
            .unwrap()
            .command,
        Commands::SdkHelp
    ));
    assert!(Cli::try_parse_from(["maiyulao-plc", "eval"]).is_err());
    let cli = Cli::try_parse_from(["maiyulao-plc", "eval", "--batch", "-"]).unwrap();
    assert!(matches!(
        cli.command,
        Commands::Eval {
            script: None,
            batch: Some(_),
            ..
        }
    ));
    // SCRIPT and --batch are mutually exclusive.
    assert!(Cli::try_parse_from(["maiyulao-plc", "eval", "s.js", "--batch", "l"]).is_err());
}

#[test]
fn decompile_file_and_eval_source_bridge() {
    let dir = tempfile::tempdir().unwrap();
    let path = write_project(dir.path());
    let mut engine = Engine::default();
    let cfg = LoadConfig::default();
    let mut budget = cfg.budget();
    let out = vm::decompile_file(
        &mut engine,
        &path,
        &cfg,
        &plc_vm::DecompileOpts::default(),
        &mut budget,
        &mut RequestTrace::disabled("test"),
    )
    .unwrap();
    assert!(out.loss_report.fingerprint_exact);
    assert!(
        out.code.contains("plc.ld.xio(\"Stop\", \"c3\")"),
        "{}",
        out.code
    );
    let ev = vm::eval_source(&out.code, None, &mut cfg.budget());
    if plc_vm::js_vm_available() {
        let ev = ev.unwrap();
        assert_eq!(
            ev.projects[0].semantic_fingerprint.as_deref(),
            Some(out.meta.semantic_fingerprint.as_str())
        );
    } else {
        assert_eq!(
            ev.err().map(|e| e.code),
            Some(PlcErrorCode::ToolUnavailable)
        );
    }
}

#[test]
fn mcp_decompile_and_eval_tools() {
    use crate::mcp::{DecompileParam, EvalParam};
    let dir = tempfile::tempdir().unwrap();
    let path = write_project(dir.path());
    let server = PlcMcpServer::new(LoadConfig::default());
    let dec = server
        .plc_decompile(
            Parameters(DecompileParam {
                path: path.display().to_string(),
                strict: Some(true),
                emit_comments: None,
                load: LoadParams::default(),
            }),
            RequestMetaObject::default(),
        )
        .unwrap()
        .0;
    assert_eq!(dec["loss_report"]["fingerprint_exact"], true);
    let ev = server.plc_eval(
        Parameters(EvalParam {
            source: dec["code"].as_str().unwrap().to_string(),
            workspace_root: None,
        }),
        RequestMetaObject::default(),
    );
    let js_vm = plc_vm::js_vm_available();
    match ev {
        Ok(v) => {
            assert!(js_vm, "eval must not succeed without js-vm");
            assert_eq!(
                v.0["projects"][0]["semantic_fingerprint"],
                dec["meta"]["semantic_fingerprint"]
            );
        }
        Err(e) => {
            assert!(!js_vm, "{e}");
            assert!(e.starts_with("TOOL_UNAVAILABLE"), "{e}");
        }
    }
    let missing = server.plc_decompile(
        Parameters(DecompileParam {
            path: dir.path().join("nope.json").display().to_string(),
            strict: None,
            emit_comments: Some(false),
            load: LoadParams::default(),
        }),
        RequestMetaObject::default(),
    );
    assert!(missing.is_err());
}

#[test]
fn cli_parses_new_subcommands_and_global_options() {
    let cli =
        Cli::try_parse_from(["maiyulao-plc", "export-st", "in.json", "-o", "out.st"]).unwrap();
    assert!(matches!(
        cli.command,
        Commands::ExportSt {
            output: Some(_),
            verify_ironplc: false,
            ..
        }
    ));
    assert_eq!(cli.load.config(), LoadConfig::default());
    let cli = Cli::try_parse_from(["maiyulao-plc", "sim-run", "in.json", "--scenario", "s.json"])
        .unwrap();
    assert!(matches!(cli.command, Commands::SimRun { dt_ms: None, .. }));
    assert!(Cli::try_parse_from(["maiyulao-plc", "sim-run", "in.json"]).is_err());

    let cli = Cli::try_parse_from([
        "maiyulao-plc",
        "lint",
        "in.json",
        "--dialect",
        "siemens_s7",
        "--strict-lossy",
        "--naming-profile",
        "twincat",
    ])
    .unwrap();
    assert_eq!(cli.load.dialect, Some(DialectProfile::SiemensS7));
    assert!(cli.load.strict_lossy);
    assert!(matches!(
        cli.command,
        Commands::Lint {
            naming_profile: NamingProfile::TwinCat,
            ..
        }
    ));
    let cli = Cli::try_parse_from(["maiyulao-plc", "--dialect", "logix", "mcp"]).unwrap();
    assert_eq!(cli.load.dialect, Some(DialectProfile::RockwellLogix));
    let cli =
        Cli::try_parse_from(["maiyulao-plc", "export-smt", "in.json", "--pou", "Main"]).unwrap();
    assert!(matches!(
        cli.command,
        Commands::ExportSmt { pou: Some(_), .. }
    ));
    assert!(Cli::try_parse_from(["maiyulao-plc", "verify-ironplc", "in.json"]).is_ok());
    for bad in [
        vec!["maiyulao-plc", "inspect", "x", "--dialect", "codesys"],
        vec!["maiyulao-plc", "lint", "x", "--naming-profile", "nope"],
        vec![
            "maiyulao-plc",
            "sim-run",
            "x",
            "--scenario",
            "s",
            "--dt-ms",
            "0",
        ],
        vec!["maiyulao-plc", "inspect", "x", "--fuel-steps", "0"],
    ] {
        assert!(Cli::try_parse_from(&bad).is_err(), "{bad:?}");
    }
}

#[test]
fn export_smt_target_selection() {
    let dir = tempfile::tempdir().unwrap();
    let project = write_project(dir.path());
    let mut engine = Engine::default();
    let cfg = LoadConfig::default();
    let sem = engine.semir(&project, &cfg, &mut cfg.budget()).unwrap();
    assert_eq!(smt_target_pou(&sem, None).unwrap(), "Main");
    assert_eq!(smt_target_pou(&sem, Some("main")).unwrap(), "Main");
    assert_eq!(
        smt_target_pou(&sem, Some("Nope")).unwrap_err().code,
        PlcErrorCode::InvalidArgs
    );
    let mut budget = cfg.budget();
    let smt = export_ld_smtlib_from_semir(&sem, "Main", &mut budget).unwrap();
    let again = export_ld_smtlib_from_semir(&sem, "Main", &mut cfg.budget()).unwrap();
    assert_eq!(smt, again, "SMT export must be deterministic");
    let report = smt_report(&sem, "Main", None, &smt);
    assert_eq!(report["verified_by"], serde_json::json!([]));
    assert_eq!(report["vendor_ide_tested"], false);
    assert_eq!(report["dialect"], "iec_strict");
}
