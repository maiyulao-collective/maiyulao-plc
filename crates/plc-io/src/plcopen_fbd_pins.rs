//! Block output pins that a PLCopen TC6 FBD body leaves implicit.
//!
//! A TC6 `<connection refLocalId=…>` that reads a block may omit
//! `formalParameter`; the IR's counterpart is an `FbdEdge` whose `from_pin` is
//! `None`.
//!
//! * **Import** ([`FbdRedirects`]): readers of a negated output are pointed at
//!   the inverter that replaces it, and a reader of a block that declares
//!   exactly one (non-negated) output gets that pin's name, so the IR keeps it.
//! * **Export** ([`resolve_unnamed_outputs`]): TC6 needs every output declared
//!   in `outputVariables` and named on each reading `connection`. An edge with
//!   no pin reuses its block's only named, non-negated output, or falls back to
//!   [`FBD_DEFAULT_OUTPUT`]; the pin is inferred either way, so it is reported
//!   as `PLCOPEN_EXPORT_FBD_PIN_UNNAMED`.

use plc_ir::{ConversionWarning, FbdNodeKind};
use std::collections::{BTreeMap, BTreeSet};

/// Where readers of one element output are redirected on import.
#[derive(Default)]
pub(crate) struct FbdRedirects {
    /// `(block id, output pin)` → inverter id.
    pub(crate) pins: BTreeMap<(String, String), String>,
    /// Block id → inverter id when the block has exactly one (negated) output,
    /// for connections that omit `formalParameter`.
    pub(crate) single_output: BTreeMap<String, String>,
    /// Block id → its output pin when the block declares exactly one
    /// (non-negated) output, for connections that omit `formalParameter`.
    pub(crate) single_pin: BTreeMap<String, String>,
    /// `inVariable` id → inverter id.
    pub(crate) variables: BTreeMap<String, String>,
}

impl FbdRedirects {
    /// Point readers of a negated output at the inverter that replaces it, and
    /// name the pin a `formalParameter`-less connection reads when its block
    /// declares exactly one output.
    pub(crate) fn redirect(
        &self,
        from_node: String,
        from_pin: Option<String>,
    ) -> (String, Option<String>) {
        let from_pin = from_pin.or_else(|| self.single_pin.get(&from_node).cloned());
        let target = match &from_pin {
            Some(pin) => self.pins.get(&(from_node.clone(), pin.clone())),
            None => self
                .single_output
                .get(&from_node)
                .or_else(|| self.variables.get(&from_node)),
        };
        match target {
            Some(not_id) => (not_id.clone(), Some("OUT".to_string())),
            None => (from_node, from_pin),
        }
    }
}

/// Output pin written for a block edge whose IR `from_pin` is missing and
/// whose block names no other (non-negated) output.
pub(crate) const FBD_DEFAULT_OUTPUT: &str = "OUT";

/// `pin` when it names something (blank counts as missing).
pub(crate) fn named_pin(pin: Option<&str>) -> Option<&str> {
    pin.map(str::trim).filter(|p| !p.is_empty())
}

/// Output pin for every block with edges `(from, from_pin, to)` leaving it
/// without a pin name, reporting one warning per such block.
///
/// Only edges the FBD writer keeps count: a block feeding a block or an
/// `outVariable` (the consumers that have a `connectionPointIn`).
pub(crate) fn resolve_unnamed_outputs<'a>(
    edges: impl IntoIterator<Item = (&'a str, Option<&'a str>, &'a str)>,
    kind_of: &BTreeMap<&str, FbdNodeKind>,
    negated_out: &BTreeSet<(String, String)>,
    path: &str,
    warnings: &mut Vec<ConversionWarning>,
) -> BTreeMap<String, String> {
    let mut named: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    let mut unnamed: BTreeMap<&str, usize> = BTreeMap::new();
    for (from, from_pin, to) in edges {
        let kept = kind_of.get(from) == Some(&FbdNodeKind::Block)
            && matches!(
                kind_of.get(to),
                Some(FbdNodeKind::Block | FbdNodeKind::VariableWrite)
            );
        if !kept {
            continue;
        }
        match named_pin(from_pin) {
            Some(pin) if negated_out.contains(&(from.to_string(), pin.to_string())) => {}
            Some(pin) => {
                let pins = named.entry(from).or_default();
                if !pins.contains(&pin) {
                    pins.push(pin);
                }
            }
            None => *unnamed.entry(from).or_default() += 1,
        }
    }
    let mut resolved = BTreeMap::new();
    for (block, count) in unnamed {
        let pin = match named.get(block).map(Vec::as_slice) {
            Some([only]) => *only,
            _ => FBD_DEFAULT_OUTPUT,
        };
        warnings.push(ConversionWarning::warn(
            "PLCOPEN_EXPORT_FBD_PIN_UNNAMED",
            path,
            format!(
                "{count} edge(s) out of block id={block} carry no pin name; written from output '{pin}' with formalParameter=\"{pin}\""
            ),
        ));
        resolved.insert(block.to_string(), pin.to_string());
    }
    resolved
}
