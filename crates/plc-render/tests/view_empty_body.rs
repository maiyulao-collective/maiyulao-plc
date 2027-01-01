//! `L3 ViewIR` empty-body normalisation (issue #21): every content-free body
//! projects to the same `(empty POU)` view, whatever its language tag, while
//! bodies with content and the legacy `render_pou` output are unchanged.

use plc_ir::{
    freeze, DialectProfile, FbdGraph, FreezeOpts, FuelBudget, Pou, PouBody, PouKind, PouLanguage,
    ProjIR, Project, SemIR, SfcChart, SfcStep, SourceFormat,
};
use plc_render::{render_pou, render_semir_pou, RenderOpts, ViewPou};

const EMPTY: &str = "(empty POU)";

fn pou(name: &str, language: PouLanguage, body: PouBody) -> Pou {
    Pou {
        name: name.into(),
        kind: PouKind::FunctionBlock,
        language,
        return_type: None,
        variables: vec![],
        body,
        span: None,
    }
}

fn step(id: &str) -> SfcStep {
    SfcStep {
        id: id.into(),
        name: id.into(),
        initial: true,
        actions: vec![],
    }
}

fn sem(pous: Vec<Pou>) -> SemIR {
    let mut p = Project::new("EmptyBodies", SourceFormat::PlcopenXml);
    p.pous = pous;
    let proj = ProjIR::from_project(&p, DialectProfile::IecStrict);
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

/// Body section of a `ViewIR` canonical text (`"POU ..\n<body>\n-- nodes --\n.."`).
fn body_text(v: &ViewPou) -> &str {
    let (_, rest) = v
        .canonical_text
        .split_once('\n')
        .unwrap_or_else(|| panic!("no header in {:?}", v.canonical_text));
    match rest.rfind("\n-- nodes --\n") {
        Some(end) => &rest[..end],
        None => panic!("no nodes section in {:?}", v.canonical_text),
    }
}

fn header(v: &ViewPou) -> &str {
    v.canonical_text.lines().next().unwrap_or_default()
}

#[test]
fn content_free_bodies_share_the_empty_pou_view() {
    let cases = [
        ("Src", PouLanguage::Sfc, PouBody::Empty),
        ("Sfc", PouLanguage::Sfc, PouBody::Sfc(SfcChart::default())),
        ("Fbd", PouLanguage::Fbd, PouBody::Fbd(FbdGraph::default())),
        ("Ld", PouLanguage::Ld, PouBody::Ladder(vec![])),
        (
            "Il",
            PouLanguage::Il,
            PouBody::InstructionList(String::new()),
        ),
        (
            "St",
            PouLanguage::St,
            PouBody::StructuredText(" \n\t\n".into()),
        ),
        ("None", PouLanguage::Unknown, PouBody::Empty),
    ];
    let pous = cases.iter().map(|(n, l, b)| pou(n, *l, b.clone()));
    let snapshot = sem(pous.collect());
    for (name, language, _) in &cases {
        let v = view(&snapshot, name);
        assert_eq!(body_text(&v), EMPTY, "{name}: {}", v.canonical_text);
        // The language tag is kept: only the body projection is normalised.
        assert_eq!(v.language, *language);
        let tag = format!("({language:?})");
        assert!(header(&v).contains(&tag), "{}", header(&v));
        assert_eq!(v.layout.boxes.len(), 1, "{:?}", v.layout.boxes);
        assert_eq!(v.layout.boxes[0].kind, "TEXT");
    }
}

#[test]
fn bodies_with_content_are_not_folded() {
    let chart = SfcChart {
        steps: vec![step("s1")],
        transitions: vec![],
    };
    let snapshot = sem(vec![
        pou("Sfc", PouLanguage::Sfc, PouBody::Sfc(chart)),
        pou(
            "St",
            PouLanguage::St,
            PouBody::StructuredText("x := 1;".into()),
        ),
        pou(
            "Il",
            PouLanguage::Il,
            PouBody::InstructionList("LD A".into()),
        ),
    ]);
    assert_eq!(body_text(&view(&snapshot, "Sfc")), "sfc(1 nodes, 0 edges)");
    assert_eq!(body_text(&view(&snapshot, "St")), "x := 1;");
    assert_eq!(body_text(&view(&snapshot, "Il")), "LD A");
}

#[test]
fn legacy_render_pou_output_is_unchanged() {
    let sfc = pou("Sfc", PouLanguage::Sfc, PouBody::Sfc(SfcChart::default()));
    assert_eq!(render_pou(&sfc).canonical_text, "sfc(0 nodes, 0 edges)");
    let fbd = pou("Fbd", PouLanguage::Fbd, PouBody::Fbd(FbdGraph::default()));
    assert_eq!(render_pou(&fbd).canonical_text, "fbd(0 nodes, 0 edges)");
    let empty = pou("E", PouLanguage::Sfc, PouBody::Empty);
    assert_eq!(render_pou(&empty).canonical_text, EMPTY);
}
