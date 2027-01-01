//! Basic importer for Siemens TIA Portal Openness **SimaticML** XML exports.
//!
//! TIA Portal Openness exports every block / tag table as a `<Document>` whose
//! children are typed objects such as `SW.Blocks.OB`, `SW.Blocks.FC`,
//! `SW.Blocks.FB` and `SW.Tags.PlcTagTable`. This module lowers the public,
//! documented subset of that structure into [`Project`]:
//!
//! * block `AttributeList/Name`, `AttributeList/ProgrammingLanguage` and the
//!   `Interface/Sections/Section` members (`Input` / `Output` / `InOut` /
//!   `Static` / `Temp` / `Constant`, plus the FC `Return` type);
//! * SCL compile units (`NetworkSource/StructuredText` token streams made of
//!   `Token` / `Blank` / `NewLine` / `Access` / `Text` / comments), rebuilt
//!   into readable source for [`PouBody::StructuredText`]. Local `#name` and
//!   global `"name"` markers are normalised to plain IEC identifiers; names
//!   that are not valid identifiers keep their SCL double quotes;
//! * `SW.Tags.PlcTagTable` → `SW.Tags.PlcTag` (`Name`, `DataTypeName`,
//!   `LogicalAddress`, comment) and `SW.Tags.PlcUserConstant` entries as
//!   [`Project::global_tags`].
//!
//! LAD `FlgNet` networks (`FlgNet/v4` and `/v5`) are lowered into
//! [`PouBody::Ladder`] rungs: `Contact` (normally open / `Negated` closed),
//! `PContact` / `NContact`, `Coil`, `SCoil` / `RCoil` (set / reset), `O`
//! junctions and multi-target `NameCon` wires (parallel OR branches), box
//! instructions such as `TON` / `CTU` with their `Instance`, and block
//! `Call`s. Operands keep DB qualification (`"DB_Motor"."Running"` →
//! `DB_Motor.Running`) and slice access (`.%X0`). The resulting two-terminal
//! power-flow graph is reduced with the same series/parallel reducer as
//! PLCopen LD; constructs the LD tree cannot hold are reported.
//!
//! FBD `FlgNet` and STL (`StatementList`) networks are **not** lowered: each
//! one records an explicit [`ConversionWarning`] summarising the parts,
//! operands and wires it contains, so nothing is dropped silently.
//!
//! The IR has no dedicated SimaticML [`SourceFormat`] variant yet, so imported
//! projects report [`SourceFormat::Unknown`] together with a
//! `SIMATICML_FORMAT` info warning naming [`SIMATICML_FORMAT_TAG`].
//!
//! Input is screened with a streaming `quick-xml` pass before `roxmltree`
//! builds the tree: document size, element count and nesting depth are bounded
//! by [`SimaticLimits`], and DTDs (entity-expansion attacks) are rejected.

use crate::plcopen_graph::{reduce_series_parallel, LdEdge, UnionFind};
use crate::IoError;
use plc_ir::{
    CoilKind, ContactKind, ConversionWarning, LdNode, PinBinding, Pou, PouBody, PouKind,
    PouLanguage, Project, Rung, SourceFormat, Tag, VarScope,
};
use quick_xml::events::Event;
use quick_xml::Reader;
use roxmltree::{Document, Node};
use std::collections::{BTreeMap, BTreeSet};

/// Format tag recorded in the `SIMATICML_FORMAT` info warning.
pub const SIMATICML_FORMAT_TAG: &str = "simaticml_xml";

/// Maximum number of names listed inside one warning message.
const LIST_PREVIEW: usize = 16;

/// Upper bound for `Num` repeat counts on `Blank` / `NewLine` tokens.
const MAX_REPEAT: usize = 256;

/// Top-level objects this importer lowers (everything else is reported).
const HANDLED_OBJECTS: &[&str] = &[
    "SW.Blocks.OB",
    "SW.Blocks.FC",
    "SW.Blocks.FB",
    "SW.Tags.PlcTagTable",
];

/// Resource limits applied to SimaticML input before it is parsed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SimaticLimits {
    /// Maximum document size in bytes.
    pub max_bytes: usize,
    /// Maximum element nesting depth.
    pub max_depth: usize,
    /// Maximum number of elements in the document.
    pub max_elements: usize,
}

impl Default for SimaticLimits {
    fn default() -> Self {
        Self {
            max_bytes: 64 * 1024 * 1024,
            max_depth: 256,
            max_elements: 2_000_000,
        }
    }
}

/// Cheap content sniffing: a `<Document>` that mentions Siemens automation
/// namespaces or `SW.Blocks.` / `SW.Tags.` objects.
pub fn looks_like_simaticml(content: &str) -> bool {
    let trimmed = content.trim_start_matches('\u{feff}').trim_start();
    trimmed.starts_with('<')
        && trimmed.contains("<Document")
        && (trimmed.contains("Siemens.Automation")
            || trimmed.contains("SW.Blocks.")
            || trimmed.contains("SW.Tags."))
}

/// Import a TIA Portal Openness SimaticML XML document with default limits.
pub fn import_simaticml_xml(xml: &str, fallback_name: &str) -> Result<Project, IoError> {
    import_simaticml_xml_with_limits(xml, fallback_name, &SimaticLimits::default())
}

/// Import a TIA Portal Openness SimaticML XML document with explicit limits.
pub fn import_simaticml_xml_with_limits(
    xml: &str,
    fallback_name: &str,
    limits: &SimaticLimits,
) -> Result<Project, IoError> {
    screen_xml(xml, limits)?;
    let doc = Document::parse(xml).map_err(|e| IoError::Xml(e.to_string()))?;
    let root = doc.root_element();
    if root.tag_name().name() != "Document" {
        return Err(IoError::Parse(format!(
            "expected SimaticML <Document> root element, found <{}>",
            root.tag_name().name()
        )));
    }

    let mut project = Project::new(fallback_name, SourceFormat::Unknown);
    let version = child(root, "Engineering").and_then(|n| n.attribute("version"));
    project.warnings.push(ConversionWarning::info(
        "SIMATICML_FORMAT",
        "project",
        match version {
            Some(v) => format!(
                "imported as {SIMATICML_FORMAT_TAG} (Siemens TIA Portal Openness SimaticML, engineering version {v}); source_format is reported as unknown"
            ),
            None => format!(
                "imported as {SIMATICML_FORMAT_TAG} (Siemens TIA Portal Openness SimaticML); source_format is reported as unknown"
            ),
        },
    ));

    for node in root.descendants().filter(Node::is_element) {
        match node.tag_name().name() {
            "SW.Blocks.OB" => import_block(node, PouKind::Program, &mut project),
            "SW.Blocks.FC" => import_block(node, PouKind::Function, &mut project),
            "SW.Blocks.FB" => import_block(node, PouKind::FunctionBlock, &mut project),
            "SW.Tags.PlcTagTable" => import_tag_table(node, &mut project),
            _ => {}
        }
    }

    for node in root.children().filter(Node::is_element) {
        let object = node.tag_name().name();
        if object.starts_with("SW.") && !HANDLED_OBJECTS.contains(&object) {
            let name = attribute_field(node, "Name").unwrap_or_else(|| "?".to_string());
            project.warnings.push(ConversionWarning::warn(
                "SIMATICML_OBJECT_SKIPPED",
                format!("object:{name}"),
                format!("SimaticML object <{object}> '{name}' is not imported"),
            ));
        }
    }

    Ok(project)
}

/// Streaming pre-check: size, element count, nesting depth and no DTD.
fn screen_xml(xml: &str, limits: &SimaticLimits) -> Result<(), IoError> {
    if xml.len() > limits.max_bytes {
        return Err(IoError::Xml(format!(
            "SimaticML document is {} bytes, exceeding the {}-byte limit",
            xml.len(),
            limits.max_bytes
        )));
    }
    let mut reader = Reader::from_str(xml);
    let mut depth: usize = 0;
    let mut elements: usize = 0;
    loop {
        let event = match reader.read_event() {
            Ok(event) => event,
            Err(err) => {
                return Err(IoError::Xml(format!(
                    "malformed SimaticML XML near byte {}: {err}",
                    reader.buffer_position()
                )));
            }
        };
        match event {
            Event::Start(_) => {
                check_element(&mut elements, depth + 1, limits)?;
                depth += 1;
            }
            Event::Empty(_) => check_element(&mut elements, depth + 1, limits)?,
            Event::End(_) => depth = depth.saturating_sub(1),
            Event::DocType(_) => {
                return Err(IoError::Xml(
                    "DOCTYPE / DTD declarations are not allowed in SimaticML input".to_string(),
                ));
            }
            Event::Eof => break,
            _ => {}
        }
    }
    Ok(())
}

fn check_element(
    elements: &mut usize,
    depth: usize,
    limits: &SimaticLimits,
) -> Result<(), IoError> {
    *elements += 1;
    if *elements > limits.max_elements {
        return Err(IoError::Xml(format!(
            "SimaticML document exceeds the {}-element limit",
            limits.max_elements
        )));
    }
    if depth > limits.max_depth {
        return Err(IoError::Xml(format!(
            "SimaticML document exceeds the nesting depth limit of {}",
            limits.max_depth
        )));
    }
    Ok(())
}

