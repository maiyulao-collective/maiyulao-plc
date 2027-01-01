//! PLCopen TC6 XML v2.01 exporter for the neutral IR.
//!
//! * **Interface**: every IR [`VarScope`] maps onto its TC6 section
//!   (`inputVars`, `outputVars`, `inOutVars`, `externalVars`, `localVars`,
//!   `tempVars`, `localVars constant="true"`), with `returnType`,
//!   `initialValue/simpleValue` and `documentation`.
//! * **ST / IL**: the source text inside `<xhtml:p>`.
//! * **LD**: the unwired element list (kept as before; the importer reports it
//!   with `PLCOPEN_LD_NO_WIRES`). Blocks are not written and are reported.
//! * **FBD**: `inVariable` / `outVariable` / `block` with
//!   `inputVariables` / `outputVariables`, `connectionPointIn/connection`
//!   (`refLocalId`, `formalParameter`). The explicit `NOT` blocks the importer
//!   synthesises for `negated="true"` are folded back into `negated`.
//! * **SFC**: `step` (`initialStep`), `transition` (inline ST condition),
//!   `actionBlock/action` (qualifier + reference), `selectionDivergence` /
//!   `selectionConvergence` for alternative branches,
//!   `simultaneousDivergence` / `simultaneousConvergence` for the pairwise
//!   transitions the importer flattens, and `jumpStep` for back edges.
//!
//! `localId`s are allocated sequentially (1, 2, …) in IR order, so the output
//! is deterministic and independent of the ids an IR producer chose. Anything
//! that cannot be written losslessly is reported as a [`ConversionWarning`].

use crate::plcopen_graph::{
    negated_input_id, negated_output_id, negated_variable_id, FBD_NOT_TYPE,
};
use crate::IoError;
use plc_ir::{
    CoilKind, ContactKind, ConversionWarning, FbdGraph, FbdNodeKind, LdNode, Pou, PouBody, PouKind,
    Project, SfcChart, Tag, VarScope,
};
use quick_xml::events::{BytesDecl, BytesEnd, BytesStart, BytesText, Event};
use quick_xml::Writer;
use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};
use std::io::Cursor;

/// Namespace of PLCopen TC6 XML v2.01.
pub const TC6_NAMESPACE: &str = "http://www.plcopen.org/xml/tc6_0201";

/// Elementary IEC types written as TC6 elementary elements (`<BOOL/>` …).
const ELEMENTARY_TYPES: &[(&str, &str)] = &[
    ("BOOL", "BOOL"),
    ("BYTE", "BYTE"),
    ("WORD", "WORD"),
    ("DWORD", "DWORD"),
    ("LWORD", "LWORD"),
    ("SINT", "SINT"),
    ("INT", "INT"),
    ("DINT", "DINT"),
    ("LINT", "LINT"),
    ("USINT", "USINT"),
    ("UINT", "UINT"),
    ("UDINT", "UDINT"),
    ("ULINT", "ULINT"),
    ("REAL", "REAL"),
    ("LREAL", "LREAL"),
    ("TIME", "TIME"),
    ("DATE", "DATE"),
    ("DT", "DT"),
    ("TOD", "TOD"),
    ("STRING", "string"),
    ("WSTRING", "wstring"),
];

/// IEC 61131-3 SFC action qualifiers.
const ACTION_QUALIFIERS: &[&str] = &["N", "R", "S", "L", "D", "P", "SD", "DS", "SL", "P0", "P1"];

/// Qualifiers that need a `duration` the IR does not carry.
const TIMED_QUALIFIERS: &[&str] = &["L", "D", "SD", "DS", "SL"];

/// Small event writer that maps `quick-xml` errors and scrubs characters
/// XML 1.0 cannot carry.
struct Out {
    w: Writer<Cursor<Vec<u8>>>,
    scrubbed: usize,
}

type Attrs<'a> = &'a [(&'a str, &'a str)];

impl Out {
    fn new() -> Self {
        Self {
            w: Writer::new_with_indent(Cursor::new(Vec::new()), ' ', 2),
            scrubbed: 0,
        }
    }

