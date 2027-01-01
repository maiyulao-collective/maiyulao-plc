//! `L3 ViewIR` entry points (`docs/ARCHITECTURE_SPEC_V1.md` §3.4 / §7.1).
//!
//! The renderer reads only a frozen, read-only [`SemIR`] snapshot (never the
//! writable `L0` project model) and produces, per POU, three synchronized
//! channels keyed by one stable `node_id`:
//!
//! 1. SVG, where every node carries `data-id` (plus `data-tag` / `data-rung` /
//!    `data-kind`, and `data-mark` when a structural mark applies);
//! 2. `layout.json` bounding boxes ([`RenderLayout`]), one box per `node_id`;
//! 3. canonical text, whose `-- nodes --` section lists every `node_id` in
//!    layout order.
//!
//! Every traversal, layout step, emitted SVG byte and PNG pixel is charged to
//! the caller's `&mut FuelBudget`; exhaustion returns `BUDGET_EXCEEDED`.
//! Structural marks recorded by `freeze()` (dead rungs, dangling FBD pins,
//! duplicate coils, ...) are rendered visibly (dashed red / amber outline) and
//! exported as metadata; nothing is dropped. Maps are `BTreeMap` and ids are
//! allocated in deterministic drawing order, so repeated renders are
//! byte-identical.

use crate::{rasterize_svg_to_png, render_body, Ctx, RenderLayout};
use plc_ir::sem::{MarkKind, SemPou, StructuralMark};
use plc_ir::{DialectProfile, FuelBudget, PlcError, PlcErrorCode, PouBody, PouLanguage, SemIR};
use serde::{Deserialize, Serialize};
use std::sync::Arc;

const DEFAULT_TEXT_MAX_LINES: usize = 60;

fn default_text_max_lines() -> usize {
    DEFAULT_TEXT_MAX_LINES
}

/// Options of the `ViewIR` render entry points. Unknown fields are rejected
/// (`#[serde(deny_unknown_fields)]`), so a misspelled option never passes silently.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RenderOpts {
    /// Also rasterize each SVG to PNG via `resvg` (pixel bytes are charged to the budget).
    #[serde(default)]
    pub png: bool,
    /// Maximum number of source lines drawn on an ST / IL text card.
    #[serde(default = "default_text_max_lines")]
    pub text_max_lines: usize,
}

impl Default for RenderOpts {
    fn default() -> Self {
        Self {
            png: false,
            text_max_lines: DEFAULT_TEXT_MAX_LINES,
        }
    }
}

/// One structural finding as rendered: the `SemIR` mark (`source == "semir"`)
/// or a view-derived placeholder (`source == "view"`), with the `node_id` it is
/// drawn on when it maps to one.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct ViewMark {
    pub kind: String,
    pub path: String,
    pub detail: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub node_id: Option<String>,
    pub source: String,
}

/// Three-channel view of one POU.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ViewPou {
    pub pou_id: String,
    pub name: String,
    pub language: PouLanguage,
    pub svg: String,
    pub layout: RenderLayout,
    pub canonical_text: String,
    /// PNG bytes when [`RenderOpts::png`] is set (not serialized).
    #[serde(skip)]
    pub png: Option<Vec<u8>>,
    pub marks: Vec<ViewMark>,
}

/// Views of every POU of a snapshot, in source declaration order.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ViewIR {
    pub project: String,
    pub dialect: DialectProfile,
    pub snapshot_id: String,
    /// Project-level marks (global identifiers / types).
    pub marks: Vec<ViewMark>,
    pub pous: Vec<ViewPou>,
}

/// Render one POU of a frozen snapshot. An unknown POU name is `INVALID_ARGS`.
pub fn render_semir_pou(
    sem: &SemIR,
    pou_name: &str,
    opts: &RenderOpts,
    budget: &mut FuelBudget,
) -> Result<ViewPou, PlcError> {
    budget.consume(1, "render semir pou")?;
    let pou = sem.pou(pou_name).ok_or_else(|| {
        PlcError::invalid_args(format!("unknown POU `{pou_name}`"))
            .with_path(format!("pous/{pou_name}"))
    })?;
    render_sem_pou(pou, opts, budget)
}