fn import_block(block: Node<'_, '_>, kind: PouKind, project: &mut Project) {
    let object = block.tag_name().name();
    let short = object.trim_start_matches("SW.Blocks.");
    let attrs = child(block, "AttributeList");
    let name = attribute_field(block, "Name")
        .unwrap_or_else(|| format!("Unnamed_{short}_{}", block.attribute("ID").unwrap_or("0")));
    let path = format!("block:{name}");

    let lang_text = attribute_field(block, "ProgrammingLanguage").unwrap_or_default();
    let declared = map_language(&lang_text);
    if declared == PouLanguage::Unknown {
        let shown = if lang_text.is_empty() {
            "<missing>"
        } else {
            lang_text.as_str()
        };
        project.warnings.push(ConversionWarning::warn(
            "SIMATICML_LANGUAGE_UNKNOWN",
            path.as_str(),
            format!("{short} programming language '{shown}' is not mapped to an IEC language"),
        ));
    }

    let mut return_type = None;
    let sections = attrs
        .and_then(|a| a.descendants().find(|n| is(*n, "Sections")))
        .or_else(|| {
            child(block, "Interface").and_then(|i| i.descendants().find(|n| is(*n, "Sections")))
        });
    let variables = match sections {
        Some(sections) => {
            import_interface(sections, &path, &mut project.warnings, &mut return_type)
        }
        None => Vec::new(),
    };
    if kind != PouKind::Function {
        return_type = None;
    }

    let mut scl_parts: Vec<String> = Vec::new();
    let mut unknown_scl: BTreeSet<String> = BTreeSet::new();
    // Lowered LAD networks, plus the warning to emit if SCL wins the body.
    let mut rungs: Vec<Rung> = Vec::new();
    let mut lad_pending: Vec<ConversionWarning> = Vec::new();
    for (index, unit) in block
        .descendants()
        .filter(|n| is(*n, "SW.Blocks.CompileUnit"))
        .enumerate()
    {
        let label = match multilingual_composition(unit, "Title") {
            Some(title) => format!("network {} '{title}'", index + 1),
            None => format!("network {}", index + 1),
        };
        let Some(source) = unit.descendants().find(|n| is(*n, "NetworkSource")) else {
            continue;
        };
        let unit_lang = child(unit, "AttributeList")
            .and_then(|a| child(a, "ProgrammingLanguage"))
            .map(|n| text_of(n).trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| lang_text.clone());
        for content in source.children().filter(Node::is_element) {
            match content.tag_name().name() {
                "StructuredText" => {
                    let mut out = String::new();
                    render_scl_children(content, &mut out, &mut unknown_scl);
                    let text = tidy_source(&out);
                    if !text.is_empty() {
                        scl_parts.push(text);
                    }
                }
                "FlgNet" => {
                    let partial = ConversionWarning::warn(
                        "SIMATICML_FLGNET_PARTIAL",
                        path.as_str(),
                        format!(
                            "{label}: {} FlgNet graph with {} is not lowered to IR; only the block interface is imported",
                            if unit_lang.is_empty() { "graphical" } else { unit_lang.as_str() },
                            flgnet_summary(content)
                        ),
                    );
                    if map_language(&unit_lang) != PouLanguage::Ld {
                        project.warnings.push(partial);
                        continue;
                    }
                    let net_path = format!("{path}#network{}", index + 1);
                    let title = multilingual_composition(unit, "Title");
                    match lower_lad_flgnet(
                        content,
                        rungs.len(),
                        title,
                        &net_path,
                        &mut project.warnings,
                    ) {
                        Some(rung) => {
                            rungs.push(rung);
                            lad_pending.push(partial);
                        }
                        None => project.warnings.push(ConversionWarning::info(
                            "SIMATICML_FLGNET_EMPTY",
                            net_path.as_str(),
                            format!("{label}: LAD FlgNet has no parts; no rung is created"),
                        )),
                    }
                }
                "StatementList" => {
                    let statements = content
                        .descendants()
                        .filter(|n| is(*n, "StlStatement"))
                        .count();
                    project.warnings.push(ConversionWarning::warn(
                        "SIMATICML_STL_UNSUPPORTED",
                        path.as_str(),
                        format!(
                            "{label}: STL statement list with {statements} statement(s) is not lowered to IR"
                        ),
                    ));
                }
                other => project.warnings.push(ConversionWarning::warn(
                    "SIMATICML_NETWORK_UNSUPPORTED",
                    path.as_str(),
                    format!("{label}: network source <{other}> is not lowered to IR"),
                )),
            }
        }
    }

    if !unknown_scl.is_empty() {
        let names: Vec<String> = unknown_scl.into_iter().collect();
        project.warnings.push(ConversionWarning::warn(
            "SIMATICML_SCL_ELEMENT_UNKNOWN",
            path.as_str(),
            format!(
                "SCL token element(s) without a dedicated mapping were rendered from their children only: {}",
                preview(&names)
            ),
        ));
    }

    let (language, body) = if scl_parts.is_empty() {
        if rungs.is_empty() {
            (declared, PouBody::Empty)
        } else {
            if declared != PouLanguage::Ld {
                project.warnings.push(ConversionWarning::info(
                    "SIMATICML_LANGUAGE_MIXED",
                    path.as_str(),
                    format!(
                        "block is declared as '{lang_text}' but its body is built from LAD networks"
                    ),
                ));
            }
            (PouLanguage::Ld, PouBody::Ladder(rungs))
        }
    } else {
        // SCL becomes the body; LAD networks stay reported, not mixed in.
        project.warnings.append(&mut lad_pending);
        if declared != PouLanguage::St {
            project.warnings.push(ConversionWarning::info(
                "SIMATICML_LANGUAGE_MIXED",
                path.as_str(),
                format!(
                    "block is declared as '{lang_text}' but contains SCL networks; the SCL text becomes the ST body and other networks are reported separately"
                ),
            ));
        }
        (
            PouLanguage::St,
            PouBody::StructuredText(scl_parts.join("\n").trim().to_string()),
        )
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

fn map_language(lang: &str) -> PouLanguage {
    let upper = lang.trim().to_ascii_uppercase();
    let base = upper.strip_prefix("F_").unwrap_or(&upper);
    match base {
        "SCL" | "ST" => PouLanguage::St,
        "LAD" | "LAD_CLASSIC" | "LAD_IEC" => PouLanguage::Ld,
        "FBD" | "FBD_CLASSIC" | "FBD_IEC" => PouLanguage::Fbd,
        "STL" => PouLanguage::Il,
        "GRAPH" => PouLanguage::Sfc,
        _ => PouLanguage::Unknown,
    }
}

fn import_interface(
    sections: Node<'_, '_>,
    path: &str,
    warnings: &mut Vec<ConversionWarning>,
    return_type: &mut Option<String>,
) -> Vec<Tag> {
    let mut variables = Vec::new();
    for section in children(sections, "Section") {
        let section_name = section.attribute("Name").unwrap_or("");
        let scope = match section_name {
            "Input" => VarScope::Input,
            "Output" => VarScope::Output,
            "InOut" => VarScope::InOut,
            "Static" => VarScope::Local,
            "Temp" => VarScope::Temp,
            "Constant" => VarScope::Constant,
            "Return" => {
                for member in children(section, "Member") {
                    let data_type = normalize_type(member.attribute("Datatype").unwrap_or(""));
                    if !data_type.is_empty() && !data_type.eq_ignore_ascii_case("void") {
                        *return_type = Some(data_type);
                    }
                }
                continue;
            }
            other => {
                warnings.push(ConversionWarning::warn(
                    "SIMATICML_SECTION_UNKNOWN",
                    path,
                    format!("interface section '{other}' is imported with local scope"),
                ));
                VarScope::Local
            }
        };
        for member in children(section, "Member") {
            if let Some(tag) = member_tag(member, scope, path, warnings) {
                variables.push(tag);
            }
        }
    }
    variables
}

fn member_tag(
    member: Node<'_, '_>,
    scope: VarScope,
    path: &str,
    warnings: &mut Vec<ConversionWarning>,
) -> Option<Tag> {
    let name = member.attribute("Name").map(str::trim).unwrap_or("");
    if name.is_empty() {
        warnings.push(ConversionWarning::warn(
            "SIMATICML_MEMBER_UNNAMED",
            path,
            "interface member without a Name attribute is skipped",
        ));
        return None;
    }
    let mut data_type = normalize_type(member.attribute("Datatype").unwrap_or(""));
    if data_type.is_empty() {
        data_type = "UNKNOWN".to_string();
    }
    let nested = member
        .children()
        .filter(|n| is(*n, "Member") || is(*n, "Sections"))
        .count();
    if nested > 0 {
        warnings.push(ConversionWarning::warn(
            "SIMATICML_NESTED_MEMBERS_NOT_EXPANDED",
            path,
            format!(
                "member '{name}' ({data_type}) has {nested} nested member/section element(s) that are not expanded"
            ),
        ));
    }
    let initial_value = child(member, "StartValue")
        .map(|n| text_of(n).trim().to_string())
        .filter(|s| !s.is_empty());
    let comment = child(member, "Comment").and_then(multi_language_text);
    Some(Tag {
        name: name.to_string(),
        data_type,
        scope,
        address: None,
        initial_value,
        comment,
    })
}

fn import_tag_table(table: Node<'_, '_>, project: &mut Project) {
    let table_name = attribute_field(table, "Name").unwrap_or_else(|| "PlcTagTable".to_string());
    let path = format!("tag_table:{table_name}");
    let mut imported = 0usize;
    for tag_node in table
        .descendants()
        .filter(|n| is(*n, "SW.Tags.PlcTag") || is(*n, "SW.Tags.PlcUserConstant"))
    {
        let constant = is(tag_node, "SW.Tags.PlcUserConstant");
        let Some(name) = attribute_field(tag_node, "Name") else {
            project.warnings.push(ConversionWarning::warn(
                "SIMATICML_TAG_UNNAMED",
                path.as_str(),
                "tag without a Name is skipped",
            ));
            continue;
        };
        let data_type = attribute_field(tag_node, "DataTypeName")
            .map(|t| normalize_type(&t))
            .filter(|t| !t.is_empty())
            .unwrap_or_else(|| "UNKNOWN".to_string());
        let (scope, address, initial_value) = if constant {
            (VarScope::Constant, None, attribute_field(tag_node, "Value"))
        } else {
            (
                VarScope::Global,
                attribute_field(tag_node, "LogicalAddress"),
                None,
            )
        };
        project.global_tags.push(Tag {
            name,
            data_type,
            scope,
            address,
            initial_value,
            comment: multilingual_composition(tag_node, "Comment"),
        });
        imported += 1;
    }
    if imported == 0 {
        project.warnings.push(ConversionWarning::info(
            "SIMATICML_TAG_TABLE_EMPTY",
            path.as_str(),
            "tag table contains no SW.Tags.PlcTag entries",
        ));
    }
}

// ---------------------------------------------------------------------------
// SCL token stream rendering
// ---------------------------------------------------------------------------

fn render_scl_children(node: Node<'_, '_>, out: &mut String, unknown: &mut BTreeSet<String>) {
    for c in node.children().filter(Node::is_element) {
        render_scl_element(c, out, unknown);
    }
}

fn render_scl_element(node: Node<'_, '_>, out: &mut String, unknown: &mut BTreeSet<String>) {
    match node.tag_name().name() {
        "Token" => out.push_str(node.attribute("Text").unwrap_or("")),
        "Blank" => out.push_str(&" ".repeat(repeat_count(node))),
        "NewLine" => out.push_str(&"\n".repeat(repeat_count(node))),
        "Text" => out.push_str(&text_of(node)),
        "LineComment" => {
            out.push_str("//");
            render_scl_children(node, out, unknown);
        }
        "Comment" => {
            out.push_str("(*");
            render_scl_children(node, out, unknown);
            out.push_str("*)");
        }
        "Access" => render_access(node, out, unknown),
        "Parameter" => {
            out.push_str(node.attribute("Name").unwrap_or(""));
            render_scl_children(node, out, unknown);
        }
        other => {
            unknown.insert(other.to_string());
            render_scl_children(node, out, unknown);
        }
    }
}

fn repeat_count(node: Node<'_, '_>) -> usize {
    node.attribute("Num")
        .and_then(|n| n.trim().parse::<usize>().ok())
        .unwrap_or(1)
        .min(MAX_REPEAT)
}

fn render_access(node: Node<'_, '_>, out: &mut String, unknown: &mut BTreeSet<String>) {
    if let Some(symbol) = child(node, "Symbol") {
        render_symbol(symbol, out, unknown);
    } else if let Some(constant) = child(node, "Constant") {
        out.push_str(&constant_value(constant));
    } else if let Some(call) = child(node, "CallInfo") {
        render_call(call, out, unknown);
    } else {
        unknown.insert(format!(
            "Access[{}]",
            node.attribute("Scope").unwrap_or("?")
        ));
        render_scl_children(node, out, unknown);
    }
}

fn render_symbol(symbol: Node<'_, '_>, out: &mut String, unknown: &mut BTreeSet<String>) {
    // TIA V17+ writes explicit `<Token Text="."/>` separators; older exports
    // only list the components, so the dots are implied.
    let explicit_separators = symbol.children().any(|n| is(n, "Token"));
    let mut first = true;
    for c in symbol.children().filter(Node::is_element) {
        if is(c, "Component") {
            if !explicit_separators && !first {
                out.push('.');
            }
            render_component(c, out, unknown);
            first = false;
        } else {
            render_scl_element(c, out, unknown);
        }
    }
}

fn render_component(component: Node<'_, '_>, out: &mut String, unknown: &mut BTreeSet<String>) {
    push_identifier(out, component.attribute("Name").unwrap_or(""));
    let elements: Vec<Node<'_, '_>> = component.children().filter(Node::is_element).collect();
    if !elements.is_empty() {
        render_component_children(elements, out, unknown);
    }
    // Bit / byte / word slice access (`"DB".Status.%X0`), V14+ attribute form.
    if let Some(slice) = component
        .attribute("SliceAccessModifier")
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        out.push_str(".%");
        out.push_str(&slice.to_ascii_uppercase());
    }
}

fn render_component_children(
    elements: Vec<Node<'_, '_>>,
    out: &mut String,
    unknown: &mut BTreeSet<String>,
) {
    if elements.iter().any(|n| is(*n, "Token")) {
        for e in elements {
            render_scl_element(e, out, unknown);
        }
    } else {
        // Older exports list array indices as bare `<Access>` children.
        out.push('[');
        for (i, e) in elements.into_iter().enumerate() {
            if i > 0 {
                out.push(',');
            }
            render_scl_element(e, out, unknown);
        }
        out.push(']');
    }
}

fn render_call(call: Node<'_, '_>, out: &mut String, unknown: &mut BTreeSet<String>) {
    if let Some(instance) = child(call, "Instance") {
        for (i, component) in children(instance, "Component").enumerate() {
            if i > 0 {
                out.push('.');
            }
            render_component(component, out, unknown);
        }
    } else {
        push_identifier(out, call.attribute("Name").unwrap_or(""));
    }
    for c in call.children().filter(Node::is_element) {
        if !is(c, "Instance") {
            render_scl_element(c, out, unknown);
        }
    }
}

fn constant_value(constant: Node<'_, '_>) -> String {
    if let Some(value) = child(constant, "ConstantValue") {
        return text_of(value).trim().to_string();
    }
    constant.attribute("Name").unwrap_or("").to_string()
}

fn push_identifier(out: &mut String, name: &str) {
    if name.is_empty() {
        return;
    }
    if is_identifier(name) {
        out.push_str(name);
    } else {
        out.push('"');
        out.push_str(name);
        out.push('"');
    }
}

fn is_identifier(s: &str) -> bool {
    let bytes = s.as_bytes();
    !bytes.is_empty()
        && (bytes[0].is_ascii_alphabetic() || bytes[0] == b'_')
        && bytes
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || *b == b'_')
}

