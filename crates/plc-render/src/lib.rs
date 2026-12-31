//! Headless PLC diagram renderer producing three synchronized channels:
//! 1. Structured SVG (`data-id`, `data-tag`, `data-rung`, `data-kind`)
//! 2. Exact `RenderLayout` JSON bounding boxes for AI/VLM grounding
//! 3. Optional raster PNG via `resvg` with cached system fonts
//!
//! Text and attribute values are escaped by the `svg` crate (`&`, `<`, `>` in
//! text nodes; additionally `"` and `'` in attributes). Characters that are
//! illegal in XML 1.0 (C0 control characters other than whitespace) cannot be
//! escaped at all, so every user-provided string passes through [`xml_safe`]
//! before it reaches the SVG tree; otherwise `usvg` would reject the document.

use petgraph::graph::NodeIndex;
use petgraph::stable_graph::StableDiGraph;
use plc_ir::{CoilKind, ContactKind, LdNode, PinBinding, Pou, PouBody, Rung};
use resvg::{tiny_skia, usvg};
use rust_sugiyama::configure::Config as SugiyamaConfig;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::OnceLock;
use svg::node::element::{Group, Line, Polygon, Polyline, Rectangle, Text};
use svg::Document;
use svg::Node as _;
use thiserror::Error;

// ---------------------------------------------------------------------------
// Ladder geometry
// ---------------------------------------------------------------------------

/// Minimum width of one LD element cell (contact / coil / block).
const CELL_W: f64 = 128.0;
/// Minimum vertical pitch of one LD branch row.
const BRANCH_H: f64 = 64.0;
const RAIL_PAD_X: f64 = 36.0;
const RUNG_PAD_Y: f64 = 38.0;
/// Horizontal clearance between a parallel bus bar and the elements it encloses.
const PAR_PAD_X: f64 = 12.0;
/// Horizontal padding reserved around an operand label inside an LD cell.
const LABEL_PAD_X: f64 = 24.0;
/// Header (type name) height inside an LD function block body.
const BLOCK_HEADER_H: f64 = 30.0;
/// Vertical pitch between two pins of an LD function block.
const PIN_PITCH: f64 = 18.0;
/// Minimum pin stub length on either side of an LD function block body.
const PIN_STUB_MIN: f64 = 20.0;
/// Outer horizontal margin of an LD block cell (wire lead-in / lead-out).
const BLOCK_MARGIN_X: f64 = 8.0;
/// Free space kept below the lowest drawing of a branch before the next branch starts.
const BRANCH_GAP_Y: f64 = 22.0;
/// Vertical offset (relative to a branch top `y`) of the power-flow wire.
const WIRE_DY: f64 = 16.0;

const WIRE_COLOR: &str = "#1f2937";

/// Concrete monospace families first: `fontdb` maps the bare generic `monospace`
/// to "Courier New", which most headless Linux hosts lack, so text would silently
/// vanish from the PNG channel. `usvg` picks the first installed family.
const MONO_FONT: &str =
    "DejaVu Sans Mono, Liberation Mono, Noto Sans Mono, Menlo, Consolas, Courier New, monospace";

// ---------------------------------------------------------------------------
// Layered graph (FBD / SFC) geometry
// ---------------------------------------------------------------------------

const NODE_MIN_W: f64 = 132.0;
const NODE_H: f64 = 44.0;
/// Vertical gap between two Sugiyama layers (room for edge labels).
const LAYER_GAP: f64 = 56.0;
/// Minimum horizontal gap between two nodes of the same layer.
const NODE_GAP_X: f64 = 40.0;
const GRAPH_MARGIN_X: f64 = 40.0;
const GRAPH_TOP: f64 = 64.0;
const COMPONENT_GAP: f64 = 64.0;
const ARROW_LEN: f64 = 10.0;
const ARROW_HALF_W: f64 = 5.0;
/// Separation between parallel straight edges joining the same node pair.
const PARALLEL_EDGE_SEP: f64 = 10.0;
/// Separation between successive detour routes (lanes and vertical runs).
const DETOUR_SEP: f64 = 14.0;
const EDGE_COLOR: &str = "#475569";

#[derive(Debug, Error)]
pub enum RenderError {
    #[error("SVG parse error: {0}")]
    SvgParse(String),
    #[error("Zero-sized canvas cannot be rasterized")]
    ZeroSize,
    #[error("PNG encoding error: {0}")]
    PngEncode(String),
}

/// Exact pixel bounding box emitted alongside SVG for machine vision / LLM grounding.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LayoutBox {
    pub id: String,
    pub kind: String,
    pub label: String,
    pub rung: Option<usize>,
    pub x: f64,
    pub y: f64,
    pub w: f64,
    pub h: f64,
}

/// Machine-readable layout manifest paired with SVG output.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RenderLayout {
    pub pou: String,
    pub width: f64,
    pub height: f64,
    pub boxes: Vec<LayoutBox>,
}

/// Combined vector + structured layout + canonical text output for one POU.
#[derive(Debug, Clone)]
pub struct RenderedPou {
    pub svg: String,
    pub layout: RenderLayout,
    pub canonical_text: String,
}

/// One directed edge of a layered graph, optionally carrying a label
/// (FBD pin pair, SFC transition condition) and a stable id.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GraphEdge {
    pub from: String,
    pub to: String,
    pub label: Option<String>,
    pub id: Option<String>,
}

impl GraphEdge {
    pub fn new(from: impl Into<String>, to: impl Into<String>) -> Self {
        Self {
            from: from.into(),
            to: to.into(),
            label: None,
            id: None,
        }
    }
}

/// Render any [`Pou`] to structured SVG, bounding-box layout JSON, and canonical text.
pub fn render_pou(pou: &Pou) -> RenderedPou {
    match &pou.body {
        PouBody::Ladder(rungs) => render_ladder_pou(&pou.name, rungs),
        PouBody::Fbd(graph) => {
            let nodes: Vec<(String, String)> = graph
                .nodes
                .iter()
                .map(|n| (n.id.clone(), n.label.clone()))
                .collect();
            let edges: Vec<GraphEdge> = graph
                .edges
                .iter()
                .map(|e| {
                    let label = match (e.from_pin.as_deref(), e.to_pin.as_deref()) {
                        (Some(a), Some(b)) => Some(format!("{a} -> {b}")),
                        (Some(a), None) => Some(a.to_string()),
                        (None, Some(b)) => Some(b.to_string()),
                        (None, None) => None,
                    };
                    GraphEdge {
                        from: e.from_node.clone(),
                        to: e.to_node.clone(),
                        label,
                        id: None,
                    }
                })
                .collect();
            render_layered_graph_labeled(&pou.name, "fbd", &nodes, &edges)
        }
        PouBody::Sfc(chart) => {
            // Initial step(s) first: layering starts from them, so the chart reads top-down.
            let mut steps: Vec<_> = chart.steps.iter().collect();
            steps.sort_by_key(|s| !s.initial);
            let nodes: Vec<(String, String)> = steps
                .iter()
                .map(|s| (s.id.clone(), s.name.clone()))
                .collect();
            let edges: Vec<GraphEdge> = chart
                .transitions
                .iter()
                .map(|t| GraphEdge {
                    from: t.from_step.clone(),
                    to: t.to_step.clone(),
                    label: Some(t.condition.trim().to_string()).filter(|c| !c.is_empty()),
                    id: Some(t.id.clone()),
                })
                .collect();
            render_layered_graph_labeled(&pou.name, "sfc", &nodes, &edges)
        }
        PouBody::StructuredText(src) | PouBody::InstructionList(src) => {
            render_text_card(&pou.name, src)
        }
        PouBody::Empty => render_text_card(&pou.name, "(empty POU)"),
    }
}

// ---------------------------------------------------------------------------
// Text helpers
// ---------------------------------------------------------------------------

/// Replace characters that XML 1.0 forbids (and that therefore cannot be
/// escaped) with U+FFFD, and fold line breaks / tabs into spaces so a label
/// stays on one line. `&`, `<`, `>`, `"` and `'` are left alone: the `svg`
/// crate escapes them when serializing.
fn xml_safe(s: &str) -> String {
    s.chars()
        .map(|c| match c {
            '\t' | '\n' | '\r' => ' ',
            '\u{FFFE}' | '\u{FFFF}' => '\u{FFFD}',
            c if (c as u32) < 0x20 => '\u{FFFD}',
            c => c,
        })
        .collect()
}

/// Expand tabs to 4-column stops so code indentation survives `xml:space="preserve"`.
fn expand_tabs(line: &str) -> String {
    let mut out = String::with_capacity(line.len());
    let mut col = 0usize;
    for c in line.chars() {
        if c == '\t' {
            let n = 4 - (col % 4);
            out.extend(std::iter::repeat_n(' ', n));
            col += n;
        } else {
            out.push(c);
            col += 1;
        }
    }
    out
}

/// Make code indentation and column alignment survive SVG whitespace collapsing.
///
/// The `svg` crate pretty-prints `<text>` content on its own line, so
/// `xml:space="preserve"` would also keep those formatting newlines. Instead,
/// leading indentation and every run of two or more spaces become U+00A0
/// (no-break space), which XML/SVG never collapse; single spaces stay as-is.
fn preserve_spaces(line: &str) -> String {
    let chars: Vec<char> = line.chars().collect();
    let mut out = String::with_capacity(line.len());
    let mut leading = true;
    for (i, &c) in chars.iter().enumerate() {
        if c == ' ' {
            let prev_space = i > 0 && chars[i - 1] == ' ';
            let next_space = chars.get(i + 1) == Some(&' ');
            if leading || prev_space || next_space {
                out.push('\u{00A0}');
            } else {
                out.push(' ');
            }
        } else {
            leading = false;
            out.push(c);
        }
    }
    out
}

