//! Lowering of PLCopen TC6 graphical bodies (`<LD>`, `<FBD>`, `<SFC>`) into the
//! neutral IR by following `localId` and `connectionPointIn/connection/@refLocalId`.
//!
//! * **LD**: every power-flow element (contact / coil / block) is an edge between
//!   two electrical nets. Wires that join on one `connectionPointIn` (parallel
//!   join) or fan out from one output are merged into a single net with a
//!   union-find. The resulting two-terminal multigraph (left rail → right rail)
//!   is reduced with the classic series/parallel rules into
//!   [`LdNode::Series`] / [`LdNode::Parallel`]. Networks that cannot be reduced
//!   (bridges, feedback cycles) or carry dangling wires are kept, in document
//!   order, with an explicit [`ConversionWarning`]. Each `<comment>` becomes the
//!   [`Rung::comment`] of the rung holding the next power-flow element in
//!   document order.

//! * **FBD**: `block` / `inVariable` / `outVariable` / `inOutVariable` become
//!   [`FbdNode`]s and every resolved connection becomes an [`FbdEdge`];
//!   `connector` / `continuation` pairs are collapsed into direct edges.
//! * **SFC**: `step` / `transition` / `actionBlock` become [`SfcChart`] entries;
//!   divergences, convergences and `jumpStep`s are traversed to find the
//!   source and target steps of each transition, and `inVariable`s feeding a
//!   transition `condition` become its condition text.

use crate::collect_xml_text;
use crate::plcopen_ld_comment::{attach_ld_comments, LdComment};
pub(crate) use crate::union_find::UnionFind;
use plc_ir::{
    base_tag_name, CoilKind, ContactKind, ConversionWarning, FbdEdge, FbdGraph, FbdNode,
    FbdNodeKind, LdNode, PinBinding, Rung, SfcChart, SfcStep, SfcTransition,
};
use roxmltree::Node;
use std::collections::{BTreeMap, BTreeSet};

/// One `<connection>` inside a `<connectionPointIn>`.
#[derive(Debug, Clone)]
struct Link {
    ref_id: String,
    formal: Option<String>,
}

fn child_elem<'a, 'input>(node: Node<'a, 'input>, name: &str) -> Option<Node<'a, 'input>> {
    node.children()
        .find(|n| n.is_element() && n.tag_name().name() == name)
}

fn local_id(el: Node<'_, '_>) -> Option<String> {
    el.attribute("localId")
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
}

fn element_text(el: Node<'_, '_>, child: &str) -> String {
    child_elem(el, child)
        .map(collect_xml_text)
        .unwrap_or_default()
}

fn point_links(point_in: Node<'_, '_>) -> Vec<Link> {
    point_in
        .children()
        .filter(|n| n.is_element() && n.tag_name().name() == "connection")
        .filter_map(|c| {
            c.attribute("refLocalId").map(|r| Link {
                ref_id: r.trim().to_string(),
                formal: c
                    .attribute("formalParameter")
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(ToOwned::to_owned),
            })
        })
        .collect()
}

/// Links of every direct `connectionPointIn` child of `el`.
fn direct_links(el: Node<'_, '_>) -> Vec<Link> {
    el.children()
        .filter(|n| n.is_element() && n.tag_name().name() == "connectionPointIn")
        .flat_map(point_links)
        .collect()
}

/// One `inputVariables/variable` pin of a block.
struct BlockPin {
    pin: String,
    negated: bool,
    links: Vec<Link>,
}

fn block_inputs(block: Node<'_, '_>) -> Vec<BlockPin> {
    let Some(section) = child_elem(block, "inputVariables") else {
        return Vec::new();
    };
    section
        .children()
        .filter(|n| n.is_element() && n.tag_name().name() == "variable")
        .enumerate()
        .map(|(idx, v)| BlockPin {
            pin: v
                .attribute("formalParameter")
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned)
                .unwrap_or_else(|| format!("IN{idx}")),
            negated: v.attribute("negated") == Some("true"),
            links: direct_links(v),
        })
        .collect()
}

// ---------------------------------------------------------------------------
// LD
// ---------------------------------------------------------------------------

enum LdRole {
    LeftRail,
    RightRail,
    Power(LdNode),
    InVar(String),
    OutVar(String),
}

struct LdElem {
    id: String,
    role: LdRole,
    /// `(target pin, link)` for every incoming connection.
    inputs: Vec<(Option<String>, Link)>,
}