fn tidy_source(src: &str) -> String {
    let lines: Vec<&str> = src.lines().map(str::trim_end).collect();
    lines.join("\n").trim_matches('\n').to_string()
}

// ---------------------------------------------------------------------------
// LAD FlgNet lowering
// ---------------------------------------------------------------------------

/// Power-flow output pins of LAD boxes, in priority order.
const BOX_POWER_OUTPUTS: &[&str] = &["eno", "Q", "QU", "Q1", "out", "QD", "ENO"];

/// Power-flow input pins of LAD boxes, in priority order.
const BOX_POWER_INPUTS: &[&str] = &["en", "IN", "CU", "CD", "S", "S1", "R1", "CLK", "in", "EN"];

/// One endpoint of a FlgNet `<Wire>`.
#[derive(Debug, Clone, PartialEq, Eq)]
enum WireEnd {
    Rail,
    Ident(String),
    Pin(String, String),
    Open,
}

/// Role of a LAD part in the power-flow network.
#[derive(Debug, Clone)]
enum LadRole {
    Contact(ContactKind),
    Coil(CoilKind),
    /// `O` junction: every pin sits on one electrical net.
    Or,
    /// Box instruction or block call (`TON`, `CTU`, `Call` …).
    Box {
        name: String,
        instance: Option<String>,
    },
}

#[derive(Debug, Clone)]
struct LadPart {
    uid: String,
    role: LadRole,
}

/// Pin-level view of one FlgNet, built from its `<Wires>`.
#[derive(Default)]
struct WireIndex {
    /// `(uid, pin)` → wire (net) indices the pin sits on.
    pin_nets: BTreeMap<(String, String), Vec<usize>>,
    /// Wires whose source is the power rail.
    rail_nets: Vec<usize>,
    /// `(uid, pin)` fed by an operand → operand text, in wire order.
    inputs: Vec<((String, String), String)>,
    /// `(uid, pin)` writing an operand → operand text, in wire order.
    outputs: Vec<((String, String), String)>,
    /// Wires whose source is a part pin: wire → `(uid, pin)`.
    sources: BTreeMap<usize, (String, String)>,
    /// `(uid, pin)` that are targets of a wire whose source is the rail or a pin.
    fed_pins: Vec<(usize, String, String)>,
}

fn wire_end(node: Node<'_, '_>) -> Option<WireEnd> {
    let uid = || node.attribute("UId").unwrap_or("").trim().to_string();
    match node.tag_name().name() {
        "Powerrail" => Some(WireEnd::Rail),
        "IdentCon" => Some(WireEnd::Ident(uid())),
        "NameCon" => Some(WireEnd::Pin(
            uid(),
            node.attribute("Name").unwrap_or("").trim().to_string(),
        )),
        "OpenCon" => Some(WireEnd::Open),
        _ => None,
    }
}

