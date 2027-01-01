//! Beckhoff TwinCAT 3 **`TcPlcObject` XML** exporter (`.TcPOU` / `.TcGVL` / `.TcDUT`).
//!
//! * the `TcPlcObject` attributes (`Version`, `ProductVersion`), every attribute
//!   of a POU / GVL / DUT except `Name` (`Id`, `SpecialFunc`, …) and each POU's
//!   `LineIds` come back verbatim from the [`UnknownAttrBag`](plc_ir::UnknownAttrBag)
//!   slots the importer records (`twincat:TcPlcObject`, `twincat:POU`,
//!   `twincat:LineIds`, `twincat:GVL:<name>`, `twincat:DUT:<name>`);
//! * the whole project is written into **one** `TcPlcObject`, DUTs first, then
//!   GVLs, then POUs. TwinCAT XAE keeps one object per file: the bundle is what
//!   `plc-io` re-imports and verifies, nothing more (`vendor_ide_tested` stays
//!   `false`);
//! * an ST body produced by the TwinCAT importer (`<Declaration>` + `\n` +
//!   `<ST>`) is split back verbatim (pragmas, comments and layout included) when
//!   its declaration still declares exactly the POU's kind, return type and
//!   variables; otherwise the declaration is regenerated from the IR and
//!   followed by the implementation part (or the whole body);
//! * LD rungs are lowered to ST: series = `AND`, parallel = `OR`, coils are
//!   assignments, set / reset coils `IF`s, boxes calls gated by rung power.
//!   Edge contacts have no `R_TRIG` / `F_TRIG` instance to live in: they are
//!   written as level contacts behind an inline `UNSUPPORTED` comment. FBD /
//!   SFC / IL bodies are not lowered at all; their implementation is an ST
//!   comment saying so;
//! * data types become `TYPE … END_TYPE` DUTs (`STRUCT` / `UNION` / enumeration /
//!   alias, `EXTENDS` from the importer's comment); global tags become
//!   `VAR_GLOBAL [CONSTANT | RETAIN]` sections of the first bagged GVL (`GVL`
//!   when none is bagged); further bagged GVLs keep their ids with an empty list.
//!
//! Every deviation surfaces through the re-import ledger: a lowered POU comes
//! back as ST (`CoercedWithWarning` with the lowering note), a regenerated
//! declaration changes the body text, a `RETAIN` section or a data type comment
//! the importer cannot read back is a coerced / dropped item, and bag slots of
//! other vendors are dropped.

use super::{finish, write_raw, xml_err, VendorExport, VendorFormat};
use crate::twincat_decl::{parse_pou_header, parse_var_declarations};
use crate::xml_out::XmlOut;
use plc_ir::{
    CoilKind, ContactKind, DataTypeDef, FieldValue, FuelBudget, LdNode, PlcError, PouBody, PouKind,
    ProjIR, ProjPou, ProjTag, RawNode, Rung, VarScope,
};

const ROOT_SLOT: &str = "twincat:TcPlcObject";
/// `TcPlcObject Version` written when the project carries none.
const DEFAULT_VERSION: &str = "1.1.0.1";
const SECTIONS: &[&str] = &[
    "VAR",
    "VAR_INPUT",
    "VAR_OUTPUT",
    "VAR_IN_OUT",
    "VAR_TEMP",
    "VAR_STAT",
    "VAR_INST",
    "VAR_GLOBAL",
    "VAR_EXTERNAL",
    "VAR_CONFIG",
];

type Res = Result<(), PlcError>;

/// Export `ir` as TwinCAT 3 `TcPlcObject` XML (see the module docs).
pub fn export_twincat(ir: &ProjIR, budget: &mut FuelBudget) -> Result<VendorExport, PlcError> {
    budget.consume(1, "export_twincat")?;
    let mut out = XmlOut::new();
    out.decl("utf-8", None).map_err(xml_err)?;
    let root = match ir.extensions.get(ROOT_SLOT) {
        Some(node) => attr_list(node),
        None => vec![("Version", DEFAULT_VERSION)],
    };
    out.start("TcPlcObject", &root).map_err(xml_err)?;
    for dt in &ir.data_types {
        budget.consume(1 + dt.fields.len() as u64, "export TwinCAT DUT")?;
        let bag = ir.extensions.get(&format!("twincat:DUT:{}", dt.name));
        object(&mut out, "DUT", &dt.name, bag, &dut_text(dt))?;
        out.end("DUT").map_err(xml_err)?;
    }
    write_gvls(&mut out, ir, budget)?;
    let mut names = Vec::with_capacity(ir.pous.len());
    let mut notes = Vec::with_capacity(ir.pous.len());
    for pou in &ir.pous {
        let (name, note) = write_pou(&mut out, pou, budget)?;
        names.push(Some(name));
        notes.push(note);
    }
    out.end("TcPlcObject").map_err(xml_err)?;
    finish(VendorFormat::TwinCat, ir, out, &names, &notes, budget)
}

