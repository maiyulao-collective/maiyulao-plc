//! Shared L5 round-trip fixtures: projects that exercise every construct the
//! decompiler must carry over verbatim (dead rungs, duplicate coils, redundant
//! branches, dangling FBD pins, FB instances, retain / address / init, rung
//! numbering gaps, verbatim bodies, UDTs, several dialects).
#![allow(dead_code)]

use plc_ir::{
    freeze, CoilKind, ContactKind, DataTypeDef, DialectProfile, FbdEdge, FbdGraph, FbdNode,
    FbdNodeKind, FieldValue, FreezeOpts, FuelBudget, LdNode, PinBinding, PouBody, PouKind,
    PouLanguage, ProjIR, ProjPou, ProjTag, Rung, SemIR, SfcChart, SfcStep, SfcTransition,
    SourceFormat, Tag, UnknownAttrBag, VarScope,
};

pub fn tag(name: &str, ty: &str, scope: VarScope) -> ProjTag {
    ProjTag {
        name: name.into(),
        data_type: ty.into(),
        scope,
        address: FieldValue::Inherit,
        initial_value: FieldValue::Inherit,
        comment: FieldValue::Inherit,
        retain: FieldValue::Inherit,
        extensions: UnknownAttrBag::default(),
    }
}

pub fn with(
    mut t: ProjTag,
    address: Option<&str>,
    init: Option<&str>,
    retain: Option<bool>,
) -> ProjTag {
    if let Some(a) = address {
        t.address = FieldValue::Explicit(a.into());
    }
    if let Some(i) = init {
        t.initial_value = FieldValue::Explicit(i.into());
    }
    if let Some(r) = retain {
        t.retain = FieldValue::Explicit(r);
    }
    t
}

pub fn pou(
    name: &str,
    kind: PouKind,
    language: PouLanguage,
    vars: Vec<ProjTag>,
    body: PouBody,
) -> ProjPou {
    ProjPou {
        name: name.into(),
        kind,
        language,
        revision: 0,
        return_type: FieldValue::Inherit,
        variables: vars,
        body,
        span: None,
        extensions: UnknownAttrBag::default(),
    }
}

pub fn c(id: &str, op: &str, k: ContactKind) -> LdNode {
    LdNode::Contact {
        id: id.into(),
        operand: op.into(),
        contact_kind: k,
    }
}

pub fn q(id: &str, op: &str, k: CoilKind) -> LdNode {
    LdNode::Coil {
        id: id.into(),
        operand: op.into(),
        coil_kind: k,
    }
}

fn pins(p: &[(&str, &str)]) -> Vec<PinBinding> {
    p.iter()
        .map(|(pin, op)| PinBinding {
            pin: (*pin).into(),
            operand: (*op).into(),
        })
        .collect()
}

pub fn block(
    id: &str,
    name: &str,
    inst: Option<&str>,
    ins: &[(&str, &str)],
    outs: &[(&str, &str)],
) -> LdNode {
    LdNode::Block {
        id: id.into(),
        name: name.into(),
        instance: inst.map(Into::into),
        inputs: pins(ins),
        outputs: pins(outs),
    }
}

pub fn series(items: Vec<LdNode>) -> LdNode {
    LdNode::Series { items }
}

pub fn rung(number: usize, comment: Option<&str>, root: LdNode) -> Rung {
    Rung {
        number,
        comment: comment.map(Into::into),
        root,
        raw_text: Some("vendor raw text (not preserved)".into()),
    }
}

