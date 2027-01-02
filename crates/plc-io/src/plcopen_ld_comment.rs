//! Rung comments of PLCopen TC6 `<LD>` bodies.
//!
//! A TC6 `<comment>` is not wired to the rung it annotates, so the importer
//! anchors each one to the rung of the next power-flow element in document
//! order. [`crate::plcopen_ld_export`] writes a rung's comment right before the
//! rung's first element, so export → import keeps [`Rung::comment`].

use crate::collect_xml_text;
use plc_ir::{ConversionWarning, Rung};
use roxmltree::Node;
use std::collections::BTreeMap;

/// One non-empty LD `<comment>`, anchored at its document position.
pub(crate) struct LdComment {
    /// Number of LD elements collected before the comment: it belongs to the
    /// rung of the first power-flow element at or after this index.
    pos: usize,
    text: String,
}

impl LdComment {
    /// Read `<comment><content>..</content></comment>` found after `pos`
    /// collected LD elements; several `<xhtml:p>` paragraphs are joined with
    /// newlines. `None` when the comment carries no text.
    pub(crate) fn parse(el: Node<'_, '_>, pos: usize) -> Option<Self> {
        let content = el
            .children()
            .find(|n| n.is_element() && n.tag_name().name() == "content")?;
        let paras: Vec<String> = content
            .descendants()
            .filter(|n| n.is_element() && n.tag_name().name() == "p")
            .map(collect_xml_text)
            .filter(|s| !s.is_empty())
            .collect();
        let text = if paras.is_empty() {
            collect_xml_text(content)
        } else {
            paras.join("\n")
        };
        (!text.is_empty()).then_some(Self { pos, text })
    }
}

/// Attach every comment to the rung of the first power-flow element at or after
/// its document position (`rung_of` maps element order → rung index). Comments
/// after the last power-flow element go to the last rung. Several comments on
/// one rung are joined with newlines; comments of a body without rungs are
/// reported as dropped.
pub(crate) fn attach_ld_comments(
    rungs: &mut [Rung],
    comments: Vec<LdComment>,
    rung_of: &BTreeMap<usize, usize>,
    path: &str,
    warnings: &mut Vec<ConversionWarning>,
) {
    let Some(last) = rungs.len().checked_sub(1) else {
        if !comments.is_empty() {
            warnings.push(ConversionWarning::warn(
                "PLCOPEN_LD_COMMENT_UNATTACHED",
                path,
                format!(
                    "{} LD comment(s) dropped: the body has no rung to attach them to",
                    comments.len()
                ),
            ));
        }
        return;
    };
    for c in comments {
        let target = match rung_of.range(c.pos..).next() {
            Some((_, &rung)) => rung.min(last),
            None => {
                warnings.push(ConversionWarning::info(
                    "PLCOPEN_LD_COMMENT_TRAILING",
                    path,
                    format!("LD comment after the last power-flow element attached to rung {last}"),
                ));
                last
            }
        };
        match &mut rungs[target].comment {
            Some(existing) => {
                existing.push('\n');
                existing.push_str(&c.text);
            }
            slot @ None => *slot = Some(c.text),
        }
    }
}