/// Attributes of a bagged node except `Name`, in `BTreeMap` order.
fn attr_list(node: &RawNode) -> Vec<(&str, &str)> {
    node.attrs
        .iter()
        .filter(|(k, _)| k.as_str() != "Name")
        .map(|(k, v)| (k.as_str(), v.as_str()))
        .collect()
}

/// `<kind Name=".." ..>` and its `<Declaration>`; the caller closes `kind`.
fn object(out: &mut XmlOut, kind: &str, name: &str, bag: Option<&RawNode>, decl: &str) -> Res {
    let mut attrs = vec![("Name", name)];
    if let Some(node) = bag {
        attrs.extend(attr_list(node));
    }
    out.start(kind, &attrs).map_err(xml_err)?;
    out.cdata_leaf("Declaration", &[], decl).map_err(xml_err)
}

/// Bag key without the `#n` suffix the importer adds to duplicates.
fn base_key(key: &str) -> &str {
    match key.rsplit_once('#') {
        Some((base, n)) if !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()) => base,
        _ => key,
    }
}

fn write_gvls(out: &mut XmlOut, ir: &ProjIR, budget: &mut FuelBudget) -> Res {
    let mut gvls: Vec<(&str, Option<&RawNode>)> = ir
        .extensions
        .0
        .iter()
        .filter_map(|(k, n)| {
            k.strip_prefix("twincat:GVL:")
                .map(|rest| (base_key(rest), Some(n)))
        })
        .collect();
    if gvls.is_empty() {
        if ir.global_tags.is_empty() {
            return Ok(());
        }
        gvls.push(("GVL", None));
    }
    for (i, (name, bag)) in gvls.into_iter().enumerate() {
        budget.consume(1, "export TwinCAT GVL")?;
        let tags = if i == 0 {
            ir.global_tags.as_slice()
        } else {
            &[]
        };
        let mut decl = var_sections(tags, true, budget)?;
        if decl.is_empty() {
            decl.push_str("VAR_GLOBAL\nEND_VAR\n");
        }
        object(out, "GVL", name, bag, decl.trim_end())?;
        out.end("GVL").map_err(xml_err)?;
    }
    Ok(())
}

/// IEC identifier TwinCAT accepts as a POU name (other characters become `_`).
fn identifier(name: &str) -> String {
    let mut id: String = name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    if !id.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_') {
        id.insert(0, '_');
    }
    id
}

/// Write one POU; returns its name in the file and the ledger note.
fn write_pou(
    out: &mut XmlOut,
    pou: &ProjPou,
    budget: &mut FuelBudget,
) -> Result<(String, Option<String>), PlcError> {
    budget.consume(1, "export TwinCAT POU")?;
    let name = identifier(&pou.name);
    let (decl, st, lowering) = pou_text(pou, &name, budget)?;
    let renamed = (name != pou.name).then(|| {
        format!(
            "`{}` is not an IEC identifier, written as `{name}`",
            pou.name
        )
    });
    let notes: Vec<String> = renamed.into_iter().chain(lowering).collect();
    let note = (!notes.is_empty()).then(|| notes.join("; "));
    object(out, "POU", &name, pou.extensions.get("twincat:POU"), &decl)?;
    out.start("Implementation", &[]).map_err(xml_err)?;
    out.cdata_leaf("ST", &[], &st).map_err(xml_err)?;
    out.end("Implementation").map_err(xml_err)?;
    // Duplicates were keyed `twincat:LineIds#2`, `#3`, … in document order.
    let mut line_ids: Vec<(usize, &RawNode)> = pou
        .extensions
        .0
        .iter()
        .filter_map(|(k, n)| line_ids_rank(k).map(|r| (r, n)))
        .collect();
    line_ids.sort_by_key(|(rank, _)| *rank);
    for (_, node) in line_ids {
        write_raw(out, node, false, 2, budget)?;
    }
    out.end("POU").map_err(xml_err)?;
    Ok((name, note))
}

