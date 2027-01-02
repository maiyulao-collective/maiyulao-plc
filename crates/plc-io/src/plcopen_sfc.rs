//! Lowering of a PLCopen TC6 `<SFC>` body into [`SfcChart`].
//!
//! `step` / `transition` / `actionBlock` become [`SfcChart`] entries;
//! divergences, convergences and `jumpStep`s are traversed to find the source
//! and target steps of each transition, and `inVariable`s feeding a transition
//! `condition` become its condition text. A `<condition negated="true">` is
//! lowered as `NOT (<condition>)` so the inversion survives the IR and every
//! exporter that writes the condition text back.

use crate::collect_xml_text;
use crate::plcopen_graph::{
    child_elem, direct_links, element_text, local_id, non_empty_attr, Link,
};
use plc_ir::{ConversionWarning, SfcChart, SfcStep, SfcTransition};
use roxmltree::Node;
use std::collections::{BTreeMap, BTreeSet};

enum SfcRole {
    Step,
    Transition,
    Jump(String),
    Branch,
    InVar(String),
    ActionBlock,
}

struct SfcIndex {
    roles: BTreeMap<String, SfcRole>,
    links_of: BTreeMap<String, Vec<Link>>,
    consumers: BTreeMap<String, Vec<String>>,
    step_by_name: BTreeMap<String, String>,
}

impl SfcIndex {
    fn upstream_steps(&self, id: &str, seen: &mut BTreeSet<String>, out: &mut Vec<String>) {
        for link in self.links_of.get(id).map(Vec::as_slice).unwrap_or(&[]) {
            if !seen.insert(link.ref_id.clone()) {
                continue;
            }
            match self.roles.get(&link.ref_id) {
                Some(SfcRole::Step) => out.push(link.ref_id.clone()),
                Some(SfcRole::Branch) => self.upstream_steps(&link.ref_id, seen, out),
                _ => {}
            }
        }
    }

    fn downstream_steps(
        &self,
        id: &str,
        seen: &mut BTreeSet<String>,
        out: &mut Vec<String>,
        unresolved_jumps: &mut Vec<String>,
    ) {
        for consumer in self.consumers.get(id).map(Vec::as_slice).unwrap_or(&[]) {
            if !seen.insert(consumer.clone()) {
                continue;
            }
            match self.roles.get(consumer) {
                Some(SfcRole::Step) => out.push(consumer.clone()),
                Some(SfcRole::Jump(target)) => match self.step_by_name.get(target) {
                    Some(step) => out.push(step.clone()),
                    None => unresolved_jumps.push(target.clone()),
                },
                Some(SfcRole::Branch) => {
                    self.downstream_steps(consumer, seen, out, unresolved_jumps);
                }
                _ => {}
            }
        }
    }
}

fn transition_condition(
    el: Node<'_, '_>,
    tid: &str,
    idx: &SfcIndex,
    path: &str,
    warnings: &mut Vec<ConversionWarning>,
) -> String {
    let cond = child_elem(el, "condition");
    // TC6 `<condition negated="true">` inverts whichever form the condition
    // takes (inline body, named reference or wired connection).
    let negated = cond.is_some_and(condition_negated);
    if let Some(expr) = cond.and_then(|c| positive_condition(c, tid, idx, path, warnings)) {
        if !negated {
            return expr;
        }
        warnings.push(ConversionWarning::info(
            "PLCOPEN_SFC_CONDITION_NEGATED",
            path,
            format!(
                "transition localId={tid} condition is negated=\"true\"; lowered as NOT ({expr})"
            ),
        ));
        return format!("NOT ({expr})");
    }
    let negation_note = if negated {
        " (its negated=\"true\" flag has nothing to invert)"
    } else {
        ""
    };
    warnings.push(ConversionWarning::warn(
        "PLCOPEN_SFC_CONDITION_MISSING",
        path,
        format!(
            "transition localId={tid} has no usable condition{negation_note}; lowered as FALSE"
        ),
    ));
    "FALSE".to_string()
}

/// `negated` attribute of a TC6 `<condition>` (`xsd:boolean`, default false).
fn condition_negated(cond: Node<'_, '_>) -> bool {
    matches!(cond.attribute("negated").map(str::trim), Some("true" | "1"))
}