/// Render every POU of a frozen snapshot, in source declaration order.
pub fn render_semir_project(
    sem: &SemIR,
    opts: &RenderOpts,
    budget: &mut FuelBudget,
) -> Result<ViewIR, PlcError> {
    budget.consume(1, "render semir project")?;
    let mut pous = Vec::with_capacity(sem.declaration_order().len());
    for id in sem.declaration_order() {
        let pou: &Arc<SemPou> = sem.pou_by_id(id).ok_or_else(|| {
            PlcError::verify_failed(format!("declared POU `{id}` has no shard"))
                .with_path(format!("pous/{id}"))
        })?;
        pous.push(render_sem_pou(pou, opts, budget)?);
    }
    let mut marks = Vec::with_capacity(sem.marks().len());
    for m in sem.marks() {
        budget.consume(1, "render project mark")?;
        marks.push(semir_mark(m, None));
    }
    marks.sort();
    Ok(ViewIR {
        project: sem.name().to_string(),
        dialect: sem.dialect(),
        snapshot_id: sem.snapshot_id().to_hex(),
        marks,
        pous,
    })
}

/// Wire name of a mark kind (its `snake_case` serde name).
pub(crate) fn mark_name(kind: MarkKind) -> &'static str {
    match kind {
        MarkKind::DeadRung => "dead_rung",
        MarkKind::DanglingPin => "dangling_pin",
        MarkKind::DuplicateOutputCoil => "duplicate_output_coil",
        MarkKind::RedundantParallelBranch => "redundant_parallel_branch",
        MarkKind::UnresolvedReference => "unresolved_reference",
        MarkKind::InvalidIdentifier => "invalid_identifier",
        MarkKind::MissingType => "missing_type",
    }
}

fn semir_mark(m: &StructuralMark, node_id: Option<String>) -> ViewMark {
    ViewMark {
        kind: mark_name(m.kind).to_string(),
        path: m.path.clone(),
        detail: m.detail.clone(),
        node_id,
        source: "semir".into(),
    }
}

/// Where a POU mark lives in the drawing.
enum Target {
    Rung(usize),
    Node(String),
    Edge(usize),
    Pou,
}

fn target_of(m: &StructuralMark, base: &str) -> Target {
    let Some(rest) = m.path.strip_prefix(base) else {
        return Target::Pou;
    };
    if let Some(n) = rest.strip_prefix("/rungs/") {
        if let Ok(n) = n.parse::<usize>() {
            return Target::Rung(n);
        }
    }
    if let Some(id) = rest.strip_prefix("/nodes/") {
        return Target::Node(id.to_string());
    }
    if let Some(i) = rest.strip_prefix("/edges/") {
        if let Ok(i) = i.parse::<usize>() {
            return Target::Edge(i);
        }
    }
    Target::Pou
}