fn line_ids_rank(key: &str) -> Option<usize> {
    let rest = key.strip_prefix("twincat:LineIds")?;
    if rest.is_empty() {
        return Some(1);
    }
    rest.strip_prefix('#')?.parse().ok()
}

/// `(declaration, implementation, lowering note)` of one POU.
fn pou_text(
    pou: &ProjPou,
    name: &str,
    budget: &mut FuelBudget,
) -> Result<(String, String, Option<String>), PlcError> {
    let not_lowered = |what: &str| {
        (
            format!("(* {what} body is not lowered by maiyulao-plc: the TwinCAT exporter writes ST only *)"),
            Some(format!("{what} body is not lowered to TwinCAT (only ST is written); the implementation is a comment")),
        )
    };
    let (st, note) = match &pou.body {
        PouBody::StructuredText(body) => {
            budget.consume_bytes(body.len(), "export TwinCAT ST body")?;
            return Ok(match split_body(body) {
                Some((decl, st)) if name == pou.name && declares(pou, decl) => {
                    (decl.to_string(), st.to_string(), None)
                }
                Some((_, st)) => (gen_decl(pou, name, budget)?, st.to_string(), None),
                None => (gen_decl(pou, name, budget)?, body.clone(), None),
            });
        }
        PouBody::Ladder(rungs) => lower_rungs(rungs, budget)?,
        PouBody::Fbd(_) => not_lowered("FBD"),
        PouBody::Sfc(_) => not_lowered("SFC"),
        PouBody::InstructionList(_) => not_lowered("IL"),
        PouBody::Empty => (
            String::new(),
            Some("empty body has no TwinCAT form; written as an empty ST implementation".into()),
        ),
    };
    Ok((gen_decl(pou, name, budget)?, st, note))
}

/// `true` when `decl` re-imports to exactly the POU's kind, return type and variables.
fn declares(pou: &ProjPou, decl: &str) -> bool {
    let mut sink = Vec::new();
    let header = parse_pou_header(decl);
    let (kind, ret) = header.unwrap_or((PouKind::Program, None));
    let vars = parse_var_declarations(decl, VarScope::Local, "", &mut sink);
    let explicit_ret = pou.return_type.as_explicit();
    kind == pou.kind
        && ret.as_ref() == explicit_ret
        && vars.len() == pou.variables.len()
        && vars
            .iter()
            .zip(&pou.variables)
            .all(|(a, b)| *a == b.to_tag())
}

/// Declaration generated from the IR: header plus `VAR*` sections.
fn gen_decl(pou: &ProjPou, name: &str, budget: &mut FuelBudget) -> Result<String, PlcError> {
    let mut s = match (pou.kind, pou.return_type.as_explicit()) {
        (PouKind::Program, _) => format!("PROGRAM {name}\n"),
        (PouKind::FunctionBlock, _) => format!("FUNCTION_BLOCK {name}\n"),
        (PouKind::Function, Some(ret)) => format!("FUNCTION {name} : {ret}\n"),
        (PouKind::Function, None) => format!("FUNCTION {name}\n"),
    };
    s.push_str(&var_sections(&pou.variables, false, budget)?);
    Ok(s.trim_end().to_string())
}

fn section_keyword(scope: VarScope, global: bool) -> &'static str {
    match scope {
        VarScope::Input => "VAR_INPUT",
        VarScope::Output => "VAR_OUTPUT",
        VarScope::InOut => "VAR_IN_OUT",
        VarScope::Local => "VAR",
        VarScope::Temp => "VAR_TEMP",
        VarScope::Global => "VAR_GLOBAL",
        VarScope::External => "VAR_EXTERNAL",
        VarScope::Constant if global => "VAR_GLOBAL CONSTANT",
        VarScope::Constant => "VAR CONSTANT",
    }
}