/// Siemens S7 ladder: seal-in, TON/CTU, dead rung, duplicate coil, redundant
/// branch, empty element, undeclared TON instance, non-builder block shapes,
/// rung numbers starting at 1 with a gap, retain / address / init globals.
pub fn s7_ladder() -> ProjIR {
    use CoilKind as K;
    use ContactKind as C;
    let mut ir = ProjIR::new(
        "S7Line",
        SourceFormat::PlcopenXml,
        DialectProfile::SiemensS7,
    );
    ir.global_tags = vec![
        with(
            tag("Start", "BOOL", VarScope::Global),
            Some("%I0.0"),
            None,
            None,
        ),
        with(
            tag("Stop", "BOOL", VarScope::Global),
            Some("%I0.1"),
            Some("FALSE"),
            None,
        ),
        with(
            tag("Motor", "BOOL", VarScope::Global),
            Some("%Q0.0"),
            None,
            Some(false),
        ),
        with(
            tag("Parts", "INT", VarScope::Global),
            Some("%MW10"),
            Some("0"),
            Some(true),
        ),
        with(
            tag("Done", "BOOL", VarScope::Global),
            None,
            None,
            Some(true),
        ),
        tag("Lamp", "BOOL", VarScope::Global),
        with(
            tag("Level", " REAL ", VarScope::Global),
            None,
            Some("1.5"),
            None,
        ),
    ];
    let locals = vec![
        tag("T1", "TON", VarScope::Local),
        with(tag("C1", "CTU", VarScope::Local), None, None, Some(true)),
        with(
            tag("Pulse", "BOOL", VarScope::Temp),
            None,
            Some("TRUE"),
            None,
        ),
        tag("Limit", "INT", VarScope::Input),
    ];
    let rungs = vec![
        rung(
            1,
            Some("seal-in"),
            series(vec![
                LdNode::Parallel {
                    branches: vec![c("c1", "Start", C::Normal), c("c2", "Motor", C::Normal)],
                },
                c("c3", "Stop", C::Negated),
                q("q1", "Motor", K::Normal),
            ]),
        ),
        rung(
            2,
            None,
            series(vec![
                c("c4", "Motor", C::Normal),
                block("b1", "TON", Some("T1"), &[("PT", "T#2s")], &[("Q", "Done")]),
            ]),
        ),
        rung(
            3,
            None,
            series(vec![
                c("c5", "Start", C::RisingEdge),
                block(
                    "b2",
                    "CTU",
                    Some("C1"),
                    &[("R", "Stop"), ("PV", "Limit")],
                    &[("CV", "Parts"), ("Q", "Lamp")],
                ),
            ]),
        ),
        // Dead rung: no coil, kept verbatim.
        rung(
            5,
            Some("dead"),
            series(vec![c("c6", "Lamp", C::FallingEdge)]),
        ),
        // Duplicate coil + redundant parallel branches.
        rung(
            6,
            None,
            series(vec![
                LdNode::Parallel {
                    branches: vec![c("c7", "Start", C::Normal), c("c8", "Start", C::Normal)],
                },
                q("q2", "Motor", K::Normal),
                q("q3", "Lamp", K::Set),
                q("q4", "Lamp", K::Reset),
                q("q5", "Done", K::Negated),
            ]),
        ),
        // Empty rung root and an empty element inside a series.
        rung(7, None, LdNode::Empty),
        rung(
            8,
            None,
            series(vec![LdNode::Empty, c("c9", "Pulse", C::Normal)]),
        ),
        // Undeclared TON instance (must NOT be auto-declared on replay), a
        // block with an unknown pin, an instance-less function and a
        // lower-case FB name: all literal nodes.
        rung(
            9,
            None,
            series(vec![
                block(
                    "b3",
                    "TON",
                    Some("Ghost"),
                    &[("IN", "Start"), ("PT", "T#1s")],
                    &[("Q", "Lamp")],
                ),
                block(
                    "b4",
                    "TON",
                    Some("T1"),
                    &[("PT", "T#5s"), ("EN", "Start")],
                    &[("ENO", "Done")],
                ),
                block("b5", "MOVE", None, &[("IN", "Limit")], &[("OUT", "Parts")]),
                block("b6", "ton", Some("T1"), &[], &[]),
            ]),
        ),
        rung(10, None, series(vec![])),
        rung(11, None, LdNode::Parallel { branches: vec![] }),
    ];
    ir.pous.push(pou(
        "Main",
        PouKind::Program,
        PouLanguage::Ld,
        locals,
        PouBody::Ladder(rungs),
    ));
    ir.pous.push(pou(
        "Idle",
        PouKind::Program,
        PouLanguage::Ld,
        vec![],
        PouBody::Ladder(vec![]),
    ));
    ir
}

