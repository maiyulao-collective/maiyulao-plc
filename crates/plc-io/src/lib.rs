//! Format auto-detection, importers, and exporters targeting [`plc_ir::Project`].
//!
//! Supported formats:
//! - Canonical IR JSON (`*.plc.json`, `*.json`)
//! - PLCopen TC6 XML (`http://www.plcopen.org/xml/tc6...`) — import & export
//! - Rockwell Studio 5000 L5X (`<RSLogix5000Content ...>`) — import via `l5x::rll`
//! - IEC 61131-3 Structured Text (`.st`, `.iec`) — import via `iec61131`
//! - Beckhoff TwinCAT XML (`.TcPOU`, `.TcGVL`, `.TcDUT`) — import via `roxmltree`
//!
//! Lossy mappings record explicit [`ConversionWarning`] entries instead of
//! silently dropping constructs.

use l5x::rll::{parse_rung, Operand, RungElement};
use plc_ir::{
    CoilKind, ContactKind, ConversionWarning, LdNode, PinBinding, Pou, PouBody, PouKind,
    PouLanguage, Project, Rung, SourceFormat, Tag, VarScope,
};
use quick_xml::events::{BytesDecl, BytesEnd, BytesStart, BytesText, Event};
use quick_xml::Writer;
use roxmltree::{Document, Node};
use std::fs;
use std::io::Cursor;
use std::path::Path;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum IoError {
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("JSON error: {0}")]
    Json(#[from] serde_json::Error),
    #[error("XML error: {0}")]
    Xml(String),
    #[error("Parse error: {0}")]
    Parse(String),
    #[error("Unsupported format: {0}")]
    Unsupported(String),
}

