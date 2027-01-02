//! Rockwell Studio 5000 **L5X** exporter.
//!
//! * `RSLogix5000Content` / `Controller` attributes, the controller sections the
//!   importer bags (`DataTypes`, `Modules`, `AddOnInstructionDefinitions`,
//!   `Tasks`, …) and every tag's `l5x:Tag` slot (`TagType`, `Radix`,
//!   `ExternalAccess`, `Data`, …) come back verbatim from the
//!   [`UnknownAttrBag`](plc_ir::UnknownAttrBag); controller sections follow the
//!   Studio 5000 schema order around `Tags` / `Programs`;
//! * POUs named `Program.Routine` are grouped into `<Program>`s (other names
//!   become `Name.MainRoutine`); the first routine's variables are the
//!   program-scoped `Tags`; `l5x:Program` / `l5x:Routine` slots restore their
//!   attributes;
//! * LD rungs become RLL neutral text (`XIC` / `XIO`, `OTE` / `OTL` / `OTU`,
//!   `[a,b]` branches, boxes with positional operands, the imported Logix
//!   one-shot block as `ONS(storage)`); IEC edge contacts have no RLL
//!   equivalent and are written as level `XIC` with a POU note; ST bodies become
//!   numbered `STContent` lines; all text goes into CDATA (split at `]]>`);
//! * empty elements are always expanded (`<Tag ...></Tag>`) because the pinned
//!   `l5x` validator counts `<a/>` as an unclosed nesting level.
//!
//! Not written (reported through the ledger by the re-import comparison): user
//! data types from the IR, FBD / SFC / IL routines, addresses and initial values.

use super::{finish, write_raw, xml_err, VendorExport, VendorFormat};
use crate::xml_out::XmlOut;
use plc_ir::{
    CoilKind, ContactKind, FuelBudget, LdNode, PlcError, PouBody, ProjIR, ProjPou, ProjTag, RawNode,
};

/// Controller sections written before `Tags` (Studio 5000 schema order).
const BEFORE_TAGS: &[&str] = &[
    "RedundancyInfo",
    "Security",
    "SafetyInfo",
    "DataTypes",
    "Modules",
    "AddOnInstructionDefinitions",
];
/// Controller sections written after `Programs`, in this order; others follow by name.
const AFTER_PROGRAMS: &[&str] = &[
    "Tasks",
    "ParameterConnections",
    "CommPorts",
    "CST",
    "WallClockTime",
    "Trends",
    "DataLogs",
    "TimeSynchronize",
    "EthernetPorts",
];
/// Timer / counter instructions written with their full three operands.
const THREE_OPERANDS: &[&str] = &["TON", "TOF", "RTO", "CTU", "CTD"];

type Res = Result<(), PlcError>;
/// `(routine name, POU)` of one program.
type Routine<'a> = (&'a str, &'a ProjPou);