/// Deterministic monospace text width estimate (no font metrics needed headless).
/// ASCII glyphs are ~0.62em wide in common monospace fonts; wide (CJK etc.) glyphs ~1em.
fn text_width(s: &str, font_size: f64) -> f64 {
    s.chars()
        .map(|c| if c.is_ascii() { 0.62 } else { 1.05 })
        .sum::<f64>()
        * font_size
}

fn wire(x1: f64, y1: f64, x2: f64, y2: f64) -> Line {
    Line::new()
        .set("x1", x1)
        .set("y1", y1)
        .set("x2", x2)
        .set("y2", y2)
        .set("stroke", WIRE_COLOR)
        .set("stroke-width", 2)
}

// ---------------------------------------------------------------------------
// Ladder Diagram
// ---------------------------------------------------------------------------

/// Deterministic power-rail Ladder Diagram renderer (never uses generic force/Sugiyama layout).
fn render_ladder_pou(pou_name: &str, rungs: &[Rung]) -> RenderedPou {
    let mut boxes = Vec::new();
    let mut canonical_lines = Vec::new();
    let title = xml_safe(&format!("POU: {pou_name} (LD)"));
    let headers: Vec<String> = rungs
        .iter()
        .map(|rung| {
            xml_safe(&format!(
                "R{}{}",
                rung.number,
                rung.comment
                    .as_deref()
                    .map(|c| format!(" · {c}"))
                    .unwrap_or_default()
            ))
        })
        .collect();

    // Every rung shares one pair of vertical power rails, so the canvas width is
    // driven by the widest rung (and by headers that must not spill past the rail).
    let mut inner_w = 4.0 * CELL_W;
    let mut rung_heights: Vec<f64> = Vec::with_capacity(rungs.len());
    for (rung, header) in rungs.iter().zip(&headers) {
        let size = measure_ld(&rung.root);
        inner_w = inner_w.max(size.w).max(text_width(header, 11.0) + 16.0);
        rung_heights.push(size.h.max(BRANCH_H) + RUNG_PAD_Y);
    }
    let width = (RAIL_PAD_X * 2.0 + inner_w).max(text_width(&title, 14.0) + RAIL_PAD_X * 2.0);
    let total_h: f64 = 52.0 + rung_heights.iter().sum::<f64>().max(100.0);
    let right_rail = width - RAIL_PAD_X;

    let mut doc = Document::new()
        .set("viewBox", (0, 0, width, total_h))
        .set("width", width)
        .set("height", total_h)
        .set("xmlns", "http://www.w3.org/2000/svg");

    doc = doc.add(
        Rectangle::new()
            .set("x", 0)
            .set("y", 0)
            .set("width", width)
            .set("height", total_h)
            .set("fill", "#ffffff"),
    );
    doc = doc.add(
        Text::new(title)
            .set("x", RAIL_PAD_X)
            .set("y", 26.0)
            .set("font-family", MONO_FONT)
            .set("font-size", 14)
            .set("font-weight", "bold")
            .set("fill", "#111827"),
    );

    // Left and right power rails
    for rail_x in [RAIL_PAD_X, right_rail] {
        doc = doc.add(
            Line::new()
                .set("x1", rail_x)
                .set("y1", 40.0)
                .set("x2", rail_x)
                .set("y2", total_h - 16.0)
                .set("stroke", "#111827")
                .set("stroke-width", 3)
                .set("data-kind", "RAIL"),
        );
    }

    let mut cursor_y = 52.0;
    for ((rung, header), rh) in rungs.iter().zip(headers).zip(rung_heights) {
        canonical_lines.push(format!(
            "Rung {}: {}",
            rung.number,
            rung.to_canonical_text()
        ));
        let base_y = cursor_y + 28.0;
        let mut g = Group::new().set("data-rung", rung.number);
        g.append(
            Text::new(header)
                .set("x", RAIL_PAD_X + 8.0)
                .set("y", cursor_y + 12.0)
                .set("font-family", MONO_FONT)
                .set("font-size", 11)
                .set("fill", "#4b5563"),
        );

        let end_x = draw_ld_node(
            &mut g,
            &rung.root,
            rung.number,
            RAIL_PAD_X,
            base_y,
            &mut boxes,
        );
        // Connect tail wire to right power rail
        if end_x < right_rail {
            g.append(wire(end_x, base_y + WIRE_DY, right_rail, base_y + WIRE_DY));
        }
        doc = doc.add(g);
        cursor_y += rh;
    }

    RenderedPou {
        svg: doc.to_string(),
        layout: RenderLayout {
            pou: pou_name.to_string(),
            width,
            height: total_h,
            boxes,
        },
        canonical_text: canonical_lines.join("\n"),
    }
}

/// Measured footprint of an LD sub-tree: `w` horizontal span, `h` vertical
/// pitch (distance from this sub-tree's top `y` to where a following branch may start).
#[derive(Debug, Clone, Copy, PartialEq)]
struct LdSize {
    w: f64,
    h: f64,
}

/// Width of a contact / coil cell, widened so that long operands never overlap neighbours.
fn ld_element_width(operand: &str) -> f64 {
    CELL_W.max(text_width(&xml_safe(operand), 11.0) + LABEL_PAD_X)
}

/// Pre-computed geometry of an LD function block cell.
#[derive(Debug, Clone, Copy, PartialEq)]
struct BlockMetrics {
    /// Input pin stub length (left of the body).
    stub_in: f64,
    /// Output pin stub length (right of the body).
    stub_out: f64,
    body_w: f64,
    body_h: f64,
    /// Total cell width including margins.
    width: f64,
    /// Vertical pitch consumed by the block (see [`LdSize::h`]).
    pitch: f64,
}

impl BlockMetrics {
    fn inner_w(&self) -> f64 {
        self.stub_in + self.body_w + self.stub_out
    }
}

struct BlockSpec<'a> {
    id: &'a str,
    name: &'a str,
    instance: Option<&'a str>,
    inputs: &'a [PinBinding],
    outputs: &'a [PinBinding],
}

fn max_text_width<'a>(items: impl Iterator<Item = &'a str>, font_size: f64) -> f64 {
    items
        .map(|s| text_width(&xml_safe(s), font_size))
        .fold(0.0, f64::max)
}

fn block_metrics(spec: &BlockSpec<'_>) -> BlockMetrics {
    let in_pin_w = max_text_width(spec.inputs.iter().map(|p| p.pin.as_str()), 10.0);
    let out_pin_w = max_text_width(spec.outputs.iter().map(|p| p.pin.as_str()), 10.0);
    let in_op_w = max_text_width(spec.inputs.iter().map(|p| p.operand.as_str()), 10.0);
    let out_op_w = max_text_width(spec.outputs.iter().map(|p| p.operand.as_str()), 10.0);
    let name_w = text_width(&xml_safe(spec.name), 12.0);
    let inst_w = spec
        .instance
        .map(|i| text_width(&xml_safe(i), 11.0))
        .unwrap_or(0.0);

    let body_w = 56.0_f64.max(name_w + 16.0).max(in_pin_w + out_pin_w + 20.0);
    let stub_in = if spec.inputs.is_empty() {
        PIN_STUB_MIN
    } else {
        PIN_STUB_MIN.max(in_op_w + 10.0)
    };
    let stub_out = if spec.outputs.is_empty() {
        PIN_STUB_MIN
    } else {
        PIN_STUB_MIN.max(out_op_w + 10.0)
    };
    let rows = spec.inputs.len().max(spec.outputs.len());
    let body_h = if rows == 0 {
        36.0
    } else {
        BLOCK_HEADER_H + (rows as f64) * PIN_PITCH + 6.0
    };
    let inner = stub_in + body_w + stub_out;
    let width = CELL_W
        .max(inner + 2.0 * BLOCK_MARGIN_X)
        .max(inst_w + 2.0 * BLOCK_MARGIN_X);
    // Body top sits at y + 2; reserve room for the next branch's instance label.
    let pitch = BRANCH_H.max(2.0 + body_h + BRANCH_GAP_Y);
    BlockMetrics {
        stub_in,
        stub_out,
        body_w,
        body_h,
        width,
        pitch,
    }
}

fn block_spec(node: &LdNode) -> Option<BlockSpec<'_>> {
    match node {
        LdNode::Block {
            id,
            name,
            instance,
            inputs,
            outputs,
        } => Some(BlockSpec {
            id,
            name,
            instance: instance.as_deref(),
            inputs,
            outputs,
        }),
        _ => None,
    }
}

fn measure_ld(node: &LdNode) -> LdSize {
    match node {
        LdNode::Empty => LdSize {
            w: 0.0,
            h: BRANCH_H,
        },
        LdNode::Contact { operand, .. } | LdNode::Coil { operand, .. } => LdSize {
            w: ld_element_width(operand),
            h: BRANCH_H,
        },
        LdNode::Block { .. } => block_spec(node)
            .map(|s| block_metrics(&s))
            .map(|m| LdSize {
                w: m.width,
                h: m.pitch,
            })
            .unwrap_or(LdSize {
                w: CELL_W,
                h: BRANCH_H,
            }),
        LdNode::Series { items } => {
            let sizes: Vec<LdSize> = items.iter().map(measure_ld).collect();
            LdSize {
                w: sizes.iter().map(|s| s.w).sum(),
                h: sizes.iter().map(|s| s.h).fold(BRANCH_H, f64::max),
            }
        }
        LdNode::Parallel { branches } => {
            if branches.is_empty() {
                return LdSize {
                    w: 0.0,
                    h: BRANCH_H,
                };
            }
            let sizes: Vec<LdSize> = branches.iter().map(measure_ld).collect();
            LdSize {
                w: sizes.iter().map(|s| s.w).fold(0.0, f64::max) + 2.0 * PAR_PAD_X,
                h: sizes.iter().map(|s| s.h).sum::<f64>().max(BRANCH_H),
            }
        }
    }
}

