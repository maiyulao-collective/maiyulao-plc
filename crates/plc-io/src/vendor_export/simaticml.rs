//! Siemens TIA Portal Openness **SimaticML** exporter.
//!
//! * `Engineering` / `DocumentInfo` and each block's `simaticml:Block` slot
//!   (block `ID`, `MemoryLayout`, `Number`, `Namespace`, `SecondaryType`, …)
//!   come back verbatim from the [`UnknownAttrBag`](plc_ir::UnknownAttrBag);
//!   `Name` / `ProgrammingLanguage` are merged into the attribute list in name order;
//! * POU kinds map to `SW.Blocks.OB` / `FC` / `FB`, variables to the `Interface`
//!   sections (`Input` / `Output` / `InOut` / `Static` / `Temp` / `Constant`,
//!   FC `Return`), an explicit retain flag to `Remanence="Retain" | "NonRetain"`;
//! * ST bodies become one SCL compile unit (`Token` / `Blank` / `NewLine`
//!   stream; identifiers stay inside `Token`s, they are not resolved to `Access`);
//! * LD rungs become one `FlgNet/v5` network each: parts keep the rung element
//!   ids as `UId`, parallel joins go through an `O` part, operands become
//!   `Access` parts (`LiteralConstant` for literals, `LocalVariable` when the
//!   first component is a POU variable, `GlobalVariable` otherwise), boxes that
//!   name a POU of the project become `Call`s;
//! * global tags become one `SW.Tags.PlcTagTable` (`PlcTag` / `PlcUserConstant`).
//!
//! Not written (reported through the ledger by the re-import comparison): user
//! data types, FBD / SFC / IL bodies, box template values (`time_type`, …) and
//! the edge memory bit of `PContact` / `NContact`.

use super::{finish, write_raw, xml_err, VendorExport, VendorFormat};
use crate::xml_out::XmlOut;
use plc_ir::{
    CoilKind, ContactKind, FieldValue, FuelBudget, LdNode, PlcError, PouBody, PouKind, PouLanguage,
    ProjIR, ProjPou, ProjTag, Rung, VarScope,
};
use std::collections::{BTreeMap, BTreeSet};

const NS_INTERFACE: &str = "http://www.siemens.com/automation/Openness/SW/Interface/v5";
const NS_SCL: &str =
    "http://www.siemens.com/automation/Openness/SW/NetworkSource/StructuredText/v3";
const NS_FLGNET: &str = "http://www.siemens.com/automation/Openness/SW/NetworkSource/FlgNet/v5";
/// Engineering version written when the project carries none.
const DEFAULT_ENGINEERING: &str = "V19";
/// The importer caps `Blank Num` at this repeat count.
const MAX_BLANK: usize = 256;
const LEFT: usize = 0;
const RIGHT: usize = 1;

type Res = Result<(), PlcError>;

/// Export `ir` as TIA Portal Openness SimaticML (see the module docs).
pub fn export_simaticml(ir: &ProjIR, budget: &mut FuelBudget) -> Result<VendorExport, PlcError> {
    budget.consume(1, "export_simaticml")?;
    let mut ids = Ids::new(
        ir.pous
            .iter()
            .filter_map(|p| p.extensions.get("simaticml:Block"))
            .filter_map(|b| b.attrs.get("ID").cloned())
            .collect(),
        0,
    );
    let mut out = XmlOut::new();
    out.decl("utf-8", None).map_err(xml_err)?;
    out.comment(
        "Siemens.Automation TIA Portal Openness SimaticML written by maiyulao-plc; \
         not validated in TIA Portal (vendor_ide_tested = false)",
    )
    .map_err(xml_err)?;
    out.start("Document", &[]).map_err(xml_err)?;
    match ir.extensions.get("simaticml:Engineering") {
        Some(node) => write_raw(&mut out, node, false, 1, budget)?,
        None => out
            .empty("Engineering", &[("version", DEFAULT_ENGINEERING)])
            .map_err(xml_err)?,
    }
    if let Some(node) = ir.extensions.get("simaticml:DocumentInfo") {
        write_raw(&mut out, node, false, 1, budget)?;
    }
    let calls: BTreeMap<String, &str> = ir
        .pous
        .iter()
        .map(|p| (p.name.to_ascii_uppercase(), block_type(p.kind).1))
        .collect();
    let mut names = Vec::with_capacity(ir.pous.len());
    for pou in &ir.pous {
        write_block(&mut out, pou, &calls, &mut ids, budget)?;
        names.push(Some(pou.name.clone()));
    }
    write_tag_table(&mut out, &ir.global_tags, &mut ids, budget)?;
    out.end("Document").map_err(xml_err)?;
    finish(VendorFormat::SimaticMl, ir, out, &names, &[], budget)
}

