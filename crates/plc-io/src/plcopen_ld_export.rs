//! Wired PLCopen TC6 v2.01 `<LD>` exporter.
//!
//! Emits a `<leftPowerRail>`, every contact/coil linked via
//! `<connectionPointIn><connection refLocalId=".."/></connectionPointIn>` and
//! `<connectionPointOut/>`, and a collecting `<rightPowerRail>`. This matches
//! the exact two-terminal multigraph that [`crate::plcopen_graph`] lowers back
//! into `LdNode::Series` / `LdNode::Parallel` without flattening parallel OR
//! branches into series AND.

use crate::plcopen_export::Source;
use crate::xml_out::XmlOut;
use crate::IoError;
use plc_ir::{CoilKind, ContactKind, ConversionWarning, LdNode, Rung};

/// Return `true` when `node` contains at least one contact or coil element.
fn has_wired_elem(node: &LdNode) -> bool {
    match node {
        LdNode::Contact { .. } | LdNode::Coil { .. } => true,
        LdNode::Series { items } => items.iter().any(has_wired_elem),
        LdNode::Parallel { branches } => branches.iter().any(has_wired_elem),
        LdNode::Block { .. } | LdNode::Empty => false,
    }
}

/// Emit all rungs of an `<LD>` body wired between one left and one right power rail.
pub(crate) fn write_ld_rungs(
    out: &mut XmlOut,
    rungs: &[Rung],
    path: &str,
    warnings: &mut Vec<ConversionWarning>,
) -> Result<(), IoError> {
    if !rungs.iter().any(|r| has_wired_elem(&r.root)) {
        // Still collect warnings for any dropped LD blocks.
        for rung in rungs {
            collect_block_warnings(&rung.root, path, warnings);
        }
        return out.empty("LD", &[]);
    }

    out.start("LD", &[])?;
    let left_id: usize = 1;
    let mut next_id: usize = 2;
    let left_id_s = left_id.to_string();
    out.start("leftPowerRail", &[("localId", left_id_s.as_str())])?;
    out.empty("connectionPointOut", &[])?;
    out.end("leftPowerRail")?;

    let left_src = vec![Source {
        local_id: left_id,
        formal: None,
    }];
    let mut right_sources: Vec<Source> = Vec::new();
    for rung in rungs {
        let exits = emit_ld_node(out, &rung.root, &left_src, &mut next_id, path, warnings)?;
        for src in exits {
            if src.local_id != left_id && !right_sources.contains(&src) {
                right_sources.push(src);
            }
        }
    }

    let right_id_s = next_id.to_string();
    out.start("rightPowerRail", &[("localId", right_id_s.as_str())])?;
    out.point_in(&right_sources)?;
    out.end("rightPowerRail")?;
    out.end("LD")
}

fn collect_block_warnings(node: &LdNode, path: &str, warnings: &mut Vec<ConversionWarning>) {
    match node {
        LdNode::Series { items } => {
            for item in items {
                collect_block_warnings(item, path, warnings);
            }
        }
        LdNode::Parallel { branches } => {
            for br in branches {
                collect_block_warnings(br, path, warnings);
            }
        }
        LdNode::Block { id, name, .. } => warnings.push(ConversionWarning::warn(
            "PLCOPEN_EXPORT_LD_BLOCK_DROPPED",
            path,
            format!("LD block '{name}' (id={id}) is not written by the LD exporter"),
        )),
        LdNode::Contact { .. } | LdNode::Coil { .. } | LdNode::Empty => {}
    }
}

fn push_unique(dst: &mut Vec<Source>, items: Vec<Source>) {
    for src in items {
        if !dst.contains(&src) {
            dst.push(src);
        }
    }
}

fn emit_ld_node(
    out: &mut XmlOut,
    node: &LdNode,
    sources: &[Source],
    next_id: &mut usize,
    path: &str,
    warnings: &mut Vec<ConversionWarning>,
) -> Result<Vec<Source>, IoError> {
    match node {
        LdNode::Series { items } => {
            let mut cur = sources.to_vec();
            for item in items {
                cur = emit_ld_node(out, item, &cur, next_id, path, warnings)?;
            }
            Ok(cur)
        }
        LdNode::Parallel { branches } => {
            if branches.is_empty() {
                return Ok(sources.to_vec());
            }
            let mut exits = Vec::new();
            for br in branches {
                let br_exits = emit_ld_node(out, br, sources, next_id, path, warnings)?;
                push_unique(&mut exits, br_exits);
            }
            if exits.is_empty() {
                Ok(sources.to_vec())
            } else {
                Ok(exits)
            }
        }
        LdNode::Contact {
            operand,
            contact_kind,
            ..
        } => {
            let id = *next_id;
            *next_id += 1;
            let id_s = id.to_string();
            let mut attrs = vec![("localId", id_s.as_str())];
            match contact_kind {
                ContactKind::Normal => {}
                ContactKind::Negated => attrs.push(("negated", "true")),
                ContactKind::RisingEdge => attrs.push(("edge", "rising")),
                ContactKind::FallingEdge => attrs.push(("edge", "falling")),
            }
            out.start("contact", &attrs)?;
            out.point_in(sources)?;
            out.empty("connectionPointOut", &[])?;
            out.leaf("variable", &[], operand)?;
            out.end("contact")?;
            Ok(vec![Source {
                local_id: id,
                formal: None,
            }])
        }
        LdNode::Coil {
            operand, coil_kind, ..
        } => {
            let id = *next_id;
            *next_id += 1;
            let id_s = id.to_string();
            let mut attrs = vec![("localId", id_s.as_str())];
            match coil_kind {
                CoilKind::Normal => {}
                CoilKind::Negated => attrs.push(("negated", "true")),
                CoilKind::Set => attrs.push(("storage", "set")),
                CoilKind::Reset => attrs.push(("storage", "reset")),
            }
            out.start("coil", &attrs)?;
            out.point_in(sources)?;
            out.empty("connectionPointOut", &[])?;
            out.leaf("variable", &[], operand)?;
            out.end("coil")?;
            Ok(vec![Source {
                local_id: id,
                formal: None,
            }])
        }
        LdNode::Block { id, name, .. } => {
            warnings.push(ConversionWarning::warn(
                "PLCOPEN_EXPORT_LD_BLOCK_DROPPED",
                path,
                format!("LD block '{name}' (id={id}) is not written by the LD exporter"),
            ));
            Ok(sources.to_vec())
        }
        LdNode::Empty => Ok(sources.to_vec()),
    }
}