fn index_wires(
    net: Node<'_, '_>,
    operands: &BTreeMap<String, String>,
    path: &str,
    warnings: &mut Vec<ConversionWarning>,
) -> (WireIndex, usize) {
    let mut idx = WireIndex::default();
    let wires: Vec<Node<'_, '_>> = child(net, "Wires")
        .map(|w| children(w, "Wire").collect())
        .unwrap_or_default();
    let operand = |uid: &str, warnings: &mut Vec<ConversionWarning>| match operands.get(uid) {
        Some(op) => op.clone(),
        None => {
            warnings.push(ConversionWarning::warn(
                "SIMATICML_LAD_OPERAND_UNRESOLVED",
                path,
                format!("IdentCon references UId={uid}, which is not an operand access"),
            ));
            format!("?{uid}")
        }
    };
    for (w, wire) in wires.iter().enumerate() {
        let ends: Vec<WireEnd> = wire
            .children()
            .filter(Node::is_element)
            .filter_map(wire_end)
            .collect();
        let Some((source, targets)) = ends.split_first() else {
            continue;
        };
        match source {
            WireEnd::Rail => idx.rail_nets.push(w),
            WireEnd::Pin(uid, pin) => {
                idx.pin_nets
                    .entry((uid.clone(), pin.clone()))
                    .or_default()
                    .push(w);
                idx.sources.insert(w, (uid.clone(), pin.clone()));
            }
            WireEnd::Ident(uid) => {
                let op = operand(uid, warnings);
                for t in targets {
                    if let WireEnd::Pin(tu, tp) = t {
                        idx.inputs.push(((tu.clone(), tp.clone()), op.clone()));
                    }
                }
                continue;
            }
            WireEnd::Open => continue,
        }
        for t in targets {
            match t {
                WireEnd::Pin(tu, tp) => {
                    idx.pin_nets
                        .entry((tu.clone(), tp.clone()))
                        .or_default()
                        .push(w);
                    idx.fed_pins.push((w, tu.clone(), tp.clone()));
                }
                WireEnd::Ident(uid) => {
                    if let WireEnd::Pin(su, sp) = source {
                        let op = operand(uid, warnings);
                        idx.outputs.push(((su.clone(), sp.clone()), op));
                    }
                }
                WireEnd::Rail | WireEnd::Open => {}
            }
        }
    }
    (idx, wires.len())
}

fn lad_role(part: Node<'_, '_>, path: &str, warnings: &mut Vec<ConversionWarning>) -> LadRole {
    let uid = part.attribute("UId").unwrap_or("?");
    if is(part, "Call") {
        let info = child(part, "CallInfo");
        let name = info
            .and_then(|c| c.attribute("Name"))
            .unwrap_or("CALL")
            .trim()
            .to_string();
        let instance = info
            .and_then(|c| child(c, "Instance"))
            .and_then(instance_name);
        return LadRole::Box { name, instance };
    }
    let name = part.attribute("Name").unwrap_or("").trim();
    let negated: BTreeSet<&str> = children(part, "Negated")
        .filter_map(|n| n.attribute("Name"))
        .collect();
    for pin in &negated {
        if *pin != "operand" {
            warnings.push(ConversionWarning::warn(
                "SIMATICML_LAD_NEGATION_DROPPED",
                path,
                format!("negated pin '{pin}' of part {name} (UId={uid}) has no LD IR equivalent"),
            ));
        }
    }
    let inverted = negated.contains("operand");
    match name {
        "Contact" => LadRole::Contact(if inverted {
            ContactKind::Negated
        } else {
            ContactKind::Normal
        }),
        "PContact" | "NContact" => {
            if inverted {
                warnings.push(ConversionWarning::warn(
                    "SIMATICML_LAD_NEGATION_DROPPED",
                    path,
                    format!("negated edge contact {name} (UId={uid}) lowered without negation"),
                ));
            }
            LadRole::Contact(if name == "PContact" {
                ContactKind::RisingEdge
            } else {
                ContactKind::FallingEdge
            })
        }
        "Coil" => LadRole::Coil(if inverted {
            CoilKind::Negated
        } else {
            CoilKind::Normal
        }),
        "SCoil" => LadRole::Coil(CoilKind::Set),
        "RCoil" => LadRole::Coil(CoilKind::Reset),
        "PCoil" | "NCoil" => {
            warnings.push(ConversionWarning::warn(
                "SIMATICML_LAD_COIL_EDGE_DROPPED",
                path,
                format!("edge coil {name} (UId={uid}) lowered as a plain coil"),
            ));
            LadRole::Coil(CoilKind::Normal)
        }
        "O" => LadRole::Or,
        _ => LadRole::Box {
            name: if name.is_empty() {
                "PART".to_string()
            } else {
                name.to_string()
            },
            instance: child(part, "Instance").and_then(instance_name),
        },
    }
}

/// `Instance/Component` path of a box or call (`IEC_Timer_0_DB`, `Motor_DB.T1`).
fn instance_name(instance: Node<'_, '_>) -> Option<String> {
    let mut out = String::new();
    for (i, component) in children(instance, "Component").enumerate() {
        if i > 0 {
            out.push('.');
        }
        render_component(component, &mut out, &mut BTreeSet::new());
    }
    (!out.is_empty()).then_some(out)
}

fn pick<'p>(candidates: &'p [String], priority: &[&str]) -> Option<&'p String> {
    priority
        .iter()
        .find_map(|p| candidates.iter().find(|c| c.as_str() == *p))
        .or_else(|| candidates.first())
}