/// Sequential id allocator that skips ids already taken by bagged objects.
struct Ids {
    next: u64,
    used: BTreeSet<String>,
    hex: bool,
}

impl Ids {
    fn new(used: BTreeSet<String>, first: u64) -> Self {
        Self {
            next: first,
            used,
            hex: true,
        }
    }

    fn take(&mut self) -> String {
        loop {
            let id = if self.hex {
                format!("{:X}", self.next)
            } else {
                self.next.to_string()
            };
            self.next = self.next.saturating_add(1);
            if self.used.insert(id.clone()) {
                return id;
            }
        }
    }
}

/// `(element, CallInfo BlockType)` of a POU kind.
fn block_type(kind: PouKind) -> (&'static str, &'static str) {
    match kind {
        PouKind::Program => ("SW.Blocks.OB", "OB"),
        PouKind::Function => ("SW.Blocks.FC", "FC"),
        PouKind::FunctionBlock => ("SW.Blocks.FB", "FB"),
    }
}

fn block_language(pou: &ProjPou) -> Option<&'static str> {
    match (&pou.body, pou.language) {
        (PouBody::StructuredText(_), _) | (_, PouLanguage::St) => Some("SCL"),
        (PouBody::Ladder(_), _) | (_, PouLanguage::Ld) => Some("LAD"),
        (_, PouLanguage::Fbd) => Some("FBD"),
        (_, PouLanguage::Il) => Some("STL"),
        (_, PouLanguage::Sfc) => Some("GRAPH"),
        (_, PouLanguage::Unknown) => None,
    }
}

fn write_block(
    out: &mut XmlOut,
    pou: &ProjPou,
    calls: &BTreeMap<String, &str>,
    ids: &mut Ids,
    budget: &mut FuelBudget,
) -> Res {
    budget.consume(1, "export SimaticML block")?;
    let (element, _) = block_type(pou.kind);
    let bag = pou
        .extensions
        .get("simaticml:Block")
        .filter(|b| b.name == element);
    let mut attrs: BTreeMap<String, String> = bag.map(|b| b.attrs.clone()).unwrap_or_default();
    if !attrs.contains_key("ID") {
        attrs.insert("ID".to_string(), ids.take());
    }
    let attr_list: Vec<(&str, &str)> = attrs
        .iter()
        .map(|(k, v)| (k.as_str(), v.as_str()))
        .collect();
    out.start(element, &attr_list).map_err(xml_err)?;
    out.start("AttributeList", &[]).map_err(xml_err)?;
    write_interface(out, pou, budget)?;
    // Bagged attribute fields in their own order, handled ones merged by name.
    let mut handled: Vec<(&str, &str)> = vec![("Name", pou.name.as_str())];
    if let Some(lang) = block_language(pou) {
        handled.push(("ProgrammingLanguage", lang));
    }
    let mut pending = handled.into_iter().peekable();
    for child in bag.iter().flat_map(|b| b.children.iter()) {
        while let Some((name, value)) = pending.next_if(|(n, _)| *n < child.name.as_str()) {
            out.leaf(name, &[], value).map_err(xml_err)?;
        }
        write_raw(out, child, false, 1, budget)?;
    }
    for (name, value) in pending {
        out.leaf(name, &[], value).map_err(xml_err)?;
    }
    out.end("AttributeList").map_err(xml_err)?;
    out.start("ObjectList", &[]).map_err(xml_err)?;
    match &pou.body {
        PouBody::StructuredText(src) if !src.trim().is_empty() => write_scl(out, src, ids, budget)?,
        PouBody::Ladder(rungs) => {
            let locals: BTreeSet<String> = pou
                .variables
                .iter()
                .map(|v| v.name.to_ascii_uppercase())
                .collect();
            for rung in rungs {
                write_rung(out, rung, &locals, calls, ids, budget)?;
            }
        }
        _ => {}
    }
    out.end("ObjectList").map_err(xml_err)?;
    out.end(element).map_err(xml_err)
}