/// Export `ir` as Studio 5000 L5X (see the module docs).
pub fn export_l5x(ir: &ProjIR, budget: &mut FuelBudget) -> Result<VendorExport, PlcError> {
    budget.consume(1, "export_l5x")?;
    let mut out = XmlOut::new().expand_empty(true);
    out.decl("UTF-8", Some("yes")).map_err(xml_err)?;
    let mut root: Vec<(String, String)> = match ir.extensions.get("l5x:RSLogix5000Content") {
        Some(node) => node.attrs.clone().into_iter().collect(),
        None => [
            ("SchemaRevision", "1.0"),
            ("SoftwareRevision", "32.00"),
            ("TargetName", ir.name.as_str()),
            ("TargetType", "Controller"),
            ("ContainsContext", "false"),
        ]
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect(),
    };
    root.sort();
    out.start("RSLogix5000Content", &pairs(&root))
        .map_err(xml_err)?;
    let mut ctrl = vec![("Name".to_string(), ir.name.clone())];
    if let Some(node) = ir.extensions.get("l5x:Controller") {
        ctrl.extend(
            node.attrs
                .iter()
                .filter(|(k, _)| *k != "Name")
                .map(|(k, v)| (k.clone(), v.clone())),
        );
    }
    out.start("Controller", &pairs(&ctrl)).map_err(xml_err)?;

    let mut sections: Vec<(usize, &str, &RawNode)> = ir
        .extensions
        .0
        .iter()
        .filter_map(|(k, n)| k.strip_prefix("l5x:Controller/").map(|s| (s, n)))
        .map(|(key, n)| (section_rank(&n.name), key, n))
        .collect();
    sections.sort_by(|a, b| (a.0, a.1).cmp(&(b.0, b.1)));
    for (_, _, node) in sections.iter().filter(|s| s.0 < BEFORE_TAGS.len()) {
        write_raw(&mut out, node, true, 2, budget)?;
    }
    write_tags(&mut out, &ir.global_tags, budget)?;

    // Programs in first-appearance order, routines in POU order.
    let mut programs: Vec<(&str, Vec<Routine<'_>>)> = Vec::new();
    let mut names: Vec<Option<String>> = vec![None; ir.pous.len()];
    let mut notes: Vec<Option<String>> = vec![None; ir.pous.len()];
    for (i, pou) in ir.pous.iter().enumerate() {
        budget.consume(1, "export L5X routine")?;
        if !matches!(pou.body, PouBody::Ladder(_) | PouBody::StructuredText(_)) {
            continue;
        }
        let (prog, routine) = pou
            .name
            .split_once('.')
            .unwrap_or((pou.name.as_str(), "MainRoutine"));
        names[i] = Some(format!("{prog}.{routine}"));
        if let PouBody::Ladder(rungs) = &pou.body {
            let mut edges = 0;
            for rung in rungs {
                edges += edge_contacts(&rung.root, 1, budget)?;
            }
            if edges > 0 {
                notes[i] = Some(format!(
                    "{edges} IEC edge contact(s) (XICP / XICN) written as level XIC: RLL has no operand-edge contact (ONS one-shots the rung-condition-in and writes its operand)"
                ));
            }
        }
        match programs.iter_mut().find(|(p, _)| *p == prog) {
            Some((_, list)) => list.push((routine, pou)),
            None => programs.push((prog, vec![(routine, pou)])),
        }
    }
    out.start("Programs", &[]).map_err(xml_err)?;
    for (prog, routines) in &programs {
        write_program(&mut out, prog, routines, budget)?;
    }
    out.end("Programs").map_err(xml_err)?;

    for (_, _, node) in sections.iter().filter(|s| s.0 >= BEFORE_TAGS.len()) {
        write_raw(&mut out, node, true, 2, budget)?;
    }
    out.end("Controller").map_err(xml_err)?;
    out.end("RSLogix5000Content").map_err(xml_err)?;
    finish(VendorFormat::L5x, ir, out, &names, &notes, budget)
}

/// IEC edge contacts (`XICP` / `XICN`) of an LD tree, which RLL can only write
/// as level `XIC` contacts.
fn edge_contacts(node: &LdNode, depth: usize, budget: &mut FuelBudget) -> Result<usize, PlcError> {
    budget.check_depth(depth, "export RLL rung")?;
    Ok(match node {
        LdNode::Series { items } => {
            let mut n = 0;
            for item in items {
                n += edge_contacts(item, depth + 1, budget)?;
            }
            n
        }
        LdNode::Parallel { branches } => {
            let mut n = 0;
            for branch in branches {
                n += edge_contacts(branch, depth + 1, budget)?;
            }
            n
        }
        LdNode::Contact {
            contact_kind: ContactKind::RisingEdge | ContactKind::FallingEdge,
            ..
        } => 1,
        LdNode::Contact { .. } | LdNode::Coil { .. } | LdNode::Block { .. } | LdNode::Empty => 0,
    })
}

fn pairs(list: &[(String, String)]) -> Vec<(&str, &str)> {
    list.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect()
}

fn section_rank(name: &str) -> usize {
    let after = |n: &str| AFTER_PROGRAMS.iter().position(|s| *s == n);
    match BEFORE_TAGS.iter().position(|s| *s == name) {
        Some(i) => i,
        None => BEFORE_TAGS.len() + after(name).unwrap_or(AFTER_PROGRAMS.len()),
    }
}

/// `<Tags>` with one `<Tag>` per entry; bagged attributes / children restored.
fn write_tags(out: &mut XmlOut, tags: &[ProjTag], budget: &mut FuelBudget) -> Res {
    out.start("Tags", &[]).map_err(xml_err)?;
    for tag in tags {
        budget.consume(1, "export L5X tag")?;
        let bag = tag.extensions.get("l5x:Tag");
        let mut attrs = vec![("Name".to_string(), tag.name.clone())];
        // A tag the importer could not type (e.g. an alias of an I/O member)
        // had no `DataType` in the source: never invent an empty one.
        if !tag.data_type.is_empty() {
            attrs.push(("DataType".to_string(), tag.data_type.clone()));
        }
        if let Some(b) = bag {
            attrs.extend(
                b.attrs
                    .iter()
                    .filter(|(k, _)| *k != "Name" && *k != "DataType")
                    .map(|(k, v)| (k.clone(), v.clone())),
            );
        }
        let children = bag.map(|b| b.children.as_slice()).unwrap_or_default();
        let comment = tag.comment.as_explicit();
        if comment.is_none() && children.is_empty() {
            out.empty("Tag", &pairs(&attrs)).map_err(xml_err)?;
            continue;
        }
        out.start("Tag", &pairs(&attrs)).map_err(xml_err)?;
        if let Some(text) = comment {
            out.cdata_leaf("Description", &[], text).map_err(xml_err)?;
        }
        for child in children {
            write_raw(out, child, true, 3, budget)?;
        }
        out.end("Tag").map_err(xml_err)?;
    }
    out.end("Tags").map_err(xml_err)
}

fn write_program(
    out: &mut XmlOut,
    prog: &str,
    routines: &[Routine<'_>],
    budget: &mut FuelBudget,
) -> Res {
    let Some((_, first)) = routines.first() else {
        return Ok(());
    };
    let mut attrs = vec![("Name".to_string(), prog.to_string())];
    if let Some(b) = first.extensions.get("l5x:Program") {
        attrs.extend(
            b.attrs
                .iter()
                .filter(|(k, _)| *k != "Name")
                .map(|(k, v)| (k.clone(), v.clone())),
        );
    }
    out.start("Program", &pairs(&attrs)).map_err(xml_err)?;
    if !first.variables.is_empty() {
        write_tags(out, &first.variables, budget)?;
    }
    out.start("Routines", &[]).map_err(xml_err)?;
    for (routine, pou) in routines {
        let kind = match pou.body {
            PouBody::Ladder(_) => "RLL",
            _ => "ST",
        };
        let mut attrs = vec![
            ("Name".to_string(), routine.to_string()),
            ("Type".to_string(), kind.to_string()),
        ];
        if let Some(b) = pou.extensions.get("l5x:Routine") {
            attrs.extend(
                b.attrs
                    .iter()
                    .filter(|(k, _)| *k != "Name" && *k != "Type")
                    .map(|(k, v)| (k.clone(), v.clone())),
            );
        }
        out.start("Routine", &pairs(&attrs)).map_err(xml_err)?;
        match &pou.body {
            PouBody::Ladder(rungs) => {
                out.start("RLLContent", &[]).map_err(xml_err)?;
                for rung in rungs {
                    let mut text = String::new();
                    rll_text(&rung.root, &mut text, 1, budget)?;
                    text.push(';');
                    let number = rung.number.to_string();
                    out.start("Rung", &[("Number", &number), ("Type", "N")])
                        .map_err(xml_err)?;
                    if let Some(comment) = &rung.comment {
                        out.cdata_leaf("Comment", &[], comment).map_err(xml_err)?;
                    }
                    out.cdata_leaf("Text", &[], &text).map_err(xml_err)?;
                    out.end("Rung").map_err(xml_err)?;
                }
                out.end("RLLContent").map_err(xml_err)?;
            }
            PouBody::StructuredText(src) => {
                out.start("STContent", &[]).map_err(xml_err)?;
                for (n, line) in src.lines().enumerate() {
                    budget.consume(1, "export L5X ST line")?;
                    let number = n.to_string();
                    out.cdata_leaf("Line", &[("Number", &number)], line)
                        .map_err(xml_err)?;
                }
                out.end("STContent").map_err(xml_err)?;
            }
            _ => {}
        }
        out.end("Routine").map_err(xml_err)?;
    }
    out.end("Routines").map_err(xml_err)?;
    out.end("Program").map_err(xml_err)
}

/// RLL neutral text of an LD tree (without the closing `;`).
fn rll_text(node: &LdNode, out: &mut String, depth: usize, budget: &mut FuelBudget) -> Res {
    budget.check_depth(depth, "export RLL rung")?;
    budget.consume(1, "export RLL element")?;
    let (mnemonic, operands): (&str, Vec<&str>) = match node {
        LdNode::Series { items } => {
            for item in items {
                rll_text(item, out, depth + 1, budget)?;
            }
            return Ok(());
        }
        LdNode::Parallel { branches } => {
            out.push('[');
            for (i, branch) in branches.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                rll_text(branch, out, depth + 1, budget)?;
            }
            out.push(']');
            return Ok(());
        }
        LdNode::Empty => return Ok(()),
        LdNode::Contact {
            operand,
            contact_kind,
            ..
        } => {
            // RLL has no contact that samples its operand's edge: `ONS(X)`
            // one-shots the rung-condition-in and writes `X` as its storage
            // bit, so an IEC edge contact is written as a level `XIC` and
            // reported through the POU note (see `edge_contacts`).
            let m = match contact_kind {
                ContactKind::Normal | ContactKind::RisingEdge | ContactKind::FallingEdge => "XIC",
                ContactKind::Negated => "XIO",
            };
            (m, vec![operand.as_str()])
        }
        LdNode::Coil {
            operand, coil_kind, ..
        } => {
            let m = match coil_kind {
                CoilKind::Normal | CoilKind::Negated => "OTE",
                CoilKind::Set => "OTL",
                CoilKind::Reset => "OTU",
            };
            (m, vec![operand.as_str()])
        }
        LdNode::Block {
            name,
            instance,
            inputs,
            outputs,
            ..
        } => (
            name.as_str(),
            block_operands(name, instance, inputs, outputs),
        ),
    };
    out.push_str(mnemonic);
    out.push('(');
    out.push_str(&operands.join(","));
    out.push(')');
    Ok(())
}

/// Positional `IN<n>` pins (as the L5X importer produces them) keep their
/// slots, gaps become `?`; other boxes list instance, inputs, then outputs.
fn block_operands<'a>(
    name: &str,
    instance: &'a Option<String>,
    inputs: &'a [plc_ir::PinBinding],
    outputs: &'a [plc_ir::PinBinding],
) -> Vec<&'a str> {
    let positional: Option<Vec<(usize, &str)>> = inputs
        .iter()
        .map(|b| {
            b.pin
                .strip_prefix("IN")
                .and_then(|n| n.parse::<usize>().ok())
                .map(|n| (n, b.operand.as_str()))
        })
        .collect();
    match positional {
        // Bounded: a hostile `IN<n>` index must not size the operand list.
        Some(slots)
            if instance.is_none() && outputs.is_empty() && slots.iter().all(|(n, _)| *n < 64) =>
        {
            let mut len = slots.iter().map(|(n, _)| n + 1).max().unwrap_or(0);
            if THREE_OPERANDS.contains(&name.to_ascii_uppercase().as_str()) {
                len = len.max(3);
            }
            let mut ops = vec!["?"; len];
            for (n, op) in slots {
                if let Some(slot) = ops.get_mut(n) {
                    *slot = op;
                }
            }
            ops
        }
        _ => instance
            .iter()
            .map(String::as_str)
            .chain(inputs.iter().chain(outputs).map(|b| b.operand.as_str()))
            .collect(),
    }
}