fn draw_ld_node(
    parent: &mut Group,
    node: &LdNode,
    rung_num: usize,
    x: f64,
    y: f64,
    boxes: &mut Vec<LayoutBox>,
) -> f64 {
    let mid_y = y + WIRE_DY;
    match node {
        LdNode::Empty => x,
        LdNode::Series { items } => {
            let mut cur_x = x;
            for item in items {
                cur_x = draw_ld_node(parent, item, rung_num, cur_x, y, boxes);
            }
            cur_x
        }
        LdNode::Parallel { branches } => {
            if branches.is_empty() {
                return x;
            }
            let span_w = measure_ld(node).w;
            let end_x = x + span_w;
            let left_bus = x + PAR_PAD_X;
            let right_bus = end_x - PAR_PAD_X;
            let mut cur_y = y;
            let mut branch_mids = Vec::with_capacity(branches.len());
            for br in branches {
                let bm = cur_y + WIRE_DY;
                branch_mids.push(bm);
                let bx = draw_ld_node(parent, br, rung_num, left_bus, cur_y, boxes);
                if bx < right_bus {
                    parent.append(wire(bx, bm, right_bus, bm));
                }
                // Each branch advances by its own measured pitch, so tall blocks
                // never collide with the branch below.
                cur_y += measure_ld(br).h;
            }
            if let (Some(&first_m), Some(&last_m)) = (branch_mids.first(), branch_mids.last()) {
                parent.append(wire(left_bus, first_m, left_bus, last_m));
                parent.append(wire(right_bus, first_m, right_bus, last_m));
                parent.append(wire(x, mid_y, left_bus, mid_y));
                parent.append(wire(right_bus, mid_y, end_x, mid_y));
            }
            end_x
        }
        LdNode::Contact {
            id,
            operand,
            contact_kind,
        } => {
            let sym = match contact_kind {
                ContactKind::Normal => "| |",
                ContactKind::Negated => "|/|",
                ContactKind::RisingEdge => "|P|",
                ContactKind::FallingEdge => "|N|",
            };
            let elem = LdElement {
                id,
                operand,
                kind: contact_kind.mnemonic(),
                sym,
                sym_color: "#0f172a",
                label_color: "#1d4ed8",
            };
            draw_ld_element(parent, &elem, rung_num, x, y, boxes)
        }
        LdNode::Coil {
            id,
            operand,
            coil_kind,
        } => {
            let sym = match coil_kind {
                CoilKind::Normal => "( )",
                CoilKind::Negated => "(/)",
                CoilKind::Set => "(S)",
                CoilKind::Reset => "(R)",
            };
            let elem = LdElement {
                id,
                operand,
                kind: coil_kind.mnemonic(),
                sym,
                sym_color: "#991b1b",
                label_color: "#b91c1c",
            };
            draw_ld_element(parent, &elem, rung_num, x, y, boxes)
        }
        LdNode::Block { .. } => match block_spec(node) {
            Some(spec) => draw_ld_block(parent, &spec, rung_num, x, y, boxes),
            None => x,
        },
    }
}

/// A two-terminal LD element (contact or coil).
struct LdElement<'a> {
    id: &'a str,
    operand: &'a str,
    kind: &'a str,
    sym: &'a str,
    sym_color: &'a str,
    label_color: &'a str,
}

fn draw_ld_element(
    parent: &mut Group,
    e: &LdElement<'_>,
    rung_num: usize,
    x: f64,
    y: f64,
    boxes: &mut Vec<LayoutBox>,
) -> f64 {
    let mid_y = y + WIRE_DY;
    let w = ld_element_width(e.operand);
    let cx = x + w / 2.0;
    let operand = xml_safe(e.operand);
    let eg = Group::new()
        .set("data-id", xml_safe(e.id))
        .set("data-tag", operand.as_str())
        .set("data-kind", e.kind)
        .add(wire(x, mid_y, cx - 18.0, mid_y))
        .add(wire(cx + 18.0, mid_y, x + w, mid_y))
        .add(
            Text::new(e.sym)
                .set("x", cx)
                .set("y", mid_y + 5.0)
                .set("text-anchor", "middle")
                .set("font-family", MONO_FONT)
                .set("font-size", 15)
                .set("fill", e.sym_color),
        )
        .add(
            Text::new(operand.as_str())
                .set("x", cx)
                .set("y", y + 4.0)
                .set("text-anchor", "middle")
                .set("font-family", MONO_FONT)
                .set("font-size", 11)
                .set("fill", e.label_color),
        );
    parent.append(eg);
    boxes.push(LayoutBox {
        id: e.id.to_string(),
        kind: e.kind.to_string(),
        label: e.operand.to_string(),
        rung: Some(rung_num),
        x: x + 8.0,
        y: y - 8.0,
        w: w - 16.0,
        h: 40.0,
    });
    x + w
}

/// Draw an IEC 61131-3 LD function / function block call: optional instance
/// name above the body, type name in the header, input pins (stub + operand)
/// on the left and output pins on the right. Power flow enters/leaves at the
/// header row (implicit EN/ENO).
fn draw_ld_block(
    parent: &mut Group,
    spec: &BlockSpec<'_>,
    rung_num: usize,
    x: f64,
    y: f64,
    boxes: &mut Vec<LayoutBox>,
) -> f64 {
    let m = block_metrics(spec);
    let mid_y = y + WIRE_DY;
    let ox = x + (m.width - m.inner_w()) / 2.0;
    let box_x = ox + m.stub_in;
    let box_top = y + 2.0;
    let box_right = box_x + m.body_w;
    let body_cx = box_x + m.body_w / 2.0;
    let pin_y = |i: usize| box_top + BLOCK_HEADER_H + PIN_PITCH / 2.0 + (i as f64) * PIN_PITCH;

    let name = xml_safe(spec.name);
    let mut eg = Group::new()
        .set("data-id", xml_safe(spec.id))
        .set("data-kind", "BLOCK")
        .set("data-type", name.as_str());
    if let Some(inst) = spec.instance {
        eg = eg.set("data-tag", xml_safe(inst));
    }
    eg = eg
        .add(wire(x, mid_y, box_x, mid_y))
        .add(wire(box_right, mid_y, x + m.width, mid_y))
        .add(
            Rectangle::new()
                .set("x", box_x)
                .set("y", box_top)
                .set("width", m.body_w)
                .set("height", m.body_h)
                .set("rx", 4)
                .set("fill", "#eff6ff")
                .set("stroke", "#2563eb")
                .set("stroke-width", 1.5),
        )
        .add(
            Text::new(name.as_str())
                .set("x", body_cx)
                .set("y", box_top + 19.0)
                .set("text-anchor", "middle")
                .set("font-family", MONO_FONT)
                .set("font-size", 12)
                .set("font-weight", "bold")
                .set("fill", "#1e3a8a"),
        );
    if !spec.inputs.is_empty() || !spec.outputs.is_empty() {
        eg = eg.add(
            Line::new()
                .set("x1", box_x)
                .set("y1", box_top + BLOCK_HEADER_H - 4.0)
                .set("x2", box_right)
                .set("y2", box_top + BLOCK_HEADER_H - 4.0)
                .set("stroke", "#93c5fd")
                .set("stroke-width", 1),
        );
    }

    let mut bb_left = ox;
    let mut bb_right = box_right + m.stub_out;
    let mut bb_top = box_top;
    if let Some(inst) = spec.instance {
        let inst = xml_safe(inst);
        let inst_w = text_width(&inst, 11.0);
        eg = eg.add(
            Text::new(inst.as_str())
                .set("x", body_cx)
                .set("y", y - 2.0)
                .set("text-anchor", "middle")
                .set("font-family", MONO_FONT)
                .set("font-size", 11)
                .set("fill", "#1d4ed8"),
        );
        bb_left = bb_left.min(body_cx - inst_w / 2.0);
        bb_right = bb_right.max(body_cx + inst_w / 2.0);
        bb_top = y - 12.0;
    }

    let mut pin_boxes = Vec::new();
    for (i, p) in spec.inputs.iter().enumerate() {
        let py = pin_y(i);
        let pin = xml_safe(&p.pin);
        let operand = xml_safe(&p.operand);
        eg = eg.add(
            Group::new()
                .set("data-pin", pin.as_str())
                .set("data-dir", "in")
                .set("data-tag", operand.as_str())
                .add(wire(ox, py, box_x, py))
                .add(
                    Text::new(operand.as_str())
                        .set("x", box_x - 4.0)
                        .set("y", py - 3.0)
                        .set("text-anchor", "end")
                        .set("font-family", MONO_FONT)
                        .set("font-size", 10)
                        .set("fill", "#1d4ed8"),
                )
                .add(
                    Text::new(pin.as_str())
                        .set("x", box_x + 5.0)
                        .set("y", py + 4.0)
                        .set("font-family", MONO_FONT)
                        .set("font-size", 10)
                        .set("fill", "#1e3a8a"),
                ),
        );
        pin_boxes.push(LayoutBox {
            id: format!("{}.in.{}", spec.id, p.pin),
            kind: "PIN_IN".into(),
            label: format!("{}:={}", p.pin, p.operand),
            rung: Some(rung_num),
            x: ox,
            y: py - 12.0,
            w: m.stub_in,
            h: 16.0,
        });
    }
    for (i, p) in spec.outputs.iter().enumerate() {
        let py = pin_y(i);
        let pin = xml_safe(&p.pin);
        let operand = xml_safe(&p.operand);
        eg = eg.add(
            Group::new()
                .set("data-pin", pin.as_str())
                .set("data-dir", "out")
                .set("data-tag", operand.as_str())
                .add(wire(box_right, py, box_right + m.stub_out, py))
                .add(
                    Text::new(operand.as_str())
                        .set("x", box_right + 4.0)
                        .set("y", py - 3.0)
                        .set("font-family", MONO_FONT)
                        .set("font-size", 10)
                        .set("fill", "#b91c1c"),
                )
                .add(
                    Text::new(pin.as_str())
                        .set("x", box_right - 5.0)
                        .set("y", py + 4.0)
                        .set("text-anchor", "end")
                        .set("font-family", MONO_FONT)
                        .set("font-size", 10)
                        .set("fill", "#1e3a8a"),
                ),
        );
        pin_boxes.push(LayoutBox {
            id: format!("{}.out.{}", spec.id, p.pin),
            kind: "PIN_OUT".into(),
            label: format!("{}=>{}", p.pin, p.operand),
            rung: Some(rung_num),
            x: box_right,
            y: py - 12.0,
            w: m.stub_out,
            h: 16.0,
        });
    }
    parent.append(eg);

    // Outer bounding box: instance label + pin stubs + body.
    boxes.push(LayoutBox {
        id: spec.id.to_string(),
        kind: "BLOCK".into(),
        label: match spec.instance {
            Some(inst) => format!("{inst}: {}", spec.name),
            None => spec.name.to_string(),
        },
        rung: Some(rung_num),
        x: bb_left,
        y: bb_top,
        w: bb_right - bb_left,
        h: box_top + m.body_h - bb_top,
    });
    boxes.extend(pin_boxes);
    x + m.width
}

