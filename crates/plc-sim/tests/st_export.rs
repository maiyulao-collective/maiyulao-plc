use plc_ir::{
    CoilKind, ContactKind, DataTypeDef, LdNode, Pou, PouBody, PouKind, PouLanguage, Project, Rung,
    SourceFormat, Tag, VarScope, IR_SCHEMA_VERSION,
};
use plc_sim::export_project_st_with_warnings;

fn tag(name: &str, data_type: &str, scope: VarScope) -> Tag {
    Tag {
        name: name.into(),
        data_type: data_type.into(),
        scope,
        address: None,
        initial_value: None,
        comment: None,
    }
}

#[test]
fn does_not_double_wrap_twincat_style_st_pou() {
    let body = "PROGRAM MAIN\nVAR\n    x : BOOL;\nEND_VAR\nx := TRUE;\nEND_PROGRAM\n";
    let project = Project {
        schema_version: IR_SCHEMA_VERSION.into(),
        name: "MAIN".into(),
        source_format: SourceFormat::TwincatXml,
        data_types: Vec::new(),
        global_tags: Vec::new(),
        pous: vec![Pou {
            name: "MAIN".into(),
            kind: PouKind::Program,
            language: PouLanguage::St,
            return_type: None,
            variables: vec![tag("x", "BOOL", VarScope::Local)],
            body: PouBody::StructuredText(body.into()),
            span: None,
        }],
        warnings: Vec::new(),
    };
    let export = export_project_st_with_warnings(&project);
    assert_eq!(
        export.source.matches("PROGRAM MAIN").count(),
        1,
        "{}",
        export.source
    );
    assert_eq!(
        export.source.matches("END_PROGRAM").count(),
        1,
        "{}",
        export.source
    );
    assert!(export.warnings.is_empty(), "{:?}", export.warnings);
}

#[test]
fn appends_missing_closer_when_st_header_lacks_end_keyword() {
    let body = "{attribute 'qualified_only'}\nFUNCTION_BLOCK FB_Demo\nVAR\n    a : INT;\nEND_VAR\na := 1;\n";
    let project = Project {
        schema_version: IR_SCHEMA_VERSION.into(),
        name: "FB_Demo".into(),
        source_format: SourceFormat::TwincatXml,
        data_types: Vec::new(),
        global_tags: Vec::new(),
        pous: vec![Pou {
            name: "FB_Demo".into(),
            kind: PouKind::FunctionBlock,
            language: PouLanguage::St,
            return_type: None,
            variables: vec![tag("a", "INT", VarScope::Local)],
            body: PouBody::StructuredText(body.into()),
            span: None,
        }],
        warnings: Vec::new(),
    };
    let export = export_project_st_with_warnings(&project);
    assert_eq!(
        export.source.matches("FUNCTION_BLOCK FB_Demo").count(),
        1,
        "{}",
        export.source
    );
    assert!(
        export.source.trim_end().ends_with("END_FUNCTION_BLOCK"),
        "{}",
        export.source
    );
}

#[test]
fn does_not_append_stray_end_program_after_configuration() {
    let body = "PROGRAM main\nVAR\n    x : BOOL;\nEND_VAR\nx := TRUE;\nEND_PROGRAM\n\nCONFIGURATION cfg\nRESOURCE r ON PLC\n    TASK t(INTERVAL := T#100ms, PRIORITY := 1);\n    PROGRAM p WITH t : main;\nEND_RESOURCE\nEND_CONFIGURATION\n";
    let project = Project {
        schema_version: IR_SCHEMA_VERSION.into(),
        name: "main".into(),
        source_format: SourceFormat::StructuredText,
        data_types: Vec::new(),
        global_tags: Vec::new(),
        pous: vec![Pou {
            name: "main".into(),
            kind: PouKind::Program,
            language: PouLanguage::St,
            return_type: None,
            variables: Vec::new(),
            body: PouBody::StructuredText(body.into()),
            span: None,
        }],
        warnings: Vec::new(),
    };
    let export = export_project_st_with_warnings(&project);
    assert_eq!(
        export.source.matches("END_PROGRAM").count(),
        1,
        "{}",
        export.source
    );
    assert!(
        export.source.trim_end().ends_with("END_CONFIGURATION"),
        "{}",
        export.source
    );
}