fn write_interface(out: &mut XmlOut, pou: &ProjPou, budget: &mut FuelBudget) -> Res {
    out.start("Interface", &[]).map_err(xml_err)?;
    out.start("Sections", &[("xmlns", NS_INTERFACE)])
        .map_err(xml_err)?;
    let sections = [
        ("Input", VarScope::Input),
        ("Output", VarScope::Output),
        ("InOut", VarScope::InOut),
        ("Static", VarScope::Local),
        ("Temp", VarScope::Temp),
        ("Constant", VarScope::Constant),
    ];
    for (section, scope) in sections {
        let members: Vec<&ProjTag> = pou.variables.iter().filter(|v| v.scope == scope).collect();
        if members.is_empty() {
            continue;
        }
        out.start("Section", &[("Name", section)])
            .map_err(xml_err)?;
        for member in members {
            budget.consume(1, "export interface member")?;
            write_member(out, member)?;
        }
        out.end("Section").map_err(xml_err)?;
    }
    if pou.kind == PouKind::Function {
        let ret = match &pou.return_type {
            FieldValue::Explicit(t) => t.as_str(),
            FieldValue::Inherit => "Void",
        };
        out.start("Section", &[("Name", "Return")])
            .map_err(xml_err)?;
        out.empty("Member", &[("Name", "Ret_Val"), ("Datatype", ret)])
            .map_err(xml_err)?;
        out.end("Section").map_err(xml_err)?;
    }
    out.end("Sections").map_err(xml_err)?;
    out.end("Interface").map_err(xml_err)
}

fn write_member(out: &mut XmlOut, tag: &ProjTag) -> Res {
    let mut attrs = vec![
        ("Name", tag.name.as_str()),
        ("Datatype", tag.data_type.as_str()),
    ];
    match tag.retain {
        FieldValue::Explicit(true) => attrs.push(("Remanence", "Retain")),
        FieldValue::Explicit(false) => attrs.push(("Remanence", "NonRetain")),
        FieldValue::Inherit => {}
    }
    let comment = tag.comment.as_explicit();
    let start = tag.initial_value.as_explicit();
    if comment.is_none() && start.is_none() {
        return out.empty("Member", &attrs).map_err(xml_err);
    }
    out.start("Member", &attrs).map_err(xml_err)?;
    if let Some(text) = comment {
        out.start("Comment", &[]).map_err(xml_err)?;
        out.leaf("MultiLanguageText", &[("Lang", "en-US")], text)
            .map_err(xml_err)?;
        out.end("Comment").map_err(xml_err)?;
    }
    if let Some(value) = start {
        out.leaf("StartValue", &[], value).map_err(xml_err)?;
    }
    out.end("Member").map_err(xml_err)
}

fn start_unit(out: &mut XmlOut, ids: &mut Ids, ns: &str, root: &str) -> Res {
    let id = ids.take();
    out.start(
        "SW.Blocks.CompileUnit",
        &[("ID", &id), ("CompositionName", "CompileUnits")],
    )
    .map_err(xml_err)?;
    out.start("AttributeList", &[]).map_err(xml_err)?;
    out.start("NetworkSource", &[]).map_err(xml_err)?;
    out.start(root, &[("xmlns", ns)]).map_err(xml_err)
}

fn end_unit(out: &mut XmlOut, root: &str, lang: &str) -> Res {
    out.end(root).map_err(xml_err)?;
    out.end("NetworkSource").map_err(xml_err)?;
    out.leaf("ProgrammingLanguage", &[], lang)
        .map_err(xml_err)?;
    out.end("AttributeList").map_err(xml_err)
}

/// One SCL compile unit: spaces become `Blank`, other runs `Token`, line breaks `NewLine`.
fn write_scl(out: &mut XmlOut, src: &str, ids: &mut Ids, budget: &mut FuelBudget) -> Res {
    start_unit(out, ids, NS_SCL, "StructuredText")?;
    for (i, line) in src.split('\n').enumerate() {
        if i > 0 {
            out.empty("NewLine", &[]).map_err(xml_err)?;
        }
        let mut rest = line;
        while let Some(c) = rest.chars().next() {
            budget.consume(1, "export SCL token")?;
            let blank = c == ' ';
            let len = rest
                .find(|ch: char| (ch == ' ') != blank)
                .unwrap_or(rest.len());
            let (run, tail) = rest.split_at(len);
            rest = tail;
            if !blank {
                out.empty("Token", &[("Text", run)]).map_err(xml_err)?;
                continue;
            }
            let mut n = run.len();
            while n > 0 {
                let chunk = n.min(MAX_BLANK);
                n -= chunk;
                if chunk == 1 {
                    out.empty("Blank", &[]).map_err(xml_err)?;
                } else {
                    out.empty("Blank", &[("Num", &chunk.to_string())])
                        .map_err(xml_err)?;
                }
            }
        }
    }
    end_unit(out, "StructuredText", "SCL")?;
    out.end("SW.Blocks.CompileUnit").map_err(xml_err)
}

