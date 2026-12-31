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
//! LAD / FBD (`FlgNet`) and STL (`StatementList`) networks are **not** lowered:
//! each one records an explicit [`ConversionWarning`] summarising the parts,
//! operands and wires it contains, so nothing is dropped silently.
//!
//! The IR has no dedicated SimaticML [`SourceFormat`] variant yet, so imported
//! projects report [`SourceFormat::Unknown`] together with a
//! `SIMATICML_FORMAT` info warning naming [`SIMATICML_FORMAT_TAG`].
//!
//! Input is screened with a streaming `quick-xml` pass before `roxmltree`
//! builds the tree: document size, element count and nesting depth are bounded
//! by [`SimaticLimits`], and DTDs (entity-expansion attacks) are rejected.

use crate::IoError;
use plc_ir::{
    ConversionWarning, Pou, PouBody, PouKind, PouLanguage, Project, SourceFormat, Tag, VarScope,
};
use quick_xml::events::Event;
use quick_xml::Reader;
use roxmltree::{Document, Node};
use std::collections::BTreeSet;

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
                "FlgNet" => project.warnings.push(ConversionWarning::warn(
                    "SIMATICML_FLGNET_PARTIAL",
                    path.as_str(),
                    format!(
                        "{label}: {} FlgNet graph with {} is not lowered to IR; only the block interface is imported",
                        if lang_text.is_empty() { "graphical" } else { lang_text.as_str() },
                        flgnet_summary(content)
                    ),
                )),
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
        (declared, PouBody::Empty)
    } else {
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
            PouBody::StructuredText(scl_parts.join("\n")),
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
    if elements.is_empty() {
        return;
    }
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

    #[test]
    fn lad_flgnet_is_reported_explicitly() {
        let proj = import_simaticml_xml(FIXTURE, "sample_simatic").expect("import fixture");
        let ob = pou(&proj, "Main");
        assert_eq!(ob.kind, PouKind::Program);
        assert_eq!(ob.language, PouLanguage::Ld);
        assert_eq!(ob.body, PouBody::Empty);
        assert_eq!(var(ob, "Initial_Call").scope, VarScope::Input);
        let warning = proj
            .warnings
            .iter()
            .find(|w| w.code == "SIMATICML_FLGNET_PARTIAL")
            .expect("FlgNet warning");
        assert_eq!(warning.severity, plc_ir::Severity::Warning);
        assert_eq!(warning.path, "block:Main");
        for needle in [
            "network 1 'Motor seal-in'",
            "LAD",
            "3 part(s) [Contact, Coil, Call Motor_FC]",
            "2 operand(s) [Start_PB, Motor_Out]",
            "5 wire(s)",
        ] {
            assert!(
                warning.message.contains(needle),
                "missing '{needle}' in {}",
                warning.message
            );
        }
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
