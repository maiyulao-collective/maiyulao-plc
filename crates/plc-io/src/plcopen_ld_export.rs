//! Wired PLCopen TC6 v2.01 `<LD>` exporter.
//!
//! Emits a `<leftPowerRail>`, every contact/coil/block linked via
//! `<connectionPointIn><connection refLocalId=".."/></connectionPointIn>` and
//! `<connectionPointOut/>` (plus `<inVariable>` / `<outVariable>` pin bindings
//! for LD blocks), and a collecting `<rightPowerRail>`. This matches the exact
//! two-terminal multigraph that [`crate::plcopen_graph`] lowers back into
//! `LdNode::Series` / `LdNode::Parallel` without flattening parallel OR
//! branches into series AND or dropping LD blocks.
//!
//! A non-empty [`Rung::comment`] is written as a TC6
//! `<comment localId=".."><content><xhtml:p>..</xhtml:p></content></comment>`
//! immediately before the rung's first element; [`crate::plcopen_graph`]
//! attaches each `<comment>` to the rung of the next power-flow element in
//! document order. A comment on a rung without any contact, coil or block has
//! no element to anchor to and is reported as
//! `PLCOPEN_EXPORT_LD_COMMENT_DROPPED` instead of being dropped silently.

use crate::plcopen_export::Source;
use crate::xml_out::XmlOut;
use crate::IoError;
use plc_ir::{CoilKind, ContactKind, ConversionWarning, LdNode, Rung};

/// Return `true` when `node` contains at least one contact, coil, or block.
fn has_wired_elem(node: &LdNode) -> bool {
    match node {
        LdNode::Contact { .. } | LdNode::Coil { .. } | LdNode::Block { .. } => true,
        LdNode::Series { items } => items.iter().any(has_wired_elem),
        LdNode::Parallel { branches } => branches.iter().any(has_wired_elem),
        LdNode::Empty => false,
    }
}

/// Non-empty comment text of `rung`, if any.
fn rung_comment(rung: &Rung) -> Option<&str> {
    rung.comment.as_deref().filter(|c| !c.trim().is_empty())
}

/// Record a rung comment that cannot be anchored to any `<LD>` element.
fn warn_comment_dropped(rung: &Rung, path: &str, warnings: &mut Vec<ConversionWarning>) {
    if rung_comment(rung).is_some() {
        warnings.push(ConversionWarning::warn(
            "PLCOPEN_EXPORT_LD_COMMENT_DROPPED",
            path,
            format!(
                "comment of rung {} has no contact, coil or block to anchor a <comment> to; not written",
                rung.number
            ),
        ));
    }
}

/// `<comment localId=".."><content><xhtml:p>text</xhtml:p></content></comment>`.
fn write_comment(out: &mut XmlOut, text: &str, next_id: &mut usize) -> Result<(), IoError> {
    let id_s = next_id.to_string();
    *next_id += 1;
    out.start("comment", &[("localId", id_s.as_str())])?;
    out.start("content", &[])?;
    out.leaf("xhtml:p", &[], text)?;
    out.end("content")?;
    out.end("comment")
}

/// Emit all rungs of an `<LD>` body wired between one left and one right power rail.
///
/// Rung comments are written as `<comment>` elements; a comment that cannot be
/// written is reported in `warnings` under `path`.
pub(crate) fn write_ld_rungs(
    out: &mut XmlOut,
    rungs: &[Rung],
    path: &str,
    warnings: &mut Vec<ConversionWarning>,
) -> Result<(), IoError> {
    if !rungs.iter().any(|r| has_wired_elem(&r.root)) {
        for rung in rungs {
            warn_comment_dropped(rung, path, warnings);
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
        if let Some(text) = rung_comment(rung) {
            if has_wired_elem(&rung.root) {
                write_comment(out, text, &mut next_id)?;
            } else {
                warn_comment_dropped(rung, path, warnings);
            }
        }
        let exits = emit_ld_node(out, &rung.root, &left_src, &mut next_id)?;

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
) -> Result<Vec<Source>, IoError> {
    match node {
        LdNode::Series { items } => {
            let mut cur = sources.to_vec();
            for item in items {
                cur = emit_ld_node(out, item, &cur, next_id)?;
            }
            Ok(cur)
        }
        LdNode::Parallel { branches } => {
            if branches.is_empty() {
                return Ok(sources.to_vec());
            }
            let mut exits = Vec::new();
            for br in branches {
                let br_exits = emit_ld_node(out, br, sources, next_id)?;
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
        LdNode::Block {
            name,
            instance,
            inputs,
            outputs,
            ..
        } => {
            // Emit `<inVariable>` elements before `<block>` so pin links resolve
            // cleanly in document order when re-imported by `plcopen_graph`.
            let mut in_ids: Vec<(String, usize)> = Vec::with_capacity(inputs.len());
            for pin in inputs {
                let vid = *next_id;
                *next_id += 1;
                let vid_s = vid.to_string();
                out.start("inVariable", &[("localId", vid_s.as_str())])?;
                out.empty("connectionPointOut", &[])?;
                out.leaf("expression", &[], &pin.operand)?;
                out.end("inVariable")?;
                in_ids.push((pin.pin.clone(), vid));
            }

            let bid = *next_id;
            *next_id += 1;
            let bid_s = bid.to_string();
            let mut attrs = vec![("localId", bid_s.as_str()), ("typeName", name.as_str())];
            if let Some(inst) = instance.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                attrs.push(("instanceName", inst));
            }
            out.start("block", &attrs)?;
            // Power-flow entry stays on the direct `<connectionPointIn>` child so
            // `plcopen_graph` wires it onto the block's left net rather than as a pin.
            out.point_in(sources)?;
            out.start("inputVariables", &[])?;
            for (pin_name, vid) in &in_ids {
                out.start("variable", &[("formalParameter", pin_name.as_str())])?;
                out.point_in(&[Source {
                    local_id: *vid,
                    formal: None,
                }])?;
                out.end("variable")?;
            }
            out.end("inputVariables")?;
            out.empty("inOutVariables", &[])?;
            out.start("outputVariables", &[])?;
            for pin in outputs {
                out.start("variable", &[("formalParameter", pin.pin.as_str())])?;
                out.empty("connectionPointOut", &[])?;
                out.end("variable")?;
            }
            out.end("outputVariables")?;
            out.empty("connectionPointOut", &[])?;
            out.end("block")?;

            for pin in outputs {
                let oid = *next_id;
                *next_id += 1;
                let oid_s = oid.to_string();
                out.start("outVariable", &[("localId", oid_s.as_str())])?;
                out.point_in(&[Source {
                    local_id: bid,
                    formal: Some(pin.pin.clone()),
                }])?;
                out.leaf("expression", &[], &pin.operand)?;
                out.end("outVariable")?;
            }
            Ok(vec![Source {
                local_id: bid,
                formal: None,
            }])
        }
        LdNode::Empty => Ok(sources.to_vec()),
    }
}