/// Condition expression of a `<condition>` before its `negated` flag is applied.
fn positive_condition(
    cond: Node<'_, '_>,
    tid: &str,
    idx: &SfcIndex,
    path: &str,
    warnings: &mut Vec<ConversionWarning>,
) -> Option<String> {
    if let Some(inline) = child_elem(cond, "inline") {
        let text = collect_xml_text(inline);
        if !text.is_empty() {
            return Some(text);
        }
    }
    if let Some(name) = child_elem(cond, "reference").and_then(|r| non_empty_attr(r, "name")) {
        return Some(name);
    }
    let mut parts = Vec::new();
    for link in direct_links(cond) {
        match idx.roles.get(&link.ref_id) {
            Some(SfcRole::InVar(expr)) if !expr.is_empty() => parts.push(expr.clone()),
            _ => warnings.push(ConversionWarning::warn(
                "PLCOPEN_SFC_CONDITION_UNSUPPORTED",
                path,
                format!(
                    "transition localId={tid} condition wired from localId={} which is not an inVariable",
                    link.ref_id
                ),
            )),
        }
    }
    (!parts.is_empty()).then(|| parts.join(" OR "))
}

fn sfc_action_names(
    block: Node<'_, '_>,
    aid: &str,
    path: &str,
    warnings: &mut Vec<ConversionWarning>,
) -> Vec<String> {
    let mut names = Vec::new();
    let actions = block
        .children()
        .filter(|n| n.is_element() && n.tag_name().name() == "action");
    for (k, action) in actions.enumerate() {
        let qualifier = action.attribute("qualifier").unwrap_or("N").trim();
        let name = if let Some(r) = child_elem(action, "reference") {
            r.attribute("name").unwrap_or("").trim().to_string()
        } else if child_elem(action, "inline").is_some() {
            warnings.push(ConversionWarning::warn(
                "PLCOPEN_SFC_INLINE_ACTION",
                path,
                format!(
                    "inline action #{k} of actionBlock localId={aid} kept by name only; its body is not lowered"
                ),
            ));
            format!("{aid}_inline{k}")
        } else {
            String::new()
        };
        if name.is_empty() {
            warnings.push(ConversionWarning::warn(
                "PLCOPEN_SFC_ACTION_UNNAMED",
                path,
                format!("action #{k} of actionBlock localId={aid} has no reference; skipped"),
            ));
            continue;
        }
        if action.attribute("duration").is_some() || action.attribute("indicator").is_some() {
            warnings.push(ConversionWarning::warn(
                "PLCOPEN_SFC_ACTION_TIMING_DROPPED",
                path,
                format!("duration/indicator of action '{name}' is not kept"),
            ));
        }
        if qualifier.is_empty() || qualifier.eq_ignore_ascii_case("N") {
            names.push(name);
        } else {
            names.push(format!("{qualifier}:{name}"));
        }
    }
    names
}