fn render_sem_pou(
    pou: &SemPou,
    opts: &RenderOpts,
    budget: &mut FuelBudget,
) -> Result<ViewPou, PlcError> {
    let base = format!("pous/{}", pou.name());
    let mut ctx = Ctx::view(budget, opts.text_max_lines, base.clone());
    let targets: Vec<Target> = pou.marks().iter().map(|m| target_of(m, &base)).collect();
    for (m, t) in pou.marks().iter().zip(&targets) {
        ctx.step(1, "route structural mark")?;
        let name = mark_name(m.kind).to_string();
        match t {
            Target::Rung(n) => {
                ctx.rung_marks.entry(*n).or_default().insert(name);
            }
            Target::Node(id) => {
                ctx.raw_node_marks
                    .entry(id.clone())
                    .or_default()
                    .insert(name);
            }
            Target::Edge(i) => {
                ctx.edge_marks.entry(*i).or_default().insert(name);
            }
            Target::Pou => {}
        }
    }

    let out = render_body(pou.name(), view_body(pou.body()), &mut ctx)?;

    let mut marks: Vec<ViewMark> = Vec::with_capacity(pou.marks().len());
    for (m, t) in pou.marks().iter().zip(&targets) {
        let node_id = match t {
            Target::Rung(n) => ctx.rung_ids.get(n).and_then(|v| v.first()).cloned(),
            Target::Node(id) => ctx.node_ids.get(id).and_then(|v| v.first()).cloned(),
            Target::Edge(i) => ctx.edge_ids.get(i).cloned(),
            Target::Pou => None,
        };
        marks.push(semir_mark(m, node_id));
    }
    for (kind, path, detail, node_id) in std::mem::take(&mut ctx.view_findings) {
        marks.push(ViewMark {
            kind,
            path,
            detail,
            node_id: Some(node_id),
            source: "view".into(),
        });
    }
    marks.sort();

    let canonical_text = canonical_view_text(pou, &out.canonical_text, &out.layout, &marks);
    ctx.bytes(
        canonical_text.len(),
        "render semir pou: canonical text bytes",
    )?;
    drop(ctx);

    let png = if opts.png {
        let px = (out.layout.width.ceil().max(0.0) as usize)
            .saturating_mul(out.layout.height.ceil().max(0.0) as usize)
            .saturating_mul(4);
        budget.consume_bytes(px, "render semir pou: png pixels")?;
        Some(rasterize_svg_to_png(&out.svg).map_err(|e| {
            PlcError::new(
                PlcErrorCode::UnsupportedConstruct,
                format!("PNG rasterization failed: {e}"),
            )
            .with_path(base.clone())
        })?)
    } else {
        None
    };

    Ok(ViewPou {
        pou_id: pou.id().as_str().to_string(),
        name: pou.name().to_string(),
        language: pou.language(),
        svg: out.svg,
        layout: out.layout,
        canonical_text,
        png,
        marks,
    })
}

/// Shared stand-in for every content-free body (see [`view_body`]).
static EMPTY_BODY: PouBody = PouBody::Empty;

/// `L3 ViewIR` empty-body normalisation: a body that carries no content at all
/// (no rung, no FBD node or edge, no SFC step or transition, blank ST / IL text)
/// is drawn exactly like [`PouBody::Empty`] (the `(empty POU)` card).
///
/// An importer that cannot lower a graphical body keeps `PouBody::Empty` (with
/// its ledger warning, e.g. `SIMATICML_NETWORK_UNSUPPORTED`), while a PLCopen
/// round trip of that POU carries the language tag as an empty graph
/// (`<SFC/>` -> `SfcChart::default()`). Both hold the same nothing, so they
/// project to the same view. Bodies with any content render unchanged, and the
/// legacy [`crate::render_pou`] output stays byte for byte as before.
fn view_body(body: &PouBody) -> &PouBody {
    let vacuous = match body {
        PouBody::Ladder(rungs) => rungs.is_empty(),
        PouBody::Fbd(graph) => graph.nodes.is_empty() && graph.edges.is_empty(),
        PouBody::Sfc(chart) => chart.steps.is_empty() && chart.transitions.is_empty(),
        PouBody::StructuredText(src) | PouBody::InstructionList(src) => src.trim().is_empty(),
        PouBody::Empty => true,
    };
    if vacuous {
        &EMPTY_BODY
    } else {
        body
    }
}