/// A power-flow element placed between two nets.
pub(crate) struct LdEdge {
    pub(crate) from: usize,
    pub(crate) to: usize,
    pub(crate) node: LdNode,
    pub(crate) order: usize,
}

fn contact_kind_of(el: Node<'_, '_>) -> ContactKind {
    let negated = el.attribute("negated") == Some("true");
    match (negated, el.attribute("edge").unwrap_or("none")) {
        (_, "rising") => ContactKind::RisingEdge,
        (_, "falling") => ContactKind::FallingEdge,
        (true, _) => ContactKind::Negated,
        _ => ContactKind::Normal,
    }
}

fn coil_kind_of(el: Node<'_, '_>) -> CoilKind {
    let negated = el.attribute("negated") == Some("true");
    match (negated, el.attribute("storage").unwrap_or("none")) {
        (_, "set") => CoilKind::Set,
        (_, "reset") => CoilKind::Reset,
        (true, _) => CoilKind::Negated,
        _ => CoilKind::Normal,
    }
}

fn non_empty_attr(el: Node<'_, '_>, name: &str) -> Option<String> {
    el.attribute(name)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
}

/// Collect LD elements (and rung comments) in document order, warning on
/// everything not lowered.
fn collect_ld_elements(
    ld: Node<'_, '_>,
    path: &str,
    warnings: &mut Vec<ConversionWarning>,
) -> (Vec<LdElem>, BTreeMap<String, usize>, Vec<LdComment>) {
    let mut elems: Vec<LdElem> = Vec::new();
    let mut index: BTreeMap<String, usize> = BTreeMap::new();
    let mut comments: Vec<LdComment> = Vec::new();
    for el in ld.children().filter(|n| n.is_element()) {
        let tag = el.tag_name().name();
        if tag == "comment" {
            comments.extend(LdComment::parse(el, elems.len()));
            continue;
        }
        if !matches!(
            tag,
            "leftPowerRail"
                | "rightPowerRail"
                | "contact"
                | "coil"
                | "block"
                | "inVariable"
                | "outVariable"
        ) {
            warnings.push(ConversionWarning::warn(
                "PLCOPEN_LD_ELEMENT_SKIPPED",
                path,
                format!(
                    "LD element '{tag}' (localId={}) is not lowered into the rung tree",
                    el.attribute("localId").unwrap_or("?")
                ),
            ));
            continue;
        }
        let Some(id) = local_id(el) else {
            warnings.push(ConversionWarning::warn(
                "PLCOPEN_LD_MISSING_ID",
                path,
                format!("LD element '{tag}' has no localId and cannot be wired; skipped"),
            ));
            continue;
        };
        if index.contains_key(&id) {
            warnings.push(ConversionWarning::warn(
                "PLCOPEN_LD_DUPLICATE_ID",
                path,
                format!("duplicate LD localId={id} ('{tag}'); later element skipped"),
            ));
            continue;
        }
        let mut inputs: Vec<(Option<String>, Link)> =
            direct_links(el).into_iter().map(|l| (None, l)).collect();
        let role = match tag {
            "leftPowerRail" => LdRole::LeftRail,
            "rightPowerRail" => LdRole::RightRail,
            "contact" => LdRole::Power(LdNode::Contact {
                id: id.clone(),
                operand: element_text(el, "variable"),
                contact_kind: contact_kind_of(el),
            }),
            "coil" => {
                if matches!(el.attribute("edge"), Some("rising" | "falling")) {
                    warnings.push(ConversionWarning::warn(
                        "PLCOPEN_LD_COIL_EDGE_DROPPED",
                        path,
                        format!("edge-triggered coil localId={id} lowered as a plain coil"),
                    ));
                }
                LdRole::Power(LdNode::Coil {
                    id: id.clone(),
                    operand: element_text(el, "variable"),
                    coil_kind: coil_kind_of(el),
                })
            }
            "block" => {
                for pin in block_inputs(el) {
                    if pin.negated {
                        warnings.push(ConversionWarning::warn(
                            "PLCOPEN_LD_NEGATION_DROPPED",
                            path,
                            format!(
                                "negated input pin '{}' on block localId={id} has no IR equivalent",
                                pin.pin
                            ),
                        ));
                    }
                    for link in pin.links {
                        inputs.push((Some(pin.pin.clone()), link));
                    }
                }
                LdRole::Power(LdNode::Block {
                    id: id.clone(),
                    name: el
                        .attribute("typeName")
                        .unwrap_or("BLOCK")
                        .trim()
                        .to_string(),
                    instance: non_empty_attr(el, "instanceName"),
                    inputs: Vec::new(),
                    outputs: Vec::new(),
                })
            }
            "inVariable" => LdRole::InVar(element_text(el, "expression")),
            _ => LdRole::OutVar(element_text(el, "expression")),
        };
        index.insert(id.clone(), elems.len());
        elems.push(LdElem { id, role, inputs });
    }
    (elems, index, comments)
}