/// One leaf element of a rung with its power pins.
struct Part<'a> {
    node: &'a LdNode,
    uid: String,
}

/// `(part index, pin)` producers / consumers of one electrical net.
#[derive(Default)]
struct Net {
    producers: Vec<(usize, &'static str)>,
    consumers: Vec<(usize, &'static str)>,
}

#[derive(Default)]
struct Lad<'a> {
    parts: Vec<Part<'a>>,
    nets: Vec<Net>,
}

impl<'a> Lad<'a> {
    fn net(&mut self) -> usize {
        self.nets.push(Net::default());
        self.nets.len() - 1
    }

    /// Lay out `node` between nets `from` and `to` (series / parallel tree → graph).
    fn emit(
        &mut self,
        node: &'a LdNode,
        from: usize,
        to: usize,
        depth: usize,
        budget: &mut FuelBudget,
    ) -> Res {
        budget.check_depth(depth, "export LAD network")?;
        budget.consume(1, "export LAD element")?;
        let id = match node {
            LdNode::Series { items } => {
                let mut cur = from;
                for (i, item) in items.iter().enumerate() {
                    let next = if i + 1 == items.len() { to } else { self.net() };
                    self.emit(item, cur, next, depth + 1, budget)?;
                    cur = next;
                }
                return Ok(());
            }
            LdNode::Parallel { branches } => {
                for branch in branches {
                    self.emit(branch, from, to, depth + 1, budget)?;
                }
                return Ok(());
            }
            LdNode::Empty => return Ok(()),
            LdNode::Contact { id, .. } | LdNode::Coil { id, .. } | LdNode::Block { id, .. } => id,
        };
        let (pin_in, pin_out) = power_pins(node);
        let idx = self.parts.len();
        self.nets[from].consumers.push((idx, pin_in));
        if to != RIGHT {
            self.nets[to].producers.push((idx, pin_out));
        }
        self.parts.push(Part {
            node,
            uid: id.clone(),
        });
        Ok(())
    }
}

/// Power input / output pin of a LAD element (boxes by instruction name).
fn power_pins(node: &LdNode) -> (&'static str, &'static str) {
    let LdNode::Block {
        name,
        inputs,
        outputs,
        ..
    } = node
    else {
        return ("in", "out");
    };
    let (pin_in, pin_out) = match name.to_ascii_uppercase().as_str() {
        "TON" | "TOF" | "TP" | "TONR" => ("IN", "Q"),
        "CTU" => ("CU", "Q"),
        "CTD" => ("CD", "Q"),
        "CTUD" => ("CU", "QU"),
        _ => ("en", "eno"),
    };
    let taken = |pin: &str| inputs.iter().chain(outputs).any(|b| b.pin == pin);
    (
        if taken(pin_in) { "en" } else { pin_in },
        if taken(pin_out) { "eno" } else { pin_out },
    )
}

/// One end of a FlgNet wire.
enum End {
    Rail,
    Ident(String),
    Pin(String, String),
}

fn write_rung(
    out: &mut XmlOut,
    rung: &Rung,
    locals: &BTreeSet<String>,
    calls: &BTreeMap<String, &str>,
    ids: &mut Ids,
    budget: &mut FuelBudget,
) -> Res {
    let mut lad = Lad::default();
    lad.net();
    lad.net();
    lad.emit(&rung.root, LEFT, RIGHT, 1, budget)?;
    let mut uids = Ids::new(
        lad.parts
            .iter()
            .filter(|p| !p.uid.is_empty())
            .map(|p| p.uid.clone())
            .collect(),
        21,
    );
    uids.hex = false;
    for part in &mut lad.parts {
        if part.uid.is_empty() {
            part.uid = uids.take();
        }
    }
    let uid = |i: usize| lad.parts.get(i).map(|p| p.uid.clone()).unwrap_or_default();

    // Operand accesses and their wires, in part order.
    let mut accesses: Vec<(String, &str)> = Vec::new();
    let mut wires: Vec<Vec<End>> = Vec::new();
    for part in &lad.parts {
        budget.consume(1, "export LAD operands")?;
        match part.node {
            LdNode::Contact { operand, .. } | LdNode::Coil { operand, .. } => {
                if !operand.is_empty() && operand != "?" {
                    let a = uids.take();
                    wires.push(vec![
                        End::Ident(a.clone()),
                        End::Pin(part.uid.clone(), "operand".to_string()),
                    ]);
                    accesses.push((a, operand));
                }
            }
            LdNode::Block {
                inputs, outputs, ..
            } => {
                for b in inputs {
                    let a = uids.take();
                    wires.push(vec![
                        End::Ident(a.clone()),
                        End::Pin(part.uid.clone(), b.pin.clone()),
                    ]);
                    accesses.push((a, &b.operand));
                }
                for b in outputs {
                    let a = uids.take();
                    wires.push(vec![
                        End::Pin(part.uid.clone(), b.pin.clone()),
                        End::Ident(a.clone()),
                    ]);
                    accesses.push((a, &b.operand));
                }
            }
            _ => {}
        }
    }
    // Power wires per net; several producers join through an `O` part.
    let mut joins: Vec<(String, usize)> = Vec::new();
    for (n, net) in lad.nets.iter().enumerate() {
        if n == RIGHT || net.consumers.is_empty() {
            continue;
        }
        let consumers = net
            .consumers
            .iter()
            .map(|(i, p)| End::Pin(uid(*i), p.to_string()));
        let source = match net.producers.as_slice() {
            _ if n == LEFT => End::Rail,
            [] => continue,
            [(i, p)] => End::Pin(uid(*i), p.to_string()),
            many => {
                let o = uids.take();
                for (k, (i, p)) in many.iter().enumerate() {
                    wires.push(vec![
                        End::Pin(uid(*i), p.to_string()),
                        End::Pin(o.clone(), format!("in{}", k + 1)),
                    ]);
                }
                joins.push((o.clone(), many.len()));
                End::Pin(o, "out".to_string())
            }
        };
        wires.push(std::iter::once(source).chain(consumers).collect());
    }

    start_unit(out, ids, NS_FLGNET, "FlgNet")?;
    out.start("Parts", &[]).map_err(xml_err)?;
    for (a, operand) in &accesses {
        write_access(out, a, operand, locals)?;
    }
    for part in &lad.parts {
        write_part(out, part, locals, calls, &mut uids)?;
    }
    for (o, card) in &joins {
        out.start("Part", &[("Name", "O"), ("UId", o)])
            .map_err(xml_err)?;
        out.leaf(
            "TemplateValue",
            &[("Name", "Card"), ("Type", "Cardinality")],
            &card.to_string(),
        )
        .map_err(xml_err)?;
        out.end("Part").map_err(xml_err)?;
    }
    out.end("Parts").map_err(xml_err)?;
    out.start("Wires", &[]).map_err(xml_err)?;
    for wire in &wires {
        budget.consume(1, "export LAD wire")?;
        let w = uids.take();
        out.start("Wire", &[("UId", &w)]).map_err(xml_err)?;
        for end in wire {
            match end {
                End::Rail => out.empty("Powerrail", &[]),
                End::Ident(a) => out.empty("IdentCon", &[("UId", a)]),
                End::Pin(u, p) => out.empty("NameCon", &[("UId", u), ("Name", p)]),
            }
            .map_err(xml_err)?;
        }
        out.end("Wire").map_err(xml_err)?;
    }
    out.end("Wires").map_err(xml_err)?;
    end_unit(out, "FlgNet", "LAD")?;
    if let Some(title) = &rung.comment {
        out.start("ObjectList", &[]).map_err(xml_err)?;
        write_multilingual(out, ids, "Title", title)?;
        out.end("ObjectList").map_err(xml_err)?;
    }
    out.end("SW.Blocks.CompileUnit").map_err(xml_err)
}

fn write_part(
    out: &mut XmlOut,
    part: &Part<'_>,
    locals: &BTreeSet<String>,
    calls: &BTreeMap<String, &str>,
    uids: &mut Ids,
) -> Res {
    let uid = part.uid.as_str();
    let (name, negated) = match part.node {
        LdNode::Contact { contact_kind, .. } => match contact_kind {
            ContactKind::Normal => ("Contact", false),
            ContactKind::Negated => ("Contact", true),
            ContactKind::RisingEdge => ("PContact", false),
            ContactKind::FallingEdge => ("NContact", false),
        },
        LdNode::Coil { coil_kind, .. } => match coil_kind {
            CoilKind::Normal => ("Coil", false),
            CoilKind::Negated => ("Coil", true),
            CoilKind::Set => ("SCoil", false),
            CoilKind::Reset => ("RCoil", false),
        },
        LdNode::Block { name, instance, .. } => {
            if let Some(block_type) = calls.get(&name.to_ascii_uppercase()) {
                out.start("Call", &[("UId", uid)]).map_err(xml_err)?;
                let info = [("Name", name.as_str()), ("BlockType", *block_type)];
                match instance {
                    Some(inst) => {
                        out.start("CallInfo", &info).map_err(xml_err)?;
                        write_instance(out, inst, locals, uids)?;
                        out.end("CallInfo").map_err(xml_err)?;
                    }
                    None => out.empty("CallInfo", &info).map_err(xml_err)?,
                }
                return out.end("Call").map_err(xml_err);
            }
            match instance {
                Some(inst) => {
                    out.start("Part", &[("Name", name), ("UId", uid)])
                        .map_err(xml_err)?;
                    write_instance(out, inst, locals, uids)?;
                    return out.end("Part").map_err(xml_err);
                }
                None => {
                    return out
                        .empty("Part", &[("Name", name), ("UId", uid)])
                        .map_err(xml_err)
                }
            }
        }
        _ => return Ok(()),
    };
    if !negated {
        return out
            .empty("Part", &[("Name", name), ("UId", uid)])
            .map_err(xml_err);
    }
    out.start("Part", &[("Name", name), ("UId", uid)])
        .map_err(xml_err)?;
    out.empty("Negated", &[("Name", "operand")])
        .map_err(xml_err)?;
    out.end("Part").map_err(xml_err)
}

/// `Symbol` components of an operand: `"Motor DB".Lamp.%X0` → `[("Motor DB", None), ("Lamp", Some("x0"))]`.
fn components(operand: &str) -> Vec<(String, Option<String>)> {
    let mut segments: Vec<String> = vec![String::new()];
    let mut quoted = false;
    for c in operand.trim().chars() {
        match c {
            '.' if !quoted => segments.push(String::new()),
            _ => {
                quoted ^= c == '"';
                if let Some(s) = segments.last_mut() {
                    s.push(c);
                }
            }
        }
    }
    let mut out: Vec<(String, Option<String>)> = Vec::new();
    for seg in segments {
        if let (Some(slice), Some(last)) = (seg.strip_prefix('%'), out.last_mut()) {
            if last.1.is_none() {
                last.1 = Some(slice.to_ascii_lowercase());
                continue;
            }
        }
        let name = match seg.strip_prefix('"').and_then(|s| s.strip_suffix('"')) {
            Some(inner) => inner.to_string(),
            None => seg,
        };
        out.push((name, None));
    }
    out
}

fn is_literal(operand: &str) -> bool {
    let t = operand.trim();
    let mut chars = t.chars();
    match chars.next() {
        Some(c) if c.is_ascii_digit() || c == '\'' => true,
        Some('-' | '+') => chars.next().is_some_and(|c| c.is_ascii_digit()),
        Some(_) => {
            t.contains('#') || t.eq_ignore_ascii_case("TRUE") || t.eq_ignore_ascii_case("FALSE")
        }
        None => false,
    }
}

fn scope_of(comps: &[(String, Option<String>)], locals: &BTreeSet<String>) -> &'static str {
    match comps.first() {
        Some((name, _)) if locals.contains(&name.to_ascii_uppercase()) => "LocalVariable",
        _ => "GlobalVariable",
    }
}