#[test]
fn omits_semicolon_after_end_struct_and_end_union() {
    let project = Project {
        schema_version: IR_SCHEMA_VERSION.into(),
        name: "Types".into(),
        source_format: SourceFormat::TwincatXml,
        data_types: vec![
            DataTypeDef {
                name: "ST_Motor".into(),
                base_type: "STRUCT".into(),
                fields: vec![tag("bRun", "BOOL", VarScope::Local)],
                comment: None,
            },
            DataTypeDef {
                name: "U_Word".into(),
                base_type: "UNION".into(),
                fields: vec![tag("w", "WORD", VarScope::Local)],
                comment: None,
            },
        ],
        global_tags: Vec::new(),
        pous: Vec::new(),
        warnings: Vec::new(),
    };
    let export = export_project_st_with_warnings(&project);
    assert!(!export.source.contains("END_STRUCT;"), "{}", export.source);
    assert!(!export.source.contains("END_UNION;"), "{}", export.source);
    assert!(
        export.source.contains("END_STRUCT\nEND_TYPE"),
        "{}",
        export.source
    );
    assert!(
        export.source.contains("END_UNION\nEND_TYPE"),
        "{}",
        export.source
    );
}

#[test]
fn emits_var_external_constant_for_global_constants() {
    let project = Project {
        schema_version: IR_SCHEMA_VERSION.into(),
        name: "ExtConst".into(),
        source_format: SourceFormat::PlcopenXml,
        data_types: Vec::new(),
        global_tags: vec![
            Tag {
                name: "ResetCounterValue".into(),
                data_type: "INT".into(),
                scope: VarScope::Constant,
                address: None,
                initial_value: Some("17".into()),
                comment: None,
            },
            tag("RunFlag", "BOOL", VarScope::Global),
        ],
        pous: vec![Pou {
            name: "Main".into(),
            kind: PouKind::Program,
            language: PouLanguage::St,
            return_type: None,
            variables: vec![
                tag("ResetCounterValue", "INT", VarScope::External),
                tag("RunFlag", "BOOL", VarScope::External),
            ],
            body: PouBody::StructuredText("RunFlag := ResetCounterValue > 0;\n".into()),
            span: None,
        }],
        warnings: Vec::new(),
    };
    let export = export_project_st_with_warnings(&project);
    assert!(
        export
            .source
            .contains("VAR_EXTERNAL\n    RunFlag : BOOL;\nEND_VAR"),
        "{}",
        export.source
    );
    assert!(
        export
            .source
            .contains("VAR_EXTERNAL CONSTANT\n    ResetCounterValue : INT;\nEND_VAR"),
        "{}",
        export.source
    );
}

#[test]
fn sanitizes_dotted_pou_names_and_quoted_siemens_operands() {
    let project = Project {
        schema_version: IR_SCHEMA_VERSION.into(),
        name: "Sanitize".into(),
        source_format: SourceFormat::L5x,
        data_types: Vec::new(),
        global_tags: Vec::new(),
        pous: vec![Pou {
            name: "MainProgram.MainRoutine".into(),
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
                        LdNode::Contact {
                            id: "c1".into(),
                            operand: "\"Input DB\".Start".into(),
                            contact_kind: ContactKind::Normal,
                        },
                        LdNode::Coil {
                            id: "q1".into(),
                            operand: "\"Motor DB\".Lamp".into(),
                            coil_kind: CoilKind::Normal,
                        },
                    ],
                },
            }]),
            span: None,
        }],
        warnings: Vec::new(),
    };
    let export = export_project_st_with_warnings(&project);
    assert!(
        export.source.contains("PROGRAM MainProgram_MainRoutine\n"),
        "{}",
        export.source
    );
    assert!(
        export.source.contains("Motor_DB.Lamp := Input_DB.Start;"),
        "{}",
        export.source
    );
    assert_eq!(
        export
            .warnings
            .iter()
            .filter(|w| w.code == "ST_EXPORT_IDENT_SANITIZED")
            .count(),
        3,
        "{:?}",
        export.warnings
    );
}