/// Lower one LAD `FlgNet` into a rung tree; `None` when it has no parts.
#[allow(clippy::too_many_lines)]
fn lower_lad_flgnet(
    net: Node<'_, '_>,
    number: usize,
    comment: Option<String>,
    path: &str,
    warnings: &mut Vec<ConversionWarning>,
) -> Option<Rung> {
    let mut operands: BTreeMap<String, String> = BTreeMap::new();
    let mut parts: Vec<LadPart> = Vec::new();
    for p in child(net, "Parts")?.children().filter(Node::is_element) {
        let uid = p.attribute("UId").unwrap_or("").trim().to_string();
        match p.tag_name().name() {
            "Access" => {
                let mut text = String::new();
                let mut unknown = BTreeSet::new();
                render_access(p, &mut text, &mut unknown);
                if text.is_empty() || !unknown.is_empty() {
                    warnings.push(ConversionWarning::warn(
                        "SIMATICML_LAD_OPERAND_UNRESOLVED",
                        path,
                        format!(
                            "operand access UId={uid} (Scope={}) could not be fully rendered",
                            p.attribute("Scope").unwrap_or("?")
                        ),
                    ));
                }
                if text.is_empty() {
                    text = format!("?{uid}");
                }
                operands.insert(uid, text);
            }
            "Part" | "Call" => parts.push(LadPart {
                uid,
                role: lad_role(p, path, warnings),
            }),
            other => warnings.push(ConversionWarning::warn(
                "SIMATICML_LAD_PART_SKIPPED",
                path,
                format!("FlgNet part <{other}> (UId={uid}) is not lowered"),
            )),
        }
    }
    if parts.is_empty() {
        return None;
    }
    let (idx, wire_count) = index_wires(net, &operands, path, warnings);
    let role_of: BTreeMap<&str, &LadRole> =
        parts.iter().map(|p| (p.uid.as_str(), &p.role)).collect();

    // Is `(uid, pin)` a power-flow output?
    let is_power_out = |uid: &str, pin: &str| match role_of.get(uid) {
        Some(LadRole::Contact(_) | LadRole::Coil(_) | LadRole::Or) => pin == "out",
        Some(LadRole::Box { .. }) => BOX_POWER_OUTPUTS.contains(&pin),
        None => false,
    };
    // Wires that carry power: fed by the rail or by a power-flow output.
    let power_wire = |w: usize| {
        idx.rail_nets.contains(&w) || idx.sources.get(&w).is_some_and(|(u, p)| is_power_out(u, p))
    };

    let left = wire_count;
    let right = wire_count + 1;
    let mut uf = UnionFind::new(wire_count + 2);
    for &w in &idx.rail_nets {
        uf.union(w, left);
    }
    for part in &parts {
        if matches!(part.role, LadRole::Or) {
            let nets: Vec<usize> = idx
                .pin_nets
                .iter()
                .filter(|((u, _), _)| *u == part.uid)
                .flat_map(|(_, ws)| ws.iter().copied())
                .collect();
            for pair in nets.windows(2) {
                uf.union(pair[0], pair[1]);
            }
        }
    }
    for (w, (u, p)) in &idx.sources {
        if !power_wire(*w) && idx.fed_pins.iter().any(|(fw, _, _)| fw == w) {
            warnings.push(ConversionWarning::warn(
                "SIMATICML_LAD_DATA_WIRE_DROPPED",
                path,
                format!(
                    "box-to-box data wire from pin '{p}' of UId={u} has no LD IR equivalent; dropped"
                ),
            ));
        }
    }

    let net_of = |uid: &str, pin: &str| -> Option<usize> {
        idx.pin_nets
            .get(&(uid.to_string(), pin.to_string()))
            .and_then(|ws| ws.iter().copied().find(|w| power_wire(*w)))
    };

    // Power inputs of boxes: primary feeds the tree, secondary become bindings.
    let mut box_power_in: BTreeMap<String, (Option<String>, Vec<String>)> = BTreeMap::new();
    for part in &parts {
        if let LadRole::Box { .. } = part.role {
            let mut fed: Vec<String> = Vec::new();
            for (w, u, p) in &idx.fed_pins {
                if *u == part.uid && power_wire(*w) && !fed.contains(p) {
                    fed.push(p.clone());
                }
            }
            let primary = pick(&fed, BOX_POWER_INPUTS).cloned();
            let secondary = fed
                .into_iter()
                .filter(|p| Some(p) != primary.as_ref())
                .collect();
            box_power_in.insert(part.uid.clone(), (primary, secondary));
        }
    }

    let power_in_pin = |part: &LadPart| -> Option<String> {
        match &part.role {
            LadRole::Contact(_) | LadRole::Coil(_) => Some("in".to_string()),
            LadRole::Box { .. } => box_power_in.get(&part.uid).and_then(|(p, _)| p.clone()),
            LadRole::Or => None,
        }
    };
    let power_out_pins = |part: &LadPart| -> Vec<String> {
        let mut pins: Vec<String> = Vec::new();
        for (w, (u, p)) in &idx.sources {
            if *u == part.uid && power_wire(*w) && !pins.contains(p) {
                pins.push(p.clone());
            }
        }
        pins
    };

    // Net consumption by primary power inputs (and secondary ones, resolved below).
    let mut consumers: BTreeMap<usize, Vec<(String, String)>> = BTreeMap::new();
    for part in &parts {
        if let Some(pin) = power_in_pin(part) {
            if let Some(n) = net_of(&part.uid, &pin) {
                consumers
                    .entry(uf.find(n))
                    .or_default()
                    .push((part.uid.clone(), pin));
            }
        }
        if let Some((_, secondary)) = box_power_in.get(&part.uid) {
            for pin in secondary {
                if let Some(n) = net_of(&part.uid, pin) {
                    consumers
                        .entry(uf.find(n))
                        .or_default()
                        .push((part.uid.clone(), pin.clone()));
                }
            }
        }
    }

    // Operand bindings per part.
    let bindings = |list: &[((String, String), String)], uid: &str| -> Vec<PinBinding> {
        list.iter()
            .filter(|((u, _), _)| u == uid)
            .map(|((_, p), op)| PinBinding {
                pin: p.clone(),
                operand: op.clone(),
            })
            .collect()
    };

    // Secondary power inputs driven by a single rail-side contact become
    // `pin := operand` bindings (`NOT operand` for a normally closed contact).
    let mut absorbed: BTreeSet<String> = BTreeSet::new();
    let mut extra_inputs: BTreeMap<String, Vec<PinBinding>> = BTreeMap::new();
    let left_root = uf.find(left);
    for part in &parts {
        let Some((_, secondary)) = box_power_in.get(&part.uid) else {
            continue;
        };
        for pin in secondary {
            let Some(net) = net_of(&part.uid, pin).map(|n| uf.find(n)) else {
                continue;
            };
            let producers: Vec<&LadPart> = parts
                .iter()
                .filter(|q| {
                    power_out_pins(q)
                        .iter()
                        .any(|op| net_of(&q.uid, op).map(|n| uf.find(n)) == Some(net))
                })
                .collect();
            let simple = match producers.as_slice() {
                [q] => match &q.role {
                    LadRole::Contact(kind @ (ContactKind::Normal | ContactKind::Negated)) => {
                        let fed_by_rail =
                            net_of(&q.uid, "in").map(|n| uf.find(n)) == Some(left_root);
                        let sole_consumer = consumers.get(&net).is_some_and(|c| c.len() == 1);
                        let operand = bindings(&idx.inputs, &q.uid)
                            .into_iter()
                            .find(|b| b.pin == "operand")
                            .map(|b| b.operand);
                        match (fed_by_rail && sole_consumer, operand) {
                            (true, Some(op)) => Some((
                                q.uid.clone(),
                                if *kind == ContactKind::Negated {
                                    format!("NOT {op}")
                                } else {
                                    op
                                },
                            )),
                            _ => None,
                        }
                    }
                    _ => None,
                },
                _ => None,
            };
            match simple {
                Some((contact_uid, operand)) => {
                    absorbed.insert(contact_uid);
                    extra_inputs
                        .entry(part.uid.clone())
                        .or_default()
                        .push(PinBinding {
                            pin: pin.clone(),
                            operand,
                        });
                    warnings.push(ConversionWarning::info(
                        "SIMATICML_LAD_SECONDARY_POWER_AS_BINDING",
                        path,
                        format!(
                            "power input '{pin}' of UId={} is driven by a single contact and lowered as a pin binding",
                            part.uid
                        ),
                    ));
                }
                None => {
                    warnings.push(ConversionWarning::warn(
                        "SIMATICML_LAD_SECONDARY_POWER_DROPPED",
                        path,
                        format!(
                            "power input '{pin}' of UId={} is driven by a network the LD tree cannot nest; its logic ends at the right rail",
                            part.uid
                        ),
                    ));
                    if let Some(c) = consumers.get_mut(&net) {
                        c.retain(|(u, p)| !(u == &part.uid && p == pin));
                    }
                }
            }
        }
    }

    let mut edges: Vec<LdEdge> = Vec::new();
    for (order, part) in parts.iter().enumerate() {
        if absorbed.contains(&part.uid) || matches!(part.role, LadRole::Or) {
            continue;
        }
        let from = match power_in_pin(part).and_then(|p| net_of(&part.uid, &p)) {
            Some(n) => uf.find(n),
            None => {
                warnings.push(ConversionWarning::warn(
                    "SIMATICML_LAD_DANGLING",
                    path,
                    format!(
                        "part UId={} has no incoming power connection; attached to the left power rail",
                        part.uid
                    ),
                ));
                left_root
            }
        };
        let outs = power_out_pins(part);
        let primary_out = match &part.role {
            LadRole::Box { .. } => pick(&outs, BOX_POWER_OUTPUTS).cloned(),
            _ => outs.iter().find(|p| p.as_str() == "out").cloned(),
        };
        for extra in outs.iter().filter(|p| Some(*p) != primary_out.as_ref()) {
            warnings.push(ConversionWarning::warn(
                "SIMATICML_LAD_SECONDARY_POWER_OUTPUT",
                path,
                format!(
                    "power output '{extra}' of UId={} is merged with its main output; the LD tree has one output per element",
                    part.uid
                ),
            ));
            if let (Some(a), Some(b)) = (
                net_of(&part.uid, extra),
                primary_out.as_deref().and_then(|p| net_of(&part.uid, p)),
            ) {
                uf.union(a, b);
            }
        }
        let to = primary_out
            .as_deref()
            .and_then(|p| net_of(&part.uid, p))
            .map(|n| uf.find(n))
            .filter(|n| consumers.get(n).is_some_and(|c| !c.is_empty()));
        let to = match to {
            Some(n) => n,
            None => {
                if matches!(part.role, LadRole::Contact(_)) {
                    warnings.push(ConversionWarning::warn(
                        "SIMATICML_LAD_DANGLING",
                        path,
                        format!(
                            "output of contact UId={} is not connected; attached to the right power rail",
                            part.uid
                        ),
                    ));
                }
                right
            }
        };
        let id = part.uid.clone();
        let operand = |warnings: &mut Vec<ConversionWarning>| {
            let op = bindings(&idx.inputs, &part.uid)
                .into_iter()
                .find(|b| b.pin == "operand")
                .map(|b| b.operand);
            op.unwrap_or_else(|| {
                warnings.push(ConversionWarning::warn(
                    "SIMATICML_LAD_OPERAND_MISSING",
                    path,
                    format!("part UId={} has no operand wired; written as '?'", part.uid),
                ));
                "?".to_string()
            })
        };
        let node = match &part.role {
            LadRole::Contact(kind) => {
                for b in bindings(&idx.inputs, &part.uid) {
                    if b.pin != "operand" {
                        warnings.push(ConversionWarning::warn(
                            "SIMATICML_LAD_EDGE_MEMORY_DROPPED",
                            path,
                            format!(
                                "pin '{}' := {} of contact UId={} (edge memory) has no LD IR equivalent",
                                b.pin, b.operand, part.uid
                            ),
                        ));
                    }
                }
                LdNode::Contact {
                    id,
                    operand: operand(warnings),
                    contact_kind: *kind,
                }
            }
            LadRole::Coil(kind) => LdNode::Coil {
                id,
                operand: operand(warnings),
                coil_kind: *kind,
            },
            LadRole::Box { name, instance } => {
                let mut inputs = bindings(&idx.inputs, &part.uid);
                inputs.extend(extra_inputs.remove(&part.uid).unwrap_or_default());
                LdNode::Block {
                    id,
                    name: name.clone(),
                    instance: instance.clone(),
                    inputs,
                    outputs: bindings(&idx.outputs, &part.uid),
                }
            }
            LadRole::Or => continue,
        };
        edges.push(LdEdge {
            from,
            to,
            node,
            order,
        });
    }
    // Later unions (merged secondary outputs) may have moved net roots.
    for e in &mut edges {
        e.from = uf.find(e.from);
        if e.to != right {
            e.to = uf.find(e.to);
        }
    }
    let left_root = uf.find(left);
    Some(Rung {
        number,
        comment,
        root: reduce_series_parallel(edges, left_root, right, path, "SIMATICML_LAD", warnings),
        raw_text: None,
    })
}

// ---------------------------------------------------------------------------
// FlgNet summaries
// ---------------------------------------------------------------------------

fn flgnet_summary(net: Node<'_, '_>) -> String {
    let mut parts: Vec<String> = Vec::new();
    let mut operands: Vec<String> = Vec::new();
    if let Some(list) = child(net, "Parts") {
        for p in list.children().filter(Node::is_element) {
            match p.tag_name().name() {
                "Part" => parts.push(p.attribute("Name").unwrap_or("?").to_string()),
                "Call" => parts.push(
                    child(p, "CallInfo")
                        .and_then(|c| c.attribute("Name"))
                        .map_or_else(|| "Call".to_string(), |n| format!("Call {n}")),
                ),
                "Access" => {
                    let mut operand = String::new();
                    render_access(p, &mut operand, &mut BTreeSet::new());
                    if operand.is_empty() {
                        operand = format!("<{}>", p.attribute("Scope").unwrap_or("Access"));
                    }
                    operands.push(operand);
                }
                other => parts.push(other.to_string()),
            }
        }
    }
    let wires = child(net, "Wires").map_or(0, |w| children(w, "Wire").count());
    format!(
        "{} part(s) [{}], {} operand(s) [{}] and {wires} wire(s)",
        parts.len(),
        preview(&parts),
        operands.len(),
        preview(&operands)
    )
}

