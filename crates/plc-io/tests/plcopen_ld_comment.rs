//! PLCopen TC6 `<LD>` `<comment>` import: each comment becomes the
//! `Rung::comment` of the rung holding the next power-flow element.

use plc_io::import_plcopen_xml;
use plc_ir::{PouBody, Project, Rung};

fn ld_project(ld_body: &str) -> Project {
    let xml = format!(
        r#"<?xml version="1.0" encoding="utf-8"?>
<project xmlns="http://www.plcopen.org/xml/tc6_0201" xmlns:xhtml="http://www.w3.org/1999/xhtml">
  <fileHeader companyName="t" productName="t" productVersion="1" creationDateTime="2027-01-02T00:00:00"/>
  <contentHeader name="LdComment"/>
  <types><dataTypes/><pous>
    <pou name="Main" pouType="program"><body><LD>{ld_body}</LD></body></pou>
  </pous></types>
</project>"#
    );
    import_plcopen_xml(&xml, "fallback").expect("import LD case")
}

fn ladder(project: &Project) -> &[Rung] {
    match &project.pous[0].body {
        PouBody::Ladder(rungs) => rungs,
        other => panic!("expected ladder body, got {other:?}"),
    }
}

fn has_warning(project: &Project, code: &str) -> bool {
    project.warnings.iter().any(|w| w.code == code)
}

fn refs(ids: &[u32]) -> String {
    ids.iter()
        .map(|r| format!(r#"<connection refLocalId="{r}"/>"#))
        .collect()
}

fn contact(id: u32, operand: &str, from: &[u32]) -> String {
    let links = refs(from);
    format!(
        r#"<contact localId="{id}"><connectionPointIn>{links}</connectionPointIn><connectionPointOut/><variable>{operand}</variable></contact>"#
    )
}

fn coil(id: u32, operand: &str, from: &[u32]) -> String {
    let links = refs(from);
    format!(
        r#"<coil localId="{id}"><connectionPointIn>{links}</connectionPointIn><connectionPointOut/><variable>{operand}</variable></coil>"#
    )
}

fn right_rail(id: u32, from: &[u32]) -> String {
    let links = refs(from);
    format!(
        r#"<rightPowerRail localId="{id}"><connectionPointIn>{links}</connectionPointIn></rightPowerRail>"#
    )
}

fn comment(id: u32, paragraphs: &[&str]) -> String {
    let body: String = paragraphs
        .iter()
        .map(|p| format!("<xhtml:p>{p}</xhtml:p>"))
        .collect();
    format!(r#"<comment localId="{id}"><content>{body}</content></comment>"#)
}

const LEFT_RAIL: &str = r#"<leftPowerRail localId="1"><connectionPointOut/></leftPowerRail>"#;

#[test]
fn comments_attach_to_the_following_rung() {
    let body = [
        LEFT_RAIL.to_string(),
        comment(20, &["First rung"]),
        contact(2, "A", &[1]),
        coil(3, "X", &[2]),
        comment(21, &["Line 1", "Line 2"]),
        contact(4, "B", &[1]),
        coil(5, "Y", &[4]),
        contact(6, "C", &[1]),
        coil(7, "Z", &[6]),
        right_rail(8, &[3, 5, 7]),
        comment(22, &["Trailing"]),
    ]
    .concat();
    let proj = ld_project(&body);
    let rungs = ladder(&proj);
    let comments: Vec<Option<&str>> = rungs.iter().map(|r| r.comment.as_deref()).collect();
    assert_eq!(
        comments,
        vec![Some("First rung"), Some("Line 1\nLine 2"), Some("Trailing")]
    );
    assert_eq!(rungs[1].to_canonical_text(), "XIC(B) OTE(Y)");
    assert!(!has_warning(&proj, "PLCOPEN_LD_ELEMENT_SKIPPED"));
    assert!(has_warning(&proj, "PLCOPEN_LD_COMMENT_TRAILING"));
}

#[test]
fn several_comments_on_one_rung_are_joined() {
    let body = [
        LEFT_RAIL.to_string(),
        comment(20, &["one"]),
        comment(21, &["two"]),
        contact(2, "A", &[1]),
        coil(3, "X", &[2]),
        right_rail(4, &[3]),
    ]
    .concat();
    let proj = ld_project(&body);
    assert_eq!(ladder(&proj)[0].comment.as_deref(), Some("one\ntwo"));
    assert!(proj.warnings.is_empty(), "{:?}", proj.warnings);
}

#[test]
fn empty_comment_is_ignored_without_warning() {
    let body = [
        LEFT_RAIL.to_string(),
        r#"<comment localId="9"><content/></comment>"#.to_string(),
        comment(10, &["  "]),
        contact(2, "A", &[1]),
        coil(3, "X", &[2]),
        right_rail(4, &[3]),
    ]
    .concat();
    let proj = ld_project(&body);
    assert_eq!(ladder(&proj)[0].comment, None);
    assert!(proj.warnings.is_empty(), "{:?}", proj.warnings);
}

#[test]
fn unwired_body_keeps_its_comment() {
    let body = [
        comment(20, &["Series only"]),
        r#"<contact localId="2"><variable>A</variable></contact>"#.to_string(),
        r#"<coil localId="3"><variable>X</variable></coil>"#.to_string(),
    ]
    .concat();
    let proj = ld_project(&body);
    assert!(has_warning(&proj, "PLCOPEN_LD_NO_WIRES"));
    assert_eq!(ladder(&proj)[0].comment.as_deref(), Some("Series only"));
}

#[test]
fn comment_without_rungs_is_reported() {
    let body = [
        LEFT_RAIL.to_string(),
        comment(20, &["Orphan note"]),
        right_rail(2, &[]),
    ]
    .concat();
    let proj = ld_project(&body);
    assert!(ladder(&proj).is_empty());
    assert!(has_warning(&proj, "PLCOPEN_LD_COMMENT_UNATTACHED"));
}