/// Canonical text channel: header, the body's canonical form, then every
/// `node_id` in layout order and every mark, all deterministic.
fn canonical_view_text(
    pou: &SemPou,
    body: &str,
    layout: &RenderLayout,
    marks: &[ViewMark],
) -> String {
    let mut out = format!(
        "POU {} ({:?}) id={}\n{}\n-- nodes --\n",
        pou.name(),
        pou.language(),
        pou.id(),
        body
    );
    for b in &layout.boxes {
        out.push_str(&format!("[{}] {} {:?}", b.id, b.kind, b.label));
        if let Some(r) = b.rung {
            out.push_str(&format!(" rung={r}"));
        }
        if !b.marks.is_empty() {
            out.push_str(&format!(" marks={}", b.marks.join(",")));
        }
        out.push('\n');
    }
    out.push_str("-- marks --\n");
    for m in marks {
        out.push_str(&format!("{} {} {:?}", m.kind, m.path, m.detail));
        if let Some(id) = &m.node_id {
            out.push_str(&format!(" @[{id}]"));
        }
        out.push_str(&format!(" ({})\n", m.source));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use plc_ir::{
        freeze, CoilKind, ContactKind, FbdEdge, FbdGraph, FbdNode, FbdNodeKind, FreezeOpts, LdNode,
        PinBinding, Pou, PouBody, PouKind, ProjIR, Project, Rung, SfcChart, SfcStep, SfcTransition,
        SourceFormat, Tag, VarScope,
    };
    use std::collections::BTreeSet;

    fn contact(id: &str, op: &str) -> LdNode {
        LdNode::Contact {
            id: id.into(),
            operand: op.into(),
            contact_kind: ContactKind::Normal,
        }
    }

    fn coil(id: &str, op: &str) -> LdNode {
        LdNode::Coil {
            id: id.into(),
            operand: op.into(),
            coil_kind: CoilKind::Normal,
        }
    }

    fn rung(number: usize, root: LdNode) -> Rung {
        Rung {
            number,
            comment: None,
            raw_text: None,
            root,
        }
    }

    fn pou(name: &str, language: plc_ir::PouLanguage, body: PouBody) -> Pou {
        Pou {
            name: name.into(),
            kind: PouKind::Program,
            language,
            return_type: None,
            variables: vec![],
            body,
            span: None,
        }
    }

    fn tag(name: &str) -> Tag {
        Tag {
            name: name.into(),
            data_type: "BOOL".into(),
            scope: VarScope::Global,
            address: None,
            initial_value: None,
            comment: None,
        }
    }

    /// LD with a live rung (block + duplicate / empty source ids), a dead rung
    /// and an empty rung; FBD with a dangling node and an edge to a ghost node;
    /// SFC with a back edge and a transition to a missing step; ST text.
    fn project() -> Project {
        let mut p = Project::new("Demo", SourceFormat::PlcopenXml);
        for t in ["Start", "Motor", "Stop", "Done", "A", "Q"] {
            p.global_tags.push(tag(t));
        }
        let block = LdNode::Block {
            id: "b1".into(),
            name: "TON".into(),
            instance: Some("Start".into()),
            inputs: vec![
                PinBinding {
                    pin: "IN".into(),
                    operand: "Start".into(),
                },
                PinBinding {
                    pin: "IN".into(),
                    operand: "Stop".into(),
                },
            ],
            outputs: vec![PinBinding {
                pin: "Q".into(),
                operand: "Done".into(),
            }],
        };
        p.pous.push(pou(
            "Main",
            plc_ir::PouLanguage::Ld,
            PouBody::Ladder(vec![
                rung(
                    0,
                    LdNode::Series {
                        items: vec![
                            contact("c1", "Start"),
                            LdNode::Parallel {
                                branches: vec![contact("c1", "Stop"), contact("", "Done")],
                            },
                            block,
                            coil("q1", "Motor"),
                        ],
                    },
                ),
                rung(
                    1,
                    LdNode::Series {
                        items: vec![contact("c9", "Start")],
                    },
                ),
                rung(2, LdNode::Empty),
            ]),
        ));
        p.pous.push(pou(
            "Logic",
            plc_ir::PouLanguage::Fbd,
            PouBody::Fbd(FbdGraph {
                nodes: vec![
                    FbdNode {
                        id: "n1".into(),
                        kind: FbdNodeKind::VariableRead,
                        label: "A".into(),
                        type_name: None,
                    },
                    FbdNode {
                        id: "n2".into(),
                        kind: FbdNodeKind::Block,
                        label: "AND".into(),
                        type_name: Some("AND".into()),
                    },
                    FbdNode {
                        id: "n3".into(),
                        kind: FbdNodeKind::VariableWrite,
                        label: "Q".into(),
                        type_name: None,
                    },
                ],
                edges: vec![
                    FbdEdge {
                        from_node: "n1".into(),
                        from_pin: None,
                        to_node: "n2".into(),
                        to_pin: Some("IN1".into()),
                    },
                    FbdEdge {
                        from_node: "n1".into(),
                        from_pin: None,
                        to_node: "ghost".into(),
                        to_pin: None,
                    },
                ],
            }),
        ));
        p.pous.push(pou(
            "Seq",
            plc_ir::PouLanguage::Sfc,
            PouBody::Sfc(SfcChart {
                steps: vec![
                    SfcStep {
                        id: "s1".into(),
                        name: "Init".into(),
                        initial: true,
                        actions: vec![],
                    },
                    SfcStep {
                        id: "s2".into(),
                        name: "Run".into(),
                        initial: false,
                        actions: vec![],
                    },
                ],
                transitions: vec![
                    SfcTransition {
                        id: "t1".into(),
                        from_step: "s1".into(),
                        to_step: "s2".into(),
                        condition: "Start".into(),
                    },
                    SfcTransition {
                        id: "t2".into(),
                        from_step: "s2".into(),
                        to_step: "s1".into(),
                        condition: "Stop".into(),
                    },
                    SfcTransition {
                        id: "t3".into(),
                        from_step: "s2".into(),
                        to_step: "s9".into(),
                        condition: "".into(),
                    },
                ],
            }),
        ));
        p.pous.push(pou(
            "Calc",
            plc_ir::PouLanguage::St,
            PouBody::StructuredText("Motor := Start AND NOT Stop;\n".into()),
        ));
        p
    }

    fn sem() -> SemIR {
        let proj = ProjIR::from_project(&project(), DialectProfile::IecStrict);
        match freeze(&proj, &FreezeOpts::default(), &mut FuelBudget::default()) {
            Ok(s) => s,
            Err(e) => panic!("freeze failed: {e}"),
        }
    }

    fn view(sem: &SemIR, name: &str) -> ViewPou {
        match render_semir_pou(
            sem,
            name,
            &RenderOpts::default(),
            &mut FuelBudget::default(),
        ) {
            Ok(v) => v,
            Err(e) => panic!("render {name} failed: {e}"),
        }
    }

    fn svg_ids(svg: &str) -> Vec<String> {
        svg.split(" data-id=\"")
            .skip(1)
            .filter_map(|rest| rest.split('"').next().map(str::to_string))
            .collect()
    }

    fn text_ids(text: &str) -> Vec<String> {
        text.split("-- nodes --\n")
            .nth(1)
            .and_then(|s| s.split("-- marks --\n").next())
            .unwrap_or_default()
            .lines()
            .filter_map(|l| l.strip_prefix('['))
            .filter_map(|l| l.split("] ").next().map(str::to_string))
            .collect()
    }

    fn expect_code<T: std::fmt::Debug>(r: Result<T, PlcError>, code: PlcErrorCode) {
        match r {
            Err(e) => assert_eq!(e.code, code, "{e}"),
            Ok(v) => panic!("expected {code}, got {v:?}"),
        }
    }

    #[test]
    fn three_channels_share_exact_unique_node_ids() {
        let sem = sem();
        for name in ["Main", "Logic", "Seq", "Calc"] {
            let v = view(&sem, name);
            let layout: Vec<String> = v.layout.boxes.iter().map(|b| b.id.clone()).collect();
            let unique: BTreeSet<&String> = layout.iter().collect();
            assert_eq!(
                unique.len(),
                layout.len(),
                "{name}: duplicate node_id {layout:?}"
            );
            assert!(!layout.is_empty(), "{name}: no nodes");
            let svg: BTreeSet<String> = svg_ids(&v.svg).into_iter().collect();
            assert_eq!(
                svg.len(),
                svg_ids(&v.svg).len(),
                "{name}: duplicate data-id"
            );
            let lay: BTreeSet<String> = layout.iter().cloned().collect();
            assert_eq!(svg, lay, "{name}: SVG data-id vs layout.json");
            assert_eq!(
                text_ids(&v.canonical_text),
                layout,
                "{name}: text vs layout order"
            );
            let json = serde_json::to_string(&v.layout).unwrap_or_default();
            for id in &layout {
                assert!(json.contains(&format!("\"id\":\"{id}\"")), "{name}: {id}");
            }
        }
        // Repeated / empty source ids get deterministic `~k` suffixes.
        let main = view(&sem, "Main");
        let ids: Vec<&str> = main.layout.boxes.iter().map(|b| b.id.as_str()).collect();
        for want in [
            "rung:0",
            "c1",
            "c1~1",
            "node~1",
            "b1",
            "b1.in.IN",
            "b1.in.IN~1",
            "b1.out.Q",
            "q1",
            "rung:1",
            "c9",
            "rung:2",
        ] {
            assert!(ids.contains(&want), "missing {want} in {ids:?}");
        }
        assert!(main.svg.contains("data-rung=\"1\""));
        assert!(main.svg.contains("data-tag=\"Motor\""));
        assert!(main.svg.contains("data-kind=\"RUNG\""));
    }

    #[test]
    fn dead_rungs_are_drawn_and_marked_not_dropped() {
        let sem = sem();
        let v = view(&sem, "Main");
        let rungs: Vec<_> = v.layout.boxes.iter().filter(|b| b.kind == "RUNG").collect();
        assert_eq!(rungs.len(), 3, "every rung is rendered");
        for (b, dead) in rungs.iter().zip([false, true, true]) {
            assert_eq!(b.marks.iter().any(|m| m == "dead_rung"), dead, "{b:?}");
        }
        // The dead rung's contents are still drawn.
        assert!(v
            .layout
            .boxes
            .iter()
            .any(|b| b.id == "c9" && b.rung == Some(1)));
        assert!(v.svg.contains("data-mark=\"dead_rung\""));
        assert!(v.svg.contains("stroke-dasharray=\"6 4\""));
        assert!(v
            .canonical_text
            .contains("[rung:1] RUNG \"Rung 1\" rung=1 marks=dead_rung"));
        // Metadata: every SemIR mark is exported, mapped to its drawn node.
        let Some(shard) = sem.pou("Main") else {
            panic!("Main missing")
        };
        let semir: Vec<&ViewMark> = v.marks.iter().filter(|m| m.source == "semir").collect();
        assert_eq!(semir.len(), shard.marks().len());
        let dead: Vec<Option<&str>> = semir
            .iter()
            .filter(|m| m.kind == "dead_rung")
            .map(|m| m.node_id.as_deref())
            .collect();
        assert_eq!(dead, vec![Some("rung:1"), Some("rung:2")]);
    }

    #[test]
    fn dangling_pins_and_missing_endpoints_are_drawn() {
        let sem = sem();
        let v = view(&sem, "Logic");
        let by_id = |id: &str| v.layout.boxes.iter().find(|b| b.id == id).cloned();
        // All three source nodes stay, plus a placeholder for the ghost endpoint.
        for id in ["n1", "n2", "n3"] {
            assert!(by_id(id).is_some(), "node {id} dropped");
        }
        let Some(ghost) = by_id("missing:ghost") else {
            panic!("ghost endpoint not drawn: {:?}", v.layout.boxes)
        };
        assert_eq!(ghost.kind, "missing_endpoint");
        assert_eq!(ghost.marks, vec!["missing_endpoint".to_string()]);
        // n2 (no output) and n3 (no input) are dangling per SemIR.
        for id in ["n2", "n3"] {
            let b = by_id(id).unwrap_or_else(|| panic!("{id}"));
            assert!(b.marks.contains(&"dangling_pin".to_string()), "{b:?}");
        }
        // Both edges are drawn; the one to the ghost is marked dangling.
        let Some(e1) = by_id("edge:1") else {
            panic!("dangling edge dropped")
        };
        assert_eq!(e1.kind, "edge");
        assert!(e1.marks.contains(&"dangling_pin".to_string()));
        assert!(by_id("edge:0").is_some());
        assert!(v.svg.contains("data-mark=\"dangling_pin\""));
        assert!(v.svg.contains("data-kind=\"missing_endpoint\""));
        assert!(v.svg.contains("stroke-dasharray=\"5 3\""));
        assert!(v
            .marks
            .iter()
            .any(|m| m.source == "view" && m.node_id.as_deref() == Some("missing:ghost")));
        let Some(shard) = sem.pou("Logic") else {
            panic!("Logic missing")
        };
        assert_eq!(
            v.marks.iter().filter(|m| m.source == "semir").count(),
            shard.marks().len()
        );
        // SFC: a transition to a missing step is drawn, not skipped.
        let s = view(&sem, "Seq");
        assert!(s.layout.boxes.iter().any(|b| b.id == "missing:s9"));
        assert!(s
            .layout
            .boxes
            .iter()
            .any(|b| b.id == "t3" && b.kind == "edge"));
    }

    #[test]
    fn repeated_renders_are_byte_identical() {
        let opts = RenderOpts::default();
        let a = render_semir_project(&sem(), &opts, &mut FuelBudget::default());
        let b = render_semir_project(&sem(), &opts, &mut FuelBudget::default());
        let (Ok(a), Ok(b)) = (a, b) else {
            panic!("project render failed")
        };
        let s = sem();
        for _ in 0..3 {
            let Ok(c) = render_semir_project(&s, &opts, &mut FuelBudget::default()) else {
                panic!("project render failed")
            };
            assert_eq!(c, a);
        }
        assert_eq!(a, b);
        let ja = serde_json::to_string(&a).unwrap_or_default();
        let jb = serde_json::to_string(&b).unwrap_or_default();
        assert!(!ja.is_empty());
        assert_eq!(ja, jb);
        let names: Vec<&str> = a.pous.iter().map(|p| p.name.as_str()).collect();
        assert_eq!(
            names,
            vec!["Main", "Logic", "Seq", "Calc"],
            "declaration order"
        );
        // Same budget consumption every time.
        let mut b1 = FuelBudget::default();
        let mut b2 = FuelBudget::default();
        let _ = render_semir_project(&s, &opts, &mut b1);
        let _ = render_semir_project(&s, &opts, &mut b2);
        assert_eq!(b1, b2);
        assert!(b1.remaining_steps < FuelBudget::default().remaining_steps);
    }

    #[test]
    fn budget_exhaustion_returns_budget_exceeded() {
        let s = sem();
        let opts = RenderOpts::default();
        // Step budget: every amount below the real cost fails, never panics.
        let mut full = FuelBudget::default();
        let Ok(_) = render_semir_pou(&s, "Main", &opts, &mut full) else {
            panic!("render failed")
        };
        let cost = FuelBudget::default().remaining_steps - full.remaining_steps;
        assert!(cost > 10);
        for steps in [0, 1, cost / 2, cost - 1] {
            let mut b = FuelBudget::new(steps, 512, usize::MAX);
            expect_code(
                render_semir_pou(&s, "Main", &opts, &mut b),
                PlcErrorCode::BudgetExceeded,
            );
        }
        let mut exact = FuelBudget::new(cost, 512, usize::MAX);
        assert!(render_semir_pou(&s, "Main", &opts, &mut exact).is_ok());
        // Graph layout and project entry points are metered too.
        for name in ["Logic", "Seq", "Calc"] {
            let mut b = FuelBudget::new(3, 512, usize::MAX);
            expect_code(
                render_semir_pou(&s, name, &opts, &mut b),
                PlcErrorCode::BudgetExceeded,
            );
        }
        let mut b = FuelBudget::new(50, 512, usize::MAX);
        expect_code(
            render_semir_project(&s, &opts, &mut b),
            PlcErrorCode::BudgetExceeded,
        );
        // Byte budget (SVG bytes, PNG pixels).
        let mut b = FuelBudget::new(u64::MAX, 512, 64);
        expect_code(
            render_semir_pou(&s, "Main", &opts, &mut b),
            PlcErrorCode::BudgetExceeded,
        );
        let png = RenderOpts {
            png: true,
            ..RenderOpts::default()
        };
        let mut b = FuelBudget::new(u64::MAX, 512, 200_000);
        expect_code(
            render_semir_pou(&s, "Main", &png, &mut b),
            PlcErrorCode::BudgetExceeded,
        );
    }

    #[test]
    fn deep_nesting_hits_depth_budget_not_the_stack() {
        let mut node = coil("q", "Motor");
        for i in 0..300 {
            node = if i % 2 == 0 {
                LdNode::Series { items: vec![node] }
            } else {
                LdNode::Parallel {
                    branches: vec![node],
                }
            };
        }
        let mut p = project();
        p.pous.truncate(1);
        p.pous[0].body = PouBody::Ladder(vec![rung(0, node)]);
        let proj = ProjIR::from_project(&p, DialectProfile::IecStrict);
        // freeze itself needs room for the depth; render gets a smaller cap.
        let sem = match freeze(
            &proj,
            &FreezeOpts::default(),
            &mut FuelBudget::new(10_000_000, 4_096, usize::MAX),
        ) {
            Ok(s) => s,
            Err(e) => panic!("freeze: {e}"),
        };
        let mut b = FuelBudget::new(10_000_000, 64, usize::MAX);
        expect_code(
            render_semir_pou(&sem, "Main", &RenderOpts::default(), &mut b),
            PlcErrorCode::BudgetExceeded,
        );
    }

    #[test]
    fn dump_for_manual_review() {
        let Ok(dir) = std::env::var("PLC_RENDER_DUMP") else {
            return;
        };
        let opts = RenderOpts {
            png: true,
            ..RenderOpts::default()
        };
        let Ok(v) = render_semir_project(&sem(), &opts, &mut FuelBudget::default()) else {
            panic!("render failed")
        };
        for p in &v.pous {
            let _ = std::fs::write(
                format!("{dir}/{}.png", p.name),
                p.png.clone().unwrap_or_default(),
            );
            let _ = std::fs::write(format!("{dir}/{}.txt", p.name), &p.canonical_text);
            let _ = std::fs::write(format!("{dir}/{}.svg", p.name), &p.svg);
        }
    }

    #[test]
    fn png_channel_and_options_contract() {
        let s = sem();
        let opts = RenderOpts {
            png: true,
            ..RenderOpts::default()
        };
        let Ok(v) = render_semir_pou(&s, "main", &opts, &mut FuelBudget::default()) else {
            panic!("case-insensitive lookup + png failed")
        };
        let png = v.png.unwrap_or_default();
        assert!(png.starts_with(&[0x89, b'P', b'N', b'G']));
        expect_code(
            render_semir_pou(&s, "Nope", &opts, &mut FuelBudget::default()),
            PlcErrorCode::InvalidArgs,
        );
        let parsed: Result<RenderOpts, _> = serde_json::from_str("{}");
        assert!(matches!(parsed, Ok(ref o) if *o == RenderOpts::default()));
        assert!(serde_json::from_str::<RenderOpts>("{\"pngg\":true}").is_err());
        let parsed: Result<RenderOpts, _> =
            serde_json::from_str("{\"png\":true,\"text_max_lines\":0}");
        assert!(matches!(parsed, Ok(ref o) if o.png && o.text_max_lines == 0));
        // text_max_lines = 0 still renders (summary line only).
        let zero = RenderOpts {
            png: false,
            text_max_lines: 0,
        };
        let Ok(c) = render_semir_pou(&s, "Calc", &zero, &mut FuelBudget::default()) else {
            panic!("Calc failed")
        };
        assert!(c.svg.contains("more lines"));
    }
}
