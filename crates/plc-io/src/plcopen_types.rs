//! PLCopen TC6 `<types><dataTypes>` → [`DataTypeDef`] (Issue #40).
//!
//! Every `<dataType>` under `<dataTypes>` is either mapped onto the same
//! `DataTypeDef` shapes the TwinCAT DUT importer produces (`STRUCT` with
//! field tags, `ENUM` with constant member tags, or an alias whose
//! `base_type` is the ST spelling of the TC6 type: elementary, `derived`,
//! `ARRAY [..] OF ..`, `T (lo..hi)` subrange, `STRING(n)`), or reported with a
//! `PLCOPEN_DATATYPE_*` warning. Those warning codes carry `UNSUPPORTED` /
//! `DROPPED` / `SKIPPED`, so the L0 loader books them as degraded entries and
//! `--strict-lossy` refuses the load instead of silently losing a user type.

use crate::collect_xml_text;
use plc_ir::{ConversionWarning, DataTypeDef, Tag, VarScope};
use roxmltree::{Document, Node};

/// TC6 elementary type elements (spelled as their IEC keyword).
const ELEMENTARY: &[&str] = &[
    "BOOL", "BYTE", "WORD", "DWORD", "LWORD", "SINT", "INT", "DINT", "LINT", "USINT", "UINT",
    "UDINT", "ULINT", "REAL", "LREAL", "TIME", "DATE", "DT", "TOD", "LTIME", "LDATE", "LDT",
    "LTOD", "CHAR", "WCHAR",
];

fn child<'a, 'i>(node: Node<'a, 'i>, name: &str) -> Option<Node<'a, 'i>> {
    node.children().find(|n| n.tag_name().name() == name)
}

fn first_element<'a, 'i>(node: Node<'a, 'i>) -> Option<Node<'a, 'i>> {
    node.children().find(|n| n.is_element())
}

/// ST spelling of the type in a TC6 type container (`<type>` / `<baseType>`).
fn container_text(container: Node<'_, '_>) -> Option<String> {
    first_element(container).and_then(type_text)
}

/// ST spelling of one TC6 type element, or `None` for an anonymous inline
/// `struct` / `enum` / `pointer` (or anything else ST cannot name).
pub(crate) fn type_text(spec: Node<'_, '_>) -> Option<String> {
    let name = spec.tag_name().name();
    match name {
        "derived" => spec
            .attribute("name")
            .map(str::trim)
            .filter(|n| !n.is_empty())
            .map(ToOwned::to_owned),
        "string" | "wstring" => {
            let kw = name.to_ascii_uppercase();
            Some(match spec.attribute("length").map(str::trim) {
                Some(len) if !len.is_empty() => format!("{kw}({len})"),
                _ => kw,
            })
        }
        "array" => {
            let dims = spec
                .children()
                .filter(|n| n.tag_name().name() == "dimension")
                .map(|d| {
                    let lo = d.attribute("lower")?.trim();
                    let hi = d.attribute("upper")?.trim();
                    (!lo.is_empty() && !hi.is_empty()).then(|| format!("{lo}..{hi}"))
                })
                .collect::<Option<Vec<_>>>()?;
            if dims.is_empty() {
                return None;
            }
            let base = child(spec, "baseType").and_then(container_text)?;
            Some(format!("ARRAY [{}] OF {base}", dims.join(", ")))
        }
        "subrangeSigned" | "subrangeUnsigned" => {
            let range = child(spec, "range")?;
            let lo = range.attribute("lower")?.trim();
            let hi = range.attribute("upper")?.trim();
            let base = child(spec, "baseType").and_then(container_text)?;
            Some(format!("{base} ({lo}..{hi})"))
        }
        _ if ELEMENTARY.contains(&name) => Some(name.to_string()),
        _ => None,
    }
}

/// The `<simpleValue value=".."/>` of an `<initialValue>`; `Err(())` when the
/// initial value is structured (`arrayValue` / `structValue`) and cannot be kept.
fn simple_initial(node: Node<'_, '_>) -> Result<Option<String>, ()> {
    let Some(iv) = child(node, "initialValue") else {
        return Ok(None);
    };
    match child(iv, "simpleValue") {
        Some(sv) => Ok(sv
            .attribute("value")
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned)),
        None if first_element(iv).is_none() => Ok(None),
        None => Err(()),
    }
}

fn warn(warnings: &mut Vec<ConversionWarning>, code: &str, path: &str, msg: String) {
    warnings.push(ConversionWarning::warn(code, path, msg));
}