/// Reduce a TC6 `<LD>` connection graph into structured rungs.
pub(crate) fn import_ld(
    ld: Node<'_, '_>,
    pou_name: &str,
    warnings: &mut Vec<ConversionWarning>,
) -> Vec<Rung> {
    let path = format!("pou:{pou_name}");
    let (elems, index, comments) = collect_ld_elements(ld, &path, warnings);

    if !elems.iter().any(|e| matches!(e.role, LdRole::Power(_))) {
        attach_ld_comments(&mut [], comments, &BTreeMap::new(), &path, warnings);
        return Vec::new();
    }

    if elems.iter().all(|e| e.inputs.is_empty()) {
        let vars = elems
            .iter()
            .filter(|e| matches!(e.role, LdRole::InVar(_) | LdRole::OutVar(_)))
            .count();
        warnings.push(ConversionWarning::info(
            "PLCOPEN_LD_NO_WIRES",
            path.as_str(),
            format!(
                "LD body carries no connectionPointIn links; elements kept in document order as one series rung ({vars} unwired variable element(s) dropped)"
            ),
        ));
        let rung_of: BTreeMap<usize, usize> = elems
            .iter()
            .enumerate()
            .filter(|(_, e)| matches!(e.role, LdRole::Power(_)))
            .map(|(x, _)| (x, 0))
            .collect();
        let items = elems
            .into_iter()
            .filter_map(|e| match e.role {
                LdRole::Power(node) => Some(node),
                _ => None,
            })
            .collect();
        let mut rungs = vec![Rung {
            number: 0,
            comment: None,
            root: LdNode::Series { items },
            raw_text: None,
        }];
        attach_ld_comments(&mut rungs, comments, &rung_of, &path, warnings);
        return rungs;
    }

    // Slots: [0, n) = output net of element i, [n, 2n) = input net of element i,
    // 2n = left rail, 2n + 1 = right rail.
    let n = elems.len();
    let v_left = 2 * n;
    let v_right = 2 * n + 1;
    let mut uf = UnionFind::new(2 * n + 2);
    let mut has_consumer = vec![false; n];
    let mut has_source = vec![false; n];
    let mut extra_inputs: Vec<Vec<PinBinding>> = vec![Vec::new(); n];
    let mut extra_outputs: Vec<Vec<PinBinding>> = vec![Vec::new(); n];

    for (x, elem) in elems.iter().enumerate() {
        match elem.role {
            LdRole::LeftRail => uf.union(x, v_left),
            LdRole::RightRail => uf.union(n + x, v_right),
            _ => {}
        }
        let is_power_sink = matches!(elem.role, LdRole::Power(_) | LdRole::RightRail);
        for (pin, link) in &elem.inputs {
            let Some(&s) = index.get(&link.ref_id) else {
                warnings.push(ConversionWarning::warn(
                    "PLCOPEN_LD_DANGLING_REF",
                    path.as_str(),
                    format!(
                        "localId={} references unknown refLocalId={}; wire ignored",
                        elem.id, link.ref_id
                    ),
                ));
                continue;
            };
            match (&elems[s].role, &elem.role) {
                (LdRole::InVar(expr), LdRole::Power(LdNode::Block { .. })) => {
                    extra_inputs[x].push(PinBinding {
                        pin: pin.clone().unwrap_or_else(|| "IN".to_string()),
                        operand: expr.clone(),
                    });
                }
                (LdRole::Power(LdNode::Block { .. }), LdRole::OutVar(expr)) => {
                    extra_outputs[s].push(PinBinding {
                        pin: link.formal.clone().unwrap_or_else(|| "OUT".to_string()),
                        operand: expr.clone(),
                    });
                    has_consumer[s] = true;
                }
                (LdRole::LeftRail | LdRole::Power(_), _) if is_power_sink => {
                    uf.union(n + x, s);
                    has_consumer[s] = true;
                    has_source[x] = true;
                }
                _ => {
                    warnings.push(ConversionWarning::warn(
                        "PLCOPEN_LD_LINK_IGNORED",
                        path.as_str(),
                        format!(
                            "connection localId={} -> localId={} is neither power flow nor a block pin binding; ignored",
                            link.ref_id, elem.id
                        ),
                    ));
                }
            }
        }
    }

    for (x, elem) in elems.iter().enumerate() {
        let LdRole::Power(node) = &elem.role else {
            continue;
        };
        if !has_source[x] {
            warnings.push(ConversionWarning::warn(
                "PLCOPEN_LD_DANGLING",
                path.as_str(),
                format!(
                    "element localId={} has no incoming power connection; attached to the left power rail",
                    elem.id
                ),
            ));
            uf.union(n + x, v_left);
        }
        let terminal = matches!(node, LdNode::Coil { .. })
            || (matches!(node, LdNode::Block { .. }) && !extra_outputs[x].is_empty());
        let feeds_power = elems.iter().any(|other| {
            matches!(other.role, LdRole::Power(_) | LdRole::RightRail)
                && other
                    .inputs
                    .iter()
                    .any(|(_, l)| index.get(&l.ref_id) == Some(&x))
        });
        if !feeds_power {
            if !terminal && !has_consumer[x] {
                warnings.push(ConversionWarning::warn(
                    "PLCOPEN_LD_DANGLING",
                    path.as_str(),
                    format!(
                        "output of element localId={} is not connected; attached to the right power rail",
                        elem.id
                    ),
                ));
            }
            uf.union(x, v_right);
        }
    }

    let left = uf.find(v_left);
    let right = uf.find(v_right);
    let mut edges: Vec<LdEdge> = Vec::new();
    for (x, elem) in elems.into_iter().enumerate() {
        if let LdRole::Power(mut node) = elem.role {
            if let LdNode::Block {
                inputs, outputs, ..
            } = &mut node
            {
                inputs.append(&mut extra_inputs[x]);
                outputs.append(&mut extra_outputs[x]);
            }
            edges.push(LdEdge {
                from: uf.find(n + x),
                to: uf.find(x),
                node,
                order: x,
            });
        }
    }

    // Split into rungs: connected components over nets other than the rails.
    let is_rail = |net: usize| net == left || net == right;
    let mut comp = UnionFind::new(2 * n + 2);
    for e in &edges {
        if !is_rail(e.from) && !is_rail(e.to) {
            comp.union(e.from, e.to);
        }
    }
    let mut groups: BTreeMap<usize, Vec<LdEdge>> = BTreeMap::new();
    for e in edges {
        let key = if !is_rail(e.from) {
            comp.find(e.from)
        } else if !is_rail(e.to) {
            comp.find(e.to)
        } else {
            2 * n + 2 + e.order
        };
        groups.entry(key).or_default().push(e);
    }
    let mut groups: Vec<Vec<LdEdge>> = groups.into_values().collect();
    groups.sort_by_key(|g| g.iter().map(|e| e.order).min().unwrap_or(usize::MAX));
    let rung_of: BTreeMap<usize, usize> = groups
        .iter()
        .enumerate()
        .flat_map(|(number, group)| group.iter().map(move |e| (e.order, number)))
        .collect();

    let mut rungs: Vec<Rung> = groups
        .into_iter()
        .enumerate()
        .map(|(number, group)| Rung {
            number,
            comment: None,
            root: reduce_series_parallel(
                group,
                left,
                right,
                &format!("{path}#rung{number}"),
                "PLCOPEN_LD",
                warnings,
            ),
            raw_text: None,
        })
        .collect();
    attach_ld_comments(&mut rungs, comments, &rung_of, &path, warnings);
    rungs
}

