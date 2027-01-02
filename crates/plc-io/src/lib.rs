//! Format auto-detection, importers, and exporters targeting [`plc_ir::Project`].
//!
//! Supported formats:
//! - Canonical IR JSON (`*.plc.json`, `*.json`)
//! - PLCopen TC6 XML (`http://www.plcopen.org/xml/tc6...`) — import & export
//!   (ST / IL / LD element list / FBD / SFC, see the `plcopen_export` module)
//! - Rockwell Studio 5000 L5X (`<RSLogix5000Content ...>`) — import via `l5x::rll`
//! - IEC 61131-3 Structured Text (`.st`, `.iec`) — import via `iec61131`
//! - Beckhoff TwinCAT XML (`.TcPOU`, `.TcGVL`, `.TcDUT`) — import via `roxmltree`,
//!   export via [`export_twincat`]
//! - Siemens TIA Portal Openness SimaticML XML (`<Document>` with `SW.Blocks.*` /
//!   `SW.Tags.*`) — basic import via the [`simaticml`] module
//!
//! PLCopen graphical bodies (`LD` / `FBD` / `SFC`) are lowered by following
//! `localId` / `refLocalId` links (see the `plcopen_graph` module): LD
//! connection graphs are reduced into series/parallel rung trees with a
//! union-find over electrical nets.
//!
//! Vendor exporters (see the [`vendor_export`] module) write Siemens SimaticML,
//! Rockwell L5X and Beckhoff TwinCAT 3 XML from the `L0 ProjIR` with a
//! conserved three-bucket ledger;
//! they are never claimed as validated by the vendor IDEs.
//!
//! Lossy mappings record explicit [`ConversionWarning`] entries instead of
//! silently dropping constructs.
//!
//! Golden spec v1.2 (`L0 ProjIR`) entry points:
//! - [`load::load_project`] (re-exported as [`load_project_ir`]): any source
//!   (path or bytes) + [`LoadOpts`] → `ProjIR` with real `FieldValue` /
//!   `UnknownAttrBag` / POU `revision`, an explicit `DialectProfile` and a
//!   conserved three-bucket `LossyLedger`;
//! - [`SemIrCache`]: `SnapshotId`-keyed, byte-budgeted LRU of frozen `Arc<SemIR>`.
//!
//! The legacy [`load_project`] (`&Path -> Project`) is kept unchanged for
//! backward compatibility until the CLI / MCP layer migrates (M12).

pub mod cache;
pub mod load;
mod plcopen_export;
mod plcopen_graph;
mod plcopen_ld_export;
pub mod simaticml;
mod twincat_decl;
pub mod vendor_export;
mod xml_out;

pub use cache::{CacheStats, SemIrCache};
pub use load::{
    load_project as load_project_ir, load_project_with_budget as load_project_ir_with_budget,
    LoadOpts, LoadSource,
};
pub use plcopen_export::{export_plcopen_xml_with_warnings, TC6_NAMESPACE};
pub use simaticml::import_simaticml_xml;
pub use vendor_export::{export_l5x, export_simaticml, export_twincat, VendorExport, VendorFormat};

use l5x::rll::{parse_rung, Operand, RungElement};
use plc_ir::{
    CoilKind, ContactKind, ConversionWarning, LdNode, PinBinding, Pou, PouBody, PouKind,
    PouLanguage, Project, Rung, SourceFormat, Tag, VarScope, LOGIX_ONS_BLOCK,
    LOGIX_ONS_STORAGE_PIN,
};
use roxmltree::{Document, Node};
use std::fs;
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
        if simaticml::looks_like_simaticml(trimmed) {
            // SimaticML has no dedicated `SourceFormat` variant yet: report
            // `Unknown` (never the ST keyword heuristic below) and let
            // `parse_project` / `load_project` route it to `import_simaticml_xml`.
            return SourceFormat::Unknown;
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
///
/// Legacy entry (kept for backward compatibility). New code should use
/// [`load_project_ir`], which returns the `L0 ProjIR` with its ledger and dialect.
pub fn load_project(path: &Path) -> Result<Project, IoError> {
    let content = fs::read_to_string(path)?;
    let fmt = detect_format(Some(path), &content);
    let fallback_name = path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("project")
        .to_string();
    if fmt == SourceFormat::Unknown && simaticml::looks_like_simaticml(&content) {
        return import_simaticml_xml(&content, &fallback_name);
    }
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
        SourceFormat::Unknown if simaticml::looks_like_simaticml(content) => {
            import_simaticml_xml(content, fallback_name)
        }
        SourceFormat::Unknown => Err(IoError::Unsupported(format!(
            "cannot detect PLC format for '{fallback_name}'"
        ))),
    }
}

const MAX_XML_ATTRS_PER_TAG: usize = 128;
const MAX_XML_XMLNS_PER_TAG: usize = 32;

