//! Rockwell Logix predefined types for the ST exporter (Issue #23).
//!
//! L5X projects reference controller-predefined structures (`TIMER`,
//! `COUNTER`, `CONTROL`, `MESSAGE`, `PID`, ...) that are not IEC 61131-3 types,
//! so an exported ST unit using them fails with an undeclared type. The ones
//! with a documented, plain data layout are declared as `STRUCT`s; the rest are
//! rejected with a structured warning (never silently retyped).

use plc_ir::{ConversionWarning, Project, SourceFormat};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;

/// Rockwell Logix predefined structures with a documented member layout
/// (Logix 5000 Controllers General Instructions, `1756-RM003`).
const LOGIX_BUILTIN_STRUCTS: &[(&str, &[(&str, &str)])] = &[
    (
        "TIMER",
        &[
            ("PRE", "DINT"),
            ("ACC", "DINT"),
            ("EN", "BOOL"),
            ("TT", "BOOL"),
            ("DN", "BOOL"),
        ],
    ),
    (
        "COUNTER",
        &[
            ("PRE", "DINT"),
            ("ACC", "DINT"),
            ("CU", "BOOL"),
            ("CD", "BOOL"),
            ("DN", "BOOL"),
            ("OV", "BOOL"),
            ("UN", "BOOL"),
        ],
    ),
    (
        "CONTROL",
        &[
            ("LEN", "DINT"),
            ("POS", "DINT"),
            ("EN", "BOOL"),
            ("EU", "BOOL"),
            ("DN", "BOOL"),
            ("EM", "BOOL"),
            ("ER", "BOOL"),
            ("UL", "BOOL"),
            ("IN", "BOOL"),
            ("FD", "BOOL"),
        ],
    ),
];

/// Logix predefined types whose members have no IEC 61131-3 equivalent here.
const LOGIX_UNMAPPED_TYPES: &[&str] = &[
    "MESSAGE",
    "PID",
    "PIDE_AUTOTUNE",
    "MOTION_INSTRUCTION",
    "AXIS_CIP_DRIVE",
    "AXIS_VIRTUAL",
    "AXIS_SERVO",
    "COORDINATE_SYSTEM",
    "ALARM_ANALOG",
    "ALARM_DIGITAL",
    "SERIAL_PORT_CONTROL",
    "FBD_TIMER",
    "FBD_COUNTER",
    "PHASE",
    "SEQUENCE",
];

/// Element type name of a declaration (`ARRAY[0..9] OF TIMER` -> `TIMER`), upper case.
fn declared_type_name(data_type: &str) -> String {
    let upper = data_type.trim().to_ascii_uppercase();
    let elem = if upper.starts_with("ARRAY") {
        upper.rsplit(" OF ").next().unwrap_or("")
    } else {
        upper.as_str()
    };
    elem.trim().to_string()
}

/// Declare the Logix predefined types an L5X project uses (see the module docs).
pub(super) fn export_logix_builtin_types(
    project: &Project,
    out: &mut String,
    warnings: &mut Vec<ConversionWarning>,
) {
    if project.source_format != SourceFormat::L5x {
        return;
    }
    let defined: BTreeSet<String> = project
        .data_types
        .iter()
        .map(|d| d.name.trim().to_ascii_uppercase())
        .collect();
    // type name -> declarations using it (deterministic order).
    let mut used: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let decls = project
        .data_types
        .iter()
        .flat_map(|d| {
            d.fields
                .iter()
                .map(move |f| (format!("data_types/{}", d.name), f))
        })
        .chain(
            project
                .global_tags
                .iter()
                .map(|t| ("global_tags".to_string(), t)),
        )
        .chain(project.pous.iter().flat_map(|p| {
            p.variables
                .iter()
                .map(move |v| (format!("pous/{}", p.name), v))
        }));
    for (path, tag) in decls {
        let name = declared_type_name(&tag.data_type);
        if !name.is_empty() && !defined.contains(&name) {
            used.entry(name)
                .or_default()
                .push(format!("{path}/{}", tag.name));
        }
    }
    for (name, members) in LOGIX_BUILTIN_STRUCTS {
        let Some(users) = used.get(*name) else {
            continue;
        };
        let _ = writeln!(
            out,
            "\n(* Rockwell Logix predefined type {name} (member layout per 1756-RM003) *)"
        );
        let _ = writeln!(out, "TYPE {name} :\nSTRUCT");
        for (member, ty) in *members {
            let _ = writeln!(out, "    {member} : {ty};");
        }
        let _ = writeln!(out, "END_STRUCT\nEND_TYPE");
        warnings.push(ConversionWarning::info(
            "ST_EXPORT_LOGIX_BUILTIN_TYPE",
            format!("data_types/{name}"),
            format!(
                "Logix predefined type {name} declared as an IEC STRUCT of its data members for {} declaration(s); instruction semantics (e.g. TON on a TIMER) are not implied",
                users.len()
            ),
        ));
    }
    for name in LOGIX_UNMAPPED_TYPES {
        let Some(users) = used.get(*name) else {
            continue;
        };
        let _ = writeln!(
            out,
            "\n(* TODO: Rockwell Logix predefined type {name} has no IEC 61131-3 mapping; {} declaration(s) keep the name and will not compile *)",
            users.len()
        );
        warnings.push(ConversionWarning::warn(
            "ST_EXPORT_LOGIX_TYPE_UNMAPPED",
            format!("data_types/{name}"),
            format!(
                "Logix predefined type {name} has no IEC 61131-3 mapping; used by {}{}",
                users.iter().take(8).cloned().collect::<Vec<_>>().join(", "),
                match users.len() {
                    n if n > 8 => format!(" and {} more", n - 8),
                    _ => String::new(),
                }
            ),
        ));
    }
}