fn join_parallel(a: LdNode, b: LdNode) -> LdNode {
    let mut branches = match a {
        LdNode::Parallel { branches } => branches,
        other => vec![other],
    };
    match b {
        LdNode::Parallel { branches: more } => branches.extend(more),
        other => branches.push(other),
    }
    LdNode::Parallel { branches }
}

fn series_items(node: LdNode) -> Vec<LdNode> {
    match node {
        LdNode::Series { items } => items,
        other => vec![other],
    }
}

fn join_series(a: LdNode, b: LdNode) -> LdNode {
    let mut items = series_items(a);
    items.extend(series_items(b));
    LdNode::Series { items }
}

/// Apply one parallel or series reduction; returns `false` once stable.
fn reduce_step(edges: &mut Vec<LdEdge>, left: usize, right: usize) -> bool {
    let mut parallel_pair = None;
    'outer: for (i, a) in edges.iter().enumerate() {
        for (j, b) in edges.iter().enumerate().skip(i + 1) {
            if a.from == b.from && a.to == b.to {
                parallel_pair = Some((i, j));
                break 'outer;
            }
        }
    }
    if let Some((i, j)) = parallel_pair {
        let b = edges.remove(j);
        let a = std::mem::replace(&mut edges[i].node, LdNode::Empty);
        edges[i].node = join_parallel(a, b.node);
        return true;
    }

    let nets: BTreeSet<usize> = edges.iter().flat_map(|e| [e.from, e.to]).collect();
    for w in nets {
        if w == left || w == right {
            continue;
        }
        let ins: Vec<usize> = edges
            .iter()
            .enumerate()
            .filter(|(_, e)| e.to == w)
            .map(|(k, _)| k)
            .collect();
        let outs: Vec<usize> = edges
            .iter()
            .enumerate()
            .filter(|(_, e)| e.from == w)
            .map(|(k, _)| k)
            .collect();
        if ins.len() == 1 && outs.len() == 1 && ins[0] != outs[0] {
            let (a_idx, b_idx) = (ins[0], outs[0]);
            let hi_edge = edges.remove(a_idx.max(b_idx));
            let lo_edge = edges.remove(a_idx.min(b_idx));
            let (a, b) = if a_idx < b_idx {
                (lo_edge, hi_edge)
            } else {
                (hi_edge, lo_edge)
            };
            let merged = LdEdge {
                from: a.from,
                to: b.to,
                order: a.order.min(b.order),
                node: join_series(a.node, b.node),
            };
            let pos = edges.partition_point(|e| e.order < merged.order);
            edges.insert(pos, merged);
            return true;
        }
    }
    false
}