fn preview(items: &[String]) -> String {
    let mut shown = items
        .iter()
        .take(LIST_PREVIEW)
        .cloned()
        .collect::<Vec<_>>()
        .join(", ");
    if items.len() > LIST_PREVIEW {
        shown.push_str(&format!(", … (+{} more)", items.len() - LIST_PREVIEW));
    }
    shown
}

// ---------------------------------------------------------------------------
// Generic XML helpers (namespace-agnostic: SimaticML mixes default namespaces)
// ---------------------------------------------------------------------------

fn is(node: Node<'_, '_>, name: &str) -> bool {
    node.is_element() && node.tag_name().name() == name
}

fn child<'a, 'input>(node: Node<'a, 'input>, name: &str) -> Option<Node<'a, 'input>> {
    node.children().find(|n| is(*n, name))
}

fn children<'a, 'input: 'a>(
    node: Node<'a, 'input>,
    name: &'a str,
) -> impl Iterator<Item = Node<'a, 'input>> + 'a {
    node.children().filter(move |n| is(*n, name))
}

/// Raw (untrimmed) concatenation of all descendant text nodes.
fn text_of(node: Node<'_, '_>) -> String {
    node.descendants()
        .filter(Node::is_text)
        .filter_map(|n| n.text())
        .collect()
}

/// Trimmed, non-empty `AttributeList/<field>` text of an Openness object.
fn attribute_field(object: Node<'_, '_>, field: &str) -> Option<String> {
    child(object, "AttributeList")
        .and_then(|attrs| child(attrs, field))
        .map(|n| text_of(n).trim().to_string())
        .filter(|s| !s.is_empty())
}

/// Strip the SCL double quotes around user-defined type names (`"UDT_X"`).
fn normalize_type(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.len() >= 2
        && trimmed.starts_with('"')
        && trimmed.ends_with('"')
        && !trimmed[1..trimmed.len() - 1].contains('"')
    {
        trimmed[1..trimmed.len() - 1].to_string()
    } else {
        trimmed.to_string()
    }
}

/// Interface member `<Comment><MultiLanguageText Lang=".."/></Comment>` text,
/// preferring an English culture.
fn multi_language_text(comment: Node<'_, '_>) -> Option<String> {
    let mut fallback = None;
    for item in children(comment, "MultiLanguageText") {
        let text = text_of(item).trim().to_string();
        if text.is_empty() {
            continue;
        }
        if item.attribute("Lang").is_some_and(|l| l.starts_with("en")) {
            return Some(text);
        }
        fallback.get_or_insert(text);
    }
    fallback
}