// ---------------------------------------------------------------------------
// Layered graphs (FBD / SFC / call graphs)
// ---------------------------------------------------------------------------

/// Sugiyama layered graph layout via `rust-sugiyama` for FBD, SFC, and call graphs.
pub fn render_layered_graph(
    title: &str,
    kind: &str,
    nodes: &[(String, String)],
    edges: &[(String, String)],
) -> RenderedPou {
    let edges: Vec<GraphEdge> = edges
        .iter()
        .map(|(u, v)| GraphEdge::new(u.as_str(), v.as_str()))
        .collect();
    render_layered_graph_labeled(title, kind, nodes, &edges)
}

/// Axis-aligned node rectangle in canvas coordinates.
#[derive(Debug, Clone, Copy, PartialEq)]
struct NodeRect {
    cx: f64,
    cy: f64,
    w: f64,
    h: f64,
    layer: usize,
}

impl NodeRect {
    fn left(&self) -> f64 {
        self.cx - self.w / 2.0
    }
    fn right(&self) -> f64 {
        self.cx + self.w / 2.0
    }
    fn top(&self) -> f64 {
        self.cy - self.h / 2.0
    }
    fn bottom(&self) -> f64 {
        self.cy + self.h / 2.0
    }
}

fn graph_node_width(label: &str) -> f64 {
    NODE_MIN_W.max(text_width(&xml_safe(label), 12.0) + 28.0)
}

/// Point where the ray `p + t·u` (t ≥ 0, `p` inside `r`) leaves the rectangle `r`.
fn rect_exit(r: &NodeRect, p: (f64, f64), u: (f64, f64)) -> (f64, f64) {
    let hw = r.w / 2.0;
    let hh = r.h / 2.0;
    let tx = if u.0 > 1e-9 {
        (r.cx + hw - p.0) / u.0
    } else if u.0 < -1e-9 {
        (r.cx - hw - p.0) / u.0
    } else {
        f64::INFINITY
    };
    let ty = if u.1 > 1e-9 {
        (r.cy + hh - p.1) / u.1
    } else if u.1 < -1e-9 {
        (r.cy - hh - p.1) / u.1
    } else {
        f64::INFINITY
    };
    let t = tx.min(ty);
    if t.is_finite() {
        let t = t.max(0.0);
        (p.0 + t * u.0, p.1 + t * u.1)
    } else {
        p
    }
}

fn fmt_points(points: &[(f64, f64)]) -> String {
    points
        .iter()
        .map(|(x, y)| format!("{x:.2},{y:.2}"))
        .collect::<Vec<_>>()
        .join(" ")
}

/// Solid triangular arrow head whose tip sits exactly on `tip`, pointing along unit `u`.
/// (`resvg` ignores SVG `<marker>`, so heads are explicit polygons.)
fn arrow_head(tip: (f64, f64), u: (f64, f64)) -> Polygon {
    let base = (tip.0 - u.0 * ARROW_LEN, tip.1 - u.1 * ARROW_LEN);
    let n = (-u.1, u.0);
    let pts = [
        tip,
        (base.0 + n.0 * ARROW_HALF_W, base.1 + n.1 * ARROW_HALF_W),
        (base.0 - n.0 * ARROW_HALF_W, base.1 - n.1 * ARROW_HALF_W),
    ];
    Polygon::new()
        .set("points", fmt_points(&pts))
        .set("fill", EDGE_COLOR)
        .set("data-kind", "arrow")
}

fn edge_label_parts(label: &str, cx: f64, cy: f64) -> (Rectangle, Text, f64, f64) {
    let w = text_width(label, 10.0) + 8.0;
    let h = 14.0;
    let bg = Rectangle::new()
        .set("x", cx - w / 2.0)
        .set("y", cy - h / 2.0)
        .set("width", w)
        .set("height", h)
        .set("rx", 3)
        .set("fill", "#ffffff")
        .set("fill-opacity", 0.9)
        .set("stroke", "#cbd5e1")
        .set("stroke-width", 0.8);
    let txt = Text::new(label)
        .set("x", cx)
        .set("y", cy + 3.5)
        .set("text-anchor", "middle")
        .set("font-family", MONO_FONT)
        .set("font-size", 10)
        .set("fill", "#334155");
    (bg, txt, w, h)
}

/// Back edges of a depth-first traversal that starts from vertices without
/// incoming edges (in declaration order) and then from every remaining vertex.
fn find_back_edges(
    order: &[(&str, &str)],
    idx_map: &BTreeMap<String, NodeIndex>,
    edges: &[GraphEdge],
) -> BTreeSet<(NodeIndex, NodeIndex)> {
    let mut adj: BTreeMap<NodeIndex, Vec<NodeIndex>> = BTreeMap::new();
    let mut has_incoming = BTreeSet::new();
    for e in edges {
        if e.from == e.to {
            continue;
        }
        if let (Some(&a), Some(&b)) = (idx_map.get(&e.from), idx_map.get(&e.to)) {
            let out = adj.entry(a).or_default();
            if !out.contains(&b) {
                out.push(b);
            }
            has_incoming.insert(b);
        }
    }
    let ids: Vec<NodeIndex> = order
        .iter()
        .filter_map(|(id, _)| idx_map.get(*id).copied())
        .collect();
    let roots = ids
        .iter()
        .filter(|ni| !has_incoming.contains(*ni))
        .chain(ids.iter().filter(|ni| has_incoming.contains(*ni)));

    // 1 = on the DFS stack, 2 = finished.
    let mut state: BTreeMap<NodeIndex, u8> = BTreeMap::new();
    let mut back = BTreeSet::new();
    for &root in roots {
        if state.contains_key(&root) {
            continue;
        }
        state.insert(root, 1);
        let mut stack: Vec<(NodeIndex, usize)> = vec![(root, 0)];
        while let Some(&(v, i)) = stack.last() {
            match adj.get(&v).and_then(|out| out.get(i)).copied() {
                Some(w) => {
                    if let Some(top) = stack.last_mut() {
                        top.1 += 1;
                    }
                    match state.get(&w).copied() {
                        None => {
                            state.insert(w, 1);
                            stack.push((w, 0));
                        }
                        Some(1) => {
                            back.insert((v, w));
                        }
                        Some(_) => {}
                    }
                }
                None => {
                    state.insert(v, 2);
                    stack.pop();
                }
            }
        }
    }
    back
}