fn dfs_has_cycle(
    v: usize,
    adj: &BTreeMap<usize, Vec<usize>>,
    state: &mut BTreeMap<usize, u8>,
) -> bool {
    match state.get(&v) {
        Some(1) => return true,
        Some(2) => return false,
        _ => {}
    }
    state.insert(v, 1);
    if let Some(next) = adj.get(&v) {
        for &w in next {
            if dfs_has_cycle(w, adj, state) {
                return true;
            }
        }
    }
    state.insert(v, 2);
    false
}

fn has_cycle(edges: &[LdEdge]) -> bool {
    let mut adj: BTreeMap<usize, Vec<usize>> = BTreeMap::new();
    for e in edges {
        adj.entry(e.from).or_default().push(e.to);
    }
    let mut state: BTreeMap<usize, u8> = BTreeMap::new();
    let starts: Vec<usize> = adj.keys().copied().collect();
    starts
        .into_iter()
        .any(|v| dfs_has_cycle(v, &adj, &mut state))
}

/// Reduce a two-terminal power-flow multigraph (left rail `left` → right rail
/// `right`) into a series/parallel [`LdNode`] tree.
///
/// Irreducible networks (bridges, open wires) and feedback cycles keep every
/// element in document order and record `<code_prefix>_IRREDUCIBLE` /
/// `<code_prefix>_CYCLE` at `path`.
pub(crate) fn reduce_series_parallel(
    mut edges: Vec<LdEdge>,
    left: usize,
    right: usize,
    path: &str,
    code_prefix: &str,
    warnings: &mut Vec<ConversionWarning>,
) -> LdNode {
    edges.sort_by_key(|e| e.order);
    while reduce_step(&mut edges, left, right) {}
    if edges.len() == 1 && edges[0].from == left && edges[0].to == right {
        if let Some(edge) = edges.pop() {
            return edge.node;
        }
    }
    let (code, what) = if has_cycle(&edges) {
        ("CYCLE", "contains a feedback cycle")
    } else {
        (
            "IRREDUCIBLE",
            "is not a series/parallel network between the power rails (bridge or open wire)",
        )
    };
    warnings.push(ConversionWarning::warn(
        format!("{code_prefix}_{code}"),
        path,
        format!(
            "LD connection graph {what}; {} remaining segment(s) kept in document order as a series",
            edges.len()
        ),
    ));
    edges.sort_by_key(|e| e.order);
    LdNode::Series {
        items: edges
            .into_iter()
            .flat_map(|e| series_items(e.node))
            .collect(),
    }
}