/// Consecutive tags with the same scope / retain flag share one section.
fn var_sections(
    tags: &[ProjTag],
    global: bool,
    budget: &mut FuelBudget,
) -> Result<String, PlcError> {
    let mut s = String::new();
    let mut open: Option<(VarScope, bool)> = None;
    for t in tags {
        budget.consume(1, "export TwinCAT variable")?;
        let retain = t.retain == FieldValue::Explicit(true) && t.scope != VarScope::Constant;
        if open != Some((t.scope, retain)) {
            if open.is_some() {
                s.push_str("END_VAR\n");
            }
            s.push_str(section_keyword(t.scope, global));
            s.push_str(if retain { " RETAIN\n" } else { "\n" });
            open = Some((t.scope, retain));
        }
        let address = t.address.as_explicit().map(String::as_str);
        let init = t.initial_value.as_explicit().map(String::as_str);
        let comment = t.comment.as_explicit().map(String::as_str);
        decl_line(&mut s, &t.name, address, &t.data_type, init, comment);
    }
    if open.is_some() {
        s.push_str("END_VAR\n");
    }
    Ok(s)
}

/// `    name [AT addr] : type [:= init]; [// comment]` (comment on the same line,
/// where the importer attaches it).
fn decl_line(
    s: &mut String,
    name: &str,
    address: Option<&str>,
    data_type: &str,
    init: Option<&str>,
    comment: Option<&str>,
) {
    s.push_str("    ");
    s.push_str(name);
    if let Some(addr) = address {
        s.push_str(" AT ");
        s.push_str(addr);
    }
    s.push_str(" : ");
    s.push_str(data_type);
    if let Some(init) = init {
        s.push_str(" := ");
        s.push_str(init);
    }
    s.push(';');
    let comment = comment.map(one_line).unwrap_or_default();
    if !comment.is_empty() {
        s.push_str(" // ");
        s.push_str(&comment);
    }
    s.push('\n');
}