/// Layered (Sugiyama) graph renderer with directed polygon arrow heads clipped to
/// node borders and optional edge labels.
///
/// Edges between adjacent layers are straight segments; edges that skip layers,
/// stay within one layer, or loop back to their source are routed orthogonally
/// through the free inter-layer channels and a vertical run right of every node,
/// so no edge ever crosses a node body.
pub fn render_layered_graph_labeled(
    title: &str,
    kind: &str,
    nodes: &[(String, String)],
    edges: &[GraphEdge],
) -> RenderedPou {
    let mut g = StableDiGraph::<(String, String), ()>::new();
    let mut idx_map: BTreeMap<String, NodeIndex> = BTreeMap::new();
    let mut unique_nodes: Vec<(&str, &str)> = Vec::new();
    for (id, label) in nodes {
        if idx_map.contains_key(id) {
            continue;
        }
        idx_map.insert(id.clone(), g.add_node((id.clone(), label.clone())));
        unique_nodes.push((id.as_str(), label.as_str()));
    }
    // Deterministic cycle breaking: DFS from source vertices (then declaration
    // order) and keep back edges out of the layering, so loops such as an SFC
    // return-to-initial-step are drawn as detours while the chart flows top-down
    // from its first (initial) node.
    let back_edges = find_back_edges(&unique_nodes, &idx_map, edges);
    let mut seen_pairs = BTreeSet::new();
    for e in edges {
        if e.from == e.to {
            continue;
        }
        if let (Some(&a), Some(&b)) = (idx_map.get(&e.from), idx_map.get(&e.to)) {
            if !back_edges.contains(&(a, b))
                && seen_pairs.insert((a, b))
                && !seen_pairs.contains(&(b, a))
            {
                g.add_edge(a, b, ());
            }
        }
    }

    let widths: BTreeMap<NodeIndex, f64> = idx_map
        .values()
        .filter_map(|&ni| g.node_weight(ni).map(|v| (ni, graph_node_width(&v.1))))
        .collect();
    let cfg = SugiyamaConfig {
        vertex_spacing: NODE_GAP_X,
        ..Default::default()
    };
    // A graph without edges needs no layering; every vertex goes through the
    // deterministic fallback placement below.
    let layouts = if g.edge_count() == 0 {
        Vec::new()
    } else {
        rust_sugiyama::from_graph(
            &g,
            &|_idx: NodeIndex, v: &(String, String)| (graph_node_width(&v.1), NODE_H),
            &cfg,
        )
    };

    // Normalize every connected component: rank raw y values into layer indices,
    // scale raw x so same-layer neighbours never overlap, sweep to enforce the
    // minimum gap, then pack components left to right.
    let layer_y = |li: usize| GRAPH_TOP + (li as f64) * (NODE_H + LAYER_GAP) + NODE_H / 2.0;
    let mut rects: BTreeMap<NodeIndex, NodeRect> = BTreeMap::new();
    let mut offset_x = GRAPH_MARGIN_X;
    let mut max_layers = 1usize;
    for (coords, _w, _h) in layouts {
        if coords.is_empty() {
            continue;
        }
        let mut ys: Vec<f64> = coords.iter().map(|(_, (_, y))| *y).collect();
        ys.sort_by(f64::total_cmp);
        ys.dedup_by(|a, b| (*a - *b).abs() < 0.5);
        let mut layers: Vec<Vec<(NodeIndex, f64)>> = vec![Vec::new(); ys.len()];
        for (nidx, (x, y)) in &coords {
            let li = ys.iter().position(|ly| (ly - y).abs() < 0.5).unwrap_or(0);
            layers[li].push((*nidx, *x));
        }
        max_layers = max_layers.max(ys.len());
        let w_of = |ni: &NodeIndex| widths.get(ni).copied().unwrap_or(NODE_MIN_W);
        let mut scale = 1.0_f64;
        for layer in &mut layers {
            layer.sort_by(|a, b| a.1.total_cmp(&b.1).then(a.0.cmp(&b.0)));
            for pair in layer.windows(2) {
                let dx = pair[1].1 - pair[0].1;
                if dx > 1e-6 {
                    let need = (w_of(&pair[0].0) + w_of(&pair[1].0)) / 2.0 + NODE_GAP_X;
                    scale = scale.max(need / dx);
                }
            }
        }
        let mut placed: Vec<(NodeIndex, usize, f64, f64)> = Vec::new();
        for (li, layer) in layers.iter().enumerate() {
            let mut prev: Option<(f64, f64)> = None;
            for (nidx, x) in layer {
                let w = w_of(nidx);
                let sx = x * scale;
                let cx = match prev {
                    Some((pcx, pw)) => sx.max(pcx + (pw + w) / 2.0 + NODE_GAP_X),
                    None => sx,
                };
                placed.push((*nidx, li, cx, w));
                prev = Some((cx, w));
            }
        }
        let min_left = placed
            .iter()
            .map(|(_, _, cx, w)| cx - w / 2.0)
            .fold(f64::INFINITY, f64::min);
        let shift = offset_x - min_left;
        let mut right = offset_x;
        for (nidx, li, cx, w) in placed {
            let r = NodeRect {
                cx: cx + shift,
                cy: layer_y(li),
                w,
                h: NODE_H,
                layer: li,
            };
            right = right.max(r.right());
            rects.insert(nidx, r);
        }
        offset_x = right + COMPONENT_GAP;
    }
    // Any vertex the layout engine did not return is still drawn (never silently dropped).
    for (id, _) in &unique_nodes {
        if let Some(&ni) = idx_map.get(*id) {
            if let std::collections::btree_map::Entry::Vacant(slot) = rects.entry(ni) {
                let w = widths.get(&ni).copied().unwrap_or(NODE_MIN_W);
                slot.insert(NodeRect {
                    cx: offset_x + w / 2.0,
                    cy: layer_y(0),
                    w,
                    h: NODE_H,
                    layer: 0,
                });
                offset_x += w + COMPONENT_GAP;
            }
        }
    }
    let nodes_right = rects
        .values()
        .map(NodeRect::right)
        .fold(GRAPH_MARGIN_X, f64::max);

    // Edge routing.
    let mut pair_totals: BTreeMap<(String, String), usize> = BTreeMap::new();
    for e in edges {
        let key = if e.from <= e.to {
            (e.from.clone(), e.to.clone())
        } else {
            (e.to.clone(), e.from.clone())
        };
        *pair_totals.entry(key).or_insert(0) += 1;
    }
    let mut pair_seen: BTreeMap<(String, String), usize> = BTreeMap::new();
    let mut detours = 0usize;
    let is_straight = |e: &GraphEdge, a: &NodeRect, b: &NodeRect| {
        e.from != e.to && a.layer.abs_diff(b.layer) == 1
    };
    let total_detours = edges
        .iter()
        .filter(|e| {
            match (
                idx_map.get(&e.from).and_then(|ni| rects.get(ni)),
                idx_map.get(&e.to).and_then(|ni| rects.get(ni)),
            ) {
                (Some(a), Some(b)) => !is_straight(e, a, b),
                _ => false,
            }
        })
        .count();
    // Vertical detour runs sit right of every node; their labels sit right of every run.
    let runs_right = nodes_right + 28.0 + (total_detours.saturating_sub(1) as f64) * DETOUR_SEP;
    let mut edge_groups: Vec<Group> = Vec::new();
    let mut label_boxes: Vec<LayoutBox> = Vec::new();
    let mut max_right = nodes_right;
    let mut max_bottom = layer_y(max_layers.saturating_sub(1)) + NODE_H / 2.0;

    for (ei, e) in edges.iter().enumerate() {
        let (Some(a), Some(b)) = (
            idx_map.get(&e.from).and_then(|ni| rects.get(ni)).copied(),
            idx_map.get(&e.to).and_then(|ni| rects.get(ni)).copied(),
        ) else {
            continue;
        };
        let mut eg = Group::new()
            .set("data-kind", "edge")
            .set("data-from", xml_safe(&e.from))
            .set("data-to", xml_safe(&e.to));
        if let Some(id) = &e.id {
            eg = eg.set("data-edge-id", xml_safe(id));
        }
        let straight = is_straight(e, &a, &b);
        let label_anchor: (f64, f64) = if straight {
            let canonical_forward = e.from <= e.to;
            let key = if canonical_forward {
                (e.from.clone(), e.to.clone())
            } else {
                (e.to.clone(), e.from.clone())
            };
            let total = pair_totals.get(&key).copied().unwrap_or(1);
            let k = {
                let seen = pair_seen.entry(key).or_insert(0);
                let k = *seen;
                *seen += 1;
                k
            };
            let off = (k as f64 - (total as f64 - 1.0) / 2.0) * PARALLEL_EDGE_SEP;
            let (dx, dy) = (b.cx - a.cx, b.cy - a.cy);
            let len = (dx * dx + dy * dy).sqrt().max(1e-9);
            let u = (dx / len, dy / len);
            // Normal of the canonical direction so u->v and v->u separate instead of overlapping.
            let cu = if canonical_forward { u } else { (-u.0, -u.1) };
            let n = (-cu.1, cu.0);
            let pa = (a.cx + n.0 * off, a.cy + n.1 * off);
            let pb = (b.cx + n.0 * off, b.cy + n.1 * off);
            let start = rect_exit(&a, pa, u);
            let tip = rect_exit(&b, pb, (-u.0, -u.1));
            let shaft_end = (tip.0 - u.0 * ARROW_LEN, tip.1 - u.1 * ARROW_LEN);
            eg = eg
                .add(
                    Line::new()
                        .set("x1", start.0)
                        .set("y1", start.1)
                        .set("x2", shaft_end.0)
                        .set("y2", shaft_end.1)
                        .set("stroke", EDGE_COLOR)
                        .set("stroke-width", 1.8),
                )
                .add(arrow_head(tip, u));
            ((start.0 + tip.0) / 2.0, (start.1 + tip.1) / 2.0)
        } else {
            // Orthogonal detour: leave the source through its bottom into the channel
            // below its layer, run right of every node, then drop into the channel above
            // the target and enter it through its top border.
            let k = detours as f64;
            detours += 1;
            // Lanes hug the channel borders so the channel centre stays free for
            // straight-edge labels.
            let lane_step = ((detours - 1) % 3) as f64 * 4.0;
            let lane_below = a.bottom() + 10.0 + lane_step;
            let lane_above = b.top() - 10.0 - lane_step;
            let run_x = nodes_right + 28.0 + k * DETOUR_SEP;
            let sx = a.cx + 12.0;
            let tx = b.cx - 12.0;
            let tip = (tx, b.top());
            let pts = [
                (sx, a.bottom()),
                (sx, lane_below),
                (run_x, lane_below),
                (run_x, lane_above),
                (tx, lane_above),
                (tx, b.top() - ARROW_LEN),
            ];
            eg = eg
                .add(
                    Polyline::new()
                        .set("points", fmt_points(&pts))
                        .set("fill", "none")
                        .set("stroke", EDGE_COLOR)
                        .set("stroke-width", 1.8),
                )
                .add(arrow_head(tip, (0.0, 1.0)));
            max_right = max_right.max(run_x);
            max_bottom = max_bottom.max(lane_below);
            (runs_right, (lane_below + lane_above) / 2.0)
        };
        if let Some(label) = e.label.as_deref().filter(|l| !l.trim().is_empty()) {
            let safe = xml_safe(label);
            let label_w = text_width(&safe, 10.0) + 8.0;
            // Straight edges: centred on the segment inside the inter-layer channel.
            // Detours: just right of the vertical run, which is right of every node.
            let cx = if straight {
                label_anchor.0
            } else {
                label_anchor.0 + 6.0 + label_w / 2.0
            };
            let cy = label_anchor.1;
            let (bg, txt, w, h) = edge_label_parts(&safe, cx, cy);
            eg = eg.add(bg).add(txt);
            max_right = max_right.max(cx + w / 2.0);
            max_bottom = max_bottom.max(cy + h / 2.0);
            label_boxes.push(LayoutBox {
                id: e
                    .id
                    .clone()
                    .unwrap_or_else(|| format!("{}->{}#{ei}", e.from, e.to)),
                kind: "edge_label".into(),
                label: label.to_string(),
                rung: None,
                x: cx - w / 2.0,
                y: cy - h / 2.0,
                w,
                h,
            });
        }
        edge_groups.push(eg);
    }

    let header = xml_safe(&format!("POU: {title} ({})", kind.to_ascii_uppercase()));
    let width = (max_right + GRAPH_MARGIN_X)
        .max(320.0)
        .max(text_width(&header, 14.0) + 40.0);
    let height = (max_bottom + 40.0).max(160.0);

    let mut doc = Document::new()
        .set("viewBox", (0, 0, width, height))
        .set("width", width)
        .set("height", height)
        .set("xmlns", "http://www.w3.org/2000/svg")
        .add(
            Rectangle::new()
                .set("x", 0)
                .set("y", 0)
                .set("width", width)
                .set("height", height)
                .set("fill", "#ffffff"),
        )
        .add(
            Text::new(header)
                .set("x", 20.0)
                .set("y", 26.0)
                .set("font-family", MONO_FONT)
                .set("font-size", 14)
                .set("font-weight", "bold")
                .set("fill", "#111827"),
        );
    for eg in edge_groups {
        doc = doc.add(eg);
    }

    let mut boxes = Vec::new();
    for (id, label) in &unique_nodes {
        let Some(r) = idx_map.get(*id).and_then(|ni| rects.get(ni)).copied() else {
            continue;
        };
        let safe_label = xml_safe(label);
        doc = doc.add(
            Group::new()
                .set("data-id", xml_safe(id))
                .set("data-kind", kind)
                .add(
                    Rectangle::new()
                        .set("x", r.left())
                        .set("y", r.top())
                        .set("width", r.w)
                        .set("height", r.h)
                        .set("rx", 6)
                        .set("fill", "#f8fafc")
                        .set("stroke", "#0f172a")
                        .set("stroke-width", 1.5),
                )
                .add(
                    Text::new(safe_label)
                        .set("x", r.cx)
                        .set("y", r.cy + 4.0)
                        .set("text-anchor", "middle")
                        .set("font-family", MONO_FONT)
                        .set("font-size", 12)
                        .set("fill", "#0f172a"),
                ),
        );
        boxes.push(LayoutBox {
            id: (*id).to_string(),
            kind: kind.to_string(),
            label: (*label).to_string(),
            rung: None,
            x: r.left(),
            y: r.top(),
            w: r.w,
            h: r.h,
        });
    }
    boxes.extend(label_boxes);

    RenderedPou {
        svg: doc.to_string(),
        layout: RenderLayout {
            pou: title.to_string(),
            width,
            height,
            boxes,
        },
        canonical_text: format!("{kind}({} nodes, {} edges)", nodes.len(), edges.len()),
    }
}