// ---------------------------------------------------------------------------
// FBD
// ---------------------------------------------------------------------------

/// Type name of the explicit inverter that stands in for TC6 `negated="true"`.
pub(crate) const FBD_NOT_TYPE: &str = "NOT";

/// Id of the inverter synthesised for a negated block input pin.
pub(crate) fn negated_input_id(owner: &str, pin: &str) -> String {
    format!("{owner}~nin:{pin}")
}

/// Id of the inverter synthesised for a negated block output pin.
pub(crate) fn negated_output_id(owner: &str, pin: &str) -> String {
    format!("{owner}~nout:{pin}")
}

/// Id of the inverter synthesised for a negated `inVariable` / `outVariable`.
pub(crate) fn negated_variable_id(owner: &str) -> String {
    format!("{owner}~nvar")
}

/// `formalParameter` and `negated` flag of every `outputVariables/variable`.
fn block_outputs(block: Node<'_, '_>) -> Vec<(String, bool)> {
    let Some(section) = child_elem(block, "outputVariables") else {
        return Vec::new();
    };
    section
        .children()
        .filter(|n| n.is_element() && n.tag_name().name() == "variable")
        .enumerate()
        .map(|(idx, v)| {
            (
                v.attribute("formalParameter")
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(ToOwned::to_owned)
                    .unwrap_or_else(|| format!("OUT{idx}")),
                v.attribute("negated") == Some("true"),
            )
        })
        .collect()
}

fn not_node(id: String) -> FbdNode {
    FbdNode {
        id,
        kind: FbdNodeKind::Block,
        label: FBD_NOT_TYPE.to_string(),
        type_name: Some(FBD_NOT_TYPE.to_string()),
    }
}

fn not_edge(
    from_node: String,
    from_pin: Option<String>,
    to_node: String,
    to_pin: Option<String>,
) -> FbdEdge {
    FbdEdge {
        from_node,
        from_pin,
        to_node,
        to_pin,
    }
}

/// Where readers of one element output are redirected (negated outputs).
#[derive(Default)]
struct FbdRedirects {
    /// `(block id, output pin)` → inverter id.
    pins: BTreeMap<(String, String), String>,
    /// Block id → inverter id when the block has exactly one (negated) output,
    /// for connections that omit `formalParameter`.
    single_output: BTreeMap<String, String>,
    /// `inVariable` id → inverter id.
    variables: BTreeMap<String, String>,
}