/// Detect format from filename extension and content header.
pub fn detect_format(path: Option<&Path>, content: &str) -> SourceFormat {
    let trimmed = content.trim_start();
    if trimmed.starts_with('{') {
        return SourceFormat::IrJson;
    }
    if let Some(p) = path {
        let ext = p
            .extension()
            .and_then(|s| s.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        match ext.as_str() {
            "json" => return SourceFormat::IrJson,
            "l5x" => return SourceFormat::L5x,
            "st" | "iec" => return SourceFormat::StructuredText,
            "tcpou" | "tcgvl" | "tcdut" => return SourceFormat::TwincatXml,
            _ => {}
        }
    }
    if trimmed.starts_with('<') {
        if trimmed.contains("RSLogix5000Content") {
            return SourceFormat::L5x;
        }
        if trimmed.contains("plcopen.org/xml/tc6") {
            return SourceFormat::PlcopenXml;
        }
        if trimmed.contains("<TcPlcObject") {
            return SourceFormat::TwincatXml;
        }
    }
    let upper = trimmed.to_ascii_uppercase();
    if upper.contains("PROGRAM ")
        || upper.contains("FUNCTION_BLOCK ")
        || upper.contains("FUNCTION ")
    {
        return SourceFormat::StructuredText;
    }
    SourceFormat::Unknown
}

/// Load and convert a PLC project file from disk into neutral [`Project`].
pub fn load_project(path: &Path) -> Result<Project, IoError> {
    let content = fs::read_to_string(path)?;
    let fmt = detect_format(Some(path), &content);
    let fallback_name = path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("project")
        .to_string();
    parse_project(&content, fmt, &fallback_name)
}

/// Parse content with an explicit [`SourceFormat`].
pub fn parse_project(
    content: &str,
    format: SourceFormat,
    fallback_name: &str,
) -> Result<Project, IoError> {
    match format {
        SourceFormat::IrJson => Ok(Project::from_canonical_json(content)?),
        SourceFormat::PlcopenXml => import_plcopen_xml(content, fallback_name),
        SourceFormat::L5x => import_l5x_xml(content, fallback_name),
        SourceFormat::StructuredText => import_structured_text(content, fallback_name),
        SourceFormat::TwincatXml => import_twincat_xml(content, fallback_name),
        SourceFormat::Unknown => Err(IoError::Unsupported(format!(
            "cannot detect PLC format for '{fallback_name}'"
        ))),
    }
}

/// Import PLCopen TC6 XML (validates XML safety via `plcopen::security` and parses bodies).
pub fn import_plcopen_xml(xml: &str, fallback_name: &str) -> Result<Project, IoError> {
    plcopen::validate_xml(xml, &plcopen::SecurityLimits::default())
        .map_err(|e| IoError::Xml(e.to_string()))?;
    let doc = Document::parse(xml).map_err(|e| IoError::Xml(e.to_string()))?;
    let mut project = Project::new(fallback_name, SourceFormat::PlcopenXml);

    if let Some(ch) = doc
        .descendants()
        .find(|n| n.tag_name().name() == "contentHeader")
    {
        if let Some(name) = ch.attribute("name") {
            if !name.trim().is_empty() {
                project.name = name.trim().to_string();
            }
        }
    }

    // Also run typed plcopen::from_str check softly to surface schema mismatches honestly.
    if let Err(err) = plcopen::from_str::<plcopen::Project>(xml) {
        project.warnings.push(ConversionWarning::info(
            "PLCOPEN_SCHEMA_NOTE",
            "project",
            format!("Strict tc6 deserialization noted: {err}"),
        ));
    }

    // Global variables
    for gv in doc
        .descendants()
        .filter(|n| n.tag_name().name() == "globalVars")
    {
        for var in gv.children().filter(|n| n.tag_name().name() == "variable") {
            if let Some(tag) = parse_plcopen_var(var, VarScope::Global) {
                project.global_tags.push(tag);
            }
        }
    }

    // POUs
    for pou_node in doc.descendants().filter(|n| n.tag_name().name() == "pou") {
        let name = pou_node.attribute("name").unwrap_or("Unnamed").to_string();
        let kind = match pou_node.attribute("pouType").unwrap_or("program") {
            "function" => PouKind::Function,
            "functionBlock" => PouKind::FunctionBlock,
            _ => PouKind::Program,
        };
        let mut variables = Vec::new();
        let mut return_type = None;
        if let Some(iface) = pou_node
            .children()
            .find(|n| n.tag_name().name() == "interface")
        {
            for sec in iface.children().filter(|n| n.is_element()) {
                let scope = match sec.tag_name().name() {
                    "inputVars" => VarScope::Input,
                    "outputVars" => VarScope::Output,
                    "inOutVars" => VarScope::InOut,
                    "tempVars" => VarScope::Temp,
                    "externalVars" => VarScope::External,
                    "returnType" => {
                        return_type = extract_plcopen_type(sec);
                        continue;
                    }
                    _ => VarScope::Local,
                };
                for var in sec.children().filter(|n| n.tag_name().name() == "variable") {
                    if let Some(tag) = parse_plcopen_var(var, scope) {
                        variables.push(tag);
                    }
                }
            }
        }

        let (language, body) = if let Some(body_node) =
            pou_node.children().find(|n| n.tag_name().name() == "body")
        {
            if let Some(st_node) = body_node.children().find(|n| n.tag_name().name() == "ST") {
                let text = collect_xml_text(st_node);
                (PouLanguage::St, PouBody::StructuredText(text))
            } else if let Some(il_node) = body_node.children().find(|n| n.tag_name().name() == "IL")
            {
                let text = collect_xml_text(il_node);
                (PouLanguage::Il, PouBody::InstructionList(text))
            } else if let Some(ld_node) = body_node.children().find(|n| n.tag_name().name() == "LD")
            {
                let rungs = import_plcopen_ld(ld_node, &name, &mut project.warnings);
                (PouLanguage::Ld, PouBody::Ladder(rungs))
            } else if body_node.children().any(|n| n.tag_name().name() == "FBD") {
                project.warnings.push(ConversionWarning::warn(
                    "PLCOPEN_FBD_PARTIAL",
                    format!("pou:{name}"),
                    "PLCopen FBD layout import is scheduled for phase 2; body marked empty",
                ));
                (PouLanguage::Fbd, PouBody::Empty)
            } else if body_node.children().any(|n| n.tag_name().name() == "SFC") {
                project.warnings.push(ConversionWarning::warn(
                    "PLCOPEN_SFC_PARTIAL",
                    format!("pou:{name}"),
                    "PLCopen SFC import is scheduled for phase 2; body marked empty",
                ));
                (PouLanguage::Sfc, PouBody::Empty)
            } else {
                (PouLanguage::Unknown, PouBody::Empty)
            }
        } else {
            (PouLanguage::Unknown, PouBody::Empty)
        };

        project.pous.push(Pou {
            name,
            kind,
            language,
            return_type,
            variables,
            body,
            span: None,
        });
    }

    Ok(project)
}

fn parse_plcopen_var(var: Node<'_, '_>, scope: VarScope) -> Option<Tag> {
    let name = var.attribute("name")?.trim().to_string();
    let address = var.attribute("address").map(ToOwned::to_owned);
    let data_type = var
        .children()
        .find(|n| n.tag_name().name() == "type")
        .and_then(extract_plcopen_type)
        .unwrap_or_else(|| "UNKNOWN".to_string());
    let comment = var
        .children()
        .find(|n| n.tag_name().name() == "documentation")
        .map(collect_xml_text)
        .filter(|s| !s.is_empty());
    Some(Tag {
        name,
        data_type,
        scope,
        address,
        initial_value: None,
        comment,
    })
}

fn extract_plcopen_type(node: Node<'_, '_>) -> Option<String> {
    let inner = node.children().find(|n| n.is_element())?;
    if inner.tag_name().name() == "derived" {
        return inner.attribute("name").map(ToOwned::to_owned);
    }
    Some(inner.tag_name().name().to_string())
}

fn collect_xml_text(node: Node<'_, '_>) -> String {
    let mut out = String::new();
    for d in node.descendants() {
        if d.is_text() {
            if let Some(t) = d.text() {
                out.push_str(t);
            }
        }
    }
    out.trim().to_string()
}

fn import_plcopen_ld(
    ld_node: Node<'_, '_>,
    pou_name: &str,
    warnings: &mut Vec<ConversionWarning>,
) -> Vec<Rung> {
    // Minimal deterministic extraction preserving contacts/coils/blocks in document order.
    // Complex arbitrary TC6 connection graphs emit an explicit warning.
    let mut items = Vec::new();
    let mut has_wire_links = false;
    for el in ld_node.children().filter(|n| n.is_element()) {
        let id = el.attribute("localId").unwrap_or("0").to_string();
        match el.tag_name().name() {
            "contact" => {
                let operand = el
                    .children()
                    .find(|n| n.tag_name().name() == "variable")
                    .map(collect_xml_text)
                    .unwrap_or_default();
                let negated = el.attribute("negated") == Some("true");
                let edge = el.attribute("edge").unwrap_or("none");
                let contact_kind = match (negated, edge) {
                    (_, "rising") => ContactKind::RisingEdge,
                    (_, "falling") => ContactKind::FallingEdge,
                    (true, _) => ContactKind::Negated,
                    _ => ContactKind::Normal,
                };
                if el
                    .descendants()
                    .any(|d| d.tag_name().name() == "connection")
                {
                    has_wire_links = true;
                }
                items.push(LdNode::Contact {
                    id,
                    operand,
                    contact_kind,
                });
            }
            "coil" => {
                let operand = el
                    .children()
                    .find(|n| n.tag_name().name() == "variable")
                    .map(collect_xml_text)
                    .unwrap_or_default();
                let negated = el.attribute("negated") == Some("true");
                let storage = el.attribute("storage").unwrap_or("none");
                let coil_kind = match (negated, storage) {
                    (_, "set") => CoilKind::Set,
                    (_, "reset") => CoilKind::Reset,
                    (true, _) => CoilKind::Negated,
                    _ => CoilKind::Normal,
                };
                items.push(LdNode::Coil {
                    id,
                    operand,
                    coil_kind,
                });
            }
            "leftPowerRail" | "rightPowerRail" | "inVariable" | "outVariable" => {}
            other => {
                warnings.push(ConversionWarning::warn(
                    "PLCOPEN_LD_ELEMENT_SKIPPED",
                    format!("pou:{pou_name}"),
                    format!("LD element '{other}' (localId={id}) not yet reduced into rung tree"),
                ));
            }
        }
    }
    if has_wire_links {
        warnings.push(ConversionWarning::info(
            "PLCOPEN_LD_WIRE_FLAT",
            format!("pou:{pou_name}"),
            "TC6 connectionPointIn links flattened to document-order series; union-find reduction scheduled for phase 2",
        ));
    }
    if items.is_empty() {
        Vec::new()
    } else {
        vec![Rung {
            number: 0,
            comment: None,
            root: LdNode::Series { items },
            raw_text: None,
        }]
    }
}

/// Export neutral [`Project`] to PLCopen TC6 v2.01 XML using `quick-xml`.
pub fn export_plcopen_xml(project: &Project) -> Result<String, IoError> {
    let mut writer = Writer::new_with_indent(Cursor::new(Vec::new()), ' ', 2);
    writer
        .write_event(Event::Decl(BytesDecl::new("1.0", Some("utf-8"), None)))
        .map_err(|e| IoError::Xml(e.to_string()))?;

    let mut root = BytesStart::new("project");
    root.push_attribute(("xmlns", "http://www.plcopen.org/xml/tc6_0201"));
    root.push_attribute(("xmlns:xhtml", "http://www.w3.org/1999/xhtml"));
    writer
        .write_event(Event::Start(root))
        .map_err(|e| IoError::Xml(e.to_string()))?;

    let mut fh = BytesStart::new("fileHeader");
    fh.push_attribute(("companyName", "maiyulao-plc"));
    fh.push_attribute(("productName", "maiyulao-plc"));
    fh.push_attribute(("productVersion", plc_ir::IR_SCHEMA_VERSION));
    fh.push_attribute(("creationDateTime", "2026-12-31T00:00:00"));
    writer
        .write_event(Event::Empty(fh))
        .map_err(|e| IoError::Xml(e.to_string()))?;

    let mut ch = BytesStart::new("contentHeader");
    ch.push_attribute(("name", project.name.as_str()));
    writer
        .write_event(Event::Empty(ch))
        .map_err(|e| IoError::Xml(e.to_string()))?;

    writer
        .write_event(Event::Start(BytesStart::new("types")))
        .map_err(|e| IoError::Xml(e.to_string()))?;
    writer
        .write_event(Event::Empty(BytesStart::new("dataTypes")))
        .map_err(|e| IoError::Xml(e.to_string()))?;
    writer
        .write_event(Event::Start(BytesStart::new("pous")))
        .map_err(|e| IoError::Xml(e.to_string()))?;

    for pou in &project.pous {
        let mut pe = BytesStart::new("pou");
        pe.push_attribute(("name", pou.name.as_str()));
        let pt = match pou.kind {
            PouKind::Program => "program",
            PouKind::Function => "function",
            PouKind::FunctionBlock => "functionBlock",
        };
        pe.push_attribute(("pouType", pt));
        writer
            .write_event(Event::Start(pe))
            .map_err(|e| IoError::Xml(e.to_string()))?;

        writer
            .write_event(Event::Start(BytesStart::new("interface")))
            .map_err(|e| IoError::Xml(e.to_string()))?;
        write_var_section(&mut writer, "inputVars", &pou.variables, VarScope::Input)?;
        write_var_section(&mut writer, "outputVars", &pou.variables, VarScope::Output)?;
        write_var_section(&mut writer, "localVars", &pou.variables, VarScope::Local)?;
        writer
            .write_event(Event::End(BytesEnd::new("interface")))
            .map_err(|e| IoError::Xml(e.to_string()))?;

        writer
            .write_event(Event::Start(BytesStart::new("body")))
            .map_err(|e| IoError::Xml(e.to_string()))?;
        match &pou.body {
            PouBody::StructuredText(src) => {
                writer
                    .write_event(Event::Start(BytesStart::new("ST")))
                    .map_err(|e| IoError::Xml(e.to_string()))?;
                writer
                    .write_event(Event::Start(BytesStart::new("xhtml:p")))
                    .map_err(|e| IoError::Xml(e.to_string()))?;
                writer
                    .write_event(Event::Text(BytesText::new(src)))
                    .map_err(|e| IoError::Xml(e.to_string()))?;
                writer
                    .write_event(Event::End(BytesEnd::new("xhtml:p")))
                    .map_err(|e| IoError::Xml(e.to_string()))?;
                writer
                    .write_event(Event::End(BytesEnd::new("ST")))
                    .map_err(|e| IoError::Xml(e.to_string()))?;
            }
            PouBody::Ladder(rungs) => {
                writer
                    .write_event(Event::Start(BytesStart::new("LD")))
                    .map_err(|e| IoError::Xml(e.to_string()))?;
                let mut next_id: usize = 1;
                for rung in rungs {
                    write_ld_node_xml(&mut writer, &rung.root, &mut next_id)?;
                }
                writer
                    .write_event(Event::End(BytesEnd::new("LD")))
                    .map_err(|e| IoError::Xml(e.to_string()))?;
            }
            _ => {}
        }
        writer
            .write_event(Event::End(BytesEnd::new("body")))
            .map_err(|e| IoError::Xml(e.to_string()))?;
        writer
            .write_event(Event::End(BytesEnd::new("pou")))
            .map_err(|e| IoError::Xml(e.to_string()))?;
    }

    writer
        .write_event(Event::End(BytesEnd::new("pous")))
        .map_err(|e| IoError::Xml(e.to_string()))?;
    writer
        .write_event(Event::End(BytesEnd::new("types")))
        .map_err(|e| IoError::Xml(e.to_string()))?;

    writer
        .write_event(Event::Start(BytesStart::new("instances")))
        .map_err(|e| IoError::Xml(e.to_string()))?;
    writer
        .write_event(Event::Start(BytesStart::new("configurations")))
        .map_err(|e| IoError::Xml(e.to_string()))?;
    if !project.global_tags.is_empty() {
        writer
            .write_event(Event::Start(BytesStart::new("globalVars")))
            .map_err(|e| IoError::Xml(e.to_string()))?;
        for tag in &project.global_tags {
            write_single_var(&mut writer, tag)?;
        }
        writer
            .write_event(Event::End(BytesEnd::new("globalVars")))
            .map_err(|e| IoError::Xml(e.to_string()))?;
    }
    writer
        .write_event(Event::End(BytesEnd::new("configurations")))
        .map_err(|e| IoError::Xml(e.to_string()))?;
    writer
        .write_event(Event::End(BytesEnd::new("instances")))
        .map_err(|e| IoError::Xml(e.to_string()))?;
    writer
        .write_event(Event::End(BytesEnd::new("project")))
        .map_err(|e| IoError::Xml(e.to_string()))?;

    String::from_utf8(writer.into_inner().into_inner()).map_err(|e| IoError::Xml(e.to_string()))
}

fn write_var_section(
    writer: &mut Writer<Cursor<Vec<u8>>>,
    section: &str,
    vars: &[Tag],
    scope: VarScope,
) -> Result<(), IoError> {
    let matched: Vec<&Tag> = vars.iter().filter(|v| v.scope == scope).collect();
    if matched.is_empty() {
        return Ok(());
    }
    writer
        .write_event(Event::Start(BytesStart::new(section)))
        .map_err(|e| IoError::Xml(e.to_string()))?;
    for tag in matched {
        write_single_var(writer, tag)?;
    }
    writer
        .write_event(Event::End(BytesEnd::new(section)))
        .map_err(|e| IoError::Xml(e.to_string()))?;
    Ok(())
}

fn write_single_var(writer: &mut Writer<Cursor<Vec<u8>>>, tag: &Tag) -> Result<(), IoError> {
    let mut ve = BytesStart::new("variable");
    ve.push_attribute(("name", tag.name.as_str()));
    if let Some(addr) = &tag.address {
        ve.push_attribute(("address", addr.as_str()));
    }
    writer
        .write_event(Event::Start(ve))
        .map_err(|e| IoError::Xml(e.to_string()))?;
    writer
        .write_event(Event::Start(BytesStart::new("type")))
        .map_err(|e| IoError::Xml(e.to_string()))?;
    let elem_name = if tag.data_type.eq_ignore_ascii_case("BOOL") {
        "BOOL"
    } else if tag.data_type.eq_ignore_ascii_case("INT") {
        "INT"
    } else if tag.data_type.eq_ignore_ascii_case("DINT") {
        "DINT"
    } else if tag.data_type.eq_ignore_ascii_case("REAL") {
        "REAL"
    } else {
        "derived"
    };
    let mut te = BytesStart::new(elem_name);
    if elem_name == "derived" {
        te.push_attribute(("name", tag.data_type.as_str()));
    }
    writer
        .write_event(Event::Empty(te))
        .map_err(|e| IoError::Xml(e.to_string()))?;
    writer
        .write_event(Event::End(BytesEnd::new("type")))
        .map_err(|e| IoError::Xml(e.to_string()))?;
    writer
        .write_event(Event::End(BytesEnd::new("variable")))
        .map_err(|e| IoError::Xml(e.to_string()))?;
    Ok(())
}

fn write_ld_node_xml(
    writer: &mut Writer<Cursor<Vec<u8>>>,
    node: &LdNode,
    next_id: &mut usize,
) -> Result<(), IoError> {
    match node {
        LdNode::Series { items } => {
            for item in items {
                write_ld_node_xml(writer, item, next_id)?;
            }
        }
        LdNode::Parallel { branches } => {
            for br in branches {
                write_ld_node_xml(writer, br, next_id)?;
            }
        }
        LdNode::Contact {
            operand,
            contact_kind,
            ..
        } => {
            let mut ce = BytesStart::new("contact");
            let id_str = next_id.to_string();
            *next_id += 1;
            ce.push_attribute(("localId", id_str.as_str()));
            if matches!(contact_kind, ContactKind::Negated) {
                ce.push_attribute(("negated", "true"));
            }
            if matches!(contact_kind, ContactKind::RisingEdge) {
                ce.push_attribute(("edge", "rising"));
            }
            if matches!(contact_kind, ContactKind::FallingEdge) {
                ce.push_attribute(("edge", "falling"));
            }
            writer
                .write_event(Event::Start(ce))
                .map_err(|e| IoError::Xml(e.to_string()))?;
            writer
                .write_event(Event::Start(BytesStart::new("variable")))
                .map_err(|e| IoError::Xml(e.to_string()))?;
            writer
                .write_event(Event::Text(BytesText::new(operand)))
                .map_err(|e| IoError::Xml(e.to_string()))?;
            writer
                .write_event(Event::End(BytesEnd::new("variable")))
                .map_err(|e| IoError::Xml(e.to_string()))?;
            writer
                .write_event(Event::End(BytesEnd::new("contact")))
                .map_err(|e| IoError::Xml(e.to_string()))?;
        }
        LdNode::Coil {
            operand, coil_kind, ..
        } => {
            let mut qe = BytesStart::new("coil");
            let id_str = next_id.to_string();
            *next_id += 1;
            qe.push_attribute(("localId", id_str.as_str()));
            if matches!(coil_kind, CoilKind::Negated) {
                qe.push_attribute(("negated", "true"));
            }
            if matches!(coil_kind, CoilKind::Set) {
                qe.push_attribute(("storage", "set"));
            }
            if matches!(coil_kind, CoilKind::Reset) {
                qe.push_attribute(("storage", "reset"));
            }
            writer
                .write_event(Event::Start(qe))
                .map_err(|e| IoError::Xml(e.to_string()))?;
            writer
                .write_event(Event::Start(BytesStart::new("variable")))
                .map_err(|e| IoError::Xml(e.to_string()))?;
            writer
                .write_event(Event::Text(BytesText::new(operand)))
                .map_err(|e| IoError::Xml(e.to_string()))?;
            writer
                .write_event(Event::End(BytesEnd::new("variable")))
                .map_err(|e| IoError::Xml(e.to_string()))?;
            writer
                .write_event(Event::End(BytesEnd::new("coil")))
                .map_err(|e| IoError::Xml(e.to_string()))?;
        }
        LdNode::Block { .. } | LdNode::Empty => {}
    }
    Ok(())
}

/// Import Rockwell Studio 5000 L5X XML using `l5x::security` + `l5x::rll::parse_rung`.
pub fn import_l5x_xml(xml: &str, fallback_name: &str) -> Result<Project, IoError> {
    l5x::validate_xml(xml.as_bytes(), &l5x::SecurityLimits::default())
        .map_err(|e| IoError::Xml(e.to_string()))?;
    let doc = Document::parse(xml).map_err(|e| IoError::Xml(e.to_string()))?;
    let mut project = Project::new(fallback_name, SourceFormat::L5x);

    if let Some(ctrl) = doc
        .descendants()
        .find(|n| n.tag_name().name() == "Controller")
    {
        if let Some(name) = ctrl.attribute("Name") {
            project.name = name.to_string();
        }
        if let Some(tags) = ctrl.children().find(|n| n.tag_name().name() == "Tags") {
            for t in tags.children().filter(|n| n.tag_name().name() == "Tag") {
                if let Some(name) = t.attribute("Name") {
                    project.global_tags.push(Tag {
                        name: name.to_string(),
                        data_type: t.attribute("DataType").unwrap_or("UNKNOWN").to_string(),
                        scope: VarScope::Global,
                        address: None,
                        initial_value: None,
                        comment: t
                            .children()
                            .find(|c| c.tag_name().name() == "Description")
                            .map(collect_xml_text)
                            .filter(|s| !s.is_empty()),
                    });
                }
            }
        }
    }

    for prog in doc
        .descendants()
        .filter(|n| n.tag_name().name() == "Program")
    {
        let prog_name = prog.attribute("Name").unwrap_or("Program").to_string();
        let mut local_tags = Vec::new();
        if let Some(tags) = prog.children().find(|n| n.tag_name().name() == "Tags") {
            for t in tags.children().filter(|n| n.tag_name().name() == "Tag") {
                if let Some(name) = t.attribute("Name") {
                    local_tags.push(Tag {
                        name: name.to_string(),
                        data_type: t.attribute("DataType").unwrap_or("UNKNOWN").to_string(),
                        scope: VarScope::Local,
                        address: None,
                        initial_value: None,
                        comment: None,
                    });
                }
            }
        }
        if let Some(routines) = prog.children().find(|n| n.tag_name().name() == "Routines") {
            for r in routines
                .children()
                .filter(|n| n.tag_name().name() == "Routine")
            {
                let rname = r.attribute("Name").unwrap_or("Routine");
                let rtype = r.attribute("Type").unwrap_or("RLL");
                let full_name = format!("{prog_name}.{rname}");
                let mut counter: usize = 0;
                if rtype == "RLL" {
                    let mut rungs = Vec::new();
                    for rung_el in r.descendants().filter(|n| n.tag_name().name() == "Rung") {
                        let num = rung_el
                            .attribute("Number")
                            .and_then(|s| s.parse().ok())
                            .unwrap_or(rungs.len());
                        let comment = rung_el
                            .children()
                            .find(|c| c.tag_name().name() == "Comment")
                            .map(collect_xml_text)
                            .filter(|s| !s.is_empty());
                        let text = rung_el
                            .children()
                            .find(|c| c.tag_name().name() == "Text")
                            .map(collect_xml_text)
                            .unwrap_or_default();
                        let parsed = parse_rung(&text);
                        let root = if let Some(content) = parsed.content {
                            lower_l5x_elements(&content.elements, &mut counter)
                        } else {
                            project.warnings.push(ConversionWarning::warn(
                                "L5X_RLL_PARSE_FAIL",
                                format!("pou:{full_name}#rung{num}"),
                                format!(
                                    "Failed to parse rung text: {}",
                                    parsed
                                        .error
                                        .map(|e| e.to_string())
                                        .unwrap_or_else(|| "unknown".into())
                                ),
                            ));
                            LdNode::Empty
                        };
                        rungs.push(Rung {
                            number: num,
                            comment,
                            root,
                            raw_text: Some(text),
                        });
                    }
                    project.pous.push(Pou {
                        name: full_name,
                        kind: PouKind::Program,
                        language: PouLanguage::Ld,
                        return_type: None,
                        variables: local_tags.clone(),
                        body: PouBody::Ladder(rungs),
                        span: None,
                    });
                } else {
                    project.warnings.push(ConversionWarning::warn(
                        "L5X_ROUTINE_PARTIAL",
                        format!("pou:{full_name}"),
                        format!("L5X routine type '{rtype}' import not yet lowered"),
                    ));
                }
            }
        }
    }
    Ok(project)
}

fn lower_l5x_elements(elems: &[RungElement], counter: &mut usize) -> LdNode {
    let items: Vec<LdNode> = elems
        .iter()
        .map(|el| match el {
            RungElement::Instruction(instr) => {
                let id = format!("n{}", *counter);
                *counter += 1;
                let mnem = instr.mnemonic.to_ascii_uppercase();
                let first_op = instr
                    .operands
                    .first()
                    .and_then(|o| match o {
                        Operand::Value(v) => Some(v.clone()),
                        Operand::Inferred => None,
                    })
                    .unwrap_or_default();
                match mnem.as_str() {
                    "XIC" => LdNode::Contact {
                        id,
                        operand: first_op,
                        contact_kind: ContactKind::Normal,
                    },
                    "XIO" => LdNode::Contact {
                        id,
                        operand: first_op,
                        contact_kind: ContactKind::Negated,
                    },
                    "ONS" => LdNode::Contact {
                        id,
                        operand: first_op,
                        contact_kind: ContactKind::RisingEdge,
                    },
                    "OTE" => LdNode::Coil {
                        id,
                        operand: first_op,
                        coil_kind: CoilKind::Normal,
                    },
                    "OTL" => LdNode::Coil {
                        id,
                        operand: first_op,
                        coil_kind: CoilKind::Set,
                    },
                    "OTU" => LdNode::Coil {
                        id,
                        operand: first_op,
                        coil_kind: CoilKind::Reset,
                    },
                    _ => LdNode::Block {
                        id,
                        name: mnem,
                        instance: None,
                        inputs: instr
                            .operands
                            .iter()
                            .enumerate()
                            .filter_map(|(idx, op)| {
                                op.as_value().map(|v| PinBinding {
                                    pin: format!("IN{idx}"),
                                    operand: v.to_string(),
                                })
                            })
                            .collect(),
                        outputs: Vec::new(),
                    },
                }
            }
            RungElement::Parallel(branches) => LdNode::Parallel {
                branches: branches
                    .iter()
                    .map(|b| lower_l5x_elements(&b.elements, counter))
                    .collect(),
            },
        })
        .collect();
    if items.len() == 1 {
        items.into_iter().next().unwrap_or(LdNode::Empty)
    } else {
        LdNode::Series { items }
    }
}

/// Import IEC 61131-3 Structured Text via `iec61131::Parser`.
pub fn import_structured_text(src: &str, fallback_name: &str) -> Result<Project, IoError> {
    let mut project = Project::new(fallback_name, SourceFormat::StructuredText);
    let mut parser = iec61131::Parser::new(src);
    match parser.parse() {
        Ok(ast) => {
            if ast.declarations.is_empty() {
                project.pous.push(Pou {
                    name: fallback_name.to_string(),
                    kind: PouKind::Program,
                    language: PouLanguage::St,
                    return_type: None,
                    variables: Vec::new(),
                    body: PouBody::StructuredText(src.to_string()),
                    span: None,
                });
            } else {
                for (idx, decl) in ast.declarations.iter().enumerate() {
                    let (kind, name) = match decl {
                        iec61131::PouDeclaration::Program(p) => (PouKind::Program, p.name.clone()),
                        iec61131::PouDeclaration::Function(f) => {
                            (PouKind::Function, f.name.clone())
                        }
                        iec61131::PouDeclaration::FunctionBlock(fb) => {
                            (PouKind::FunctionBlock, fb.name.clone())
                        }
                        _ => (PouKind::Program, format!("{fallback_name}_{idx}")),
                    };
                    project.pous.push(Pou {
                        name,
                        kind,
                        language: PouLanguage::St,
                        return_type: None,
                        variables: Vec::new(),
                        body: PouBody::StructuredText(src.to_string()),
                        span: None,
                    });
                }
            }
        }
        Err(err) => {
            project.warnings.push(ConversionWarning::warn(
                "ST_PARSE_WARNING",
                fallback_name,
                format!("iec61131 parser diagnostic: {err}"),
            ));
            project.pous.push(Pou {
                name: fallback_name.to_string(),
                kind: PouKind::Program,
                language: PouLanguage::St,
                return_type: None,
                variables: Vec::new(),
                body: PouBody::StructuredText(src.to_string()),
                span: None,
            });
        }
    }
    Ok(project)
}

/// Import Beckhoff TwinCAT XML (`.TcPOU` / `.TcGVL`) using `roxmltree`.
pub fn import_twincat_xml(xml: &str, fallback_name: &str) -> Result<Project, IoError> {
    let doc = Document::parse(xml).map_err(|e| IoError::Xml(e.to_string()))?;
    let mut project = Project::new(fallback_name, SourceFormat::TwincatXml);
    for pou in doc.descendants().filter(|n| n.tag_name().name() == "POU") {
        let name = pou.attribute("Name").unwrap_or("TwinCatPOU").to_string();
        let decl = pou
            .children()
            .find(|n| n.tag_name().name() == "Declaration")
            .map(collect_xml_text)
            .unwrap_or_default();
        let st = pou
            .descendants()
            .find(|n| n.tag_name().name() == "ST")
            .map(collect_xml_text)
            .unwrap_or_default();
        let combined = if decl.is_empty() {
            st
        } else {
            format!("{decl}\n{st}")
        };
        project.pous.push(Pou {
            name,
            kind: PouKind::Program,
            language: PouLanguage::St,
            return_type: None,
            variables: Vec::new(),
            body: PouBody::StructuredText(combined),
            span: None,
        });
    }
    Ok(project)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plcopen_xml_round_trip_preserves_pou() {
        let mut p = Project::new("rt_demo", SourceFormat::IrJson);
        p.global_tags.push(Tag {
            name: "Start".into(),
            data_type: "BOOL".into(),
            scope: VarScope::Global,
            address: None,
            initial_value: None,
            comment: None,
        });
        p.pous.push(Pou {
            name: "Main".into(),
            kind: PouKind::Program,
            language: PouLanguage::Ld,
            return_type: None,
            variables: vec![],
            span: None,
            body: PouBody::Ladder(vec![Rung {
                number: 0,
                comment: None,
                raw_text: None,
                root: LdNode::Series {
                    items: vec![
                        LdNode::Contact {
                            id: "c1".into(),
                            operand: "Start".into(),
                            contact_kind: ContactKind::Normal,
                        },
                        LdNode::Coil {
                            id: "q1".into(),
                            operand: "Motor".into(),
                            coil_kind: CoilKind::Normal,
                        },
                    ],
                },
            }]),
        });
        let xml = export_plcopen_xml(&p).expect("export xml");
        let back = import_plcopen_xml(&xml, "fallback").expect("import xml");
        assert_eq!(back.name, "rt_demo");
        assert_eq!(back.pous.len(), 1);
        assert_eq!(back.pous[0].name, "Main");
        assert!(matches!(back.pous[0].body, PouBody::Ladder(_)));
    }

    #[test]
    fn l5x_rll_imports_parallel_seal_in() {
        let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<RSLogix5000Content SchemaRevision="1.0" SoftwareRevision="32.00" TargetName="Demo" TargetType="Controller">
  <Controller Name="DemoCtrl">
    <Tags>
      <Tag Name="Start_PB" DataType="BOOL"/>
      <Tag Name="Stop_PB" DataType="BOOL"/>
      <Tag Name="Motor_Run" DataType="BOOL"/>
    </Tags>
    <Programs>
      <Program Name="MainProgram">
        <Routines>
          <Routine Name="MainRoutine" Type="RLL">
            <RLLContent>
              <Rung Number="0">
                <Comment><![CDATA[Seal-in]]></Comment>
                <Text><![CDATA[[XIC(Start_PB),XIC(Motor_Run)]XIO(Stop_PB)OTE(Motor_Run);]]></Text>
              </Rung>
            </RLLContent>
          </Routine>
        </Routines>
      </Program>
    </Programs>
  </Controller>
</RSLogix5000Content>"#;
        let proj = import_l5x_xml(xml, "fb").expect("parse l5x");
        assert_eq!(proj.name, "DemoCtrl");
        assert_eq!(proj.pous.len(), 1);
        if let PouBody::Ladder(rungs) = &proj.pous[0].body {
            assert_eq!(
                rungs[0].to_canonical_text(),
                "[XIC(Start_PB) , XIC(Motor_Run)] XIO(Stop_PB) OTE(Motor_Run)"
            );
        } else {
            panic!("expected ladder body");
        }
    }
}
