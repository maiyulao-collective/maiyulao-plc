//! `L0` retain flags on PLCopen TC6 var lists (Issue #54).
//!
//! The legacy [`plc_ir::Project`] has no retain field: the flags travel next to
//! it in [`plc_ir::proj::ProjExtras`] (`ProjIR::into_parts`). TC6 writes them on
//! the var list, so every exported section is split by retain state. The
//! importer overlay (`load.rs`) reads `retain` / `persistent` / `nonretain` back
//! section by section in document order, so the flags round-trip.

use plc_ir::proj::TagExtras;
use plc_ir::{FieldValue, Tag};

/// One extra var-list attribute (`retain="true"` / `nonretain="true"`).
pub(crate) type RetainAttr = Option<(&'static str, &'static str)>;

/// Var-list attribute of one retain state, in a fixed (deterministic) order.
const STATES: [(FieldValue<bool>, RetainAttr); 3] = [
    (FieldValue::Inherit, None),
    (FieldValue::Explicit(true), Some(("retain", "true"))),
    (FieldValue::Explicit(false), Some(("nonretain", "true"))),
];

/// Retain flag of tag `index` in a parallel extras list; a missing entry stays
/// `Inherit` (never an invented value).
fn retain_at(extras: &[TagExtras], index: usize) -> &FieldValue<bool> {
    const INHERIT: &FieldValue<bool> = &FieldValue::Inherit;
    extras.get(index).map_or(INHERIT, |x| &x.retain)
}

/// Split `(index, tag)` pairs into non-empty `(retain attribute, tags)` groups:
/// inherited first (no attribute, byte-identical to the flag-less export), then
/// `retain="true"`, then `nonretain="true"`; tag order is kept inside a group.
pub(crate) fn split_by_retain<'a>(
    tags: &[(usize, &'a Tag)],
    extras: &[TagExtras],
) -> Vec<(RetainAttr, Vec<&'a Tag>)> {
    STATES
        .iter()
        .filter_map(|(state, attr)| {
            let group: Vec<&Tag> = tags
                .iter()
                .filter(|(i, _)| retain_at(extras, *i) == state)
                .map(|(_, t)| *t)
                .collect();
            (!group.is_empty()).then_some((*attr, group))
        })
        .collect()
}