/// A whole-file `.st` import as `plc_io::import_structured_text` stores it:
/// every POU carries the complete source text as its body.
fn st_file_project(name: &str, pous: &[(&str, PouKind)], src: &str) -> Project {
    Project {
        schema_version: IR_SCHEMA_VERSION.into(),
        name: name.into(),
        source_format: SourceFormat::StructuredText,
        data_types: Vec::new(),
        global_tags: Vec::new(),
        pous: pous
            .iter()
            .map(|(pou_name, kind)| Pou {
                name: (*pou_name).into(),
                kind: *kind,
                language: PouLanguage::St,
                return_type: None,
                variables: Vec::new(),
                body: PouBody::StructuredText(src.into()),
                span: None,
            })
            .collect(),
        warnings: Vec::new(),
    }
}

#[test]
fn emits_st_file_starting_with_type_verbatim_without_wrapper_pou() {
    // Issue #20: the fallback POU is named after the file (even a keyword like
    // `program`); wrapping the file in it nested TYPE inside PROGRAM (P0002).
    let src = "(* header comment *)\n{attribute 'x'}\ntype Phase : (IDLE, RUNNING); END_TYPE\n\nPROGRAM Main\nVAR\n    s : Phase;\nEND_VAR\ns := RUNNING;\nEND_PROGRAM\n";
    let project = st_file_project("program", &[("program", PouKind::Program)], src);
    let export = export_project_st_with_warnings(&project);
    assert!(
        !export.source.contains("PROGRAM program"),
        "{}",
        export.source
    );
    assert!(export.source.ends_with(src), "{}", export.source);
    assert_eq!(
        export.source.matches("END_PROGRAM").count(),
        1,
        "{}",
        export.source
    );
    assert!(export.warnings.is_empty(), "{:?}", export.warnings);
}

#[test]
fn emits_st_file_starting_with_var_global_or_configuration_verbatim() {
    for src in [
        "VAR_GLOBAL\n    g : INT;\nEND_VAR\n\nPROGRAM gpio\ng := g + 1;\nEND_PROGRAM\n",
        "CONFIGURATION Cfg\n    RESOURCE R ON PLC\n        PROGRAM Inst : Main;\n    END_RESOURCE\nEND_CONFIGURATION\n",
    ] {
        let project = st_file_project("gpio", &[("gpio", PouKind::Program)], src);
        let export = export_project_st_with_warnings(&project);
        assert!(!export.source.contains("PROGRAM gpio\nVAR_GLOBAL"), "{}", export.source);
        assert!(!export.source.contains("PROGRAM gpio\nCONFIGURATION"), "{}", export.source);
        assert!(export.source.ends_with(src), "{}", export.source);
        assert!(export.warnings.is_empty(), "{:?}", export.warnings);
    }
}

#[test]
fn emits_st_source_unit_shared_by_several_pous_once() {
    // Issue #20 (FB_Base.st): two FBs parsed from one file share the whole-file body.
    let src = "(* bases *)\nFUNCTION_BLOCK FB_Base\nVAR\n    a : BOOL;\nEND_VAR\na := TRUE;\nEND_FUNCTION_BLOCK\n\nFUNCTION_BLOCK FB_BaseV2\nVAR\n    b : INT;\nEND_VAR\nb := 2;\nEND_FUNCTION_BLOCK\n";
    let project = st_file_project(
        "FB_Base",
        &[
            ("FB_Base", PouKind::FunctionBlock),
            ("FB_BaseV2", PouKind::FunctionBlock),
        ],
        src,
    );
    let export = export_project_st_with_warnings(&project);
    assert_eq!(
        export.source.matches("FUNCTION_BLOCK FB_Base\n").count(),
        1,
        "{}",
        export.source
    );
    assert_eq!(
        export.source.matches("FUNCTION_BLOCK FB_BaseV2\n").count(),
        1,
        "{}",
        export.source
    );
    assert_eq!(export.warnings.len(), 1, "{:?}", export.warnings);
    assert_eq!(export.warnings[0].code, "ST_EXPORT_SHARED_SOURCE_UNIT");
    assert_eq!(export.warnings[0].path, "pous/FB_BaseV2");
}