fn write_components(out: &mut XmlOut, comps: &[(String, Option<String>)]) -> Res {
    for (name, slice) in comps {
        match slice {
            Some(s) => out.empty(
                "Component",
                &[("Name", name.as_str()), ("SliceAccessModifier", s.as_str())],
            ),
            None => out.empty("Component", &[("Name", name.as_str())]),
        }
        .map_err(xml_err)?;
    }
    Ok(())
}

fn write_access(out: &mut XmlOut, uid: &str, operand: &str, locals: &BTreeSet<String>) -> Res {
    if is_literal(operand) {
        out.start("Access", &[("Scope", "LiteralConstant"), ("UId", uid)])
            .map_err(xml_err)?;
        out.start("Constant", &[]).map_err(xml_err)?;
        out.leaf("ConstantValue", &[], operand.trim())
            .map_err(xml_err)?;
        out.end("Constant").map_err(xml_err)?;
        return out.end("Access").map_err(xml_err);
    }
    let comps = components(operand);
    out.start(
        "Access",
        &[("Scope", scope_of(&comps, locals)), ("UId", uid)],
    )
    .map_err(xml_err)?;
    out.start("Symbol", &[]).map_err(xml_err)?;
    write_components(out, &comps)?;
    out.end("Symbol").map_err(xml_err)?;
    out.end("Access").map_err(xml_err)
}