    fn clean<'s>(&mut self, s: &'s str) -> Cow<'s, str> {
        if s.chars().all(is_xml_char) {
            return Cow::Borrowed(s);
        }
        Cow::Owned(
            s.chars()
                .map(|c| {
                    if is_xml_char(c) {
                        c
                    } else {
                        self.scrubbed += 1;
                        '\u{fffd}'
                    }
                })
                .collect(),
        )
    }

    fn element(&mut self, name: &str, attrs: Attrs<'_>) -> BytesStart<'static> {
        let mut el = BytesStart::new(name.to_string());
        for (k, v) in attrs {
            let v = self.clean(v).into_owned();
            el.push_attribute((*k, v.as_str()));
        }
        el
    }

    fn event(&mut self, event: Event<'_>) -> Result<(), IoError> {
        self.w
            .write_event(event)
            .map_err(|e| IoError::Xml(e.to_string()))
    }

    fn start(&mut self, name: &str, attrs: Attrs<'_>) -> Result<(), IoError> {
        let el = self.element(name, attrs);
        self.event(Event::Start(el))
    }

    fn empty(&mut self, name: &str, attrs: Attrs<'_>) -> Result<(), IoError> {
        let el = self.element(name, attrs);
        self.event(Event::Empty(el))
    }

    fn end(&mut self, name: &str) -> Result<(), IoError> {
        self.event(Event::End(BytesEnd::new(name.to_string())))
    }

    fn text(&mut self, text: &str) -> Result<(), IoError> {
        let text = self.clean(text).into_owned();
        self.event(Event::Text(BytesText::new(&text)))
    }

    /// `<name attrs>text</name>`.
    fn leaf(&mut self, name: &str, attrs: Attrs<'_>, text: &str) -> Result<(), IoError> {
        self.start(name, attrs)?;
        self.text(text)?;
        self.end(name)
    }

    /// `<wrapper><xhtml:p>text</xhtml:p></wrapper>`.
    fn xhtml(&mut self, wrapper: &str, attrs: Attrs<'_>, text: &str) -> Result<(), IoError> {
        self.start(wrapper, attrs)?;
        self.leaf("xhtml:p", &[], text)?;
        self.end(wrapper)
    }

    fn position(&mut self, x: usize, y: usize) -> Result<(), IoError> {
        let (x, y) = (x.to_string(), y.to_string());
        self.empty("position", &[("x", &x), ("y", &y)])
    }

    /// `<connectionPointIn>` holding one `<connection>` per source.
    fn point_in(&mut self, sources: &[Source]) -> Result<(), IoError> {
        if sources.is_empty() {
            return self.empty("connectionPointIn", &[]);
        }
        self.start("connectionPointIn", &[])?;
        for src in sources {
            let id = src.local_id.to_string();
            match &src.formal {
                Some(formal) => self.empty(
                    "connection",
                    &[("refLocalId", &id), ("formalParameter", formal)],
                )?,
                None => self.empty("connection", &[("refLocalId", &id)])?,
            }
        }
        self.end("connectionPointIn")
    }

    fn finish(self) -> Result<(String, usize), IoError> {
        let scrubbed = self.scrubbed;
        String::from_utf8(self.w.into_inner().into_inner())
            .map(|s| (s, scrubbed))
            .map_err(|e| IoError::Xml(e.to_string()))
    }
}

fn is_xml_char(c: char) -> bool {
    matches!(c, '\t' | '\n' | '\r')
        || ('\u{20}'..='\u{d7ff}').contains(&c)
        || ('\u{e000}'..='\u{fffd}').contains(&c)
        || c >= '\u{10000}'
}

/// One `<connection refLocalId=".." formalParameter=".."/>`.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Source {
    local_id: usize,
    formal: Option<String>,
}

/// Export the project and return every lossy mapping as a warning.
pub fn export_plcopen_xml_with_warnings(
    project: &Project,
) -> Result<(String, Vec<ConversionWarning>), IoError> {
    let mut warnings = Vec::new();
    let mut out = Out::new();
    out.event(Event::Decl(BytesDecl::new("1.0", Some("utf-8"), None)))?;
    out.start(
        "project",
        &[
            ("xmlns", TC6_NAMESPACE),
            ("xmlns:xhtml", "http://www.w3.org/1999/xhtml"),
        ],
    )?;
    out.empty(
        "fileHeader",
        &[
            ("companyName", "maiyulao-plc"),
            ("productName", "maiyulao-plc"),
            ("productVersion", plc_ir::IR_SCHEMA_VERSION),
            ("creationDateTime", "2026-12-31T00:00:00"),
        ],
    )?;
    out.empty("contentHeader", &[("name", project.name.as_str())])?;

    out.start("types", &[])?;
    out.empty("dataTypes", &[])?;
    if !project.data_types.is_empty() {
        let names: Vec<&str> = project.data_types.iter().map(|d| d.name.as_str()).collect();
        warnings.push(ConversionWarning::warn(
            "PLCOPEN_EXPORT_DATATYPES_SKIPPED",
            "project",
            format!(
                "{} user data type(s) are not written to <dataTypes>: {}",
                names.len(),
                names.join(", ")
            ),
        ));
    }
    out.start("pous", &[])?;
    for pou in &project.pous {
        write_pou(&mut out, pou, &mut warnings)?;
    }
    out.end("pous")?;
    out.end("types")?;

    out.start("instances", &[])?;
    out.start("configurations", &[])?;
    if !project.global_tags.is_empty() {
        out.start("configuration", &[("name", "Config")])?;
        let (constants, vars): (Vec<&Tag>, Vec<&Tag>) = project
            .global_tags
            .iter()
            .partition(|t| t.scope == VarScope::Constant);
        for (tags, attrs) in [(vars, &[][..]), (constants, &[("constant", "true")][..])] {
            if tags.is_empty() {
                continue;
            }
            out.start("globalVars", attrs)?;
            for tag in tags {
                if !matches!(tag.scope, VarScope::Global | VarScope::Constant) {
                    warnings.push(ConversionWarning::warn(
                        "PLCOPEN_EXPORT_VAR_SCOPE",
                        format!("global:{}", tag.name),
                        format!(
                            "project-level tag '{}' has scope {:?}; written as a global variable",
                            tag.name, tag.scope
                        ),
                    ));
                }
                write_var(&mut out, tag)?;
            }
            out.end("globalVars")?;
        }
        out.end("configuration")?;
    }
    out.end("configurations")?;
    out.end("instances")?;
    out.end("project")?;

    let (xml, scrubbed) = out.finish()?;
    if scrubbed > 0 {
        warnings.push(ConversionWarning::warn(
            "PLCOPEN_EXPORT_INVALID_XML_CHAR",
            "project",
            format!("{scrubbed} character(s) not allowed in XML 1.0 were replaced with U+FFFD"),
        ));
    }
    Ok((xml, warnings))
}

