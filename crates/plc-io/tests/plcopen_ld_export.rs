use plc_io::{export_plcopen_xml, import_plcopen_xml};
use plc_ir::{
    CoilKind, ContactKind, LdNode, Pou, PouBody, PouKind, PouLanguage, Project, Rung, SourceFormat,
};

fn ladder(pou: &Pou) -> &[Rung] {
    match &pou.body {
        PouBody::Ladder(r) => r,
        other => panic!("expected ladder, got {other:?}"),
    }
}

#[test]
fn plcopen_export_preserves_parallel_seal_in_wires() {
    let json = include_str!("../../../tests/fixtures/motor_seal_in.plc.json");
    let p = Project::from_canonical_json(json).expect("fixture");
    let xml = export_plcopen_xml(&p).expect("export");
    assert!(xml.contains("<leftPowerRail"), "{xml}");
    assert!(xml.contains("<rightPowerRail"), "{xml}");
    let back = import_plcopen_xml(&xml, "fb").expect("re-import");
    assert!(!back
        .warnings
        .iter()
        .any(|w| w.code == "PLCOPEN_LD_NO_WIRES"));
    assert_eq!(
        ladder(&back.pous[0])[0].to_canonical_text(),
        "[XIC(Start_PB) , XIC(Motor_Run)] XIO(Stop_PB) XIC(Overload_OK) OTE(Motor_Run)"
    );
}

#[test]
fn plcopen_export_keeps_multiple_rungs_separate() {
    let mut p = Project::new("multi", SourceFormat::IrJson);
    p.pous.push(Pou {
        name: "Main".into(),
        kind: PouKind::Program,
        language: PouLanguage::Ld,
        return_type: None,
        variables: vec![],
        span: None,
        body: PouBody::Ladder(vec![
            Rung {
                number: 0,
                comment: None,
                raw_text: None,
                root: LdNode::Series {
                    items: vec![
                        LdNode::Contact {
                            id: "a".into(),
                            operand: "A".into(),
                            contact_kind: ContactKind::Normal,
                        },
                        LdNode::Coil {
                            id: "x".into(),
                            operand: "X".into(),
                            coil_kind: CoilKind::Normal,
                        },
                    ],
                },
            },
            Rung {
                number: 1,
                comment: None,
                raw_text: None,
                root: LdNode::Series {
                    items: vec![
                        LdNode::Contact {
                            id: "b".into(),
                            operand: "B".into(),
                            contact_kind: ContactKind::Negated,
                        },
                        LdNode::Coil {
                            id: "y".into(),
                            operand: "Y".into(),
                            coil_kind: CoilKind::Set,
                        },
                    ],
                },
            },
        ]),
    });
    let xml = export_plcopen_xml(&p).expect("export");
    let back = import_plcopen_xml(&xml, "fb").expect("re-import");
    let rungs = ladder(&back.pous[0]);
    assert_eq!(rungs.len(), 2, "{xml}");
    assert_eq!(rungs[0].to_canonical_text(), "XIC(A) OTE(X)");
    assert_eq!(rungs[1].to_canonical_text(), "XIO(B) OTL(Y)");
}

fn comment_rung(number: usize, comment: Option<&str>, root: LdNode) -> Rung {
    Rung {
        number,
        comment: comment.map(ToOwned::to_owned),
        raw_text: None,
        root,
    }
}

fn ld_pou(rungs: Vec<Rung>) -> Project {
    let mut p = Project::new("comments", SourceFormat::IrJson);
    p.pous.push(Pou {
        name: "Main".into(),
        kind: PouKind::Program,
        language: PouLanguage::Ld,
        return_type: None,
        variables: vec![],
        span: None,
        body: PouBody::Ladder(rungs),
    });
    p
}

fn contact_coil(input: &str, output: &str) -> LdNode {
    LdNode::Series {
        items: vec![
            LdNode::Contact {
                id: format!("c_{input}"),
                operand: input.into(),
                contact_kind: ContactKind::Normal,
            },
            LdNode::Coil {
                id: format!("q_{output}"),
                operand: output.into(),
                coil_kind: CoilKind::Normal,
            },
        ],
    }
}

#[test]
fn plcopen_export_roundtrips_rung_comments() {
    let p = ld_pou(vec![
        comment_rung(0, Some("Motor start/stop seal-in"), contact_coil("A", "X")),
        comment_rung(1, None, contact_coil("B", "Y")),
        comment_rung(
            2,
            Some("a < b && \"c\"\nsecond line"),
            contact_coil("C", "Z"),
        ),
    ]);
    let (xml, warnings) = plc_io::export_plcopen_xml_with_warnings(&p).expect("export");
    assert!(warnings.is_empty(), "{warnings:?}");
    assert_eq!(xml.matches("<comment ").count(), 2, "{xml}");
    let back = import_plcopen_xml(&xml, "fb").expect("re-import");
    assert!(
        !back
            .warnings
            .iter()
            .any(|w| w.code.starts_with("PLCOPEN_LD_")),
        "{:?}",
        back.warnings
    );
    let rungs = ladder(&back.pous[0]);
    let comments: Vec<Option<&str>> = rungs.iter().map(|r| r.comment.as_deref()).collect();
    assert_eq!(
        comments,
        vec![
            Some("Motor start/stop seal-in"),
            None,
            Some("a < b && \"c\"\nsecond line"),
        ],
        "{xml}"
    );
    assert_eq!(rungs[2].to_canonical_text(), "XIC(C) OTE(Z)");
}

