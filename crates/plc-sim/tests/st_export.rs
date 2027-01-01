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
