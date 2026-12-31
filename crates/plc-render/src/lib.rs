//! Headless PLC diagram renderer producing three synchronized channels:
//! 1. Structured SVG (`data-id`, `data-tag`, `data-rung`, `data-kind`)
//! 2. Exact `RenderLayout` JSON bounding boxes for AI/VLM grounding
//! 3. Optional raster PNG via `resvg` with cached system fonts

use petgraph::stable_graph::StableDiGraph;
use plc_ir::{CoilKind, ContactKind, LdNode, Pou, PouBody, Rung};
use resvg::{tiny_skia, usvg};
use rust_sugiyama::configure::Config as SugiyamaConfig;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::sync::OnceLock;
use svg::node::element::{Group, Line, Rectangle, Text};
use svg::Document;
use thiserror::Error;

const CELL_W: f64 = 128.0;
const BRANCH_H: f64 = 64.0;
const RAIL_PAD_X: f64 = 36.0;
const RUNG_PAD_Y: f64 = 38.0;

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
            let edges: Vec<(String, String)> = graph
                .edges
                .iter()
                .map(|e| (e.from_node.clone(), e.to_node.clone()))
                .collect();
            render_layered_graph(&pou.name, "fbd", &nodes, &edges)
        }
        PouBody::Sfc(chart) => {
            let nodes: Vec<(String, String)> = chart
                .steps
                .iter()
                .map(|s| (s.id.clone(), s.name.clone()))
                .collect();
            let edges: Vec<(String, String)> = chart
                .transitions
                .iter()
                .map(|t| (t.from_step.clone(), t.to_step.clone()))
                .collect();
            render_layered_graph(&pou.name, "sfc", &nodes, &edges)
        }
        PouBody::StructuredText(src) | PouBody::InstructionList(src) => {
            render_text_card(&pou.name, src)
        }
        PouBody::Empty => render_text_card(&pou.name, "(empty POU)"),
    }
}