// ---------------------------------------------------------------------------
// Text card (ST / IL)
// ---------------------------------------------------------------------------

const TEXT_CARD_MAX_LINES: usize = 60;
const TEXT_LINE_H: f64 = 18.0;

fn render_text_card(title: &str, text: &str) -> RenderedPou {
    let all: Vec<String> = text
        .lines()
        .map(|l| preserve_spaces(&xml_safe(&expand_tabs(l))))
        .collect();
    let hidden = all.len().saturating_sub(TEXT_CARD_MAX_LINES);
    let mut lines: Vec<String> = all.into_iter().take(TEXT_CARD_MAX_LINES).collect();
    if hidden > 0 {
        lines.push(format!("... ({hidden} more lines)"));
    }
    let header = xml_safe(&format!("POU: {title}"));
    let width = lines
        .iter()
        .map(|l| text_width(l, 12.0) + 40.0)
        .fold(760.0_f64, f64::max)
        .max(text_width(&header, 14.0) + 40.0);
    let height = (lines.len().max(1) as f64) * TEXT_LINE_H + 64.0;
    let mut doc = Document::new()
        .set("viewBox", (0, 0, width, height))
        .set("width", width)
        .set("height", height)
        .set("xmlns", "http://www.w3.org/2000/svg")
        .add(
            Rectangle::new()
                .set("x", 0)
                .set("y", 0)
                .set("width", width)
                .set("height", height)
                .set("fill", "#f8fafc"),
        )
        .add(
            Text::new(header)
                .set("x", 20.0)
                .set("y", 26.0)
                .set("font-family", MONO_FONT)
                .set("font-size", 14)
                .set("font-weight", "bold")
                .set("fill", "#111827"),
        );
    for (i, line) in lines.into_iter().enumerate() {
        if line.trim().is_empty() {
            continue;
        }
        doc = doc.add(
            Text::new(line)
                .set("x", 20.0)
                .set("y", 50.0 + (i as f64) * TEXT_LINE_H)
                .set("font-family", MONO_FONT)
                .set("font-size", 12)
                .set("fill", "#1f2937"),
        );
    }
    RenderedPou {
        svg: doc.to_string(),
        layout: RenderLayout {
            pou: title.to_string(),
            width,
            height,
            boxes: Vec::new(),
        },
        canonical_text: text.to_string(),
    }
}

fn cached_font_resolver() -> &'static usvg::FontdbResolver {
    static RESOLVER: OnceLock<usvg::FontdbResolver> = OnceLock::new();
    RESOLVER.get_or_init(usvg::FontdbResolver::system)
}