fn struct_fields(
    spec: Node<'_, '_>,
    path: &str,
    warnings: &mut Vec<ConversionWarning>,
) -> Vec<Tag> {
    let mut fields = Vec::new();
    for var in spec
        .children()
        .filter(|n| n.tag_name().name() == "variable")
    {
        let Some(name) = var
            .attribute("name")
            .map(str::trim)
            .filter(|n| !n.is_empty())
        else {
            warn(
                warnings,
                "PLCOPEN_DATATYPE_FIELD_UNSUPPORTED",
                path,
                "struct member without a name skipped".into(),
            );
            continue;
        };
        let Some(data_type) = child(var, "type").and_then(container_text) else {
            let kind = child(var, "type")
                .and_then(first_element)
                .map_or("<missing>", |n| n.tag_name().name());
            warn(
                warnings,
                "PLCOPEN_DATATYPE_FIELD_UNSUPPORTED",
                path,
                format!("inline '{kind}' type of member '{name}' cannot be named in ST; skipped"),
            );
            continue;
        };
        let initial_value = simple_initial(var).unwrap_or_else(|()| {
            warn(
                warnings,
                "PLCOPEN_DATATYPE_DEFAULT_DROPPED",
                path,
                format!("structured initial value of member '{name}' is not kept"),
            );
            None
        });
        fields.push(Tag {
            name: name.to_string(),
            data_type,
            scope: VarScope::Local,
            address: None,
            initial_value,
            comment: child(var, "documentation")
                .map(collect_xml_text)
                .filter(|s| !s.is_empty()),
        });
    }
    fields
}

fn enum_members(spec: Node<'_, '_>) -> Option<Vec<Tag>> {
    let underlying = child(spec, "baseType")
        .and_then(container_text)
        .unwrap_or_else(|| "INT".to_string());
    let members: Vec<Tag> = child(spec, "values")?
        .children()
        .filter(|n| n.tag_name().name() == "value")
        .filter_map(|v| {
            let name = v
                .attribute("name")
                .map(str::trim)
                .filter(|n| !n.is_empty())?;
            Some(Tag {
                name: name.to_string(),
                data_type: underlying.clone(),
                scope: VarScope::Constant,
                address: None,
                initial_value: v
                    .attribute("value")
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(ToOwned::to_owned),
                comment: None,
            })
        })
        .collect();
    (!members.is_empty()).then_some(members)
}

fn import_one(dt: Node<'_, '_>, warnings: &mut Vec<ConversionWarning>) -> Option<DataTypeDef> {
    let Some(name) = dt
        .attribute("name")
        .map(str::trim)
        .filter(|n| !n.is_empty())
    else {
        warn(
            warnings,
            "PLCOPEN_DATATYPE_SKIPPED",
            "data_types",
            "<dataType> without a name skipped".into(),
        );
        return None;
    };
    let path = format!("data_types/{name}");
    let comment = child(dt, "documentation")
        .map(collect_xml_text)
        .filter(|s| !s.is_empty());
    let Some(spec) = child(dt, "baseType").and_then(first_element) else {
        warn(
            warnings,
            "PLCOPEN_DATATYPE_UNSUPPORTED",
            &path,
            format!("data type '{name}' has no <baseType>; not imported"),
        );
        return None;
    };
    let kind = spec.tag_name().name();
    let (base_type, fields) = match kind {
        "struct" => ("STRUCT".to_string(), struct_fields(spec, &path, warnings)),
        "enum" => match enum_members(spec) {
            Some(members) => ("ENUM".to_string(), members),
            None => {
                warn(
                    warnings,
                    "PLCOPEN_DATATYPE_UNSUPPORTED",
                    &path,
                    format!("enumeration '{name}' has no named <value>; not imported"),
                );
                return None;
            }
        },
        _ => match type_text(spec) {
            Some(alias) => (alias, Vec::new()),
            None => {
                warn(
                    warnings,
                    "PLCOPEN_DATATYPE_UNSUPPORTED",
                    &path,
                    format!("data type '{name}' with base '{kind}' cannot be mapped; not imported"),
                );
                return None;
            }
        },
    };
    if child(dt, "initialValue").is_some_and(|iv| first_element(iv).is_some()) {
        warn(
            warnings,
            "PLCOPEN_DATATYPE_DEFAULT_DROPPED",
            &path,
            format!("type-level initial value of '{name}' is not kept"),
        );
    }
    Some(DataTypeDef {
        name: name.to_string(),
        base_type,
        fields,
        comment,
    })
}

/// Import every `<dataTypes>/<dataType>` of a TC6 document, in document order.
pub(crate) fn import_data_types(
    doc: &Document<'_>,
    warnings: &mut Vec<ConversionWarning>,
) -> Vec<DataTypeDef> {
    doc.descendants()
        .filter(|n| n.tag_name().name() == "dataType")
        .filter(|n| {
            n.parent_element()
                .is_some_and(|p| p.tag_name().name() == "dataTypes")
        })
        .filter_map(|dt| import_one(dt, warnings))
        .collect()
}