/// Rockwell Logix: UDT, FBD with dangling pins, SFC, ST FB with return type,
/// IL, verbatim language/body mismatches.
pub fn logix_mixed() -> ProjIR {
    let mut ir = ProjIR::new(
        "LogixCell",
        SourceFormat::L5x,
        DialectProfile::RockwellLogix,
    );
    ir.data_types.push(DataTypeDef {
        name: "Axis_UDT".into(),
        base_type: "STRUCT".into(),
        fields: vec![
            Tag {
                name: "Pos".into(),
                data_type: "REAL".into(),
                scope: VarScope::Local,
                address: None,
                initial_value: Some("0.0".into()),
                comment: Some("position".into()),
            },
            Tag {
                name: "Homed".into(),
                data_type: "BOOL".into(),
                scope: VarScope::Local,
                address: None,
                initial_value: None,
                comment: None,
            },
        ],
        comment: Some("axis".into()),
    });
    ir.global_tags = vec![
        tag("Axis1", "Axis_UDT", VarScope::Global),
        with(
            tag("Run", "BOOL", VarScope::Global),
            Some("Local:1:I.Data.0"),
            None,
            None,
        ),
        with(
            tag("Out", "BOOL", VarScope::Global),
            None,
            Some("0"),
            Some(true),
        ),
    ];
    let graph = FbdGraph {
        nodes: vec![
            FbdNode {
                id: "1".into(),
                kind: FbdNodeKind::VariableRead,
                label: "Run".into(),
                type_name: None,
            },
            FbdNode {
                id: "2".into(),
                kind: FbdNodeKind::Block,
                label: "AND".into(),
                type_name: Some("AND".into()),
            },
            FbdNode {
                id: "3".into(),
                kind: FbdNodeKind::VariableWrite,
                label: "Out".into(),
                type_name: None,
            },
            // Dangling: constant with no outgoing edge, write with no input.
            FbdNode {
                id: "4".into(),
                kind: FbdNodeKind::Constant,
                label: "TRUE".into(),
                type_name: None,
            },
            FbdNode {
                id: "5".into(),
                kind: FbdNodeKind::VariableWrite,
                label: "Nowhere".into(),
                type_name: None,
            },
        ],
        edges: vec![
            FbdEdge {
                from_node: "1".into(),
                from_pin: None,
                to_node: "2".into(),
                to_pin: Some("IN1".into()),
            },
            FbdEdge {
                from_node: "2".into(),
                from_pin: Some("OUT".into()),
                to_node: "3".into(),
                to_pin: None,
            },
            // Edge to a node that does not exist.
            FbdEdge {
                from_node: "2".into(),
                from_pin: Some("OUT".into()),
                to_node: "99".into(),
                to_pin: None,
            },
        ],
    };
    ir.pous.push(pou(
        "Logic",
        PouKind::Program,
        PouLanguage::Fbd,
        vec![],
        PouBody::Fbd(graph),
    ));
    let chart = SfcChart {
        steps: vec![
            SfcStep {
                id: "s0".into(),
                name: "Init".into(),
                initial: true,
                actions: vec!["Out := FALSE;".into()],
            },
            SfcStep {
                id: "s1".into(),
                name: "Running".into(),
                initial: false,
                actions: vec![],
            },
        ],
        transitions: vec![
            SfcTransition {
                id: "t0".into(),
                from_step: "s0".into(),
                to_step: "s1".into(),
                condition: "Run".into(),
            },
            SfcTransition {
                id: "t1".into(),
                from_step: "s1".into(),
                to_step: "s0".into(),
                condition: "NOT Run".into(),
            },
        ],
    };
    ir.pous.push(pou(
        "Seq",
        PouKind::Program,
        PouLanguage::Sfc,
        vec![],
        PouBody::Sfc(chart),
    ));
    let mut calc = pou(
        "Scale",
        PouKind::Function,
        PouLanguage::St,
        vec![
            tag("x", "REAL", VarScope::Input),
            with(
                tag("k", "REAL", VarScope::Constant),
                None,
                Some("2.0"),
                None,
            ),
        ],
        PouBody::StructuredText("Scale := x * k; // \"quoted\" \\ back\u{2028}line\n".into()),
    );
    calc.return_type = FieldValue::Explicit("REAL".into());
    ir.pous.push(calc);
    ir.pous.push(pou(
        "Counter",
        PouKind::FunctionBlock,
        PouLanguage::St,
        vec![
            tag("n", "DINT", VarScope::Output),
            tag("Inner", "TON", VarScope::Local),
        ],
        PouBody::StructuredText("n := n + 1;".into()),
    ));
    ir.pous.push(pou(
        "Legacy",
        PouKind::Program,
        PouLanguage::Il,
        vec![tag("Cnt", "Counter", VarScope::Local)],
        PouBody::InstructionList("LD Run\nST Out".into()),
    ));
    // Language / body pairs no typed builder produces.
    ir.pous.push(pou(
        "Blank",
        PouKind::Program,
        PouLanguage::Ld,
        vec![],
        PouBody::Empty,
    ));
    ir.pous.push(pou(
        "Odd",
        PouKind::Program,
        PouLanguage::St,
        vec![],
        PouBody::Fbd(FbdGraph::default()),
    ));
    ir.pous.push(pou(
        "Void",
        PouKind::Program,
        PouLanguage::Unknown,
        vec![],
        PouBody::Empty,
    ));
    ir
}

pub fn frozen(ir: &ProjIR) -> SemIR {
    match freeze(ir, &FreezeOpts::default(), &mut FuelBudget::default()) {
        Ok(s) => s,
        Err(e) => panic!("freeze failed: {e}"),
    }
}