/// Input-boundary guard run before `plcopen` / `l5x` (`quick-xml 0.37.5`):
/// bounds attributes and `xmlns` declarations on every start/empty tag in `O(n)`
/// time to mitigate `RUSTSEC-2026-0194` (quadratic duplicate-attr check) and
/// `RUSTSEC-2026-0195` (unbounded `NsReader` namespace allocation).
pub fn check_xml_tag_limits(xml: &str) -> Result<(), IoError> {
    let bytes = xml.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] != b'<' {
            i += 1;
            continue;
        }
        if bytes[i..].starts_with(b"<!--") {
            let Some(rel) = bytes[i + 4..].windows(3).position(|w| w == b"-->") else {
                return Err(IoError::Xml("unterminated XML comment".to_string()));
            };
            i += 4 + rel + 3;
            continue;
        }
        if bytes[i..].starts_with(b"<![CDATA[") {
            let Some(rel) = bytes[i + 9..].windows(3).position(|w| w == b"]]>") else {
                return Err(IoError::Xml("unterminated CDATA section".to_string()));
            };
            i += 9 + rel + 3;
            continue;
        }
        if bytes[i..].starts_with(b"<?") {
            let Some(rel) = bytes[i + 2..].windows(2).position(|w| w == b"?>") else {
                return Err(IoError::Xml(
                    "unterminated processing instruction".to_string(),
                ));
            };
            i += 2 + rel + 2;
            continue;
        }
        if bytes[i..].starts_with(b"</") || bytes[i..].starts_with(b"<!") {
            i += 2;
            while i < bytes.len() && bytes[i] != b'>' {
                i += 1;
            }
            i = (i + 1).min(bytes.len());
            continue;
        }
        // Start or empty tag: skip tag name, then count attributes outside quotes.
        i += 1;
        while i < bytes.len()
            && !bytes[i].is_ascii_whitespace()
            && bytes[i] != b'>'
            && bytes[i] != b'/'
        {
            i += 1;
        }
        let mut attrs = 0usize;
        let mut xmlns = 0usize;
        while i < bytes.len() {
            while i < bytes.len() && bytes[i].is_ascii_whitespace() {
                i += 1;
            }
            if i >= bytes.len() {
                break;
            }
            if bytes[i] == b'>' {
                i += 1;
                break;
            }
            if bytes[i] == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'>' {
                i += 2;
                break;
            }
            let name_start = i;
            while i < bytes.len()
                && !bytes[i].is_ascii_whitespace()
                && bytes[i] != b'='
                && bytes[i] != b'>'
                && bytes[i] != b'/'
            {
                i += 1;
            }
            let attr_name = &bytes[name_start..i];
            if attr_name.is_empty() {
                i += 1;
                continue;
            }
            attrs += 1;
            if attrs > MAX_XML_ATTRS_PER_TAG {
                return Err(IoError::Xml(format!(
                    "XML start tag exceeds attribute limit ({MAX_XML_ATTRS_PER_TAG})"
                )));
            }
            if attr_name == b"xmlns" || attr_name.starts_with(b"xmlns:") {
                xmlns += 1;
                if xmlns > MAX_XML_XMLNS_PER_TAG {
                    return Err(IoError::Xml(format!(
                        "XML start tag exceeds xmlns declaration limit ({MAX_XML_XMLNS_PER_TAG})"
                    )));
                }
            }
            while i < bytes.len() && bytes[i].is_ascii_whitespace() {
                i += 1;
            }
            if i < bytes.len() && bytes[i] == b'=' {
                i += 1;
                while i < bytes.len() && bytes[i].is_ascii_whitespace() {
                    i += 1;
                }
                if i < bytes.len() && (bytes[i] == b'"' || bytes[i] == b'\'') {
                    let q = bytes[i];
                    i += 1;
                    while i < bytes.len() && bytes[i] != q {
                        i += 1;
                    }
                    if i < bytes.len() {
                        i += 1;
                    }
                }
            }
        }
    }
    Ok(())
}

