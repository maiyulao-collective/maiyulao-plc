//! `L0` retain flags in the ST exporter (Issue #54).
//!
//! The legacy [`plc_ir::Project`] has no retain field: the flags travel next to
//! it in [`plc_ir::proj::ProjExtras`] (`ProjIR::into_parts`). IEC 61131-3 writes
//! retention on the variable section, so each section is split into a plain and
//! a `RETAIN` part. Sections with no `RETAIN` form (`VAR_IN_OUT`,
//! `VAR_EXTERNAL`, `VAR_TEMP`, `CONSTANT`, every section of a `FUNCTION`) keep a
//! retentive variable in the plain section and report `ST_EXPORT_RETAIN_DROPPED`
//! instead of silently losing the flag.

use plc_ir::proj::TagExtras;
use plc_ir::{ConversionWarning, FieldValue, PouKind, Tag, VarScope};

/// One flag per tag: `true` only for an explicit `retain` (`Inherit` and an
/// explicit `false` both freeze to non-retentive, see `SemTag::retain`).
/// Missing extras (a shorter list) are non-retentive, never invented.
pub(super) fn retain_flags(len: usize, extras: &[TagExtras]) -> Vec<bool> {
    (0..len)
        .map(|i| {
            extras
                .get(i)
                .is_some_and(|x| x.retain == FieldValue::Explicit(true))
        })
        .collect()
}

/// `RETAIN` header of a POU-level section, `None` where IEC 61131-3 has none.
pub(super) fn retain_header(scope: VarScope, kind: PouKind) -> Option<&'static str> {
    if kind == PouKind::Function {
        // A FUNCTION keeps no state between calls.
        return None;
    }
    match scope {
        VarScope::Input => Some("VAR_INPUT RETAIN"),
        VarScope::Output => Some("VAR_OUTPUT RETAIN"),
        VarScope::Local => Some("VAR RETAIN"),
        VarScope::InOut
        | VarScope::Global
        | VarScope::External
        | VarScope::Constant
        | VarScope::Temp => None,
    }
}

/// Split `(tag, retain)` pairs of one section into `(plain, retained)`.
///
/// With `retain_section == None` every retentive tag stays in the plain list and
/// an `ST_EXPORT_RETAIN_DROPPED` warning names the `section` that cannot carry it.
pub(super) fn split_retained<'a>(
    tags: &[(&'a Tag, bool)],
    retain_section: Option<&str>,
    section: &str,
    path: &str,
    warnings: &mut Vec<ConversionWarning>,
) -> (Vec<&'a Tag>, Vec<&'a Tag>) {
    let mut plain = Vec::new();
    let mut retained = Vec::new();
    for &(tag, retain) in tags {
        match (retain, retain_section) {
            (true, Some(_)) => retained.push(tag),
            (true, None) => {
                warnings.push(ConversionWarning::warn(
                    "ST_EXPORT_RETAIN_DROPPED",
                    format!("{path}/{}", tag.name),
                    format!(
                        "RETAIN cannot be expressed on a {section} variable; exported without retention"
                    ),
                ));
                plain.push(tag);
            }
            (false, _) => plain.push(tag),
        }
    }
    (plain, retained)
}