/// Map a TC6 `<SFC>` body onto [`SfcChart`].
///
/// Action qualifiers other than `N` are kept as a `"<qualifier>:<action>"` prefix.
pub(crate) fn import_sfc(
    sfc: Node<'_, '_>,
    pou_name: &str,
    warnings: &mut Vec<ConversionWarning>,
) -> SfcChart {
    let path = format!("pou:{pou_name}");
    let mut chart = SfcChart::default();
    let mut idx = SfcIndex {
        roles: BTreeMap::new(),
        links_of: BTreeMap::new(),
        consumers: BTreeMap::new(),
        step_by_name: BTreeMap::new(),
    };
    let mut transitions: Vec<(String, Node<'_, '_>)> = Vec::new();
    let mut action_blocks: Vec<(String, Node<'_, '_>)> = Vec::new();
    let mut doc_order: Vec<String> = Vec::new();

    for el in sfc.children().filter(|n| n.is_element()) {
        let tag = el.tag_name().name();
        let role = match tag {
            "step" | "macroStep" => SfcRole::Step,
            "transition" => SfcRole::Transition,
            "jumpStep" => {
                SfcRole::Jump(el.attribute("targetName").unwrap_or("").trim().to_string())
            }
            "selectionDivergence"
            | "selectionConvergence"
            | "simultaneousDivergence"
            | "simultaneousConvergence" => SfcRole::Branch,
            "inVariable" => SfcRole::InVar(element_text(el, "expression")),
            "actionBlock" => SfcRole::ActionBlock,
            other => {
                warnings.push(ConversionWarning::warn(
                    "PLCOPEN_SFC_ELEMENT_SKIPPED",
                    path.as_str(),
                    format!(
                        "SFC element '{other}' (localId={}) is not lowered",
                        el.attribute("localId").unwrap_or("?")
                    ),
                ));
                continue;
            }
        };
        let Some(id) = local_id(el) else {
            warnings.push(ConversionWarning::warn(
                "PLCOPEN_SFC_MISSING_ID",
                path.as_str(),
                format!("SFC element '{tag}' has no localId; skipped"),
            ));
            continue;
        };
        if idx.roles.contains_key(&id) {
            warnings.push(ConversionWarning::warn(
                "PLCOPEN_SFC_DUPLICATE_ID",
                path.as_str(),
                format!("duplicate SFC localId={id} ('{tag}'); later element skipped"),
            ));
            continue;
        }
        idx.links_of.insert(id.clone(), direct_links(el));
        doc_order.push(id.clone());
        match role {
            SfcRole::Step => {
                let name = el
                    .attribute("name")
                    .unwrap_or(id.as_str())
                    .trim()
                    .to_string();
                if tag == "macroStep" {
                    warnings.push(ConversionWarning::warn(
                        "PLCOPEN_SFC_MACRO_STEP_FLATTENED",
                        path.as_str(),
                        format!("macroStep '{name}' lowered as a plain step; its inner body is not kept"),
                    ));
                }
                idx.step_by_name.insert(name.clone(), id.clone());
                chart.steps.push(SfcStep {
                    id: id.clone(),
                    name,
                    initial: el.attribute("initialStep") == Some("true"),
                    actions: Vec::new(),
                });
            }
            SfcRole::Transition => transitions.push((id.clone(), el)),
            SfcRole::ActionBlock => action_blocks.push((id.clone(), el)),
            _ => {}
        }
        idx.roles.insert(id, role);
    }

    // Walk elements in document order so divergence branches (and therefore
    // flattened transition targets) keep their source order instead of the
    // lexical order of their localIds.
    let mut consumers: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for id in &doc_order {
        let Some(links) = idx.links_of.get(id) else {
            continue;
        };
        for link in links {
            if !idx.roles.contains_key(&link.ref_id) {
                warnings.push(ConversionWarning::warn(
                    "PLCOPEN_SFC_DANGLING_REF",
                    path.as_str(),
                    format!(
                        "localId={id} references unknown refLocalId={}; wire ignored",
                        link.ref_id
                    ),
                ));
                continue;
            }
            consumers
                .entry(link.ref_id.clone())
                .or_default()
                .push(id.clone());
        }
    }
    idx.consumers = consumers;

    for (tid, el) in &transitions {
        let mut from = Vec::new();
        idx.upstream_steps(tid, &mut BTreeSet::new(), &mut from);
        let mut to = Vec::new();
        let mut unresolved = Vec::new();
        idx.downstream_steps(tid, &mut BTreeSet::new(), &mut to, &mut unresolved);
        for target in unresolved {
            warnings.push(ConversionWarning::warn(
                "PLCOPEN_SFC_JUMP_UNRESOLVED",
                path.as_str(),
                format!("jumpStep after transition localId={tid} targets unknown step '{target}'"),
            ));
        }
        if from.is_empty() || to.is_empty() {
            warnings.push(ConversionWarning::warn(
                "PLCOPEN_SFC_DANGLING_TRANSITION",
                path.as_str(),
                format!(
                    "transition localId={tid} has no resolvable source or target step; skipped"
                ),
            ));
            continue;
        }
        let condition = transition_condition(*el, tid, &idx, &path, warnings);
        if from.len() > 1 || to.len() > 1 {
            warnings.push(ConversionWarning::warn(
                "PLCOPEN_SFC_SIMULTANEOUS_FLATTENED",
                path.as_str(),
                format!(
                    "transition localId={tid} links {} source and {} target steps; synchronisation flattened into pairwise transitions",
                    from.len(),
                    to.len()
                ),
            ));
        }
        let mut k = 0usize;
        for f in &from {
            for t in &to {
                let id = if k == 0 {
                    tid.clone()
                } else {
                    format!("{tid}.{k}")
                };
                chart.transitions.push(SfcTransition {
                    id,
                    from_step: f.clone(),
                    to_step: t.clone(),
                    condition: condition.clone(),
                });
                k += 1;
            }
        }
    }

    for (aid, el) in &action_blocks {
        let step_id = idx
            .links_of
            .get(aid)
            .and_then(|links| {
                links
                    .iter()
                    .find(|l| matches!(idx.roles.get(&l.ref_id), Some(SfcRole::Step)))
            })
            .map(|l| l.ref_id.clone());
        let Some(step_id) = step_id else {
            warnings.push(ConversionWarning::warn(
                "PLCOPEN_SFC_ACTION_UNATTACHED",
                path.as_str(),
                format!("actionBlock localId={aid} is not connected to a step; skipped"),
            ));
            continue;
        };
        let names = sfc_action_names(*el, aid, &path, warnings);
        if let Some(step) = chart.steps.iter_mut().find(|s| s.id == step_id) {
            step.actions.extend(names);
        }
    }
    chart
}