/// Map a TC6 `<FBD>` body onto [`FbdGraph`].
///
/// `negated="true"` on block pins, `inVariable` and `outVariable` has no
/// dedicated IR field; it is lowered losslessly into an explicit `NOT` block
/// whose id is derived from its owner (see [`negated_input_id`],
/// [`negated_output_id`], [`negated_variable_id`]) and which is inserted
/// directly after its owner. The PLCopen exporter folds those inverters back
/// into `negated` attributes.
pub(crate) fn import_fbd(
    fbd: Node<'_, '_>,
    pou_name: &str,
    warnings: &mut Vec<ConversionWarning>,
) -> FbdGraph {
    let path = format!("pou:{pou_name}");
    let mut graph = FbdGraph::default();
    let mut known: BTreeSet<String> = BTreeSet::new();
    let mut continuation_of: BTreeMap<String, String> = BTreeMap::new();
    let mut connector_links: BTreeMap<String, Vec<Link>> = BTreeMap::new();
    let mut pending: Vec<(String, Option<String>, Link)> = Vec::new();
    let mut synthetic: Vec<FbdEdge> = Vec::new();
    let mut redirects = FbdRedirects::default();
    let mut negations = 0usize;
    let mut exec_order = false;

    for el in fbd.children().filter(|n| n.is_element()) {
        let tag = el.tag_name().name();
        if el.attribute("executionOrderId").is_some() {
            exec_order = true;
        }
        match tag {
            "block" | "inVariable" | "outVariable" | "inOutVariable" => {
                let Some(id) = local_id(el) else {
                    warnings.push(ConversionWarning::warn(
                        "PLCOPEN_FBD_MISSING_ID",
                        path.as_str(),
                        format!("FBD element '{tag}' has no localId; skipped"),
                    ));
                    continue;
                };
                if !known.insert(id.clone()) {
                    warnings.push(ConversionWarning::warn(
                        "PLCOPEN_FBD_DUPLICATE_ID",
                        path.as_str(),
                        format!("duplicate FBD localId={id} ('{tag}'); later element skipped"),
                    ));
                    continue;
                }
                if tag != "block" {
                    for attr in ["edge", "storage"] {
                        if matches!(
                            el.attribute(attr),
                            Some(v) if !v.trim().is_empty() && v.trim() != "none"
                        ) {
                            warnings.push(ConversionWarning::warn(
                                "PLCOPEN_FBD_MODIFIER_DROPPED",
                                path.as_str(),
                                format!(
                                    "{attr}=\"{}\" on '{tag}' localId={id} has no FBD IR equivalent",
                                    el.attribute(attr).unwrap_or_default()
                                ),
                            ));
                        }
                    }
                }
                let var_negated = tag != "block" && el.attribute("negated") == Some("true");
                match tag {
                    "block" => {
                        let type_name = el.attribute("typeName").unwrap_or("BLOCK").trim();
                        graph.nodes.push(FbdNode {
                            id: id.clone(),
                            kind: FbdNodeKind::Block,
                            label: non_empty_attr(el, "instanceName")
                                .unwrap_or_else(|| type_name.to_string()),
                            type_name: Some(type_name.to_string()),
                        });
                        for pin in block_inputs(el) {
                            if pin.negated {
                                let not_id = negated_input_id(&id, &pin.pin);
                                graph.nodes.push(not_node(not_id.clone()));
                                known.insert(not_id.clone());
                                synthetic.push(not_edge(
                                    not_id.clone(),
                                    Some("OUT".into()),
                                    id.clone(),
                                    Some(pin.pin.clone()),
                                ));
                                for link in pin.links {
                                    pending.push((not_id.clone(), Some("IN".into()), link));
                                }
                                negations += 1;
                            } else {
                                for link in pin.links {
                                    pending.push((id.clone(), Some(pin.pin.clone()), link));
                                }
                            }
                        }
                        let outputs = block_outputs(el);
                        for (out, negated) in &outputs {
                            if !*negated {
                                continue;
                            }
                            let not_id = negated_output_id(&id, out);
                            graph.nodes.push(not_node(not_id.clone()));
                            known.insert(not_id.clone());
                            synthetic.push(not_edge(
                                id.clone(),
                                Some(out.clone()),
                                not_id.clone(),
                                Some("IN".into()),
                            ));
                            if outputs.len() == 1 {
                                redirects.single_output.insert(id.clone(), not_id.clone());
                            }
                            redirects.pins.insert((id.clone(), out.clone()), not_id);
                            negations += 1;
                        }
                    }
                    "inVariable" => {
                        let expr = element_text(el, "expression");
                        let kind = if base_tag_name(&expr).is_some() {
                            FbdNodeKind::VariableRead
                        } else {
                            FbdNodeKind::Constant
                        };
                        graph.nodes.push(FbdNode {
                            id: id.clone(),
                            kind,
                            label: expr,
                            type_name: None,
                        });
                        if var_negated {
                            let not_id = negated_variable_id(&id);
                            graph.nodes.push(not_node(not_id.clone()));
                            known.insert(not_id.clone());
                            synthetic.push(not_edge(
                                id.clone(),
                                None,
                                not_id.clone(),
                                Some("IN".into()),
                            ));
                            redirects.variables.insert(id, not_id);
                            negations += 1;
                        }
                    }
                    _ => {
                        if tag == "inOutVariable" {
                            warnings.push(ConversionWarning::warn(
                                "PLCOPEN_FBD_INOUT_AS_WRITE",
                                path.as_str(),
                                format!(
                                    "inOutVariable localId={id} lowered as a variable write; its read-back side is not modelled"
                                ),
                            ));
                        }
                        graph.nodes.push(FbdNode {
                            id: id.clone(),
                            kind: FbdNodeKind::VariableWrite,
                            label: element_text(el, "expression"),
                            type_name: None,
                        });
                        let target = if var_negated {
                            let not_id = negated_variable_id(&id);
                            graph.nodes.push(not_node(not_id.clone()));
                            known.insert(not_id.clone());
                            synthetic.push(not_edge(
                                not_id.clone(),
                                Some("OUT".into()),
                                id.clone(),
                                None,
                            ));
                            negations += 1;
                            (not_id, Some("IN".to_string()))
                        } else {
                            (id.clone(), None)
                        };
                        for link in direct_links(el) {
                            pending.push((target.0.clone(), target.1.clone(), link));
                        }
                    }
                }
            }
            "connector" => {
                if let Some(name) = non_empty_attr(el, "name") {
                    connector_links.insert(name, direct_links(el));
                }
            }
            "continuation" => {
                if let (Some(id), Some(name)) = (local_id(el), non_empty_attr(el, "name")) {
                    continuation_of.insert(id, name);
                }
            }
            other => {
                warnings.push(ConversionWarning::warn(
                    "PLCOPEN_FBD_ELEMENT_SKIPPED",
                    path.as_str(),
                    format!(
                        "FBD element '{other}' (localId={}) is not lowered",
                        el.attribute("localId").unwrap_or("?")
                    ),
                ));
            }
        }
    }

    for (to_node, to_pin, link) in pending {
        match resolve_fbd_source(&link, &known, &continuation_of, &connector_links) {
            Some((from_node, from_pin)) => {
                let (from_node, from_pin) = redirect_source(&redirects, from_node, from_pin);
                graph.edges.push(FbdEdge {
                    from_node,
                    from_pin,
                    to_node,
                    to_pin,
                });
            }
            None => warnings.push(ConversionWarning::warn(
                "PLCOPEN_FBD_DANGLING_REF",
                path.as_str(),
                format!(
                    "connection into localId={to_node} references unresolved refLocalId={}; edge dropped",
                    link.ref_id
                ),
            )),
        }
    }
    graph.edges.extend(synthetic);
    if negations > 0 {
        warnings.push(ConversionWarning::info(
            "PLCOPEN_FBD_NEGATION_AS_NOT",
            path.as_str(),
            format!(
                "{negations} negated connection(s) lowered into explicit NOT block(s); the PLCopen exporter folds them back into negated=\"true\""
            ),
        ));
    }
    if exec_order {
        warnings.push(ConversionWarning::info(
            "PLCOPEN_FBD_EXEC_ORDER_DROPPED",
            path.as_str(),
            "executionOrderId attributes are not kept; evaluation order follows the data-flow graph",
        ));
    }
    graph
}