/// `ObjectList/MultilingualText[@CompositionName]` item text of an Openness
/// object (tag comments, network titles), preferring an English culture.
fn multilingual_composition(object: Node<'_, '_>, composition: &str) -> Option<String> {
    let list = child(object, "ObjectList")?;
    let text = list.children().find(|n| {
        is(*n, "MultilingualText") && n.attribute("CompositionName") == Some(composition)
    })?;
    let mut fallback = None;
    for item in text
        .descendants()
        .filter(|n| is(*n, "MultilingualTextItem"))
    {
        let Some(attrs) = child(item, "AttributeList") else {
            continue;
        };
        let value = child(attrs, "Text")
            .map(|n| text_of(n).trim().to_string())
            .unwrap_or_default();
        if value.is_empty() {
            continue;
        }
        let english = child(attrs, "Culture").is_some_and(|c| text_of(c).trim().starts_with("en"));
        if english {
            return Some(value);
        }
        fallback.get_or_insert(value);
    }
    fallback
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{detect_format, load_project, parse_project};
    use std::path::Path;

    const FIXTURE: &str = include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../tests/fixtures/sample_simatic.xml"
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

    fn var<'a>(pou: &'a Pou, name: &str) -> &'a Tag {
        pou.variables
            .iter()
            .find(|t| t.name == name)
            .unwrap_or_else(|| panic!("missing variable {name}"))
    }

    fn st_body(pou: &Pou) -> &str {
        match &pou.body {
            PouBody::StructuredText(src) => src,
            other => panic!("expected ST body, got {other:?}"),
        }
    }

    #[test]
    fn scl_token_stream_is_restored_to_readable_source() {
        let proj = import_simaticml_xml(FIXTURE, "sample_simatic").expect("import fixture");
        assert_eq!(proj.source_format, SourceFormat::Unknown);
        let format_note = proj
            .warnings
            .iter()
            .find(|w| w.code == "SIMATICML_FORMAT")
            .expect("format info");
        assert!(format_note.message.contains(SIMATICML_FORMAT_TAG));
        assert!(format_note.message.contains("V18"));

        let fc = pou(&proj, "Motor_FC");
        assert_eq!(fc.kind, PouKind::Function);
        assert_eq!(fc.language, PouLanguage::St);
        assert_eq!(fc.return_type, None);
        assert_eq!(
            st_body(fc),
            "IF Start AND NOT Stop THEN\n    Run := TRUE;\nEND_IF;\nCount := Count + 1;\nData.Values[2] := Count;\nMotor_Out := Run; // drive motor"
        );
        assert!(!has_warning(&proj, "SIMATICML_SCL_ELEMENT_UNKNOWN"));
    }

    #[test]
    fn interface_sections_map_to_ir_scopes() {
        let proj = import_simaticml_xml(FIXTURE, "sample_simatic").expect("import fixture");
        let fc = pou(&proj, "Motor_FC");
        let names: Vec<&str> = fc.variables.iter().map(|t| t.name.as_str()).collect();
        assert_eq!(
            names,
            vec!["Start", "Stop", "Run", "Count", "tmpValue", "MAX_COUNT"]
        );
        assert_eq!(var(fc, "Start").scope, VarScope::Input);
        assert_eq!(var(fc, "Start").data_type, "Bool");
        assert_eq!(var(fc, "Start").comment.as_deref(), Some("start button"));
        assert_eq!(var(fc, "Stop").scope, VarScope::Input);
        assert_eq!(var(fc, "Run").scope, VarScope::Output);
        assert_eq!(var(fc, "Count").scope, VarScope::InOut);
        assert_eq!(var(fc, "tmpValue").scope, VarScope::Temp);
        assert_eq!(var(fc, "MAX_COUNT").scope, VarScope::Constant);
        assert_eq!(var(fc, "MAX_COUNT").initial_value.as_deref(), Some("100"));

        let xml = r#"<?xml version="1.0" encoding="utf-8"?>
<Document>
  <SW.Blocks.FB ID="0">
    <AttributeList>
      <Interface><Sections xmlns="http://www.siemens.com/automation/Openness/SW/Interface/v5">
        <Section Name="Input"><Member Name="Speed" Datatype="Int" /></Section>
        <Section Name="Static">
          <Member Name="cfg" Datatype="&quot;UDT_Cfg&quot;" />
          <Member Name="state" Datatype="Struct">
            <Member Name="busy" Datatype="Bool" />
          </Member>
        </Section>
      </Sections></Interface>
      <Name>Valve_FB</Name>
      <ProgrammingLanguage>SCL</ProgrammingLanguage>
    </AttributeList>
    <ObjectList>
      <SW.Blocks.CompileUnit ID="1" CompositionName="CompileUnits">
        <AttributeList>
          <NetworkSource><StructuredText xmlns="http://www.siemens.com/automation/Openness/SW/NetworkSource/StructuredText/v3">
            <Access Scope="Call"><CallInfo Name="Limit_FC" BlockType="FC">
              <Token Text="(" />
              <Parameter Name="IN"><Blank /><Token Text=":=" /><Blank />
                <Access Scope="LocalVariable"><Symbol><Component Name="Speed" /></Symbol></Access>
              </Parameter>
              <Token Text=")" />
            </CallInfo></Access>
            <Token Text=";" />
            <Blank Num="99999999999" />
          </StructuredText></NetworkSource>
          <ProgrammingLanguage>SCL</ProgrammingLanguage>
        </AttributeList>
      </SW.Blocks.CompileUnit>
    </ObjectList>
  </SW.Blocks.FB>
  <SW.Blocks.FC ID="2">
    <AttributeList>
      <Interface><Sections xmlns="http://www.siemens.com/automation/Openness/SW/Interface/v5">
        <Section Name="Input"><Member Name="IN" Datatype="Int" /></Section>
        <Section Name="Return"><Member Name="Ret_Val" Datatype="Int" /></Section>
      </Sections></Interface>
      <Name>Limit_FC</Name>
      <ProgrammingLanguage>SCL</ProgrammingLanguage>
    </AttributeList>
  </SW.Blocks.FC>
  <SW.Types.PlcStruct ID="3"><AttributeList><Name>UDT_Cfg</Name></AttributeList></SW.Types.PlcStruct>
</Document>"#;
        let proj = import_simaticml_xml(xml, "inline").expect("import inline FB");
        let fb = pou(&proj, "Valve_FB");
        assert_eq!(fb.kind, PouKind::FunctionBlock);
        assert_eq!(fb.return_type, None);
        assert_eq!(var(fb, "Speed").scope, VarScope::Input);
        assert_eq!(var(fb, "cfg").scope, VarScope::Local);
        assert_eq!(var(fb, "cfg").data_type, "UDT_Cfg");
        assert_eq!(var(fb, "state").data_type, "Struct");
        assert_eq!(st_body(fb), "Limit_FC(IN := Speed);");
        assert!(has_warning(&proj, "SIMATICML_NESTED_MEMBERS_NOT_EXPANDED"));
        assert!(has_warning(&proj, "SIMATICML_OBJECT_SKIPPED"));

        let limit = pou(&proj, "Limit_FC");
        assert_eq!(limit.kind, PouKind::Function);
        assert_eq!(limit.return_type.as_deref(), Some("Int"));
        assert_eq!(limit.body, PouBody::Empty);
        assert_eq!(limit.variables.len(), 1);
    }

    #[test]
    fn plc_tag_table_becomes_global_tags() {
        let proj = import_simaticml_xml(FIXTURE, "sample_simatic").expect("import fixture");
        let names: Vec<&str> = proj.global_tags.iter().map(|t| t.name.as_str()).collect();
        assert_eq!(
            names,
            vec!["Start_PB", "Motor_Out", "Speed_SP", "MAX_SPEED"]
        );
        let tag = |name: &str| {
            proj.global_tags
                .iter()
                .find(|t| t.name == name)
                .expect("tag")
        };
        assert_eq!(tag("Start_PB").data_type, "Bool");
        assert_eq!(tag("Start_PB").address.as_deref(), Some("%I0.0"));
        assert_eq!(tag("Start_PB").scope, VarScope::Global);
        assert_eq!(
            tag("Start_PB").comment.as_deref(),
            Some("Start push button")
        );
        assert_eq!(tag("Motor_Out").address.as_deref(), Some("%Q0.0"));
        assert_eq!(tag("Speed_SP").data_type, "Int");
        assert_eq!(tag("Speed_SP").address.as_deref(), Some("%MW10"));
        assert_eq!(
            tag("Speed_SP").comment.as_deref(),
            Some("Drehzahl-Sollwert")
        );
        assert_eq!(tag("MAX_SPEED").scope, VarScope::Constant);
        assert_eq!(tag("MAX_SPEED").initial_value.as_deref(), Some("1500"));
        assert_eq!(tag("MAX_SPEED").address, None);
    }

    const LAD_V5: &str = include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../tests/fixtures/simatic_lad_v5.xml"
    ));

    fn rungs(pou: &Pou) -> Vec<String> {
        match &pou.body {
            PouBody::Ladder(rungs) => rungs.iter().map(Rung::to_canonical_text).collect(),
            other => panic!("expected ladder body, got {other:?}"),
        }
    }

    /// One OB whose compile units hold the given `(language, network source)`.
    fn block_doc(block_lang: &str, units: &[(&str, &str)]) -> String {
        let units: String = units
            .iter()
            .enumerate()
            .map(|(i, (lang, src))| {
                format!(
                    r#"<SW.Blocks.CompileUnit ID="{id}" CompositionName="CompileUnits"><AttributeList>
<NetworkSource>{src}</NetworkSource><ProgrammingLanguage>{lang}</ProgrammingLanguage>
</AttributeList></SW.Blocks.CompileUnit>"#,
                    id = i + 10
                )
            })
            .collect();
        format!(
            r#"<?xml version="1.0" encoding="utf-8"?>
<Document><SW.Blocks.OB ID="0"><AttributeList><Name>Net</Name>
<ProgrammingLanguage>{block_lang}</ProgrammingLanguage></AttributeList>
<ObjectList>{units}</ObjectList></SW.Blocks.OB></Document>"#
        )
    }

    fn flgnet(parts: &str, wires: &str) -> String {
        format!(
            r#"<FlgNet xmlns="http://www.siemens.com/automation/Openness/SW/NetworkSource/FlgNet/v5"><Parts>{parts}</Parts><Wires>{wires}</Wires></FlgNet>"#
        )
    }

    fn access(uid: u32, name: &str) -> String {
        format!(
            r#"<Access Scope="GlobalVariable" UId="{uid}"><Symbol><Component Name="{name}" /></Symbol></Access>"#
        )
    }

    fn wire(uid: u32, ends: &str) -> String {
        format!(r#"<Wire UId="{uid}">{ends}</Wire>"#)
    }

    #[test]
    fn lad_flgnet_v4_network_is_lowered_to_a_rung() {
        let proj = import_simaticml_xml(FIXTURE, "sample_simatic").expect("import fixture");
        let ob = pou(&proj, "Main");
        assert_eq!(ob.kind, PouKind::Program);
        assert_eq!(ob.language, PouLanguage::Ld);
        assert_eq!(var(ob, "Initial_Call").scope, VarScope::Input);
        // Two rail-fed paths: the seal-in contact/coil and the EN of the FC call.
        assert_eq!(
            rungs(ob),
            vec!["[XIC(Start_PB) OTE(Motor_Out) , Motor_FC()]".to_string()]
        );
        let PouBody::Ladder(list) = &ob.body else {
            unreachable!()
        };
        assert_eq!(list[0].comment.as_deref(), Some("Motor seal-in"));
        assert!(!has_warning(&proj, "SIMATICML_FLGNET_PARTIAL"));
        assert!(!proj
            .warnings
            .iter()
            .any(|w| w.code.starts_with("SIMATICML_LAD_")));
    }

    #[test]
    fn lad_flgnet_v5_fixture_covers_coils_or_branches_db_slices_and_instances() {
        let proj = import_simaticml_xml(LAD_V5, "lad_v5").expect("import v5 fixture");
        let ob = pou(&proj, "Main_LAD");
        assert_eq!(ob.language, PouLanguage::Ld);
        assert_eq!(
            rungs(ob),
            vec![
                // `O` part joins two parallel contacts; DB-qualified operand.
                "[XIC(Start_PB) , XIC(DB_Motor.Running)] XIO(Stop_PB) OTE(DB_Motor.Running)",
                // One wire fans out to SCoil + Coil; bit slice; quoted DB name.
                "XIC(Status.%X0) [OTL(Latched) , OTE(\"Motor DB\".Lamp)]",
                "XIO(Reset_PB) OTU(Latched)",
                // TON with a global instance DB, PT constant and ET output.
                "XIC(DB_Motor.Running) TON(IEC_Timer_0_DB, PT:=T#5S, ET=>DB_Motor.Elapsed) OTE(Alarm)",
                // CTU multi-instance; R driven by a rail-side contact becomes a binding.
                "XICP(Pulse) CTU(Counter, PV:=10, R:=Reset_PB, CV=>Count) OTE(Done)",
            ]
        );
        let PouBody::Ladder(list) = &ob.body else {
            unreachable!()
        };
        assert_eq!(list[0].comment.as_deref(), Some("Seal-in"));
        let refs = ob.collect_tag_refs();
        assert!(refs.writes.contains("DB_Motor"));
        assert!(refs.reads.contains("Status"));
        assert!(ob.collect_callees().contains("CTU"));
        assert!(has_warning(
            &proj,
            "SIMATICML_LAD_SECONDARY_POWER_AS_BINDING"
        ));
        assert!(has_warning(&proj, "SIMATICML_LAD_EDGE_MEMORY_DROPPED"));
        assert!(!has_warning(&proj, "SIMATICML_LAD_DATA_WIRE_DROPPED"));
        assert!(!has_warning(&proj, "SIMATICML_LAD_IRREDUCIBLE"));
        assert!(!has_warning(&proj, "SIMATICML_FLGNET_PARTIAL"));
        let edge = proj
            .warnings
            .iter()
            .find(|w| w.code == "SIMATICML_LAD_EDGE_MEMORY_DROPPED")
            .expect("edge memory warning");
        assert_eq!(edge.path, "block:Main_LAD#network5");
        assert!(edge.message.contains("M_Edge"));
    }

    #[test]
    fn lad_lossy_constructs_are_reported() {
        // R of the CTU is fed by two contacts in series: not a single binding.
        let counter = flgnet(
            &[
                access(1, "Up"),
                access(2, "A"),
                access(3, "B"),
                access(4, "Q"),
                r#"<Part Name="Contact" UId="10" /><Part Name="Contact" UId="11" /><Part Name="Contact" UId="12" />"#.to_string(),
                r#"<Part Name="CTU" UId="13"><Instance Scope="LocalVariable"><Component Name="C1" /></Instance></Part>"#.to_string(),
                r#"<Part Name="PCoil" UId="14" />"#.to_string(),
            ]
            .concat(),
            &[
                wire(20, r#"<Powerrail /><NameCon UId="10" Name="in" /><NameCon UId="11" Name="in" />"#),
                wire(21, r#"<IdentCon UId="1" /><NameCon UId="10" Name="operand" />"#),
                wire(22, r#"<IdentCon UId="2" /><NameCon UId="11" Name="operand" />"#),
                wire(23, r#"<IdentCon UId="3" /><NameCon UId="12" Name="operand" />"#),
                wire(24, r#"<NameCon UId="10" Name="out" /><NameCon UId="13" Name="CU" />"#),
                wire(25, r#"<NameCon UId="11" Name="out" /><NameCon UId="12" Name="in" />"#),
                wire(26, r#"<NameCon UId="12" Name="out" /><NameCon UId="13" Name="R" />"#),
                wire(27, r#"<NameCon UId="13" Name="Q" /><NameCon UId="14" Name="in" />"#),
                wire(28, r#"<IdentCon UId="4" /><NameCon UId="14" Name="operand" />"#),
                wire(29, r#"<IdentCon UId="99" /><NameCon UId="13" Name="PV" />"#),
            ]
            .concat(),
        );
        // A box-to-box data wire and a contact whose output is open.
        let data = flgnet(
            &[
                access(1, "X"),
                access(2, "Y"),
                r#"<Part Name="Add" UId="10" /><Part Name="Move" UId="11" /><Part Name="Contact" UId="12" />"#.to_string(),
            ]
            .concat(),
            &[
                wire(20, r#"<Powerrail /><NameCon UId="10" Name="en" /><NameCon UId="11" Name="en" /><NameCon UId="12" Name="in" />"#),
                wire(21, r#"<IdentCon UId="1" /><NameCon UId="10" Name="IN1" />"#),
                wire(22, r#"<NameCon UId="10" Name="OUT" /><NameCon UId="11" Name="IN" />"#),
                wire(23, r#"<NameCon UId="11" Name="OUT1" /><IdentCon UId="2" />"#),
                wire(24, r#"<IdentCon UId="1" /><NameCon UId="12" Name="operand" />"#),
                wire(25, r#"<NameCon UId="12" Name="out" /><OpenCon UId="30" />"#),
            ]
            .concat(),
        );
        let xml = block_doc(
            "LAD",
            &[("LAD", &counter), ("LAD", &data), ("LAD", &flgnet("", ""))],
        );
        let proj = import_simaticml_xml(&xml, "lossy").expect("import lossy LAD");
        let ob = pou(&proj, "Net");
        let texts = rungs(ob);
        assert_eq!(texts.len(), 2, "{texts:?}");
        // The R logic cannot nest inside the CTU, so it ends at the right rail.
        assert_eq!(
            texts[0],
            "[XIC(Up) CTU(C1, PV:=?99) OTE(Q) , XIC(A) XIC(B)]"
        );
        assert_eq!(texts[1], "[Add(IN1:=X) , Move(OUT1=>Y) , XIC(X)]");
        for code in [
            "SIMATICML_LAD_SECONDARY_POWER_DROPPED",
            "SIMATICML_LAD_COIL_EDGE_DROPPED",
            "SIMATICML_LAD_OPERAND_UNRESOLVED",
            "SIMATICML_LAD_DATA_WIRE_DROPPED",
            "SIMATICML_LAD_DANGLING",
            "SIMATICML_FLGNET_EMPTY",
        ] {
            assert!(
                has_warning(&proj, code),
                "missing {code}: {:?}",
                proj.warnings
            );
        }
        let dropped = proj
            .warnings
            .iter()
            .find(|w| w.code == "SIMATICML_LAD_SECONDARY_POWER_DROPPED")
            .expect("secondary power warning");
        assert_eq!(dropped.path, "block:Net#network1");
    }

    #[test]
    fn fbd_flgnet_and_mixed_scl_blocks_stay_reported() {
        let net = flgnet(
            &[
                access(1, "A"),
                access(2, "Q"),
                r#"<Part Name="A" UId="10" /><Part Name="Coil" UId="11" />"#.to_string(),
            ]
            .concat(),
            &[
                wire(20, r#"<IdentCon UId="1" /><NameCon UId="10" Name="in1" />"#),
                wire(
                    21,
                    r#"<NameCon UId="10" Name="out" /><NameCon UId="11" Name="in" />"#,
                ),
                wire(
                    22,
                    r#"<IdentCon UId="2" /><NameCon UId="11" Name="operand" />"#,
                ),
            ]
            .concat(),
        );
        let proj = import_simaticml_xml(&block_doc("FBD", &[("FBD", &net)]), "fbd")
            .expect("import FBD block");
        assert_eq!(pou(&proj, "Net").body, PouBody::Empty);
        let warning = proj
            .warnings
            .iter()
            .find(|w| w.code == "SIMATICML_FLGNET_PARTIAL")
            .expect("FlgNet warning");
        assert_eq!(warning.severity, plc_ir::Severity::Warning);
        assert_eq!(warning.path, "block:Net");
        for needle in [
            "network 1",
            "FBD",
            "2 part(s) [A, Coil]",
            "2 operand(s) [A, Q]",
            "3 wire(s)",
        ] {
            assert!(
                warning.message.contains(needle),
                "missing '{needle}' in {}",
                warning.message
            );
        }

        // SCL + LAD in one block: SCL stays the body, the LAD network is reported.
        let lad = flgnet(
            &[
                access(1, "A"),
                access(2, "Q"),
                r#"<Part Name="Contact" UId="10" /><Part Name="Coil" UId="11" />"#.to_string(),
            ]
            .concat(),
            &[
                wire(20, r#"<Powerrail /><NameCon UId="10" Name="in" />"#),
                wire(
                    21,
                    r#"<IdentCon UId="1" /><NameCon UId="10" Name="operand" />"#,
                ),
                wire(
                    22,
                    r#"<NameCon UId="10" Name="out" /><NameCon UId="11" Name="in" />"#,
                ),
                wire(
                    23,
                    r#"<IdentCon UId="2" /><NameCon UId="11" Name="operand" />"#,
                ),
            ]
            .concat(),
        );
        let scl = r#"<StructuredText xmlns="http://www.siemens.com/automation/Openness/SW/NetworkSource/StructuredText/v3"><Token Text="Q" /><Blank /><Token Text=":=" /><Blank /><Token Text="A" /><Token Text=";" /></StructuredText>"#;
        let proj = import_simaticml_xml(&block_doc("LAD", &[("SCL", scl), ("LAD", &lad)]), "mixed")
            .expect("import mixed block");
        assert_eq!(st_body(pou(&proj, "Net")), "Q := A;");
        assert!(has_warning(&proj, "SIMATICML_FLGNET_PARTIAL"));
        assert!(has_warning(&proj, "SIMATICML_LANGUAGE_MIXED"));
    }

    #[test]
    fn slice_access_renders_in_attribute_and_token_forms() {
        let mut out = String::new();
        let doc = Document::parse(
            r#"<Access Scope="GlobalVariable"><Symbol><Component Name="DB 1" /><Component Name="Word" SliceAccessModifier="b1" /></Symbol></Access>"#,
        )
        .expect("xml");
        render_access(doc.root_element(), &mut out, &mut BTreeSet::new());
        assert_eq!(out, "\"DB 1\".Word.%B1");

        let mut out = String::new();
        let doc = Document::parse(
            r#"<Access Scope="GlobalVariable"><Symbol><Component Name="DB_Motor" /><Token Text="." /><Component Name="Status" /><Token Text="." /><Token Text="%X0" /></Symbol></Access>"#,
        )
        .expect("xml");
        render_access(doc.root_element(), &mut out, &mut BTreeSet::new());
        assert_eq!(out, "DB_Motor.Status.%X0");
    }

    #[test]
    fn malformed_or_hostile_xml_errors_without_panicking() {
        let cases = [
            "",
            "not xml at all",
            "<Document><SW.Blocks.FC ID=\"0\"><AttributeList>",
            "<Document><a></b></Document>",
            "<?xml version=\"1.0\"?><!DOCTYPE Document [<!ENTITY a \"aaaaaaaa\"><!ENTITY b \"&a;&a;&a;&a;\">]><Document>&b;</Document>",
            "<Project><SW.Blocks.FC /></Project>",
        ];
        for xml in cases {
            assert!(
                import_simaticml_xml(xml, "bad").is_err(),
                "expected error for {xml:?}"
            );
        }

        let deep = format!(
            "<Document>{}{}</Document>",
            "<x>".repeat(300),
            "</x>".repeat(300)
        );
        assert!(matches!(
            import_simaticml_xml(&deep, "deep"),
            Err(IoError::Xml(msg)) if msg.contains("depth")
        ));

        let tight = SimaticLimits {
            max_bytes: 64,
            ..SimaticLimits::default()
        };
        assert!(matches!(
            import_simaticml_xml_with_limits(FIXTURE, "big", &tight),
            Err(IoError::Xml(msg)) if msg.contains("byte")
        ));

        let few = SimaticLimits {
            max_elements: 10,
            ..SimaticLimits::default()
        };
        assert!(matches!(
            import_simaticml_xml_with_limits(FIXTURE, "many", &few),
            Err(IoError::Xml(msg)) if msg.contains("element")
        ));
    }

    #[test]
    fn load_project_routes_simaticml_documents() {
        assert!(looks_like_simaticml(FIXTURE));
        assert!(!looks_like_simaticml("<Document><Other/></Document>"));
        assert!(!looks_like_simaticml("PROGRAM Main END_PROGRAM"));

        let path = Path::new("sample_simatic.xml");
        assert_eq!(detect_format(Some(path), FIXTURE), SourceFormat::Unknown);
        let parsed = parse_project(FIXTURE, SourceFormat::Unknown, "sample_simatic")
            .expect("parse_project routes SimaticML");
        assert_eq!(parsed.pous.len(), 2);

        let fixture_path =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/sample_simatic.xml");
        let loaded = load_project(&fixture_path).expect("load_project routes SimaticML");
        assert_eq!(loaded.name, "sample_simatic");
        assert_eq!(loaded.pous.len(), 2);
        assert_eq!(loaded.global_tags.len(), 4);
        assert!(has_warning(&loaded, "SIMATICML_FORMAT"));

        assert!(parse_project("<Document/>", SourceFormat::Unknown, "x").is_err());
    }
}