fn one_line(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn dut_text(dt: &DataTypeDef) -> String {
    let mut s = format!("TYPE {}", dt.name);
    if let Some(base) = dt
        .comment
        .as_deref()
        .and_then(|c| c.strip_prefix("EXTENDS "))
    {
        s.push_str(" EXTENDS ");
        s.push_str(base);
    }
    s.push_str(" :\n");
    match dt.base_type.as_str() {
        kw @ ("STRUCT" | "UNION") => {
            s.push_str(kw);
            s.push('\n');
            for f in &dt.fields {
                let (addr, init) = (f.address.as_deref(), f.initial_value.as_deref());
                decl_line(
                    &mut s,
                    &f.name,
                    addr,
                    &f.data_type,
                    init,
                    f.comment.as_deref(),
                );
            }
            s.push_str("END_");
            s.push_str(kw);
            s.push('\n');
        }
        "ENUM" => {
            let members: Vec<String> = dt
                .fields
                .iter()
                .map(|f| match &f.initial_value {
                    Some(v) => format!("{} := {v}", f.name),
                    None => f.name.clone(),
                })
                .collect();
            s.push_str("(\n    ");
            s.push_str(&members.join(",\n    "));
            s.push_str("\n)");
            // The importer reads a missing underlying type as `INT`.
            match dt.fields.first().map(|f| f.data_type.as_str()) {
                Some(ty) if ty != "INT" => {
                    s.push(' ');
                    s.push_str(ty);
                }
                _ => {}
            }
            s.push_str(";\n");
        }
        alias => {
            s.push_str("    ");
            s.push_str(alias);
            s.push_str(";\n");
        }
    }
    s.push_str("END_TYPE");
    s
}

/// Split an importer-made body (`decl.trim() + "\n" + st.trim()`) back into its
/// two parts; `None` unless re-joining them gives `body` byte for byte.
fn split_body(body: &str) -> Option<(&str, &str)> {
    let end = decl_end(body)?;
    let decl = body.get(..end)?.trim();
    let st = body.get(end..)?.trim();
    let joined = if decl.is_empty() {
        st.to_string()
    } else {
        format!("{decl}\n{st}")
    };
    (joined == body).then_some((decl, st))
}

fn is_ident_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

/// Offset just past the end of the comment / pragma / string opening at `i`,
/// or `None` when `i` does not open one.
fn skip_opaque(b: &[u8], i: usize) -> Option<usize> {
    let find = |from: usize, pat: &[u8]| {
        b.get(from..)
            .and_then(|rest| rest.windows(pat.len()).position(|w| w == pat))
            .map_or(b.len(), |p| from + p + pat.len())
    };
    match (b.get(i)?, b.get(i + 1)) {
        (b'/', Some(b'/')) => Some(find(i + 2, b"\n")),
        (b'(', Some(b'*')) => Some(find(i + 2, b"*)")),
        (b'{', _) => Some(find(i + 1, b"}")),
        (q @ (b'\'' | b'"'), _) => Some(find(i + 1, &[*q])),
        _ => None,
    }
}

/// Skip whitespace, comments and pragmas (not strings).
fn skip_trivia(b: &[u8], mut i: usize) -> usize {
    while let Some(&c) = b.get(i) {
        if c.is_ascii_whitespace() {
            i += 1;
        } else if matches!(c, b'/' | b'(' | b'{') {
            match skip_opaque(b, i) {
                Some(next) => i = next,
                None => break,
            }
        } else {
            break;
        }
    }
    i
}

/// The identifier-like word starting at `i` (upper-cased) and its end.
fn word_at(text: &str, i: usize) -> Option<(String, usize)> {
    let b = text.as_bytes();
    let len = b
        .get(i..)?
        .iter()
        .take_while(|c| is_ident_byte(**c))
        .count();
    let word = text.get(i..i + len).filter(|w| !w.is_empty())?;
    Some((word.to_ascii_uppercase(), i + len))
}

/// Offset just past the `END_VAR` closing the section opened before `from`.
fn end_var_after(text: &str, from: usize) -> Option<usize> {
    let b = text.as_bytes();
    let mut i = from;
    while i < b.len() {
        if let Some(next) = skip_opaque(b, i) {
            i = next;
        } else if is_ident_byte(b[i]) {
            let (word, end) = word_at(text, i)?;
            if word == "END_VAR" {
                return Some(end);
            }
            i = end;
        } else {
            i += 1;
        }
    }
    None
}

/// Offset just past the POU header line and the `VAR*` … `END_VAR` sections
/// that follow it (`None` without a POU header).
fn decl_end(text: &str) -> Option<usize> {
    let b = text.as_bytes();
    let start = skip_trivia(b, 0);
    let (head, _) = word_at(text, start)?;
    if !matches!(head.as_str(), "PROGRAM" | "FUNCTION_BLOCK" | "FUNCTION") {
        return None;
    }
    let mut end = b
        .get(start..)?
        .iter()
        .position(|&c| c == b'\n')
        .map_or(b.len(), |p| start + p);
    loop {
        let at = skip_trivia(b, end);
        match word_at(text, at) {
            Some((word, after)) if SECTIONS.contains(&word.as_str()) => {
                end = end_var_after(text, after)?;
            }
            _ => return Some(end),
        }
    }
}

/// LD → ST lowering state.
#[derive(Default)]
struct Lowering {
    st: String,
    edges: usize,
    boxes: usize,
}

fn lower_rungs(
    rungs: &[Rung],
    budget: &mut FuelBudget,
) -> Result<(String, Option<String>), PlcError> {
    let mut lw = Lowering::default();
    for rung in rungs {
        budget.consume(1, "export TwinCAT rung")?;
        lw.st.push_str(&format!("(* Rung {} *)\n", rung.number));
        if let Some(c) = &rung.comment {
            lw.st
                .push_str(&format!("(* {} *)\n", one_line(c).replace("*)", "* )")));
        }
        lower_node(&rung.root, "TRUE".to_string(), &mut lw, 1, budget)?;
    }
    let mut note =
        "LD rungs lowered to ST (rung structure and element ids are not kept)".to_string();
    if lw.edges > 0 {
        note.push_str(&format!(
            "; {} edge contact(s) written as level contacts (no R_TRIG / F_TRIG instance)",
            lw.edges
        ));
    }
    if lw.boxes > 0 {
        note.push_str(&format!(
            "; {} box(es) written as calls gated by rung power (EN / ENO not modelled)",
            lw.boxes
        ));
    }
    Ok((lw.st.trim_end().to_string(), Some(note)))
}

fn and(power: &str, term: &str) -> String {
    if power == "TRUE" {
        term.to_string()
    } else {
        format!("{power} AND {term}")
    }
}

/// Emit the statements of `node` fed by `power`; returns the power it passes on.
fn lower_node(
    node: &LdNode,
    power: String,
    lw: &mut Lowering,
    depth: usize,
    budget: &mut FuelBudget,
) -> Result<String, PlcError> {
    budget.check_depth(depth, "export TwinCAT LD node")?;
    budget.consume(1, "export TwinCAT LD node")?;
    Ok(match node {
        LdNode::Series { items } => {
            let mut p = power;
            for item in items {
                p = lower_node(item, p, lw, depth + 1, budget)?;
            }
            p
        }
        LdNode::Parallel { branches } => {
            let mut outs = Vec::with_capacity(branches.len());
            for branch in branches {
                outs.push(lower_node(branch, power.clone(), lw, depth + 1, budget)?);
            }
            match outs.len() {
                0 => power,
                1 => outs.concat(),
                _ => format!("({})", outs.join(" OR ")),
            }
        }
        LdNode::Contact {
            operand,
            contact_kind,
            ..
        } => match contact_kind {
            ContactKind::Normal => and(&power, operand),
            ContactKind::Negated => and(&power, &format!("NOT {operand}")),
            ContactKind::RisingEdge | ContactKind::FallingEdge => {
                lw.edges += 1;
                let edge = if *contact_kind == ContactKind::RisingEdge {
                    "rising"
                } else {
                    "falling"
                };
                lw.st.push_str(&format!(
                    "(* UNSUPPORTED: {edge} edge contact on {operand} written as a level contact *)\n"
                ));
                and(&power, operand)
            }
        },
        LdNode::Coil {
            operand, coil_kind, ..
        } => {
            lw.st.push_str(&match coil_kind {
                CoilKind::Normal => format!("{operand} := {power};\n"),
                CoilKind::Negated => format!("{operand} := NOT ({power});\n"),
                CoilKind::Set => format!("IF {power} THEN\n    {operand} := TRUE;\nEND_IF\n"),
                CoilKind::Reset => format!("IF {power} THEN\n    {operand} := FALSE;\nEND_IF\n"),
            });
            power
        }
        LdNode::Block {
            name,
            instance,
            inputs,
            outputs,
            ..
        } => {
            lw.boxes += 1;
            let args: Vec<String> = inputs
                .iter()
                .map(|p| format!("{} := {}", p.pin, p.operand))
                .chain(
                    outputs
                        .iter()
                        .map(|p| format!("{} => {}", p.pin, p.operand)),
                )
                .collect();
            let call = format!(
                "{}({});",
                instance.as_deref().unwrap_or(name),
                args.join(", ")
            );
            if power == "TRUE" {
                lw.st.push_str(&call);
                lw.st.push('\n');
            } else {
                lw.st
                    .push_str(&format!("IF {power} THEN\n    {call}\nEND_IF\n"));
            }
            power
        }
        LdNode::Empty => power,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn split_body_recovers_importer_layout_or_refuses() {
        let body = "{attribute 'x'}\nFUNCTION_BLOCK FB\nVAR_INPUT\n    a : BOOL; (* END_VAR in a comment *)\nEND_VAR\nVAR s : STRING := 'END_VAR'; END_VAR\nx := a;";
        let Some((decl, st)) = split_body(body) else {
            panic!("importer layout must split");
        };
        assert!(decl.ends_with("'END_VAR'; END_VAR"));
        assert_eq!(st, "x := a;");
        // Header only, empty implementation.
        assert_eq!(split_body("PROGRAM P\n"), Some(("PROGRAM P", "")));
        // No header, unterminated section, or non-importer whitespace: refuse.
        assert_eq!(split_body("x := 1;"), None);
        assert_eq!(split_body("PROGRAM P\nVAR\n  a : INT;"), None);
        assert_eq!(split_body("PROGRAM P\n\n\nx := 1;"), None);
        assert_eq!(split_body(""), None);
    }

    #[test]
    fn identifier_replaces_what_twincat_rejects() {
        assert_eq!(
            identifier("MainProgram.MainRoutine"),
            "MainProgram_MainRoutine"
        );
        assert_eq!(identifier("1st"), "_1st");
        assert_eq!(identifier(""), "_");
        assert_eq!(identifier("FB_Pump"), "FB_Pump");
        assert_eq!(identifier("Pumpe_ä"), "Pumpe__");
    }

    #[test]
    fn base_key_and_line_ids_rank_follow_importer_suffixes() {
        assert_eq!(base_key("GVL_IO#2"), "GVL_IO");
        assert_eq!(base_key("GVL#A"), "GVL#A");
        assert_eq!(base_key("GVL#"), "GVL#");
        assert_eq!(line_ids_rank("twincat:LineIds"), Some(1));
        assert_eq!(line_ids_rank("twincat:LineIds#10"), Some(10));
        assert_eq!(line_ids_rank("twincat:LineIdsX"), None);
        assert_eq!(line_ids_rank("twincat:POU"), None);
    }
}