#[test]
fn plcopen_export_reports_unanchored_rung_comment() {
    let p = ld_pou(vec![
        comment_rung(0, Some("kept"), contact_coil("A", "X")),
        comment_rung(1, Some("no elements"), LdNode::Empty),
        comment_rung(2, Some("   "), contact_coil("B", "Y")),
    ]);
    let (xml, warnings) = plc_io::export_plcopen_xml_with_warnings(&p).expect("export");
    let dropped: Vec<_> = warnings
        .iter()
        .filter(|w| w.code == "PLCOPEN_EXPORT_LD_COMMENT_DROPPED")
        .collect();
    assert_eq!(dropped.len(), 1, "{warnings:?}");
    assert_eq!(dropped[0].severity, plc_ir::Severity::Warning);
    assert_eq!(xml.matches("<comment ").count(), 1, "{xml}");

    // A body whose rungs carry no element at all still reports the comment.
    let empty = ld_pou(vec![comment_rung(0, Some("lonely"), LdNode::Empty)]);
    let (_, warnings) = plc_io::export_plcopen_xml_with_warnings(&empty).expect("export");
    assert!(
        warnings
            .iter()
            .any(|w| w.code == "PLCOPEN_EXPORT_LD_COMMENT_DROPPED"),
        "{warnings:?}"
    );
}

#[test]
fn plcopen_export_preserves_vendor_rung_comments() {
    use plc_io::load_project;
    use std::path::Path;
    for (rel, expected) in [
        ("../../tests/fixtures/motor.L5X", "Motor start/stop seal-in"),
        ("../../tests/fixtures/sample_simatic.xml", "Motor seal-in"),
        ("../../tests/fixtures/simatic_lad_v5.xml", "Seal-in"),
    ] {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join(rel);
        let before = load_project(&path).expect("load before");
        let first_comment = |project: &Project| -> Option<String> {
            project.pous.iter().find_map(|pou| match &pou.body {
                PouBody::Ladder(rungs) => rungs.first().and_then(|r| r.comment.clone()),
                _ => None,
            })
        };
        assert_eq!(first_comment(&before).as_deref(), Some(expected), "{rel}");
        let (xml, _) = plc_io::export_plcopen_xml_with_warnings(&before).expect("export plcopen");
        assert!(xml.contains("<comment "), "{rel}:\n{xml}");
        let after = import_plcopen_xml(&xml, "fb").expect("re-import");
        assert_eq!(
            first_comment(&after).as_deref(),
            Some(expected),
            "{rel}:\n{xml}"
        );
    }
}

#[test]
fn plcopen_export_roundtrips_ld_blocks_on_repo_fixtures() {
    use plc_io::load_project;
    use std::path::Path;
    for rel in [
        "../../tests/fixtures/plcopen_ld_fbd_sfc.xml",
        "../../tests/fixtures/sample_simatic.xml",
        "../../tests/fixtures/simatic_lad_v5.xml",
    ] {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join(rel);
        let before = load_project(&path).expect("load before");
        let (xml, warnings) =
            plc_io::export_plcopen_xml_with_warnings(&before).expect("export plcopen");
        assert!(
            !warnings
                .iter()
                .any(|w| w.code == "PLCOPEN_EXPORT_LD_BLOCK_DROPPED"),
            "{rel}: {warnings:?}"
        );
        let after = import_plcopen_xml(&xml, "fb").expect("re-import");
        for (pb, pa) in before.pous.iter().zip(after.pous.iter()) {
            if let (PouBody::Ladder(rb), PouBody::Ladder(ra)) = (&pb.body, &pa.body) {
                let flatten_rail_branches = |rungs: &[Rung]| -> Vec<String> {
                    rungs
                        .iter()
                        .flat_map(|r| match &r.root {
                            LdNode::Parallel { branches } => {
                                branches.iter().map(LdNode::to_canonical_text).collect()
                            }
                            other => vec![other.to_canonical_text()],
                        })
                        .collect()
                };
                assert_eq!(
                    flatten_rail_branches(rb),
                    flatten_rail_branches(ra),
                    "{rel} pou={}:\n{xml}",
                    pb.name
                );
            }
        }
    }
}