/// Rasterize an SVG document to PNG bytes via `resvg` with cached system fonts.
pub fn rasterize_svg_to_png(svg_xml: &str) -> Result<Vec<u8>, RenderError> {
    let opts = usvg::Options::default();
    let resolvers = usvg::Resolvers {
        font: cached_font_resolver(),
        ..Default::default()
    };
    let tree = usvg::Tree::from_str(svg_xml, &opts, &resolvers)
        .map_err(|e| RenderError::SvgParse(e.to_string()))?;
    let size = tree.size().to_int_size();
    let mut pixmap =
        tiny_skia::Pixmap::new(size.width(), size.height()).ok_or(RenderError::ZeroSize)?;
    resvg::render(&tree, tiny_skia::Transform::default(), &mut pixmap.as_mut());
    pixmap
        .encode_png()
        .map_err(|e| RenderError::PngEncode(e.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use plc_ir::{
        FbdEdge, FbdGraph, FbdNode, FbdNodeKind, PouLanguage, Rung, SfcChart, SfcStep,
        SfcTransition,
    };

    const PNG_MAGIC: [u8; 4] = [0x89, b'P', b'N', b'G'];

    fn pou_with(name: &str, language: PouLanguage, body: PouBody) -> Pou {
        Pou {
            name: name.into(),
            kind: plc_ir::PouKind::Program,
            language,
            return_type: None,
            variables: vec![],
            span: None,
            body,
        }
    }

    fn ladder(rungs: Vec<Rung>) -> Pou {
        pou_with("Main", PouLanguage::Ld, PouBody::Ladder(rungs))
    }

    fn rung(number: usize, comment: Option<&str>, root: LdNode) -> Rung {
        Rung {
            number,
            comment: comment.map(str::to_string),
            raw_text: None,
            root,
        }
    }

    fn contact(id: &str, operand: &str) -> LdNode {
        LdNode::Contact {
            id: id.into(),
            operand: operand.into(),
            contact_kind: ContactKind::Normal,
        }
    }

    fn coil(id: &str, operand: &str) -> LdNode {
        LdNode::Coil {
            id: id.into(),
            operand: operand.into(),
            coil_kind: CoilKind::Normal,
        }
    }

    fn pin(pin: &str, operand: &str) -> PinBinding {
        PinBinding {
            pin: pin.into(),
            operand: operand.into(),
        }
    }

    fn ton_block(id: &str, n_in: usize) -> LdNode {
        let all_in = [
            pin("IN", "Start"),
            pin("PT", "T#5s"),
            pin("R", "Reset"),
            pin("LIM", "Limit"),
        ];
        LdNode::Block {
            id: id.into(),
            name: "TON".into(),
            instance: Some("Timer1".into()),
            inputs: all_in.into_iter().take(n_in).collect(),
            outputs: vec![pin("Q", "Done"), pin("ET", "Elapsed")],
        }
    }

    fn find<'a>(layout: &'a RenderLayout, id: &str) -> &'a LayoutBox {
        layout
            .boxes
            .iter()
            .find(|b| b.id == id)
            .unwrap_or_else(|| panic!("missing layout box {id}"))
    }

    /// Every box lies inside the canvas with positive extent.
    fn assert_boxes_sane(layout: &RenderLayout) {
        assert!(layout.width > 0.0 && layout.height > 0.0);
        for b in &layout.boxes {
            assert!(b.x >= 0.0 && b.y >= 0.0, "negative origin: {b:?}");
            assert!(b.w > 0.0 && b.h > 0.0, "empty box: {b:?}");
            assert!(b.x + b.w <= layout.width + 1e-6, "box past width: {b:?}");
            assert!(b.y + b.h <= layout.height + 1e-6, "box past height: {b:?}");
        }
    }

    fn overlaps(a: &LayoutBox, b: &LayoutBox) -> bool {
        a.x < b.x + b.w && b.x < a.x + a.w && a.y < b.y + b.h && b.y < a.y + a.h
    }

    /// `<text>` content as serialized by the `svg` crate (pretty-printed or bare).
    fn has_text(svg: &str, content: &str) -> bool {
        svg.contains(&format!(">\n{content}\n</text>"))
            || svg.contains(&format!(">{content}</text>"))
    }

    fn assert_png(svg: &str) {
        let png = rasterize_svg_to_png(svg).expect("png bytes");
        assert!(png.starts_with(&PNG_MAGIC));
    }

    #[test]
    fn renders_ld_svg_layout_and_png() {
        let pou = ladder(vec![rung(
            0,
            Some("test"),
            LdNode::Series {
                items: vec![contact("c1", "Start"), coil("q1", "Motor")],
            },
        )]);
        let out = render_pou(&pou);
        assert!(out.svg.contains("data-id=\"c1\""));
        assert!(out.svg.contains("data-tag=\"Motor\""));
        assert_eq!(out.layout.boxes.len(), 2);
        assert_boxes_sane(&out.layout);
        assert_png(&out.svg);
    }

    #[test]
    fn ld_block_draws_instance_pins_and_exact_bbox() {
        let pou = ladder(vec![rung(
            0,
            None,
            LdNode::Series {
                items: vec![contact("c1", "Enable"), ton_block("b1", 2)],
            },
        )]);
        let out = render_pou(&pou);
        let svg = &out.svg;
        assert!(svg.contains("data-kind=\"BLOCK\""));
        assert!(svg.contains("data-type=\"TON\""));
        assert!(has_text(svg, "Timer1"), "instance name drawn");
        for p in ["IN", "PT", "Q", "ET"] {
            assert!(svg.contains(&format!("data-pin=\"{p}\"")), "pin {p} drawn");
            assert!(has_text(svg, p), "pin label {p} drawn");
        }
        for op in ["Start", "T#5s", "Done", "Elapsed"] {
            assert!(has_text(svg, op), "operand {op} drawn");
        }
        assert!(svg.contains("data-dir=\"in\"") && svg.contains("data-dir=\"out\""));

        let block = find(&out.layout, "b1");
        assert_eq!(block.kind, "BLOCK");
        assert_eq!(block.label, "Timer1: TON");
        // Two pin rows below the header.
        assert!(block.h >= BLOCK_HEADER_H + 2.0 * PIN_PITCH);
        // Every pin box sits inside the block's outer box.
        for pid in ["b1.in.IN", "b1.in.PT", "b1.out.Q", "b1.out.ET"] {
            let p = find(&out.layout, pid);
            assert!(p.x >= block.x - 1e-6 && p.x + p.w <= block.x + block.w + 1e-6);
            assert!(p.y >= block.y - 1e-6 && p.y + p.h <= block.y + block.h + 1e-6);
        }
        // Contact before the block does not overlap it.
        assert!(!overlaps(find(&out.layout, "c1"), block));
        assert_boxes_sane(&out.layout);
        assert_png(svg);
    }

    #[test]
    fn ld_block_height_grows_with_pin_count() {
        let small = render_pou(&ladder(vec![rung(0, None, ton_block("b", 1))]));
        let large = render_pou(&ladder(vec![rung(0, None, ton_block("b", 4))]));
        let hs = find(&small.layout, "b").h;
        let hl = find(&large.layout, "b").h;
        assert!(hl >= hs + 2.0 * PIN_PITCH - 1e-6, "{hs} -> {hl}");
        // Taller block makes the rung (and canvas) taller.
        assert!(large.layout.height > small.layout.height);
    }

    #[test]
    fn ld_block_without_instance_or_pins_still_renders() {
        let node = LdNode::Block {
            id: "b0".into(),
            name: "NOP".into(),
            instance: None,
            inputs: vec![],
            outputs: vec![],
        };
        let out = render_pou(&ladder(vec![rung(0, None, node)]));
        let b = find(&out.layout, "b0");
        assert_eq!(b.label, "NOP");
        assert!(!out.svg.contains("data-pin="));
        assert_eq!(out.layout.boxes.len(), 1);
        assert_boxes_sane(&out.layout);
    }

    #[test]
    fn long_operand_widens_cell_and_keeps_rails_aligned() {
        let long = "Very_Long_Global_Struct.Member[12].Enable_Interlock_Flag";
        let pou = ladder(vec![
            rung(
                0,
                None,
                LdNode::Series {
                    items: vec![contact("c_long", long), coil("q1", "Q")],
                },
            ),
            rung(
                1,
                None,
                LdNode::Series {
                    items: vec![contact("c_short", "A"), coil("q2", "B")],
                },
            ),
        ]);
        let out = render_pou(&pou);
        let c = find(&out.layout, "c_long");
        let q = find(&out.layout, "q1");
        let short = find(&out.layout, "c_short");
        // Cell grew to hold the label and the next element starts after it.
        assert!(c.w >= text_width(long, 11.0));
        assert!(c.w > short.w);
        assert!(q.x >= c.x + c.w, "coil overlaps long contact");
        // Both rungs share a single right rail placed right of every element.
        let right_rail = out.layout.width - RAIL_PAD_X;
        for b in &out.layout.boxes {
            assert!(b.x >= RAIL_PAD_X && b.x + b.w <= right_rail, "{b:?}");
        }
        assert_eq!(out.svg.matches("data-kind=\"RAIL\"").count(), 2);
        assert_boxes_sane(&out.layout);
        assert_png(&out.svg);
    }

    #[test]
    fn parallel_branches_keep_stable_vertical_spacing() {
        let root = LdNode::Series {
            items: vec![
                LdNode::Parallel {
                    branches: vec![
                        ton_block("b1", 4),
                        contact("c2", "Bypass"),
                        contact("c3", "Manual_Override_With_A_Long_Name"),
                    ],
                },
                coil("q", "Out"),
            ],
        };
        let out = render_pou(&ladder(vec![rung(0, None, root)]));
        let b1 = find(&out.layout, "b1");
        let c2 = find(&out.layout, "c2");
        let c3 = find(&out.layout, "c3");
        let q = find(&out.layout, "q");
        assert!(c2.y >= b1.y + b1.h, "branch 2 collides with tall block");
        assert!(
            c3.y - c2.y >= BRANCH_H - 1e-6,
            "contact branches keep one row pitch"
        );
        for b in [b1, c2, c3] {
            assert!(!overlaps(b, q));
            assert!(q.x >= b.x + b.w, "coil must sit right of the parallel span");
        }
        assert!(!overlaps(b1, c2) && !overlaps(c2, c3) && !overlaps(b1, c3));
        assert_boxes_sane(&out.layout);
        assert_png(&out.svg);
    }

    #[test]
    fn ld_special_characters_are_escaped_and_rasterize() {
        let pou = ladder(vec![rung(
            3,
            Some("a<b & \"quoted\" 'x'\u{1}"),
            LdNode::Series {
                items: vec![contact("c<1>", "X<1> & Y"), coil("q\"1", "Out\"\u{7}")],
            },
        )]);
        let out = render_pou(&pou);
        assert!(out.svg.contains("data-tag=\"X&lt;1&gt; &amp; Y\""));
        assert!(out.svg.contains("data-id=\"q&quot;1\""));
        assert!(out.svg.contains("a&lt;b &amp;"));
        assert!(!out.svg.contains('\u{1}') && !out.svg.contains('\u{7}'));
        // Layout keeps the original identifiers.
        assert_eq!(find(&out.layout, "c<1>").label, "X<1> & Y");
        assert_png(&out.svg);
    }

    #[test]
    fn rect_exit_clips_to_border() {
        let r = NodeRect {
            cx: 100.0,
            cy: 100.0,
            w: 100.0,
            h: 40.0,
            layer: 0,
        };
        let close =
            |a: (f64, f64), b: (f64, f64)| (a.0 - b.0).abs() < 1e-9 && (a.1 - b.1).abs() < 1e-9;
        assert!(close(
            rect_exit(&r, (100.0, 100.0), (1.0, 0.0)),
            (150.0, 100.0)
        ));
        assert!(close(
            rect_exit(&r, (100.0, 100.0), (0.0, -1.0)),
            (100.0, 80.0)
        ));
        let d = 0.5_f64.sqrt();
        // Diagonal hits the short (top/bottom) side first.
        assert!(close(rect_exit(&r, (100.0, 100.0), (d, d)), (120.0, 120.0)));
    }

    fn polygon_tips(svg: &str) -> Vec<(f64, f64)> {
        svg.match_indices("<polygon")
            .filter_map(|(i, _)| {
                let rest = &svg[i..];
                let start = rest.find("points=\"")? + 8;
                let end = rest[start..].find('"')? + start;
                let first = rest[start..end].split(' ').next()?;
                let (x, y) = first.split_once(',')?;
                Some((x.parse().ok()?, y.parse().ok()?))
            })
            .collect()
    }

    fn on_border(b: &LayoutBox, p: (f64, f64)) -> bool {
        let eps = 0.02;
        let inside_x = p.0 >= b.x - eps && p.0 <= b.x + b.w + eps;
        let inside_y = p.1 >= b.y - eps && p.1 <= b.y + b.h + eps;
        let on_vertical = (p.0 - b.x).abs() < eps || (p.0 - b.x - b.w).abs() < eps;
        let on_horizontal = (p.1 - b.y).abs() < eps || (p.1 - b.y - b.h).abs() < eps;
        inside_x && inside_y && (on_vertical || on_horizontal)
    }

    #[test]
    fn renders_fbd_with_sugiyama_arrows_and_pin_labels() {
        let node = |id: &str, kind, label: &str| FbdNode {
            id: id.into(),
            kind,
            label: label.into(),
            type_name: None,
        };
        let pou = pou_with(
            "Loop",
            PouLanguage::Fbd,
            PouBody::Fbd(FbdGraph {
                nodes: vec![
                    node("n1", FbdNodeKind::VariableRead, "PV"),
                    node("n2", FbdNodeKind::Block, "PID"),
                    node("n3", FbdNodeKind::VariableWrite, "CV"),
                ],
                edges: vec![
                    FbdEdge {
                        from_node: "n1".into(),
                        from_pin: None,
                        to_node: "n2".into(),
                        to_pin: None,
                    },
                    FbdEdge {
                        from_node: "n2".into(),
                        from_pin: Some("OUT".into()),
                        to_node: "n3".into(),
                        to_pin: Some("IN".into()),
                    },
                ],
            }),
        );
        let out = render_pou(&pou);
        assert!(out.svg.contains("data-id=\"n2\""));
        assert!(!out.svg.contains("<marker"));
        let tips = polygon_tips(&out.svg);
        assert_eq!(tips.len(), 2, "one solid arrow head per edge");
        // Arrow tips touch the target borders instead of the centers.
        let n2 = find(&out.layout, "n2");
        let n3 = find(&out.layout, "n3");
        assert!(tips.iter().any(|&t| on_border(n2, t)), "{tips:?} vs {n2:?}");
        assert!(tips.iter().any(|&t| on_border(n3, t)), "{tips:?} vs {n3:?}");
        // Pin label is emitted (escaped `>`), and grounded in the layout.
        assert!(out.svg.contains("OUT -&gt; IN"));
        let lbl = out
            .layout
            .boxes
            .iter()
            .find(|b| b.kind == "edge_label")
            .expect("edge label box");
        assert_eq!(lbl.label, "OUT -> IN");
        let node_boxes: Vec<&LayoutBox> = out
            .layout
            .boxes
            .iter()
            .filter(|b| b.kind == "fbd")
            .collect();
        assert_eq!(node_boxes.len(), 3);
        for (i, a) in node_boxes.iter().enumerate() {
            for b in &node_boxes[i + 1..] {
                assert!(!overlaps(a, b), "nodes overlap: {a:?} {b:?}");
            }
        }
        assert_boxes_sane(&out.layout);
        assert_png(&out.svg);
    }

    #[test]
    fn layered_graph_legacy_api_still_works() {
        let nodes = vec![
            ("a".to_string(), "A".to_string()),
            ("b".to_string(), "B".to_string()),
        ];
        let out = render_layered_graph("G", "call", &nodes, &[("a".into(), "b".into())]);
        assert_eq!(out.layout.boxes.len(), 2);
        assert_eq!(polygon_tips(&out.svg).len(), 1);
        assert_boxes_sane(&out.layout);
    }

    #[test]
    fn renders_sfc_with_arrows_condition_labels_and_back_edge() {
        let step = |id: &str, name: &str, initial| SfcStep {
            id: id.into(),
            name: name.into(),
            initial,
            actions: vec![],
        };
        let tr = |id: &str, from: &str, to: &str, cond: &str| SfcTransition {
            id: id.into(),
            from_step: from.into(),
            to_step: to.into(),
            condition: cond.into(),
        };
        let pou = pou_with(
            "Seq",
            PouLanguage::Sfc,
            PouBody::Sfc(SfcChart {
                steps: vec![
                    step("s1", "Init", true),
                    step("s2", "Fill", false),
                    step("s3", "Drain", false),
                ],
                transitions: vec![
                    tr("t1", "s1", "s2", "Start AND NOT Fault"),
                    tr("t2", "s2", "s3", "Level > 10 & Ready"),
                    tr("t3", "s3", "s1", "Level < 1"),
                ],
            }),
        );
        let out = render_pou(&pou);
        assert_eq!(polygon_tips(&out.svg).len(), 3);
        assert!(out.svg.contains("Level &gt; 10 &amp; Ready"));
        assert!(out.svg.contains("Level &lt; 1"));
        assert!(out.svg.contains("data-edge-id=\"t3\""));
        let labels: Vec<&LayoutBox> = out
            .layout
            .boxes
            .iter()
            .filter(|b| b.kind == "edge_label")
            .collect();
        assert_eq!(labels.len(), 3);
        assert!(labels
            .iter()
            .any(|b| b.id == "t2" && b.label == "Level > 10 & Ready"));
        let steps: Vec<&LayoutBox> = out
            .layout
            .boxes
            .iter()
            .filter(|b| b.kind == "sfc")
            .collect();
        assert_eq!(steps.len(), 3);
        // Initial step on top; the back edge t3 does not invert the flow.
        let init = find(&out.layout, "s1");
        assert!(steps.iter().all(|s| s.id == "s1" || s.y > init.y + init.h));
        for (i, a) in steps.iter().enumerate() {
            for b in &steps[i + 1..] {
                assert!(!overlaps(a, b), "steps overlap: {a:?} {b:?}");
            }
            // Labels never sit on top of a step body.
            for l in &labels {
                assert!(!overlaps(a, l), "label covers step: {l:?} {a:?}");
            }
        }
        // Every arrow tip lands on some step's border.
        for t in polygon_tips(&out.svg) {
            assert!(steps.iter().any(|s| on_border(s, t)), "tip {t:?} floats");
        }
        assert_boxes_sane(&out.layout);
        assert_png(&out.svg);
    }

    #[test]
    fn self_loop_and_unknown_endpoints_do_not_panic() {
        let nodes = vec![("a".to_string(), "A".to_string())];
        let edges = vec![
            GraphEdge {
                from: "a".into(),
                to: "a".into(),
                label: Some("retry".into()),
                id: Some("loop".into()),
            },
            GraphEdge::new("a", "missing"),
        ];
        let out = render_layered_graph_labeled("G", "sfc", &nodes, &edges);
        assert_eq!(polygon_tips(&out.svg).len(), 1);
        assert_eq!(find(&out.layout, "loop").kind, "edge_label");
        assert_boxes_sane(&out.layout);
        assert_png(&out.svg);
    }

    #[test]
    fn st_text_card_escapes_special_characters_and_rasterizes() {
        let src = "IF a < b AND c > d THEN\n\tmsg := \"x & y\";\n\tq := a <> b;\u{0007}\nEND_IF;";
        let pou = pou_with(
            "Calc",
            PouLanguage::St,
            PouBody::StructuredText(src.to_string()),
        );
        let out = render_pou(&pou);
        assert!(out.svg.contains("IF a &lt; b AND c &gt; d THEN"));
        assert!(out.svg.contains("a &lt;&gt; b;"));
        assert!(!out.svg.contains("a < b"));
        assert!(!out.svg.contains('\u{7}'));
        // Tab expanded and indentation kept as no-break spaces (never collapsed).
        assert!(out
            .svg
            .contains("\u{a0}\u{a0}\u{a0}\u{a0}msg := \"x &amp; y\";"));
        assert_eq!(out.canonical_text, src);
        assert_png(&out.svg);
    }

    #[test]
    fn text_card_rasterizes_quotes_ampersands_and_long_input() {
        let mut src = String::from("(* \"title\" & <tag> 'q' *)\n");
        for i in 0..80 {
            src.push_str(&format!("x{i} := x{i} & 16#FF; (* <{i}> *)\n"));
        }
        let out = render_text_card("Big<&>\"", &src);
        assert!(out.svg.contains("POU: Big&lt;&amp;&gt;\""));
        assert!(out.svg.contains("... (21 more lines)"));
        assert_png(&out.svg);
        let il = render_pou(&pou_with(
            "Il",
            PouLanguage::Il,
            PouBody::InstructionList("LD a\nAND b < c\nST q".into()),
        ));
        assert_png(&il.svg);
    }

    #[test]
    fn xml_safe_only_touches_illegal_characters() {
        assert_eq!(xml_safe("a<b>&\"'"), "a<b>&\"'");
        assert_eq!(xml_safe("a\u{0}b\u{1f}c"), "a\u{fffd}b\u{fffd}c");
        assert_eq!(xml_safe("l1\nl2\tx"), "l1 l2 x");
        assert_eq!(expand_tabs("\tx\ty"), "    x   y");
        assert_eq!(
            preserve_spaces("  a := b;  (* c *)"),
            "\u{a0}\u{a0}a := b;\u{a0}\u{a0}(* c *)"
        );
        assert_eq!(preserve_spaces("x y"), "x y");
    }
}