fn write_instance(
    out: &mut XmlOut,
    instance: &str,
    locals: &BTreeSet<String>,
    uids: &mut Ids,
) -> Res {
    let comps = components(instance);
    let uid = uids.take();
    out.start(
        "Instance",
        &[("Scope", scope_of(&comps, locals)), ("UId", &uid)],
    )
    .map_err(xml_err)?;
    write_components(out, &comps)?;
    out.end("Instance").map_err(xml_err)
}

/// `MultilingualText[@CompositionName]` with one `en-US` item.
fn write_multilingual(out: &mut XmlOut, ids: &mut Ids, composition: &str, text: &str) -> Res {
    let (id, item) = (ids.take(), ids.take());
    out.start(
        "MultilingualText",
        &[("ID", &id), ("CompositionName", composition)],
    )
    .map_err(xml_err)?;
    out.start("ObjectList", &[]).map_err(xml_err)?;
    out.start(
        "MultilingualTextItem",
        &[("ID", &item), ("CompositionName", "Items")],
    )
    .map_err(xml_err)?;
    out.start("AttributeList", &[]).map_err(xml_err)?;
    out.leaf("Culture", &[], "en-US").map_err(xml_err)?;
    out.leaf("Text", &[], text).map_err(xml_err)?;
    out.end("AttributeList").map_err(xml_err)?;
    out.end("MultilingualTextItem").map_err(xml_err)?;
    out.end("ObjectList").map_err(xml_err)?;
    out.end("MultilingualText").map_err(xml_err)
}