#[test]
fn keeps_distinct_generated_pous_with_identical_bodies_and_wraps_statement_bodies() {
    // Negative cases: only self-contained source units are deduplicated or emitted
    // verbatim; ordinary statement bodies (even ones starting with a `Type…`
    // identifier) still get their generated POU header.
    let project = st_file_project(
        "two",
        &[("A", PouKind::Program), ("B", PouKind::Program)],
        "TypeCode := TypeCode + 1;\n",
    );
    let export = export_project_st_with_warnings(&project);
    assert!(export.source.contains("PROGRAM A\n"), "{}", export.source);
    assert!(export.source.contains("PROGRAM B\n"), "{}", export.source);
    assert_eq!(
        export.source.matches("TypeCode := TypeCode + 1;").count(),
        2,
        "{}",
        export.source
    );
    assert_eq!(
        export.source.matches("END_PROGRAM").count(),
        2,
        "{}",
        export.source
    );
    assert!(export.warnings.is_empty(), "{:?}", export.warnings);
}

/// Issue #46: the L5X `ONS(Start_ONS)` one-shot samples the rung-condition-in
/// and writes its storage bit; it is never an `R_TRIG` on the storage bit.
#[test]
fn logix_ons_one_shots_the_rung_in_and_writes_the_storage_bit() {
    let ons = LdNode::Block {
        id: "n1".into(),
        name: plc_ir::LOGIX_ONS_BLOCK.into(),
        instance: None,
        inputs: vec![plc_ir::PinBinding {
            pin: plc_ir::LOGIX_ONS_STORAGE_PIN.into(),
            operand: "Start_ONS".into(),
        }],
        outputs: Vec::new(),
    };
    let project = Project {
        schema_version: IR_SCHEMA_VERSION.into(),
        name: "OnsDemo".into(),
        source_format: SourceFormat::L5x,
        data_types: Vec::new(),
        global_tags: vec![
            tag("Start_PB", "BOOL", VarScope::Global),
            tag("Start_ONS", "BOOL", VarScope::Global),
            tag("Pulse", "BOOL", VarScope::Global),
        ],
        pous: vec![Pou {
            name: "MainProgram".into(),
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
                        LdNode::Contact {
                            id: "n0".into(),
                            operand: "Start_PB".into(),
                            contact_kind: ContactKind::Normal,
                        },
                        ons,
                        LdNode::Coil {
                            id: "n2".into(),
                            operand: "Pulse".into(),
                            coil_kind: CoilKind::Normal,
                        },
                    ],
                },
            }]),
            span: None,
        }],
        warnings: Vec::new(),
    };
    let export = export_project_st_with_warnings(&project);
    let st = &export.source;
    assert!(st.contains("    mlp_r0_os0 : BOOL;\n"), "{st}");
    let fired = st
        .find("    mlp_r0_os0 := Start_PB AND NOT Start_ONS;")
        .unwrap_or(usize::MAX);
    let stored = st
        .find("    Start_ONS := Start_PB;\n")
        .unwrap_or(usize::MAX);
    let pulse = st.find("    Pulse := mlp_r0_os0;\n").unwrap_or(usize::MAX);
    assert!(
        fired < stored && stored < pulse && pulse < usize::MAX,
        "{st}"
    );
    assert!(!st.contains("R_TRIG"), "{st}");
    assert!(!st.contains("TODO"), "{st}");
    assert!(export.warnings.is_empty(), "{:?}", export.warnings);
}