/// Import PLCopen TC6 XML (validates XML safety via `plcopen::security` and parses bodies).
pub fn import_plcopen_xml(xml: &str, fallback_name: &str) -> Result<Project, IoError> {
    check_xml_tag_limits(xml)?;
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
        let scope = if gv.attribute("constant") == Some("true") {
            VarScope::Constant
        } else {
            VarScope::Global
        };
        for var in gv.children().filter(|n| n.tag_name().name() == "variable") {
            if let Some(tag) = parse_plcopen_var(var, scope) {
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
                let constant = sec.attribute("constant") == Some("true");
                let scope = match sec.tag_name().name() {
                    "localVars" if constant => VarScope::Constant,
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
                let rungs = plcopen_graph::import_ld(ld_node, &name, &mut project.warnings);
                (PouLanguage::Ld, PouBody::Ladder(rungs))
            } else if let Some(fbd_node) =
                body_node.children().find(|n| n.tag_name().name() == "FBD")
            {
                let graph = plcopen_graph::import_fbd(fbd_node, &name, &mut project.warnings);
                (PouLanguage::Fbd, PouBody::Fbd(graph))
            } else if let Some(sfc_node) =
                body_node.children().find(|n| n.tag_name().name() == "SFC")
            {
                let chart = plcopen_graph::import_sfc(sfc_node, &name, &mut project.warnings);
                for section in ["actions", "transitions"] {
                    if let Some(sec) = pou_node.children().find(|n| n.tag_name().name() == section)
                    {
                        let count = sec.children().filter(|n| n.is_element()).count();
                        project.warnings.push(ConversionWarning::warn(
                            "PLCOPEN_SFC_BODIES_SKIPPED",
                            format!("pou:{name}"),
                            format!(
                                "{count} named SFC {section} body(ies) are referenced by name only; their bodies are not lowered"
                            ),
                        ));
                    }
                }
                (PouLanguage::Sfc, PouBody::Sfc(chart))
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
    let initial_value = var
        .children()
        .find(|n| n.tag_name().name() == "initialValue")
        .and_then(|iv| iv.children().find(|n| n.tag_name().name() == "simpleValue"))
        .and_then(|sv| sv.attribute("value"))
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned);
    Some(Tag {
        name,
        data_type,
        scope,
        address,
        initial_value,
        comment,
    })
}

fn extract_plcopen_type(node: Node<'_, '_>) -> Option<String> {
    let inner = node.children().find(|n| n.is_element())?;
    match inner.tag_name().name() {
        "derived" => inner.attribute("name").map(ToOwned::to_owned),
        // TC6 spells the string types in lower case.
        "string" => Some("STRING".to_string()),
        "wstring" => Some("WSTRING".to_string()),
        other => Some(other.to_string()),
    }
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

/// Export neutral [`Project`] to PLCopen TC6 v2.01 XML using `quick-xml`.
///
/// Lossy mappings are discarded; use [`export_plcopen_xml_with_warnings`] to
/// receive them as [`ConversionWarning`]s.
pub fn export_plcopen_xml(project: &Project) -> Result<String, IoError> {
    export_plcopen_xml_with_warnings(project).map(|(xml, _)| xml)
}

/// Import Rockwell Studio 5000 L5X XML using `l5x::security` + `l5x::rll::parse_rung`.
pub fn import_l5x_xml(xml: &str, fallback_name: &str) -> Result<Project, IoError> {
    check_xml_tag_limits(xml)?;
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
            let nodes = l5x_tag_nodes(tags);
            project.global_tags = nodes
                .iter()
                .map(|(name, t)| Tag {
                    name: name.to_string(),
                    data_type: l5x_data_type(*t).unwrap_or_default().to_string(),
                    scope: VarScope::Global,
                    address: None,
                    initial_value: None,
                    comment: t
                        .children()
                        .find(|c| c.tag_name().name() == "Description")
                        .map(collect_xml_text)
                        .filter(|s| !s.is_empty()),
                })
                .collect();
            let known = project.global_tags.clone();
            resolve_l5x_tag_types(
                &mut project.global_tags,
                &nodes,
                &known,
                "global_tags",
                &mut project.warnings,
            );
        }
    }

    for prog in doc
        .descendants()
        .filter(|n| n.tag_name().name() == "Program")
    {
        let prog_name = prog.attribute("Name").unwrap_or("Program").to_string();
        let mut local_tags = Vec::new();
        if let Some(tags) = prog.children().find(|n| n.tag_name().name() == "Tags") {
            let nodes = l5x_tag_nodes(tags);
            local_tags = nodes
                .iter()
                .map(|(name, t)| Tag {
                    name: name.to_string(),
                    data_type: l5x_data_type(*t).unwrap_or_default().to_string(),
                    scope: VarScope::Local,
                    address: None,
                    initial_value: None,
                    comment: None,
                })
                .collect();
            // Program-scoped names shadow controller-scoped ones (Logix scoping).
            let mut known = local_tags.clone();
            known.extend(project.global_tags.iter().cloned());
            resolve_l5x_tag_types(
                &mut local_tags,
                &nodes,
                &known,
                &format!("program:{prog_name}/tags"),
                &mut project.warnings,
            );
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
                        let rung_path = format!("pou:{full_name}#rung{num}");
                        let root = if let Some(content) = parsed.content {
                            lower_l5x_elements(
                                &content.elements,
                                &mut counter,
                                &rung_path,
                                &mut project.warnings,
                            )
                        } else {
                            project.warnings.push(ConversionWarning::warn(
                                "L5X_RLL_PARSE_FAIL",
                                rung_path.as_str(),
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
                } else if rtype == "ST" {
                    let source = l5x_st_source(r);
                    if source.trim().is_empty() {
                        project.warnings.push(ConversionWarning::warn(
                            "L5X_ST_EMPTY",
                            format!("pou:{full_name}"),
                            "ST routine has no <STContent><Line> text",
                        ));
                    }
                    project.pous.push(Pou {
                        name: full_name,
                        kind: PouKind::Program,
                        language: PouLanguage::St,
                        return_type: None,
                        variables: local_tags.clone(),
                        body: PouBody::StructuredText(source),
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

/// `(Name, node)` of every named `<Tag>` in an L5X `<Tags>` section.
fn l5x_tag_nodes<'a, 'i>(tags: Node<'a, 'i>) -> Vec<(&'a str, Node<'a, 'i>)> {
    tags.children()
        .filter(|n| n.tag_name().name() == "Tag")
        .filter_map(|t| t.attribute("Name").map(|name| (name, t)))
        .collect()
}

/// The `DataType` of an L5X element. Studio 5000 writes `DataType`; some
/// third-party exporters (e.g. printable L5X generators) write `Datatype`, so
/// the attribute name is matched case-insensitively. Blank values count as absent.
fn l5x_data_type<'a>(node: Node<'a, '_>) -> Option<&'a str> {
    node.attribute("DataType")
        .or_else(|| {
            node.attributes()
                .find(|a| a.name().eq_ignore_ascii_case("DataType"))
                .map(|a| a.value())
        })
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

/// Give every L5X tag without a `DataType` an honest type instead of a fake
/// `UNKNOWN` placeholder: an alias of a whole tag takes that tag's type
/// (`L5X_TAG_ALIAS_FLATTENED`); any other tag keeps an empty type and is
/// reported (`L5X_TAG_TYPE_MISSING`), so exporters flag it too.
fn resolve_l5x_tag_types(
    tags: &mut [Tag],
    nodes: &[(&str, Node<'_, '_>)],
    known: &[Tag],
    scope_path: &str,
    warnings: &mut Vec<ConversionWarning>,
) {
    for (tag, (_, node)) in tags.iter_mut().zip(nodes) {
        if !tag.data_type.is_empty() {
            continue;
        }
        let path = format!("{scope_path}/{}", tag.name);
        let alias = node
            .attribute("AliasFor")
            .map(str::trim)
            .filter(|a| !a.is_empty());
        let Some(alias) = alias else {
            warnings.push(ConversionWarning::warn(
                "L5X_TAG_TYPE_MISSING",
                path,
                "tag has no DataType attribute; its type is left empty",
            ));
            continue;
        };
        let target = known
            .iter()
            .filter(|k| !k.data_type.is_empty())
            .find(|k| k.name.eq_ignore_ascii_case(alias))
            .map(|k| k.data_type.clone());
        match target {
            Some(data_type) => {
                warnings.push(ConversionWarning::warn(
                    "L5X_TAG_ALIAS_FLATTENED",
                    path,
                    format!("alias for '{alias}' imported as a separate tag of type {data_type}"),
                ));
                tag.data_type = data_type;
            }
            None => warnings.push(ConversionWarning::warn(
                "L5X_TAG_TYPE_MISSING",
                path,
                format!(
                    "alias for '{alias}' (a member, I/O point or unknown tag) has no resolvable DataType; its type is left empty"
                ),
            )),
        }
    }
}

/// Join `<STContent><Line Number="n">` entries (sorted by `Number`) into ST source.
fn l5x_st_source(routine: Node<'_, '_>) -> String {
    let mut lines: Vec<(usize, String)> = Vec::new();
    if let Some(content) = routine
        .children()
        .find(|n| n.tag_name().name() == "STContent")
    {
        for (idx, line) in content
            .children()
            .filter(|n| n.tag_name().name() == "Line")
            .enumerate()
        {
            let number = line
                .attribute("Number")
                .and_then(|s| s.trim().parse().ok())
                .unwrap_or(idx);
            let text: String = line
                .descendants()
                .filter(|d| d.is_text())
                .filter_map(|d| d.text())
                .collect();
            lines.push((number, text.trim_end().to_string()));
        }
    }
    lines.sort_by_key(|(number, _)| *number);
    lines
        .into_iter()
        .map(|(_, text)| text)
        .collect::<Vec<_>>()
        .join("\n")
}

/// Rockwell instructions lowered to [`LdNode::Block`] with positional `IN<n>` pins.
const L5X_KNOWN_BLOCKS: &[&str] = &[
    "TON", "TOF", "RTO", "CTU", "CTD", "RES", "MOV", "COP", "CLR", "ADD", "SUB", "MUL", "DIV",
    "EQU", "NEQ", "LES", "LEQ", "GRT", "GEQ", "LIM", "JSR", "RET", "JMP", "LBL", "AFI", "NOP",
];

fn lower_l5x_instruction(
    instr: &l5x::rll::Instruction,
    id: String,
    path: &str,
    warnings: &mut Vec<ConversionWarning>,
) -> LdNode {
    let mnem = instr.mnemonic.to_ascii_uppercase();
    let first_op = instr
        .operands
        .first()
        .and_then(|o| match o {
            Operand::Value(v) => Some(v.clone()),
            Operand::Inferred => None,
        })
        .unwrap_or_default();
    if mnem == LOGIX_ONS_BLOCK {
        // `ONS(bit)` one-shots its rung-condition-in and writes `bit` itself; it
        // is not a rising-edge contact on `bit` (see `plc_ir::LOGIX_ONS_BLOCK`).
        let inputs = if first_op.trim().is_empty() {
            warnings.push(ConversionWarning::warn(
                "L5X_ONS_STORAGE_MISSING",
                path,
                format!(
                    "ONS ({id}) has no storage bit operand; its one-shot cannot be simulated or exported"
                ),
            ));
            Vec::new()
        } else {
            vec![PinBinding {
                pin: LOGIX_ONS_STORAGE_PIN.to_string(),
                operand: first_op,
            }]
        };
        return LdNode::Block {
            id,
            name: LOGIX_ONS_BLOCK.to_string(),
            instance: None,
            inputs,
            outputs: Vec::new(),
        };
    }
    let (contact, coil) = match mnem.as_str() {
        "XIC" => (Some(ContactKind::Normal), None),
        "XIO" => (Some(ContactKind::Negated), None),
        "OTE" => (None, Some(CoilKind::Normal)),
        "OTL" => (None, Some(CoilKind::Set)),
        "OTU" => (None, Some(CoilKind::Reset)),
        _ => (None, None),
    };
    if let Some(contact_kind) = contact {
        return LdNode::Contact {
            id,
            operand: first_op,
            contact_kind,
        };
    }
    if let Some(coil_kind) = coil {
        return LdNode::Coil {
            id,
            operand: first_op,
            coil_kind,
        };
    }
    if L5X_KNOWN_BLOCKS.contains(&mnem.as_str()) {
        warnings.push(ConversionWarning::info(
            "L5X_INSTRUCTION_GENERIC_PINS",
            path,
            format!("instruction {mnem} ({id}) kept as a block with positional IN<n> operand pins"),
        ));
    } else {
        warnings.push(ConversionWarning::warn(
            "L5X_INSTRUCTION_UNKNOWN",
            path,
            format!(
                "unknown instruction {mnem} ({id}) kept as an opaque block; operand roles and power-flow semantics are not modelled"
            ),
        ));
    }
    LdNode::Block {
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
    }
}

fn lower_l5x_elements(
    elems: &[RungElement],
    counter: &mut usize,
    path: &str,
    warnings: &mut Vec<ConversionWarning>,
) -> LdNode {
    let mut items: Vec<LdNode> = Vec::with_capacity(elems.len());
    for el in elems {
        match el {
            RungElement::Instruction(instr) => {
                let id = format!("n{}", *counter);
                *counter += 1;
                items.push(lower_l5x_instruction(instr, id, path, warnings));
            }
            RungElement::Parallel(branches) => {
                let mut lowered = Vec::with_capacity(branches.len());
                for branch in branches {
                    lowered.push(lower_l5x_elements(
                        &branch.elements,
                        counter,
                        path,
                        warnings,
                    ));
                }
                items.push(LdNode::Parallel { branches: lowered });
            }
        }
    }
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
    // `iec61131` 0.7.0 lexes any character it does not know (`{` of a
    // pragma, `@`, `$`, ...) as `Eof`, so `parse()` can return `Ok` after
    // silently dropping the rest of the unit (a leading `{attribute ...}`
    // yields zero declarations). Treat unparsed trailing code as a failure
    // so it takes the same fallback path as a parser error.
    let parsed = parser
        .parse()
        .map_err(|err| err.to_string())
        .and_then(|ast| {
            let consumed = if ast.declarations.is_empty() {
                0
            } else {
                ast.span.end
            };
            match st_unparsed_code_at(src, consumed) {
                Some(at) => Err(format!(
                    "parser stopped at byte {at} on a token it does not support \
                 (e.g. a `{{...}}` pragma); the rest of the unit was not parsed"
                )),
                None => Ok(ast),
            }
        });
    match parsed {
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
            // Keep the POU kind the source declares: a FUNCTION_BLOCK that the
            // parser rejects (e.g. on `T#3S`) must not be reported as a PROGRAM.
            let (kind, name) = match twincat_decl::parse_st_pou_head(src) {
                Some((kind, name)) => {
                    let name = name.unwrap_or_else(|| fallback_name.to_string());
                    (kind, name)
                }
                None => {
                    project.warnings.push(ConversionWarning::warn(
                        "ST_POU_KIND_DEFAULTED",
                        fallback_name,
                        "no leading PROGRAM / FUNCTION_BLOCK / FUNCTION keyword found after \
                         comments and pragmas; POU kind defaulted to Program",
                    ));
                    (PouKind::Program, fallback_name.to_string())
                }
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
    Ok(project)
}

/// Byte offset of the first Structured Text code at or after `from`, skipping
/// whitespace, `//`, `(* *)` and `/* */` comments and `{...}` pragmas.
///
/// `None` means everything from `from` on is trivia, i.e. the parser really
/// consumed the whole unit. An unterminated comment or pragma counts as
/// trivia up to the end of input, matching how the lexer skips comments.
fn st_unparsed_code_at(src: &str, from: usize) -> Option<usize> {
    /// Length of the comment / pragma starting at `rest[0]`, if any.
    fn trivia_len(rest: &str) -> Option<usize> {
        let skip_to = |open: usize, close: &str| {
            rest[open..]
                .find(close)
                .map_or(rest.len(), |off| open + off + close.len())
        };
        if rest.starts_with("//") {
            Some(rest.find('\n').unwrap_or(rest.len()))
        } else if rest.starts_with("(*") {
            Some(skip_to(2, "*)"))
        } else if rest.starts_with("/*") {
            Some(skip_to(2, "*/"))
        } else if rest.starts_with('{') {
            Some(skip_to(1, "}"))
        } else {
            None
        }
    }

    let mut i = from.min(src.len());
    while !src.is_char_boundary(i) {
        i += 1;
    }
    while let Some(c) = src[i..].chars().next() {
        if c.is_whitespace() {
            i += c.len_utf8();
        } else if let Some(len) = trivia_len(&src[i..]) {
            i += len;
        } else {
            return Some(i);
        }
    }
    None
}

/// Import Beckhoff TwinCAT XML (`.TcPOU` / `.TcGVL` / `.TcDUT`) using `roxmltree`.
///
/// * `<POU>`: kind / return type / variables come from the `<Declaration>`
///   header and `VAR*` sections; the body keeps declaration + `<Implementation><ST>`.
/// * `<GVL>`: every `VAR_GLOBAL` entry becomes a [`Project::global_tags`] tag.
/// * `<DUT>`: `STRUCT` / `UNION` / enumeration / alias definitions become
///   [`Project::data_types`].
pub fn import_twincat_xml(xml: &str, fallback_name: &str) -> Result<Project, IoError> {
    let doc = Document::parse(xml).map_err(|e| IoError::Xml(e.to_string()))?;
    let mut project = Project::new(fallback_name, SourceFormat::TwincatXml);
    for pou in doc.descendants().filter(|n| n.tag_name().name() == "POU") {
        let name = pou.attribute("Name").unwrap_or("TwinCatPOU").to_string();
        let path = format!("pou:{name}");
        let decl = twincat_declaration(pou);
        let implementation = pou
            .children()
            .find(|n| n.tag_name().name() == "Implementation");
        let st = implementation
            .and_then(|imp| imp.children().find(|n| n.tag_name().name() == "ST"))
            .map(collect_xml_text);
        if let Some(imp) = implementation {
            for other in imp
                .children()
                .filter(|n| n.is_element() && n.tag_name().name() != "ST")
            {
                project.warnings.push(ConversionWarning::warn(
                    "TWINCAT_IMPLEMENTATION_UNSUPPORTED",
                    path.as_str(),
                    format!(
                        "<{}> implementation is not lowered; only ST bodies are imported",
                        other.tag_name().name()
                    ),
                ));
            }
        }
        for member in pou.children().filter(|n| {
            matches!(
                n.tag_name().name(),
                "Method" | "Action" | "Property" | "Transition"
            )
        }) {
            project.warnings.push(ConversionWarning::warn(
                "TWINCAT_POU_MEMBER_SKIPPED",
                path.as_str(),
                format!(
                    "{} '{}' of POU is not imported",
                    member.tag_name().name(),
                    member.attribute("Name").unwrap_or("?")
                ),
            ));
        }
        let (kind, return_type) =
            twincat_decl::parse_pou_header(&decl).unwrap_or((PouKind::Program, None));
        let variables = twincat_decl::parse_var_declarations(
            &decl,
            VarScope::Local,
            &path,
            &mut project.warnings,
        );
        let st = st.unwrap_or_default();
        let combined = if decl.is_empty() {
            st
        } else {
            format!("{decl}\n{st}")
        };
        project.pous.push(Pou {
            name,
            kind,
            language: PouLanguage::St,
            return_type,
            variables,
            body: PouBody::StructuredText(combined),
            span: None,
        });
    }
    for gvl in doc.descendants().filter(|n| n.tag_name().name() == "GVL") {
        let name = gvl.attribute("Name").unwrap_or("GVL");
        let path = format!("gvl:{name}");
        let decl = twincat_declaration(gvl);
        let tags = twincat_decl::parse_var_declarations(
            &decl,
            VarScope::Global,
            &path,
            &mut project.warnings,
        );
        if tags.is_empty() && !decl.trim().is_empty() {
            project.warnings.push(ConversionWarning::warn(
                "TWINCAT_GVL_EMPTY",
                path.as_str(),
                "GVL declaration contains no recognisable VAR_GLOBAL entries",
            ));
        }
        project.global_tags.extend(tags);
    }
    for dut in doc.descendants().filter(|n| n.tag_name().name() == "DUT") {
        let name = dut.attribute("Name").unwrap_or("DUT");
        let path = format!("dut:{name}");
        let decl = twincat_declaration(dut);
        let defs = twincat_decl::parse_dut_declaration(&decl, name, &path, &mut project.warnings);
        project.data_types.extend(defs);
    }
    Ok(project)
}

fn twincat_declaration(node: Node<'_, '_>) -> String {
    node.children()
        .find(|n| n.tag_name().name() == "Declaration")
        .map(collect_xml_text)
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use plc_ir::FbdNodeKind;

    const PLCOPEN_FIXTURE: &str = include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../tests/fixtures/plcopen_ld_fbd_sfc.xml"
    ));
    const TCGVL_FIXTURE: &str = include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../tests/fixtures/sample.TcGVL"
    ));
    const TCDUT_FIXTURE: &str = include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../tests/fixtures/sample.TcDUT"
    ));

    fn has_warning(project: &Project, code: &str) -> bool {
        project.warnings.iter().any(|w| w.code == code)
    }

    fn pou<'a>(project: &'a Project, name: &str) -> &'a Pou {
        project
            .pous
            .iter()
            .find(|p| p.name == name)
            .unwrap_or_else(|| panic!("missing POU {name}"))
    }

    fn ladder(pou: &Pou) -> &[Rung] {
        match &pou.body {
            PouBody::Ladder(rungs) => rungs,
            other => panic!("expected ladder body, got {other:?}"),
        }
    }

    fn ld_project(ld_body: &str) -> Project {
        let xml = format!(
            r#"<?xml version="1.0" encoding="utf-8"?>
<project xmlns="http://www.plcopen.org/xml/tc6_0201">
  <fileHeader companyName="t" productName="t" productVersion="1" creationDateTime="2026-12-31T00:00:00"/>
  <contentHeader name="LdCase"/>
  <types><dataTypes/><pous>
    <pou name="Main" pouType="program"><body><LD>{ld_body}</LD></body></pou>
  </pous></types>
</project>"#
        );
        import_plcopen_xml(&xml, "fallback").expect("import LD case")
    }

    fn contact(id: u32, operand: &str, refs: &[u32]) -> String {
        let links: String = refs
            .iter()
            .map(|r| format!(r#"<connection refLocalId="{r}"/>"#))
            .collect();
        format!(
            r#"<contact localId="{id}"><connectionPointIn>{links}</connectionPointIn><connectionPointOut/><variable>{operand}</variable></contact>"#
        )
    }

    fn coil(id: u32, operand: &str, refs: &[u32]) -> String {
        let links: String = refs
            .iter()
            .map(|r| format!(r#"<connection refLocalId="{r}"/>"#))
            .collect();
        format!(
            r#"<coil localId="{id}"><connectionPointIn>{links}</connectionPointIn><connectionPointOut/><variable>{operand}</variable></coil>"#
        )
    }

    fn right_rail(id: u32, refs: &[u32]) -> String {
        let links: String = refs
            .iter()
            .map(|r| format!(r#"<connection refLocalId="{r}"/>"#))
            .collect();
        format!(
            r#"<rightPowerRail localId="{id}"><connectionPointIn>{links}</connectionPointIn></rightPowerRail>"#
        )
    }

    const LEFT_RAIL: &str = r#"<leftPowerRail localId="1"><connectionPointOut/></leftPowerRail>"#;

    #[test]
    fn plcopen_ld_reduces_parallel_join_into_tree() {
        let proj = import_plcopen_xml(PLCOPEN_FIXTURE, "fallback").expect("import fixture");
        assert_eq!(proj.name, "GraphicDemo");
        assert_eq!(proj.pous.len(), 3);
        let rungs = ladder(pou(&proj, "MotorLD"));
        assert_eq!(rungs.len(), 2);
        assert_eq!(
            rungs[0].to_canonical_text(),
            "[XIC(Start_PB) , XIC(Motor_Run)] XIO(Stop_PB) OTE(Motor_Run)"
        );
        match &rungs[0].root {
            LdNode::Series { items } => {
                assert_eq!(items.len(), 3);
                assert!(matches!(&items[0], LdNode::Parallel { branches } if branches.len() == 2));
            }
            other => panic!("expected series root, got {other:?}"),
        }
        assert_eq!(
            rungs[1].to_canonical_text(),
            "XIC(Motor_Run) TON(RunTimer, PT:=T#5s, ET=>Elapsed) [OTE(Alarm) , OTL(Latched)]"
        );
        assert!(!proj
            .warnings
            .iter()
            .any(|w| w.code.starts_with("PLCOPEN_LD_") && w.path == "pou:MotorLD"));
    }

    #[test]
    fn plcopen_fbd_maps_nodes_edges_and_lossy_attributes() {
        let proj = import_plcopen_xml(PLCOPEN_FIXTURE, "fallback").expect("import fixture");
        let calc = pou(&proj, "CalcFBD");
        assert_eq!(calc.language, PouLanguage::Fbd);
        let PouBody::Fbd(graph) = &calc.body else {
            panic!("expected FBD body");
        };
        // 7 TC6 elements + 1 explicit NOT for the negated GT.OUT pin.
        assert_eq!(graph.nodes.len(), 8);
        assert_eq!(graph.edges.len(), 7);
        let count = |kind: FbdNodeKind| graph.nodes.iter().filter(|n| n.kind == kind).count();
        assert_eq!(count(FbdNodeKind::Block), 3);
        assert_eq!(count(FbdNodeKind::VariableRead), 2);
        assert_eq!(count(FbdNodeKind::Constant), 1);
        assert_eq!(count(FbdNodeKind::VariableWrite), 2);
        assert!(graph.edges.iter().any(|e| e.from_node == "4"
            && e.from_pin.as_deref() == Some("OUT")
            && e.to_node == "5"
            && e.to_pin.as_deref() == Some("IN1")));
        assert!(calc.collect_callees().contains("ADD"));
        assert!(calc.collect_tag_refs().writes.contains("Sum"));
        // Negated GT.OUT: GT.OUT -> NOT -> Over, recorded as a lossless info.
        let not_id = "5~nout:OUT";
        assert!(graph.nodes.iter().any(|n| n.id == not_id
            && n.type_name.as_deref() == Some("NOT")
            && n.kind == FbdNodeKind::Block));
        assert!(graph.edges.iter().any(|e| e.from_node == "5"
            && e.from_pin.as_deref() == Some("OUT")
            && e.to_node == not_id));
        assert!(graph
            .edges
            .iter()
            .any(|e| e.from_node == not_id && e.to_node == "7"));
        assert!(!graph
            .edges
            .iter()
            .any(|e| e.from_node == "5" && e.to_node == "7"));
        assert!(proj.warnings.iter().any(
            |w| w.code == "PLCOPEN_FBD_NEGATION_AS_NOT" && w.severity == plc_ir::Severity::Info
        ));
        assert!(!has_warning(&proj, "PLCOPEN_FBD_NEGATION_DROPPED"));
        assert!(has_warning(&proj, "PLCOPEN_FBD_EXEC_ORDER_DROPPED"));
        assert!(!has_warning(&proj, "PLCOPEN_FBD_PARTIAL"));
    }

    #[test]
    fn plcopen_sfc_resolves_divergence_and_jump() {
        let proj = import_plcopen_xml(PLCOPEN_FIXTURE, "fallback").expect("import fixture");
        let seq = pou(&proj, "SeqSFC");
        assert_eq!(seq.language, PouLanguage::Sfc);
        let PouBody::Sfc(chart) = &seq.body else {
            panic!("expected SFC body");
        };
        assert_eq!(chart.steps.len(), 3);
        assert_eq!(chart.transitions.len(), 3);
        let init = chart.steps.iter().find(|s| s.name == "Init").expect("Init");
        assert!(init.initial);
        let run = chart.steps.iter().find(|s| s.name == "Run").expect("Run");
        assert_eq!(
            run.actions,
            vec!["MotorOn".to_string(), "S:LatchAlarm".to_string()]
        );
        let edge = |from: &str, to: &str| {
            chart
                .transitions
                .iter()
                .find(|t| t.from_step == from && t.to_step == to)
                .map(|t| t.condition.clone())
        };
        assert_eq!(edge("1", "3").as_deref(), Some("StartCmd"));
        assert_eq!(edge("3", "1").as_deref(), Some("StopCmd"));
        assert_eq!(edge("3", "10").as_deref(), Some("FaultCond"));
        assert!(has_warning(&proj, "PLCOPEN_SFC_BODIES_SKIPPED"));
        assert!(!has_warning(&proj, "PLCOPEN_SFC_PARTIAL"));
    }

    #[test]
    fn plcopen_ld_bridge_is_reported_irreducible_without_dropping_elements() {
        let body = [
            LEFT_RAIL.to_string(),
            contact(2, "A", &[1]),
            contact(3, "B", &[1]),
            contact(4, "E", &[2]),
            contact(5, "C", &[2]),
            contact(6, "D", &[3, 4]),
            right_rail(7, &[5, 6]),
        ]
        .concat();
        let proj = ld_project(&body);
        assert!(has_warning(&proj, "PLCOPEN_LD_IRREDUCIBLE"));
        let rungs = ladder(&proj.pous[0]);
        assert_eq!(rungs.len(), 1);
        let text = rungs[0].to_canonical_text();
        for op in ["XIC(A)", "XIC(B)", "XIC(E)", "XIC(C)", "XIC(D)"] {
            assert!(text.contains(op), "{op} missing from {text}");
        }
    }

    #[test]
    fn plcopen_ld_cycle_and_dangling_wires_warn() {
        let cyclic = [
            LEFT_RAIL.to_string(),
            contact(2, "X", &[1, 3]),
            contact(3, "Y", &[2]),
            coil(4, "Q", &[3]),
            right_rail(5, &[4]),
        ]
        .concat();
        let proj = ld_project(&cyclic);
        assert!(has_warning(&proj, "PLCOPEN_LD_CYCLE"));

        let dangling = [
            LEFT_RAIL.to_string(),
            contact(2, "A", &[1]),
            coil(3, "Q", &[2]),
            contact(4, "Orphan", &[]),
            coil(5, "R", &[99]),
            right_rail(6, &[3]),
        ]
        .concat();
        let proj = ld_project(&dangling);
        assert!(has_warning(&proj, "PLCOPEN_LD_DANGLING"));
        assert!(has_warning(&proj, "PLCOPEN_LD_DANGLING_REF"));
        let rungs = ladder(&proj.pous[0]);
        assert_eq!(rungs[0].to_canonical_text(), "XIC(A) OTE(Q)");
        let all: String = rungs.iter().map(Rung::to_canonical_text).collect();
        assert!(all.contains("XIC(Orphan)"));
        assert!(all.contains("OTE(R)"));
    }

    #[test]
    fn plcopen_ld_parallel_coils_and_unknown_elements() {
        let body = [
            LEFT_RAIL.to_string(),
            contact(2, "A", &[1]),
            coil(3, "Q1", &[2]),
            coil(4, "Q2", &[2]),
            right_rail(5, &[3, 4]),
            r#"<comment localId="9"><content/></comment>"#.to_string(),
        ]
        .concat();
        let proj = ld_project(&body);
        let rungs = ladder(&proj.pous[0]);
        assert_eq!(rungs.len(), 1);
        assert_eq!(rungs[0].to_canonical_text(), "XIC(A) [OTE(Q1) , OTE(Q2)]");
        assert!(has_warning(&proj, "PLCOPEN_LD_ELEMENT_SKIPPED"));
    }

    #[test]
    fn twincat_gvl_extracts_global_variables() {
        assert_eq!(
            detect_format(Some(Path::new("sample.TcGVL")), TCGVL_FIXTURE),
            SourceFormat::TwincatXml
        );
        let proj = import_twincat_xml(TCGVL_FIXTURE, "sample").expect("import gvl");
        let names: Vec<&str> = proj.global_tags.iter().map(|t| t.name.as_str()).collect();
        assert_eq!(
            names,
            vec![
                "bStartPB",
                "bStopPB",
                "nSpeedSet",
                "aLevels",
                "sLineName",
                "cMaxSpeed",
                "nRunHours",
                "nStarts"
            ]
        );
        let tag = |name: &str| {
            proj.global_tags
                .iter()
                .find(|t| t.name == name)
                .expect("tag")
        };
        assert_eq!(tag("bStartPB").address.as_deref(), Some("%IX0.0"));
        assert_eq!(
            tag("bStartPB").comment.as_deref(),
            Some("start push button")
        );
        assert_eq!(tag("bStartPB").scope, VarScope::Global);
        assert_eq!(tag("nSpeedSet").initial_value.as_deref(), Some("1500"));
        assert_eq!(tag("nSpeedSet").comment.as_deref(), Some("rpm"));
        assert_eq!(tag("aLevels").data_type, "ARRAY[1..4] OF REAL");
        assert_eq!(tag("sLineName").data_type, "STRING(20)");
        assert_eq!(tag("sLineName").initial_value.as_deref(), Some("'Line;1'"));
        assert_eq!(tag("cMaxSpeed").scope, VarScope::Constant);
        assert_eq!(tag("nStarts").data_type, "UDINT");
        assert!(has_warning(&proj, "TWINCAT_PRAGMA_DROPPED"));
        assert!(has_warning(&proj, "TWINCAT_VAR_QUALIFIER_DROPPED"));
    }

    #[test]
    fn twincat_dut_extracts_struct_enum_and_alias() {
        let proj = import_twincat_xml(TCDUT_FIXTURE, "sample").expect("import dut");
        assert_eq!(proj.data_types.len(), 1);
        let st = &proj.data_types[0];
        assert_eq!(st.name, "ST_Motor");
        assert_eq!(st.base_type, "STRUCT");
        let fields: Vec<(&str, &str)> = st
            .fields
            .iter()
            .map(|f| (f.name.as_str(), f.data_type.as_str()))
            .collect();
        assert_eq!(
            fields,
            vec![
                ("bRun", "BOOL"),
                ("rSpeed", "REAL"),
                ("eState", "E_MotorState"),
                ("aFaults", "ARRAY[0..7] OF BOOL")
            ]
        );
        assert_eq!(st.fields[0].comment.as_deref(), Some("running feedback"));
        assert_eq!(st.fields[1].initial_value.as_deref(), Some("0.0"));

        let enum_xml = r#"<TcPlcObject><DUT Name="E_MotorState"><Declaration><![CDATA[{attribute 'strict'}
TYPE E_MotorState :
(
    Idle := 0,
    Running,
    Fault := 99
) INT;
END_TYPE
]]></Declaration></DUT></TcPlcObject>"#;
        let proj = import_twincat_xml(enum_xml, "e").expect("import enum");
        let en = &proj.data_types[0];
        assert_eq!(en.base_type, "ENUM");
        let members: Vec<(&str, Option<&str>)> = en
            .fields
            .iter()
            .map(|f| (f.name.as_str(), f.initial_value.as_deref()))
            .collect();
        assert_eq!(
            members,
            vec![
                ("Idle", Some("0")),
                ("Running", None),
                ("Fault", Some("99"))
            ]
        );
        assert!(en.fields.iter().all(|f| f.data_type == "INT"));

        let alias_xml = r#"<TcPlcObject><DUT Name="T_Name"><Declaration><![CDATA[TYPE T_Name : STRING(80) := 'none';
END_TYPE]]></Declaration></DUT><DUT Name="ST_Ext"><Declaration><![CDATA[TYPE ST_Ext EXTENDS ST_Motor :
STRUCT
    nExtra : DINT;
END_STRUCT
END_TYPE]]></Declaration></DUT></TcPlcObject>"#;
        let proj = import_twincat_xml(alias_xml, "a").expect("import alias");
        assert_eq!(proj.data_types[0].name, "T_Name");
        assert_eq!(proj.data_types[0].base_type, "STRING(80)");
        assert!(has_warning(&proj, "TWINCAT_DUT_DEFAULT_DROPPED"));
        assert_eq!(proj.data_types[1].name, "ST_Ext");
        assert_eq!(proj.data_types[1].fields.len(), 1);
        assert_eq!(
            proj.data_types[1].comment.as_deref(),
            Some("EXTENDS ST_Motor")
        );
        assert!(has_warning(&proj, "TWINCAT_DUT_EXTENDS"));

        let broken = r#"<TcPlcObject><DUT Name="Bad"><Declaration>nothing here</Declaration></DUT></TcPlcObject>"#;
        let proj = import_twincat_xml(broken, "b").expect("import broken dut");
        assert!(proj.data_types.is_empty());
        assert!(has_warning(&proj, "TWINCAT_DUT_UNPARSED"));
    }

    #[test]
    fn twincat_pou_reads_header_and_variables() {
        let xml = r#"<TcPlcObject><POU Name="FB_Pump"><Declaration><![CDATA[FUNCTION_BLOCK FB_Pump
VAR_INPUT
    bEnable : BOOL;
END_VAR
VAR_OUTPUT
    bRunning : BOOL;
END_VAR
VAR
    tDelay : TON;
END_VAR]]></Declaration><Implementation><ST><![CDATA[bRunning := bEnable;]]></ST></Implementation><Method Name="Reset"/></POU></TcPlcObject>"#;
        let proj = import_twincat_xml(xml, "pump").expect("import pou");
        let p = &proj.pous[0];
        assert_eq!(p.kind, PouKind::FunctionBlock);
        let vars: Vec<(&str, VarScope)> = p
            .variables
            .iter()
            .map(|v| (v.name.as_str(), v.scope))
            .collect();
        assert_eq!(
            vars,
            vec![
                ("bEnable", VarScope::Input),
                ("bRunning", VarScope::Output),
                ("tDelay", VarScope::Local)
            ]
        );
        assert!(
            matches!(&p.body, PouBody::StructuredText(src) if src.contains("bRunning := bEnable;"))
        );
        assert!(has_warning(&proj, "TWINCAT_POU_MEMBER_SKIPPED"));

        let func = r#"<TcPlcObject><POU Name="F_Scale"><Declaration><![CDATA[FUNCTION F_Scale : REAL
VAR_INPUT
    nRaw : INT;
END_VAR]]></Declaration><Implementation><ST><![CDATA[F_Scale := INT_TO_REAL(nRaw) / 10.0;]]></ST></Implementation></POU></TcPlcObject>"#;
        let proj = import_twincat_xml(func, "f").expect("import function");
        assert_eq!(proj.pous[0].kind, PouKind::Function);
        assert_eq!(proj.pous[0].return_type.as_deref(), Some("REAL"));
    }

    #[test]
    fn l5x_st_routine_and_unknown_instruction() {
        let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<RSLogix5000Content SchemaRevision="1.0" SoftwareRevision="32.00" TargetName="Demo" TargetType="Controller">
  <Controller Name="DemoCtrl">
    <Programs>
      <Program Name="MainProgram">
        <Tags>
          <Tag Name="Counter" DataType="DINT"/>
        </Tags>
        <Routines>
          <Routine Name="Calc" Type="ST">
            <STContent>
              <Line Number="1"><![CDATA[    Counter := Counter + 1;]]></Line>
              <Line Number="0"><![CDATA[IF Run THEN]]></Line>
              <Line Number="2"><![CDATA[END_IF;]]></Line>
            </STContent>
          </Routine>
          <Routine Name="Logic" Type="RLL">
            <RLLContent>
              <Rung Number="0">
                <Text><![CDATA[XIC(Run)FOO(Counter,5)TON(Tmr,?,?)OTE(Done);]]></Text>
              </Rung>
            </RLLContent>
          </Routine>
          <Routine Name="Chart" Type="SFC"/>
        </Routines>
      </Program>
    </Programs>
  </Controller>
</RSLogix5000Content>"#;
        let proj = import_l5x_xml(xml, "fb").expect("parse l5x");
        let st = pou(&proj, "MainProgram.Calc");
        assert_eq!(st.language, PouLanguage::St);
        assert_eq!(st.variables.len(), 1);
        assert_eq!(
            st.body,
            PouBody::StructuredText(
                "IF Run THEN\n    Counter := Counter + 1;\nEND_IF;".to_string()
            )
        );
        assert!(st.collect_tag_refs().reads.contains("Counter"));

        let rungs = ladder(pou(&proj, "MainProgram.Logic"));
        let LdNode::Series { items } = &rungs[0].root else {
            panic!("expected series rung");
        };
        assert!(matches!(&items[1], LdNode::Block { name, inputs, .. }
            if name == "FOO" && inputs.len() == 2));
        assert!(proj
            .warnings
            .iter()
            .any(|w| w.code == "L5X_INSTRUCTION_UNKNOWN"
                && w.severity == plc_ir::Severity::Warning
                && w.message.contains("FOO")));
        assert!(proj
            .warnings
            .iter()
            .any(|w| w.code == "L5X_INSTRUCTION_GENERIC_PINS" && w.message.contains("TON")));
        assert!(proj
            .warnings
            .iter()
            .any(|w| w.code == "L5X_ROUTINE_PARTIAL" && w.path == "pou:MainProgram.Chart"));
        assert!(!proj.pous.iter().any(|p| p.name == "MainProgram.Chart"));
    }

    #[test]
    fn plcopen_export_without_wires_still_round_trips_with_info() {
        let mut p = Project::new("nowire", SourceFormat::IrJson);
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
                    items: vec![LdNode::Coil {
                        id: "q1".into(),
                        operand: "Out".into(),
                        coil_kind: CoilKind::Set,
                    }],
                },
            }]),
        });
        let xml = export_plcopen_xml(&p).expect("export");
        let back = import_plcopen_xml(&xml, "fb").expect("import");
        assert_eq!(ladder(&back.pous[0])[0].to_canonical_text(), "OTL(Out)");
        assert!(!back
            .warnings
            .iter()
            .any(|w| w.code == "PLCOPEN_LD_NO_WIRES"));
    }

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

    #[test]
    fn xml_tag_limits_block_attr_and_xmlns_floods() {
        let ok_xml = r#"<root xmlns="urn:a" a="1>2"><!-- a="b" xmlns:x="y" --><![CDATA[<t x="1" />]]></root>"#;
        assert!(check_xml_tag_limits(ok_xml).is_ok());

        let mut many_attrs = String::from("<root");
        for i in 0..=MAX_XML_ATTRS_PER_TAG {
            many_attrs.push_str(&format!(" a{i}=\"v\""));
        }
        many_attrs.push_str("/>");
        assert!(check_xml_tag_limits(&many_attrs).is_err());

        let mut many_xmlns = String::from("<root");
        for i in 0..=MAX_XML_XMLNS_PER_TAG {
            many_xmlns.push_str(&format!(" xmlns:n{i}=\"urn:{i}\""));
        }
        many_xmlns.push_str("/>");
        assert!(check_xml_tag_limits(&many_xmlns).is_err());
    }
}