fn write_tag_table(
    out: &mut XmlOut,
    tags: &[ProjTag],
    ids: &mut Ids,
    budget: &mut FuelBudget,
) -> Res {
    if tags.is_empty() {
        return Ok(());
    }
    let id = ids.take();
    out.start("SW.Tags.PlcTagTable", &[("ID", &id)])
        .map_err(xml_err)?;
    out.start("AttributeList", &[]).map_err(xml_err)?;
    out.leaf("Name", &[], "Default tag table")
        .map_err(xml_err)?;
    out.end("AttributeList").map_err(xml_err)?;
    out.start("ObjectList", &[]).map_err(xml_err)?;
    for tag in tags {
        budget.consume(1, "export PLC tag")?;
        let id = ids.take();
        let constant = tag.scope == VarScope::Constant;
        let (element, composition) = if constant {
            ("SW.Tags.PlcUserConstant", "UserConstants")
        } else {
            ("SW.Tags.PlcTag", "Tags")
        };
        out.start(element, &[("ID", &id), ("CompositionName", composition)])
            .map_err(xml_err)?;
        out.start("AttributeList", &[]).map_err(xml_err)?;
        out.leaf("DataTypeName", &[], &tag.data_type)
            .map_err(xml_err)?;
        if let (false, Some(addr)) = (constant, tag.address.as_explicit()) {
            out.leaf("LogicalAddress", &[], addr).map_err(xml_err)?;
        }
        out.leaf("Name", &[], &tag.name).map_err(xml_err)?;
        if let (true, Some(value)) = (constant, tag.initial_value.as_explicit()) {
            out.leaf("Value", &[], value).map_err(xml_err)?;
        }
        out.end("AttributeList").map_err(xml_err)?;
        if let Some(comment) = tag.comment.as_explicit() {
            out.start("ObjectList", &[]).map_err(xml_err)?;
            write_multilingual(out, ids, "Comment", comment)?;
            out.end("ObjectList").map_err(xml_err)?;
        }
        out.end(element).map_err(xml_err)?;
    }
    out.end("ObjectList").map_err(xml_err)?;
    out.end("SW.Tags.PlcTagTable").map_err(xml_err)
}
