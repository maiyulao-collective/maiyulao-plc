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