fn write_pou(
    out: &mut Out,
    pou: &Pou,
    warnings: &mut Vec<ConversionWarning>,
) -> Result<(), IoError> {
    let path = format!("pou:{}", pou.name);
    let pou_type = match pou.kind {
        PouKind::Program => "program",
        PouKind::Function => "function",
        PouKind::FunctionBlock => "functionBlock",
    };
    out.start("pou", &[("name", pou.name.as_str()), ("pouType", pou_type)])?;

    out.start("interface", &[])?;
    match (&pou.return_type, pou.kind) {
        (Some(rt), PouKind::Function) => {
            out.start("returnType", &[])?;
            write_type(out, rt)?;
            out.end("returnType")?;
        }
        (Some(rt), _) => warnings.push(ConversionWarning::warn(
            "PLCOPEN_EXPORT_RETURN_TYPE_DROPPED",
            path.as_str(),
            format!("return type '{rt}' is only valid on functions; not written"),
        )),
        (None, _) => {}
    }
    for var in &pou.variables {
        if var.scope == VarScope::Global {
            warnings.push(ConversionWarning::warn(
                "PLCOPEN_EXPORT_VAR_SCOPE",
                path.as_str(),
                format!(
                    "POU variable '{}' has global scope; written to externalVars",
                    var.name
                ),
            ));
        }
    }
    let sections: [(&str, &[VarScope], Attrs<'_>); 7] = [
        ("inputVars", &[VarScope::Input], &[]),
        ("outputVars", &[VarScope::Output], &[]),
        ("inOutVars", &[VarScope::InOut], &[]),
        ("externalVars", &[VarScope::External, VarScope::Global], &[]),
        ("localVars", &[VarScope::Local], &[]),
        ("tempVars", &[VarScope::Temp], &[]),
        ("localVars", &[VarScope::Constant], &[("constant", "true")]),
    ];
    for (section, scopes, attrs) in sections {
        let vars: Vec<&Tag> = pou
            .variables
            .iter()
            .filter(|v| scopes.contains(&v.scope))
            .collect();
        if vars.is_empty() {
            continue;
        }
        out.start(section, attrs)?;
        for tag in vars {
            write_var(out, tag)?;
        }
        out.end(section)?;
    }
    out.end("interface")?;

    out.start("body", &[])?;
    match &pou.body {
        PouBody::StructuredText(src) => out.xhtml("ST", &[], src)?,
        PouBody::InstructionList(src) => out.xhtml("IL", &[], src)?,
        PouBody::Ladder(rungs) => {
            out.start("LD", &[])?;
            let mut next_id: usize = 1;
            for rung in rungs {
                write_ld_node(out, &rung.root, &mut next_id, &path, warnings)?;
            }
            out.end("LD")?;
        }
        PouBody::Fbd(graph) => write_fbd(out, graph, &path, warnings)?,
        PouBody::Sfc(chart) => write_sfc(out, chart, &path, warnings)?,
        PouBody::Empty => {}
    }
    out.end("body")?;
    out.end("pou")
}

fn write_type(out: &mut Out, data_type: &str) -> Result<(), IoError> {
    let trimmed = data_type.trim();
    match ELEMENTARY_TYPES
        .iter()
        .find(|(iec, _)| iec.eq_ignore_ascii_case(trimmed))
    {
        Some((_, element)) => out.empty(element, &[]),
        None => out.empty("derived", &[("name", trimmed)]),
    }
}

fn write_var(out: &mut Out, tag: &Tag) -> Result<(), IoError> {
    match &tag.address {
        Some(addr) => out.start("variable", &[("name", &tag.name), ("address", addr)])?,
        None => out.start("variable", &[("name", &tag.name)])?,
    }
    out.start("type", &[])?;
    write_type(out, &tag.data_type)?;
    out.end("type")?;
    if let Some(init) = &tag.initial_value {
        out.start("initialValue", &[])?;
        out.empty("simpleValue", &[("value", init)])?;
        out.end("initialValue")?;
    }
    if let Some(comment) = &tag.comment {
        out.xhtml("documentation", &[], comment)?;
    }
    out.end("variable")
}

// ---------------------------------------------------------------------------
// LD (unwired element list, unchanged layout)
// ---------------------------------------------------------------------------

fn write_ld_node(
    out: &mut Out,
    node: &LdNode,
    next_id: &mut usize,
    path: &str,
    warnings: &mut Vec<ConversionWarning>,
) -> Result<(), IoError> {
    match node {
        LdNode::Series { items } => {
            for item in items {
                write_ld_node(out, item, next_id, path, warnings)?;
            }
        }
        LdNode::Parallel { branches } => {
            for br in branches {
                write_ld_node(out, br, next_id, path, warnings)?;
            }
        }
        LdNode::Contact {
            operand,
            contact_kind,
            ..
        } => {
            let id = next_id.to_string();
            *next_id += 1;
            let mut attrs = vec![("localId", id.as_str())];
            match contact_kind {
                ContactKind::Normal => {}
                ContactKind::Negated => attrs.push(("negated", "true")),
                ContactKind::RisingEdge => attrs.push(("edge", "rising")),
                ContactKind::FallingEdge => attrs.push(("edge", "falling")),
            }
            out.start("contact", &attrs)?;
            out.leaf("variable", &[], operand)?;
            out.end("contact")?;
        }
        LdNode::Coil {
            operand, coil_kind, ..
        } => {
            let id = next_id.to_string();
            *next_id += 1;
            let mut attrs = vec![("localId", id.as_str())];
            match coil_kind {
                CoilKind::Normal => {}
                CoilKind::Negated => attrs.push(("negated", "true")),
                CoilKind::Set => attrs.push(("storage", "set")),
                CoilKind::Reset => attrs.push(("storage", "reset")),
            }
            out.start("coil", &attrs)?;
            out.leaf("variable", &[], operand)?;
            out.end("coil")?;
        }
        LdNode::Block { id, name, .. } => warnings.push(ConversionWarning::warn(
            "PLCOPEN_EXPORT_LD_BLOCK_DROPPED",
            path,
            format!("LD block '{name}' (id={id}) is not written by the unwired LD exporter"),
        )),
        LdNode::Empty => {}
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// FBD
// ---------------------------------------------------------------------------

/// How a synthesised `NOT` block folds back into a `negated` attribute.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Fold {
    /// Inverter in front of block input `pin` of `owner`.
    Input { owner: String, pin: String },
    /// Inverter behind block output `pin` of `owner`.
    Output { owner: String, pin: String },
    /// Inverter behind an `inVariable`.
    ReadVar { owner: String },
    /// Inverter in front of an `outVariable`.
    WriteVar { owner: String },
}

/// An FBD edge after folding, addressed by IR node ids.
#[derive(Debug, Clone)]
struct FlatEdge {
    from: String,
    from_pin: Option<String>,
    to: String,
    to_pin: Option<String>,
}

fn detect_folds(graph: &FbdGraph) -> BTreeMap<String, Fold> {
    let kinds: BTreeMap<&str, FbdNodeKind> = graph
        .nodes
        .iter()
        .map(|n| (n.id.as_str(), n.kind))
        .collect();
    let mut folds = BTreeMap::new();
    let mut claimed: BTreeSet<(String, String, bool)> = BTreeSet::new();
    for node in &graph.nodes {
        if node.kind != FbdNodeKind::Block || node.type_name.as_deref() != Some(FBD_NOT_TYPE) {
            continue;
        }
        let ins: Vec<_> = graph
            .edges
            .iter()
            .filter(|e| e.to_node == node.id)
            .collect();
        let outs: Vec<_> = graph
            .edges
            .iter()
            .filter(|e| e.from_node == node.id)
            .collect();
        let Some((owner, tail)) = node.id.split_once('~') else {
            continue;
        };
        let owner_kind = kinds.get(owner).copied();
        let fold = if let Some(pin) = tail.strip_prefix("nin:") {
            let ok = owner_kind == Some(FbdNodeKind::Block)
                && node.id == negated_input_id(owner, pin)
                && ins.len() <= 1
                && outs.len() == 1
                && outs[0].to_node == owner
                && outs[0].to_pin.as_deref() == Some(pin);
            ok.then(|| Fold::Input {
                owner: owner.to_string(),
                pin: pin.to_string(),
            })
        } else if let Some(pin) = tail.strip_prefix("nout:") {
            let ok = owner_kind == Some(FbdNodeKind::Block)
                && node.id == negated_output_id(owner, pin)
                && ins.len() == 1
                && ins[0].from_node == owner
                && ins[0].from_pin.as_deref() == Some(pin);
            ok.then(|| Fold::Output {
                owner: owner.to_string(),
                pin: pin.to_string(),
            })
        } else if tail == "nvar" && node.id == negated_variable_id(owner) {
            match owner_kind {
                Some(FbdNodeKind::VariableRead | FbdNodeKind::Constant) => {
                    (ins.len() == 1 && ins[0].from_node == owner).then(|| Fold::ReadVar {
                        owner: owner.to_string(),
                    })
                }
                Some(FbdNodeKind::VariableWrite) => (outs.len() == 1
                    && outs[0].to_node == owner
                    && ins.len() <= 1)
                    .then(|| Fold::WriteVar {
                        owner: owner.to_string(),
                    }),
                _ => None,
            }
        } else {
            None
        };
        let Some(fold) = fold else {
            continue;
        };
        let key = match &fold {
            Fold::Input { owner, pin } => (owner.clone(), pin.clone(), true),
            Fold::Output { owner, pin } => (owner.clone(), pin.clone(), false),
            Fold::ReadVar { owner } | Fold::WriteVar { owner } => {
                (owner.clone(), String::new(), true)
            }
        };
        if claimed.insert(key) {
            folds.insert(node.id.clone(), fold);
        }
    }
    // An owner that is itself folded away cannot carry a negation.
    let folded: BTreeSet<String> = folds.keys().cloned().collect();
    folds.retain(|_, f| {
        let owner = match f {
            Fold::Input { owner, .. }
            | Fold::Output { owner, .. }
            | Fold::ReadVar { owner }
            | Fold::WriteVar { owner } => owner,
        };
        !folded.contains(owner)
    });
    folds
}

fn flatten_edges(graph: &FbdGraph, folds: &BTreeMap<String, Fold>) -> Vec<FlatEdge> {
    let mut edges = Vec::new();
    for e in &graph.edges {
        let mut from = e.from_node.clone();
        let mut from_pin = e.from_pin.clone();
        let mut to = e.to_node.clone();
        let mut to_pin = e.to_pin.clone();
        match folds.get(&e.from_node) {
            Some(Fold::Input { .. } | Fold::WriteVar { .. }) => continue,
            Some(Fold::Output { owner, pin }) => {
                from = owner.clone();
                from_pin = Some(pin.clone());
            }
            Some(Fold::ReadVar { owner }) => {
                from = owner.clone();
                from_pin = None;
            }
            None => {}
        }
        match folds.get(&e.to_node) {
            Some(Fold::Output { .. } | Fold::ReadVar { .. }) => continue,
            Some(Fold::Input { owner, pin }) => {
                to = owner.clone();
                to_pin = Some(pin.clone());
            }
            Some(Fold::WriteVar { owner }) => {
                to = owner.clone();
                to_pin = None;
            }
            None => {}
        }
        edges.push(FlatEdge {
            from,
            from_pin,
            to,
            to_pin,
        });
    }
    edges
}

fn push_unique(list: &mut Vec<String>, item: &str) {
    if !list.iter().any(|x| x == item) {
        list.push(item.to_string());
    }
}

fn write_fbd(
    out: &mut Out,
    graph: &FbdGraph,
    path: &str,
    warnings: &mut Vec<ConversionWarning>,
) -> Result<(), IoError> {
    let folds = detect_folds(graph);
    let edges = flatten_edges(graph, &folds);

    // Deterministic localIds in IR node order; folded inverters get none.
    let mut local: BTreeMap<String, usize> = BTreeMap::new();
    let mut order = Vec::new();
    for node in &graph.nodes {
        if folds.contains_key(&node.id) {
            continue;
        }
        if local.contains_key(&node.id) {
            warnings.push(ConversionWarning::warn(
                "PLCOPEN_EXPORT_FBD_DUPLICATE_ID",
                path,
                format!(
                    "duplicate FBD node id '{}'; later node not written",
                    node.id
                ),
            ));
            continue;
        }
        local.insert(node.id.clone(), order.len() + 1);
        order.push(node);
    }
    let kind_of: BTreeMap<&str, FbdNodeKind> =
        order.iter().map(|n| (n.id.as_str(), n.kind)).collect();

    let mut negated_in: BTreeSet<(String, String)> = BTreeSet::new();
    let mut negated_out: BTreeSet<(String, String)> = BTreeSet::new();
    let mut negated_var: BTreeSet<String> = BTreeSet::new();
    for fold in folds.values() {
        match fold {
            Fold::Input { owner, pin } => {
                negated_in.insert((owner.clone(), pin.clone()));
            }
            Fold::Output { owner, pin } => {
                negated_out.insert((owner.clone(), pin.clone()));
            }
            Fold::ReadVar { owner } | Fold::WriteVar { owner } => {
                negated_var.insert(owner.clone());
            }
        }
    }

    // Validate edges and attach them to their consumer.
    let mut incoming: BTreeMap<String, Vec<(Option<String>, Source)>> = BTreeMap::new();
    let mut outputs_of: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for e in &edges {
        let (Some(&src_id), Some(&src_kind), Some(&dst_kind)) = (
            local.get(&e.from),
            kind_of.get(e.from.as_str()),
            kind_of.get(e.to.as_str()),
        ) else {
            warnings.push(ConversionWarning::warn(
                "PLCOPEN_EXPORT_FBD_DANGLING_EDGE",
                path,
                format!(
                    "edge {} -> {} references an unknown node; not written",
                    e.from, e.to
                ),
            ));
            continue;
        };
        if src_kind == FbdNodeKind::VariableWrite {
            warnings.push(ConversionWarning::warn(
                "PLCOPEN_EXPORT_FBD_EDGE_INVALID",
                path,
                format!(
                    "edge {} -> {} leaves an outVariable, which has no connectionPointOut; not written",
                    e.from, e.to
                ),
            ));
            continue;
        }
        if matches!(dst_kind, FbdNodeKind::VariableRead | FbdNodeKind::Constant) {
            warnings.push(ConversionWarning::warn(
                "PLCOPEN_EXPORT_FBD_EDGE_INVALID",
                path,
                format!(
                    "edge {} -> {} enters an inVariable, which has no connectionPointIn; not written",
                    e.from, e.to
                ),
            ));
            continue;
        }
        let formal = if src_kind == FbdNodeKind::Block {
            if let Some(pin) = &e.from_pin {
                push_unique(outputs_of.entry(e.from.clone()).or_default(), pin);
            }
            e.from_pin.clone()
        } else {
            None
        };
        incoming.entry(e.to.clone()).or_default().push((
            e.to_pin.clone(),
            Source {
                local_id: src_id,
                formal,
            },
        ));
    }
    for (owner, pin) in &negated_out {
        push_unique(outputs_of.entry(owner.clone()).or_default(), pin);
    }

    out.start("FBD", &[])?;
    for (row, node) in order.iter().enumerate() {
        let id = local[&node.id].to_string();
        let y = row * 60;
        let ins = incoming.remove(&node.id).unwrap_or_default();
        let neg = negated_var.contains(&node.id);
        let mut attrs = vec![("localId", id.as_str())];
        if neg {
            attrs.push(("negated", "true"));
        }
        match node.kind {
            FbdNodeKind::VariableRead | FbdNodeKind::Constant => {
                out.start("inVariable", &attrs)?;
                out.position(0, y)?;
                out.empty("connectionPointOut", &[])?;
                out.leaf("expression", &[], &node.label)?;
                out.end("inVariable")?;
            }
            FbdNodeKind::VariableWrite => {
                if ins.len() > 1 {
                    warnings.push(ConversionWarning::warn(
                        "PLCOPEN_EXPORT_FBD_MULTI_DRIVER",
                        path,
                        format!(
                            "outVariable '{}' (id={}) is driven by {} edges; all are written",
                            node.label,
                            node.id,
                            ins.len()
                        ),
                    ));
                }
                let sources: Vec<Source> = ins.into_iter().map(|(_, s)| s).collect();
                out.start("outVariable", &attrs)?;
                out.position(400, y)?;
                out.point_in(&sources)?;
                out.leaf("expression", &[], &node.label)?;
                out.end("outVariable")?;
            }
            FbdNodeKind::Block => {
                let type_name = match &node.type_name {
                    Some(t) if !t.trim().is_empty() => t.trim().to_string(),
                    _ => {
                        warnings.push(ConversionWarning::warn(
                            "PLCOPEN_EXPORT_FBD_TYPE_MISSING",
                            path,
                            format!(
                                "FBD block id={} has no type_name; its label '{}' is written as typeName",
                                node.id, node.label
                            ),
                        ));
                        node.label.clone()
                    }
                };
                if type_name == FBD_NOT_TYPE && node.id.contains('~') {
                    warnings.push(ConversionWarning::info(
                        "PLCOPEN_EXPORT_FBD_NOT_KEPT",
                        path,
                        format!(
                            "inverter id={} no longer matches its owner's pin and is written as a NOT block",
                            node.id
                        ),
                    ));
                }
                let instance = node.label.trim();
                let mut block_attrs =
                    vec![("localId", id.as_str()), ("typeName", type_name.as_str())];
                if !instance.is_empty() && instance != type_name {
                    block_attrs.push(("instanceName", instance));
                }
                // Input pins in first-appearance order, then negated pins
                // that carry no connection.
                let mut pins: Vec<String> = Vec::new();
                let mut by_pin: BTreeMap<String, Vec<Source>> = BTreeMap::new();
                let mut unnamed = 0usize;
                for (pin, src) in ins {
                    let pin = match pin {
                        Some(p) if !p.trim().is_empty() => p,
                        _ => {
                            unnamed += 1;
                            format!("IN{unnamed}")
                        }
                    };
                    push_unique(&mut pins, &pin);
                    by_pin.entry(pin).or_default().push(src);
                }
                if unnamed > 0 {
                    warnings.push(ConversionWarning::warn(
                        "PLCOPEN_EXPORT_FBD_PIN_UNNAMED",
                        path,
                        format!(
                            "{unnamed} edge(s) into block id={} carry no pin name; written as IN1..IN{unnamed}",
                            node.id
                        ),
                    ));
                }
                for (owner, pin) in &negated_in {
                    if owner == &node.id {
                        push_unique(&mut pins, pin);
                    }
                }
                let outputs = outputs_of.remove(&node.id).unwrap_or_default();

                out.start("block", &block_attrs)?;
                out.position(200, y)?;
                if pins.is_empty() {
                    out.empty("inputVariables", &[])?;
                } else {
                    out.start("inputVariables", &[])?;
                    for pin in &pins {
                        let sources = by_pin.remove(pin).unwrap_or_default();
                        if sources.len() > 1 {
                            warnings.push(ConversionWarning::warn(
                                "PLCOPEN_EXPORT_FBD_MULTI_DRIVER",
                                path,
                                format!(
                                    "input pin '{pin}' of block id={} is driven by {} edges; all are written",
                                    node.id,
                                    sources.len()
                                ),
                            ));
                        }
                        let negated = negated_in.contains(&(node.id.clone(), pin.clone()));
                        let mut var_attrs = vec![("formalParameter", pin.as_str())];
                        if negated {
                            var_attrs.push(("negated", "true"));
                        }
                        out.start("variable", &var_attrs)?;
                        out.point_in(&sources)?;
                        out.end("variable")?;
                    }
                    out.end("inputVariables")?;
                }
                out.empty("inOutVariables", &[])?;
                if outputs.is_empty() {
                    out.empty("outputVariables", &[])?;
                } else {
                    out.start("outputVariables", &[])?;
                    for pin in &outputs {
                        let mut var_attrs = vec![("formalParameter", pin.as_str())];
                        if negated_out.contains(&(node.id.clone(), pin.clone())) {
                            var_attrs.push(("negated", "true"));
                        }
                        out.start("variable", &var_attrs)?;
                        out.empty("connectionPointOut", &[])?;
                        out.end("variable")?;
                    }
                    out.end("outputVariables")?;
                }
                out.end("block")?;
            }
        }
    }
    out.end("FBD")
}

// ---------------------------------------------------------------------------
// SFC
// ---------------------------------------------------------------------------

/// One TC6 transition: the IR's pairwise transitions regrouped.
struct LogicalTransition {
    id: String,
    from: Vec<usize>,
    to: Vec<usize>,
    condition: String,
}

/// Base id of a flattened transition (`"6.2"` → `"6"`).
fn transition_base(id: &str, ids: &BTreeSet<&str>) -> String {
    if let Some((base, k)) = id.rsplit_once('.') {
        if !k.is_empty() && k.bytes().all(|b| b.is_ascii_digit()) && ids.contains(base) {
            return base.to_string();
        }
    }
    id.to_string()
}

/// `(base id, condition, [(from step, to step, IR id)])`.
type TransitionGroup = (String, String, Vec<(usize, usize, String)>);

fn group_transitions(
    chart: &SfcChart,
    step_index: &BTreeMap<&str, usize>,
    path: &str,
    warnings: &mut Vec<ConversionWarning>,
) -> Vec<LogicalTransition> {
    let ids: BTreeSet<&str> = chart.transitions.iter().map(|t| t.id.as_str()).collect();
    // (base id, condition) → member pairs, in first-appearance order.
    let mut groups: Vec<TransitionGroup> = Vec::new();
    for t in &chart.transitions {
        let (Some(&f), Some(&to)) = (
            step_index.get(t.from_step.as_str()),
            step_index.get(t.to_step.as_str()),
        ) else {
            warnings.push(ConversionWarning::warn(
                "PLCOPEN_EXPORT_SFC_DANGLING_TRANSITION",
                path,
                format!(
                    "transition '{}' references unknown step '{}' or '{}'; not written",
                    t.id, t.from_step, t.to_step
                ),
            ));
            continue;
        };
        let base = transition_base(&t.id, &ids);
        match groups
            .iter_mut()
            .find(|(b, c, _)| *b == base && *c == t.condition)
        {
            Some((_, _, members)) => members.push((f, to, t.id.clone())),
            None => groups.push((base, t.condition.clone(), vec![(f, to, t.id.clone())])),
        }
    }

    let mut logical = Vec::new();
    for (base, condition, members) in groups {
        let mut from: Vec<usize> = Vec::new();
        let mut to: Vec<usize> = Vec::new();
        for (f, t, _) in &members {
            if !from.contains(f) {
                from.push(*f);
            }
            if !to.contains(t) {
                to.push(*t);
            }
        }
        let pairs: BTreeSet<(usize, usize)> = members.iter().map(|(f, t, _)| (*f, *t)).collect();
        let is_product = pairs.len() == members.len() && pairs.len() == from.len() * to.len();
        if members.len() == 1 || is_product {
            from.sort_unstable();
            to.sort_unstable();
            logical.push(LogicalTransition {
                id: base,
                from,
                to,
                condition,
            });
        } else {
            warnings.push(ConversionWarning::warn(
                "PLCOPEN_EXPORT_SFC_GROUP_SPLIT",
                path,
                format!(
                    "transitions sharing id '{base}' do not form a simultaneous branch; written as {} separate transition(s)",
                    members.len()
                ),
            ));
            for (f, t, id) in members {
                logical.push(LogicalTransition {
                    id,
                    from: vec![f],
                    to: vec![t],
                    condition: condition.clone(),
                });
            }
        }
    }
    logical
}

/// Split `"S:Name"` into a valid qualifier and the action name.
fn split_action(action: &str) -> (&str, &str) {
    if let Some((q, name)) = action.split_once(':') {
        let q = q.trim();
        if ACTION_QUALIFIERS.iter().any(|v| v.eq_ignore_ascii_case(q)) && !name.trim().is_empty() {
            let q = ACTION_QUALIFIERS
                .iter()
                .find(|v| v.eq_ignore_ascii_case(q))
                .copied()
                .unwrap_or("N");
            return (q, name.trim());
        }
    }
    ("N", action.trim())
}

struct Ids {
    next: usize,
}

impl Ids {
    fn take(&mut self) -> usize {
        let id = self.next;
        self.next += 1;
        id
    }
}

fn src(local_id: usize) -> Source {
    Source {
        local_id,
        formal: None,
    }
}

#[allow(clippy::too_many_lines)]
fn write_sfc(
    out: &mut Out,
    chart: &SfcChart,
    path: &str,
    warnings: &mut Vec<ConversionWarning>,
) -> Result<(), IoError> {
    // Steps (unique ids only).
    let mut step_index: BTreeMap<&str, usize> = BTreeMap::new();
    let mut steps = Vec::new();
    for step in &chart.steps {
        if step_index.contains_key(step.id.as_str()) {
            warnings.push(ConversionWarning::warn(
                "PLCOPEN_EXPORT_SFC_DUPLICATE_STEP",
                path,
                format!(
                    "duplicate SFC step id '{}'; later step not written",
                    step.id
                ),
            ));
            continue;
        }
        step_index.insert(step.id.as_str(), steps.len());
        steps.push(step);
    }
    let mut name_count: BTreeMap<&str, usize> = BTreeMap::new();
    for s in &steps {
        *name_count.entry(s.name.as_str()).or_default() += 1;
    }
    for (name, count) in &name_count {
        if *count > 1 || name.trim().is_empty() {
            warnings.push(ConversionWarning::warn(
                "PLCOPEN_EXPORT_SFC_STEP_NAME",
                path,
                format!(
                    "SFC step name '{name}' is empty or used by {count} steps; TC6 step names must be unique"
                ),
            ));
        }
    }
    let jumpable = |j: usize| {
        let name = steps[j].name.as_str();
        !name.trim().is_empty() && name_count.get(name) == Some(&1)
    };

    let logical = group_transitions(chart, &step_index, path, warnings);

    // Per-step fan-out / fan-in.
    let n = steps.len();
    let mut out_count = vec![0usize; n];
    for t in &logical {
        for &f in &t.from {
            out_count[f] += 1;
        }
    }
    // Back edges become jumpSteps; every other target is a step input.
    let is_jump = |t: &LogicalTransition, j: usize| jumpable(j) && t.from.iter().all(|&f| j <= f);
    let mut in_count = vec![0usize; n];
    for t in &logical {
        for &j in &t.to {
            if !is_jump(t, j) {
                in_count[j] += 1;
            }
        }
    }

    // Allocate localIds.
    let mut ids = Ids { next: 1 };
    let mut step_id = vec![0usize; n];
    let mut action_id = vec![None; n];
    let mut sel_div = vec![None; n];
    for j in 0..n {
        step_id[j] = ids.take();
        if !steps[j].actions.is_empty() {
            action_id[j] = Some(ids.take());
        }
        if out_count[j] > 1 {
            sel_div[j] = Some(ids.take());
        }
    }
    struct TIds {
        conv: Option<usize>,
        trans: usize,
        div: Option<usize>,
        jumps: Vec<(usize, usize)>,
    }
    let mut t_ids = Vec::new();
    for t in &logical {
        let conv = (t.from.len() > 1).then(|| ids.take());
        let trans = ids.take();
        let div = (t.to.len() > 1).then(|| ids.take());
        let jumps =
            t.to.iter()
                .filter(|&&j| is_jump(t, j))
                .map(|&j| (j, ids.take()))
                .collect();
        t_ids.push(TIds {
            conv,
            trans,
            div,
            jumps,
        });
    }
    let mut sel_conv = vec![None; n];
    for j in 0..n {
        if in_count[j] > 1 {
            sel_conv[j] = Some(ids.take());
        }
    }

    // Inputs of each step (non-jump targets), in transition order.
    let mut step_inputs: Vec<Vec<Source>> = vec![Vec::new(); n];
    for (t, tid) in logical.iter().zip(&t_ids) {
        let port = tid.div.unwrap_or(tid.trans);
        for &j in &t.to {
            if !is_jump(t, j) {
                step_inputs[j].push(src(port));
            }
        }
    }
    let step_port = |j: usize| sel_div[j].unwrap_or(step_id[j]);

    out.start("SFC", &[])?;
    let mut y = 0usize;
    let mut row = || {
        let v = y;
        y += 60;
        v
    };

    for j in 0..n {
        let step = steps[j];
        let id = step_id[j].to_string();
        let mut attrs = vec![("localId", id.as_str()), ("name", step.name.as_str())];
        if step.initial {
            attrs.push(("initialStep", "true"));
        }
        out.start("step", &attrs)?;
        out.position(200, row())?;
        if in_count[j] > 1 {
            out.point_in(&[src(sel_conv[j].unwrap_or_default())])?;
        } else if in_count[j] == 1 {
            out.point_in(&step_inputs[j])?;
        }
        if out_count[j] > 0 {
            out.empty("connectionPointOut", &[("formalParameter", "sfc")])?;
        }
        if !step.actions.is_empty() {
            out.empty("connectionPointOutAction", &[("formalParameter", "")])?;
        }
        out.end("step")?;

        if let Some(aid) = action_id[j] {
            let aid_s = aid.to_string();
            out.start("actionBlock", &[("localId", aid_s.as_str())])?;
            out.position(400, row())?;
            out.point_in(&[src(step_id[j])])?;
            for (k, action) in step.actions.iter().enumerate() {
                let (qualifier, name) = split_action(action);
                if name.is_empty() {
                    warnings.push(ConversionWarning::warn(
                        "PLCOPEN_EXPORT_SFC_ACTION_UNNAMED",
                        path,
                        format!("empty action #{k} of step '{}' not written", step.name),
                    ));
                    continue;
                }
                if TIMED_QUALIFIERS.contains(&qualifier) {
                    warnings.push(ConversionWarning::warn(
                        "PLCOPEN_EXPORT_SFC_ACTION_DURATION_MISSING",
                        path,
                        format!(
                            "action '{name}' of step '{}' uses time qualifier {qualifier}, but the IR carries no duration",
                            step.name
                        ),
                    ));
                }
                let k_s = k.to_string();
                out.start(
                    "action",
                    &[("localId", k_s.as_str()), ("qualifier", qualifier)],
                )?;
                out.empty("relPosition", &[("x", "0"), ("y", "0")])?;
                out.empty("reference", &[("name", name)])?;
                out.empty("connectionPointOut", &[])?;
                out.end("action")?;
            }
            out.end("actionBlock")?;
        }

        if let Some(div) = sel_div[j] {
            let div_s = div.to_string();
            out.start("selectionDivergence", &[("localId", div_s.as_str())])?;
            out.position(200, row())?;
            out.point_in(&[src(step_id[j])])?;
            for _ in 0..out_count[j] {
                out.empty("connectionPointOut", &[("formalParameter", "")])?;
            }
            out.end("selectionDivergence")?;
        }
    }

    for (k, (t, tid)) in logical.iter().zip(&t_ids).enumerate() {
        if let Some(conv) = tid.conv {
            let conv_s = conv.to_string();
            out.start("simultaneousConvergence", &[("localId", conv_s.as_str())])?;
            out.position(200, row())?;
            for &f in &t.from {
                out.point_in(&[src(step_port(f))])?;
            }
            out.empty("connectionPointOut", &[])?;
            out.end("simultaneousConvergence")?;
        }

        let trans_s = tid.trans.to_string();
        out.start("transition", &[("localId", trans_s.as_str())])?;
        out.position(200, row())?;
        match tid.conv {
            Some(conv) => out.point_in(&[src(conv)])?,
            None => out.point_in(&[src(step_port(t.from[0]))])?,
        }
        out.empty("connectionPointOut", &[])?;
        let condition = if t.condition.trim().is_empty() {
            warnings.push(ConversionWarning::warn(
                "PLCOPEN_EXPORT_SFC_CONDITION_EMPTY",
                path,
                format!(
                    "transition '{}' has an empty condition; written as FALSE",
                    t.id
                ),
            ));
            "FALSE"
        } else {
            t.condition.as_str()
        };
        out.start("condition", &[])?;
        let inline_name = format!("T{}", k + 1);
        out.start("inline", &[("name", inline_name.as_str())])?;
        out.xhtml("ST", &[], condition)?;
        out.end("inline")?;
        out.end("condition")?;
        out.end("transition")?;

        let port = match tid.div {
            Some(div) => {
                let div_s = div.to_string();
                out.start("simultaneousDivergence", &[("localId", div_s.as_str())])?;
                out.position(200, row())?;
                out.point_in(&[src(tid.trans)])?;
                for _ in &t.to {
                    out.empty("connectionPointOut", &[])?;
                }
                out.end("simultaneousDivergence")?;
                div
            }
            None => tid.trans,
        };
        for &(j, jid) in &tid.jumps {
            let jid_s = jid.to_string();
            out.start(
                "jumpStep",
                &[
                    ("localId", jid_s.as_str()),
                    ("targetName", steps[j].name.as_str()),
                ],
            )?;
            out.position(200, row())?;
            out.point_in(&[src(port)])?;
            out.end("jumpStep")?;
        }
    }

    for j in 0..n {
        if let Some(conv) = sel_conv[j] {
            let conv_s = conv.to_string();
            out.start("selectionConvergence", &[("localId", conv_s.as_str())])?;
            out.position(200, row())?;
            for source in &step_inputs[j] {
                out.point_in(std::slice::from_ref(source))?;
            }
            out.empty("connectionPointOut", &[])?;
            out.end("selectionConvergence")?;
        }
    }
    out.end("SFC")
}
