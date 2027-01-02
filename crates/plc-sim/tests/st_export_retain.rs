//! ST export of `L0` retain flags (Issue #54): `ProjExtras` retain flags become
//! `RETAIN` sections, and a flag a section cannot carry is reported.

use plc_ir::dialect::DialectProfile;
use plc_ir::{
    FieldValue, Pou, PouBody, PouKind, PouLanguage, ProjIR, Project, SourceFormat, Tag, VarScope,
};
use plc_sim::{export_project_st_with_extras, export_project_st_with_warnings};

fn tag(name: &str, scope: VarScope) -> Tag {
    Tag {
        name: name.into(),
        data_type: "INT".into(),
        scope,
        address: None,
        initial_value: None,
        comment: None,
    }
}

fn pou(name: &str, kind: PouKind, variables: Vec<Tag>) -> Pou {
    Pou {
        name: name.into(),
        kind,
        language: PouLanguage::St,
        return_type: (kind == PouKind::Function).then(|| "INT".to_string()),
        variables,
        body: PouBody::StructuredText(String::new()),
        span: None,
    }
}

fn project() -> Project {
    let mut p = Project::new("Retain", SourceFormat::PlcopenXml);
    p.global_tags = vec![
        tag("G_Plain", VarScope::Global),
        tag("G_Kept", VarScope::Global),
        tag("G_Const", VarScope::Constant),
    ];
    p.pous = vec![
        pou(
            "Fb",
            PouKind::FunctionBlock,
            vec![
                tag("In_Kept", VarScope::Input),
                tag("Out_Kept", VarScope::Output),
                tag("Io_Kept", VarScope::InOut),
                tag("L_Plain", VarScope::Local),
                tag("L_Kept", VarScope::Local),
                tag("L_Off", VarScope::Local),
                tag("T_Kept", VarScope::Temp),
                tag("G_Kept", VarScope::External),
            ],
        ),
        pou(
            "Fn",
            PouKind::Function,
            vec![tag("F_Kept", VarScope::Local)],
        ),
    ];
    p
}

/// Lift to `ProjIR`, set retain by name (`_Kept` / `G_Const` → true, `_Off` →
/// false), and project back into `(Project, ProjExtras)`.
fn parts() -> (Project, plc_ir::proj::ProjExtras) {
    let mut ir = ProjIR::from_project(&project(), DialectProfile::IecStrict);
    let set = |t: &mut plc_ir::ProjTag| {
        if t.name.ends_with("_Kept") || t.name == "G_Const" {
            t.retain = FieldValue::Explicit(true);
        } else if t.name.ends_with("_Off") {
            t.retain = FieldValue::Explicit(false);
        }
    };
    ir.global_tags.iter_mut().for_each(set);
    ir.pous
        .iter_mut()
        .flat_map(|p| p.variables.iter_mut())
        .for_each(set);
    ir.into_parts()
}

#[test]
fn retain_flags_become_retain_sections() {
    let (project, extras) = parts();
    let export = export_project_st_with_extras(&project, &extras);
    let st = &export.source;
    for expected in [
        "VAR_GLOBAL\n    G_Plain : INT;\nEND_VAR\nVAR_GLOBAL RETAIN\n    G_Kept : INT;\nEND_VAR\nVAR_GLOBAL CONSTANT\n    G_Const : INT;\nEND_VAR\n",
        "VAR_INPUT RETAIN\n    In_Kept : INT;\nEND_VAR\n",
        "VAR_OUTPUT RETAIN\n    Out_Kept : INT;\nEND_VAR\n",
        "VAR_IN_OUT\n    Io_Kept : INT;\nEND_VAR\n",
        "VAR_EXTERNAL\n    G_Kept : INT;\nEND_VAR\n",
        "VAR\n    L_Plain : INT;\n    L_Off : INT;\nEND_VAR\nVAR RETAIN\n    L_Kept : INT;\nEND_VAR\n",
        "VAR_TEMP\n    T_Kept : INT;\nEND_VAR\n",
        "FUNCTION Fn : INT\nVAR\n    F_Kept : INT;\nEND_VAR\n",
    ] {
        assert!(st.contains(expected), "missing:\n{expected}\nin:\n{st}");
    }
    let mut dropped: Vec<&str> = export
        .warnings
        .iter()
        .filter(|w| w.code == "ST_EXPORT_RETAIN_DROPPED")
        .map(|w| w.path.as_str())
        .collect();
    dropped.sort_unstable();
    assert_eq!(
        dropped,
        [
            "global_tags/G_Const",
            "pous/Fb/G_Kept",
            "pous/Fb/Io_Kept",
            "pous/Fb/T_Kept",
            "pous/Fn/F_Kept",
        ],
        "{:?}",
        export.warnings
    );
}

#[test]
fn legacy_project_export_is_unchanged() {
    let (project, extras) = parts();
    let legacy = export_project_st_with_warnings(&project);
    assert!(!legacy.source.contains("RETAIN"), "{}", legacy.source);
    assert!(legacy.warnings.is_empty(), "{:?}", legacy.warnings);
    // Inherited / explicit-false flags alone export exactly like the legacy path.
    let mut plain = extras.clone();
    for x in plain
        .global_tags
        .iter_mut()
        .chain(plain.pous.iter_mut().flat_map(|p| p.variables.iter_mut()))
    {
        if x.retain == FieldValue::Explicit(true) {
            x.retain = FieldValue::Inherit;
        }
    }
    assert_eq!(export_project_st_with_extras(&project, &plain), legacy);
}
