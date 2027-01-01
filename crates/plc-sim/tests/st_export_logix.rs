//! Rockwell Logix predefined types in the ST exporter (Issue #23): `TIMER` /
//! `COUNTER` / `CONTROL` are declared as IEC structs, types without a mapping
//! are rejected with a structured warning, nothing is emitted for other formats
//! or for names the project defines itself.

use plc_ir::{
    DataTypeDef, Pou, PouBody, PouKind, PouLanguage, Project, SourceFormat, Tag, VarScope,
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

fn l5x_project() -> Project {
    let mut p = Project::new("Plant", SourceFormat::L5x);
    p.global_tags = vec![
        tag("T1", "TIMER", VarScope::Global),
        tag("Msg", "MESSAGE", VarScope::Global),
        tag("Timers", "ARRAY[0..3] OF timer", VarScope::Global),
    ];
    p.pous.push(Pou {
        name: "MainProgram.MainRoutine".into(),
        kind: PouKind::Program,
        language: PouLanguage::St,
        return_type: None,
        variables: vec![
            tag("C1", "COUNTER", VarScope::Local),
            tag("Loop", "PID", VarScope::Local),
        ],
        body: PouBody::StructuredText("C1.PRE := T1.ACC;".into()),
        span: None,
    });
    p
}

fn codes(p: &Project) -> Vec<(String, String)> {
    export_project_st_with_warnings(p)
        .warnings
        .into_iter()
        .filter(|w| w.code.starts_with("ST_EXPORT_LOGIX"))
        .map(|w| (w.code, w.path))
        .collect()
}

#[test]
fn l5x_builtin_structs_are_declared_once_before_use() {
    let export = export_project_st_with_warnings(&l5x_project());
    let st = &export.source;
    assert_eq!(st.matches("TYPE TIMER :").count(), 1, "{st}");
    assert!(
        st.contains(
            "TYPE TIMER :\nSTRUCT\n    PRE : DINT;\n    ACC : DINT;\n    EN : BOOL;\n    TT : BOOL;\n    DN : BOOL;\nEND_STRUCT\nEND_TYPE\n"
        ),
        "{st}"
    );
    assert!(
        st.contains("TYPE COUNTER :\nSTRUCT\n    PRE : DINT;"),
        "{st}"
    );
    assert!(!st.contains("TYPE CONTROL"), "unused types stay out: {st}");
    let decl = st.find("TYPE TIMER").unwrap_or(usize::MAX);
    let used = st.find("T1 : TIMER;").unwrap_or(0);
    assert!(decl < used, "{st}");
}

#[test]
fn unmapped_logix_types_are_rejected_with_a_structured_warning() {
    let export = export_project_st_with_warnings(&l5x_project());
    let st = &export.source;
    assert!(st.contains("(* TODO: Rockwell Logix predefined type MESSAGE has no IEC 61131-3 mapping; 1 declaration(s)"), "{st}");
    assert!(
        st.contains("(* TODO: Rockwell Logix predefined type PID"),
        "{st}"
    );
    assert!(!st.contains("TYPE MESSAGE"), "{st}");
    assert!(
        st.contains("Msg : MESSAGE;"),
        "the declaration keeps its real type: {st}"
    );
    let unmapped: Vec<_> = export
        .warnings
        .iter()
        .filter(|w| w.code == "ST_EXPORT_LOGIX_TYPE_UNMAPPED")
        .collect();
    assert_eq!(unmapped.len(), 2, "{unmapped:?}");
    assert_eq!(unmapped[0].path, "data_types/MESSAGE");
    assert!(
        unmapped[0].message.contains("global_tags/Msg"),
        "{unmapped:?}"
    );
    assert!(unmapped[1]
        .message
        .contains("pous/MainProgram.MainRoutine/Loop"));
    assert_eq!(
        codes(&l5x_project()),
        vec![
            (
                "ST_EXPORT_LOGIX_BUILTIN_TYPE".to_string(),
                "data_types/TIMER".to_string()
            ),
            (
                "ST_EXPORT_LOGIX_BUILTIN_TYPE".to_string(),
                "data_types/COUNTER".to_string()
            ),
            (
                "ST_EXPORT_LOGIX_TYPE_UNMAPPED".to_string(),
                "data_types/MESSAGE".to_string()
            ),
            (
                "ST_EXPORT_LOGIX_TYPE_UNMAPPED".to_string(),
                "data_types/PID".to_string()
            ),
        ]
    );
}

#[test]
fn user_definitions_and_other_formats_are_left_alone() {
    let mut own = l5x_project();
    own.data_types.push(DataTypeDef {
        name: "Timer".into(),
        base_type: "STRUCT".into(),
        fields: vec![tag("Preset", "DINT", VarScope::Local)],
        comment: None,
    });
    let st = export_project_st_with_warnings(&own).source;
    assert_eq!(st.matches("TYPE Timer :").count(), 1, "{st}");
    assert!(!st.contains("TYPE TIMER :"), "{st}");

    let mut iec = l5x_project();
    iec.source_format = SourceFormat::TwincatXml;
    let export = export_project_st_with_warnings(&iec);
    assert!(!export.source.contains("Rockwell"), "{}", export.source);
    assert!(codes(&iec).is_empty());
}