/// Point readers of a negated output at the inverter that replaces it.
fn redirect_source(
    redirects: &FbdRedirects,
    from_node: String,
    from_pin: Option<String>,
) -> (String, Option<String>) {
    let target = match &from_pin {
        Some(pin) => redirects.pins.get(&(from_node.clone(), pin.clone())),
        None => redirects
            .single_output
            .get(&from_node)
            .or_else(|| redirects.variables.get(&from_node)),
    };
    match target {
        Some(not_id) => (not_id.clone(), Some("OUT".to_string())),
        None => (from_node, from_pin),
    }
}

fn resolve_fbd_source(
    link: &Link,
    known: &BTreeSet<String>,
    continuation_of: &BTreeMap<String, String>,
    connector_links: &BTreeMap<String, Vec<Link>>,
) -> Option<(String, Option<String>)> {
    let mut current = link.clone();
    for _ in 0..64 {
        if known.contains(&current.ref_id) {
            return Some((current.ref_id, current.formal));
        }
        let name = continuation_of.get(&current.ref_id)?;
        current = connector_links.get(name)?.first()?.clone();
    }
    None
}

// ---------------------------------------------------------------------------
// SFC
// ---------------------------------------------------------------------------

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
    if let Some(cond) = child_elem(el, "condition") {
        if let Some(inline) = child_elem(cond, "inline") {
            let text = collect_xml_text(inline);
            if !text.is_empty() {
                return text;
            }
        }
        if let Some(name) = child_elem(cond, "reference").and_then(|r| non_empty_attr(r, "name")) {
            return name;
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
        if !parts.is_empty() {
            return parts.join(" OR ");
        }
    }
    warnings.push(ConversionWarning::warn(
        "PLCOPEN_SFC_CONDITION_MISSING",
        path,
        format!("transition localId={tid} has no usable condition; lowered as FALSE"),
    ));
    "FALSE".to_string()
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