/// Deterministic power-rail Ladder Diagram renderer (never uses generic force/Sugiyama layout).
fn render_ladder_pou(pou_name: &str, rungs: &[Rung]) -> RenderedPou {
    let mut boxes = Vec::new();
    let mut canonical_lines = Vec::new();
    let mut max_cols: usize = 4;
    let mut rung_heights: Vec<f64> = Vec::with_capacity(rungs.len());

    for rung in rungs {
        let (c, r) = measure_ld(&rung.root);
        max_cols = max_cols.max(c);
        rung_heights.push((r.max(1) as f64) * BRANCH_H + RUNG_PAD_Y);
    }
    let width = RAIL_PAD_X * 2.0 + (max_cols as f64) * CELL_W;
    let total_h: f64 = 52.0 + rung_heights.iter().sum::<f64>().max(100.0);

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
        Text::new(format!("POU: {pou_name} (LD)"))
            .set("x", RAIL_PAD_X)
            .set("y", 26.0)
            .set("font-family", "monospace")
            .set("font-size", 14)
            .set("font-weight", "bold")
            .set("fill", "#111827"),
    );

    // Left and right power rails
    doc = doc.add(
        Line::new()
            .set("x1", RAIL_PAD_X)
            .set("y1", 40.0)
            .set("x2", RAIL_PAD_X)
            .set("y2", total_h - 16.0)
            .set("stroke", "#111827")
            .set("stroke-width", 3),
    );
    doc = doc.add(
        Line::new()
            .set("x1", width - RAIL_PAD_X)
            .set("y1", 40.0)
            .set("x2", width - RAIL_PAD_X)
            .set("y2", total_h - 16.0)
            .set("stroke", "#111827")
            .set("stroke-width", 3),
    );

    let mut cursor_y = 52.0;
    for (idx, rung) in rungs.iter().enumerate() {
        canonical_lines.push(format!(
            "Rung {}: {}",
            rung.number,
            rung.to_canonical_text()
        ));
        let rh = rung_heights[idx];
        let base_y = cursor_y + 28.0;
        let mut g = Group::new().set("data-rung", rung.number);
        g = g.add(
            Text::new(format!(
                "R{}{}",
                rung.number,
                rung.comment
                    .as_deref()
                    .map(|c| format!(" · {c}"))
                    .unwrap_or_default()
            ))
            .set("x", RAIL_PAD_X + 8.0)
            .set("y", cursor_y + 12.0)
            .set("font-family", "monospace")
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
        if end_x < width - RAIL_PAD_X {
            g = g.add(
                Line::new()
                    .set("x1", end_x)
                    .set("y1", base_y + 16.0)
                    .set("x2", width - RAIL_PAD_X)
                    .set("y2", base_y + 16.0)
                    .set("stroke", "#1f2937")
                    .set("stroke-width", 2),
            );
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

fn measure_ld(node: &LdNode) -> (usize, usize) {
    match node {
        LdNode::Empty => (0, 1),
        LdNode::Contact { .. } | LdNode::Coil { .. } | LdNode::Block { .. } => (1, 1),
        LdNode::Series { items } => {
            let cols = items.iter().map(|i| measure_ld(i).0).sum();
            let rows = items.iter().map(|i| measure_ld(i).1).max().unwrap_or(1);
            (cols, rows)
        }
        LdNode::Parallel { branches } => {
            let cols = branches.iter().map(|b| measure_ld(b).0).max().unwrap_or(1);
            let rows = branches
                .iter()
                .map(|b| measure_ld(b).1)
                .sum::<usize>()
                .max(1);
            (cols, rows)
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
    let mid_y = y + 16.0;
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
            let (cols, _) = measure_ld(node);
            let span_w = (cols.max(1) as f64) * CELL_W;
            let end_x = x + span_w;
            let mut cur_y = y;
            let mut branch_mids = Vec::new();
            for br in branches {
                let (_, br_rows) = measure_ld(br);
                let bm = cur_y + 16.0;
                branch_mids.push(bm);
                let bx = draw_ld_node(parent, br, rung_num, x + 8.0, cur_y, boxes);
                if bx < end_x - 8.0 {
                    *parent = parent.clone().add(
                        Line::new()
                            .set("x1", bx)
                            .set("y1", bm)
                            .set("x2", end_x - 8.0)
                            .set("y2", bm)
                            .set("stroke", "#1f2937")
                            .set("stroke-width", 2),
                    );
                }
                cur_y += (br_rows.max(1) as f64) * BRANCH_H;
            }
            if let (Some(&first_m), Some(&last_m)) = (branch_mids.first(), branch_mids.last()) {
                *parent = parent
                    .clone()
                    .add(
                        Line::new()
                            .set("x1", x + 8.0)
                            .set("y1", first_m)
                            .set("x2", x + 8.0)
                            .set("y2", last_m)
                            .set("stroke", "#1f2937")
                            .set("stroke-width", 2),
                    )
                    .add(
                        Line::new()
                            .set("x1", end_x - 8.0)
                            .set("y1", first_m)
                            .set("x2", end_x - 8.0)
                            .set("y2", last_m)
                            .set("stroke", "#1f2937")
                            .set("stroke-width", 2),
                    )
                    .add(
                        Line::new()
                            .set("x1", x)
                            .set("y1", mid_y)
                            .set("x2", x + 8.0)
                            .set("y2", mid_y)
                            .set("stroke", "#1f2937")
                            .set("stroke-width", 2),
                    )
                    .add(
                        Line::new()
                            .set("x1", end_x - 8.0)
                            .set("y1", mid_y)
                            .set("x2", end_x)
                            .set("y2", mid_y)
                            .set("stroke", "#1f2937")
                            .set("stroke-width", 2),
                    );
            }
            end_x
        }
        LdNode::Contact {
            id,
            operand,
            contact_kind,
        } => {
            let cx = x + CELL_W / 2.0;
            let sym = match contact_kind {
                ContactKind::Normal => "| |",
                ContactKind::Negated => "|/|",
                ContactKind::RisingEdge => "|P|",
                ContactKind::FallingEdge => "|N|",
            };
            let eg = Group::new()
                .set("data-id", id.as_str())
                .set("data-tag", operand.as_str())
                .set("data-kind", contact_kind.mnemonic())
                .add(
                    Line::new()
                        .set("x1", x)
                        .set("y1", mid_y)
                        .set("x2", cx - 18.0)
                        .set("y2", mid_y)
                        .set("stroke", "#1f2937")
                        .set("stroke-width", 2),
                )
                .add(
                    Line::new()
                        .set("x1", cx + 18.0)
                        .set("y1", mid_y)
                        .set("x2", x + CELL_W)
                        .set("y2", mid_y)
                        .set("stroke", "#1f2937")
                        .set("stroke-width", 2),
                )
                .add(
                    Text::new(sym)
                        .set("x", cx)
                        .set("y", mid_y + 5.0)
                        .set("text-anchor", "middle")
                        .set("font-family", "monospace")
                        .set("font-size", 15)
                        .set("fill", "#0f172a"),
                )
                .add(
                    Text::new(operand.as_str())
                        .set("x", cx)
                        .set("y", y + 4.0)
                        .set("text-anchor", "middle")
                        .set("font-family", "monospace")
                        .set("font-size", 11)
                        .set("fill", "#1d4ed8"),
                );
            *parent = parent.clone().add(eg);
            boxes.push(LayoutBox {
                id: id.clone(),
                kind: contact_kind.mnemonic().to_string(),
                label: operand.clone(),
                rung: Some(rung_num),
                x: x + 8.0,
                y: y - 8.0,
                w: CELL_W - 16.0,
                h: 40.0,
            });
            x + CELL_W
        }
        LdNode::Coil {
            id,
            operand,
            coil_kind,
        } => {
            let cx = x + CELL_W / 2.0;
            let sym = match coil_kind {
                CoilKind::Normal => "( )",
                CoilKind::Negated => "(/)",
                CoilKind::Set => "(S)",
                CoilKind::Reset => "(R)",
            };
            let eg = Group::new()
                .set("data-id", id.as_str())
                .set("data-tag", operand.as_str())
                .set("data-kind", coil_kind.mnemonic())
                .add(
                    Line::new()
                        .set("x1", x)
                        .set("y1", mid_y)
                        .set("x2", cx - 18.0)
                        .set("y2", mid_y)
                        .set("stroke", "#1f2937")
                        .set("stroke-width", 2),
                )
                .add(
                    Line::new()
                        .set("x1", cx + 18.0)
                        .set("y1", mid_y)
                        .set("x2", x + CELL_W)
                        .set("y2", mid_y)
                        .set("stroke", "#1f2937")
                        .set("stroke-width", 2),
                )
                .add(
                    Text::new(sym)
                        .set("x", cx)
                        .set("y", mid_y + 5.0)
                        .set("text-anchor", "middle")
                        .set("font-family", "monospace")
                        .set("font-size", 15)
                        .set("fill", "#991b1b"),
                )
                .add(
                    Text::new(operand.as_str())
                        .set("x", cx)
                        .set("y", y + 4.0)
                        .set("text-anchor", "middle")
                        .set("font-family", "monospace")
                        .set("font-size", 11)
                        .set("fill", "#b91c1c"),
                );
            *parent = parent.clone().add(eg);
            boxes.push(LayoutBox {
                id: id.clone(),
                kind: coil_kind.mnemonic().to_string(),
                label: operand.clone(),
                rung: Some(rung_num),
                x: x + 8.0,
                y: y - 8.0,
                w: CELL_W - 16.0,
                h: 40.0,
            });
            x + CELL_W
        }
        LdNode::Block { id, name, .. } => {
            let eg = Group::new()
                .set("data-id", id.as_str())
                .set("data-kind", "BLOCK")
                .add(
                    Rectangle::new()
                        .set("x", x + 16.0)
                        .set("y", y - 2.0)
                        .set("width", CELL_W - 32.0)
                        .set("height", 36.0)
                        .set("rx", 4)
                        .set("fill", "#eff6ff")
                        .set("stroke", "#2563eb")
                        .set("stroke-width", 1.5),
                )
                .add(
                    Text::new(name.as_str())
                        .set("x", x + CELL_W / 2.0)
                        .set("y", mid_y + 4.0)
                        .set("text-anchor", "middle")
                        .set("font-family", "monospace")
                        .set("font-size", 12)
                        .set("fill", "#1e3a8a"),
                );
            *parent = parent.clone().add(eg);
            boxes.push(LayoutBox {
                id: id.clone(),
                kind: "BLOCK".into(),
                label: name.clone(),
                rung: Some(rung_num),
                x: x + 16.0,
                y: y - 2.0,
                w: CELL_W - 32.0,
                h: 36.0,
            });
            x + CELL_W
        }
    }
}

/// Sugiyama layered graph layout via `rust-sugiyama` for FBD, SFC, and call graphs.
pub fn render_layered_graph(
    title: &str,
    kind: &str,
    nodes: &[(String, String)],
    edges: &[(String, String)],
) -> RenderedPou {
    let mut g = StableDiGraph::<(String, String), ()>::new();
    let mut idx_map = BTreeMap::new();
    for (id, label) in nodes {
        idx_map.insert(id.clone(), g.add_node((id.clone(), label.clone())));
    }
    for (u, v) in edges {
        if let (Some(&a), Some(&b)) = (idx_map.get(u), idx_map.get(v)) {
            g.add_edge(a, b, ());
        }
    }

    let box_w = 132.0;
    let box_h = 44.0;
    let cfg = SugiyamaConfig {
        vertex_spacing: 36.0,
        ..Default::default()
    };
    let layouts = rust_sugiyama::from_graph(&g, &|_idx, _v| (box_w, box_h), &cfg);

    let mut pos_map = BTreeMap::new();
    let mut offset_x = 40.0;
    let mut max_h = 160.0_f64;
    for (coords, w, h) in layouts {
        for (nidx, (cx, cy)) in coords {
            pos_map.insert(nidx, (cx + offset_x + w / 2.0, cy + 72.0 + h / 2.0));
        }
        offset_x += w + 64.0;
        max_h = max_h.max(h + 120.0);
    }
    let width = offset_x.max(320.0);

    let mut doc = Document::new()
        .set("viewBox", (0, 0, width, max_h))
        .set("width", width)
        .set("height", max_h)
        .set("xmlns", "http://www.w3.org/2000/svg")
        .add(
            Rectangle::new()
                .set("x", 0)
                .set("y", 0)
                .set("width", width)
                .set("height", max_h)
                .set("fill", "#ffffff"),
        )
        .add(
            Text::new(format!("POU: {title} ({})", kind.to_ascii_uppercase()))
                .set("x", 20.0)
                .set("y", 26.0)
                .set("font-family", "monospace")
                .set("font-size", 14)
                .set("font-weight", "bold")
                .set("fill", "#111827"),
        );

    for (u, v) in edges {
        if let (Some(&ai), Some(&bi)) = (idx_map.get(u), idx_map.get(v)) {
            if let (Some(&(x1, y1)), Some(&(x2, y2))) = (pos_map.get(&ai), pos_map.get(&bi)) {
                doc = doc.add(
                    Line::new()
                        .set("x1", x1)
                        .set("y1", y1)
                        .set("x2", x2)
                        .set("y2", y2)
                        .set("stroke", "#475569")
                        .set("stroke-width", 1.8),
                );
            }
        }
    }

    let mut boxes = Vec::new();
    for (id, label) in nodes {
        if let Some(&ni) = idx_map.get(id) {
            if let Some(&(cx, cy)) = pos_map.get(&ni) {
                let x = cx - box_w / 2.0;
                let y = cy - box_h / 2.0;
                doc = doc.add(
                    Group::new()
                        .set("data-id", id.as_str())
                        .set("data-kind", kind)
                        .add(
                            Rectangle::new()
                                .set("x", x)
                                .set("y", y)
                                .set("width", box_w)
                                .set("height", box_h)
                                .set("rx", 6)
                                .set("fill", "#f8fafc")
                                .set("stroke", "#0f172a")
                                .set("stroke-width", 1.5),
                        )
                        .add(
                            Text::new(label.as_str())
                                .set("x", cx)
                                .set("y", cy + 4.0)
                                .set("text-anchor", "middle")
                                .set("font-family", "monospace")
                                .set("font-size", 12)
                                .set("fill", "#0f172a"),
                        ),
                );
                boxes.push(LayoutBox {
                    id: id.clone(),
                    kind: kind.to_string(),
                    label: label.clone(),
                    rung: None,
                    x,
                    y,
                    w: box_w,
                    h: box_h,
                });
            }
        }
    }

    RenderedPou {
        svg: doc.to_string(),
        layout: RenderLayout {
            pou: title.to_string(),
            width,
            height: max_h,
            boxes,
        },
        canonical_text: format!("{kind}({} nodes, {} edges)", nodes.len(), edges.len()),
    }
}

fn render_text_card(title: &str, text: &str) -> RenderedPou {
    let lines: Vec<&str> = text.lines().take(60).collect();
    let width = 760.0;
    let height = (lines.len().max(1) as f64) * 18.0 + 64.0;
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
            Text::new(format!("POU: {title}"))
                .set("x", 20.0)
                .set("y", 26.0)
                .set("font-family", "monospace")
                .set("font-size", 14)
                .set("font-weight", "bold")
                .set("fill", "#111827"),
        );
    for (i, line) in lines.iter().enumerate() {
        doc = doc.add(
            Text::new(*line)
                .set("x", 20.0)
                .set("y", 50.0 + (i as f64) * 18.0)
                .set("font-family", "monospace")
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
    use plc_ir::{FbdEdge, FbdGraph, FbdNode, FbdNodeKind, PouLanguage, Rung};

    #[test]
    fn renders_ld_svg_layout_and_png() {
        let pou = Pou {
            name: "Main".into(),
            kind: plc_ir::PouKind::Program,
            language: PouLanguage::Ld,
            return_type: None,
            variables: vec![],
            span: None,
            body: PouBody::Ladder(vec![Rung {
                number: 0,
                comment: Some("test".into()),
                raw_text: None,
                root: LdNode::Series {
                    items: vec![
                        LdNode::Contact {
                            id: "c1".into(),
                            operand: "Start".into(),
                            contact_kind: ContactKind::Normal,
                        },
                        LdNode::Coil {
                            id: "q1".into(),
                            operand: "Motor".into(),
                            coil_kind: CoilKind::Normal,
                        },
                    ],
                },
            }]),
        };
        let out = render_pou(&pou);
        assert!(out.svg.contains("data-id=\"c1\""));
        assert!(out.svg.contains("data-tag=\"Motor\""));
        assert_eq!(out.layout.boxes.len(), 2);
        let png = rasterize_svg_to_png(&out.svg).expect("png bytes");
        assert!(png.starts_with(&[0x89, b'P', b'N', b'G']));
    }

    #[test]
    fn renders_fbd_with_sugiyama() {
        let pou = Pou {
            name: "Loop".into(),
            kind: plc_ir::PouKind::FunctionBlock,
            language: PouLanguage::Fbd,
            return_type: None,
            variables: vec![],
            span: None,
            body: PouBody::Fbd(FbdGraph {
                nodes: vec![
                    FbdNode {
                        id: "n1".into(),
                        kind: FbdNodeKind::VariableRead,
                        label: "PV".into(),
                        type_name: None,
                    },
                    FbdNode {
                        id: "n2".into(),
                        kind: FbdNodeKind::Block,
                        label: "PID".into(),
                        type_name: Some("PID".into()),
                    },
                ],
                edges: vec![FbdEdge {
                    from_node: "n1".into(),
                    from_pin: None,
                    to_node: "n2".into(),
                    to_pin: None,
                }],
            }),
        };
        let out = render_pou(&pou);
        assert_eq!(out.layout.boxes.len(), 2);
        assert!(out.svg.contains("data-id=\"n2\""));
    }
}
