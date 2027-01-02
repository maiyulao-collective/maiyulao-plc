//! PLCopen TC6 XML v2.01 exchange: XML → IR → XML → IR round trips.
//!
//! Equivalence is asserted on semantics, not on ids: FBD graphs are compared
//! by node position (kind / label / type) and edges between positions, SFC
//! charts by step names, initial flags, actions and `(from, to, condition)`
//! transition triples. The second export must be byte-identical to the first
//! (the exporter reaches a fixpoint after one cycle).

use plc_io::{export_plcopen_xml, export_plcopen_xml_with_warnings, import_plcopen_xml};
use plc_ir::{
    FbdEdge, FbdGraph, FbdNode, FbdNodeKind, Pou, PouBody, PouKind, PouLanguage, Project, SfcChart,
    SfcStep, SfcTransition, SourceFormat, Tag, VarScope,
};
use std::collections::BTreeMap;

const BASE: &str = include_str!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../tests/fixtures/plcopen_ld_fbd_sfc.xml"
));
const EDGE: &str = include_str!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../tests/fixtures/plcopen_fbd_sfc_edge.xml"
));

type VarKey = (
    String,
    String,
    VarScope,
    Option<String>,
    Option<String>,
    Option<String>,
);
type NodeKey = (FbdNodeKind, String, Option<String>);
type EdgeKey = (usize, Option<String>, usize, Option<String>);

fn vars(pou: &Pou) -> Vec<VarKey> {
    pou.variables
        .iter()
        .map(|t| {
            (
                t.name.clone(),
                t.data_type.to_ascii_uppercase(),
                t.scope,
                t.address.clone(),
                t.initial_value.clone(),
                t.comment.clone(),
            )
        })
        .collect()
}

fn fbd_signature(graph: &FbdGraph) -> (Vec<NodeKey>, Vec<EdgeKey>) {
    let pos: BTreeMap<&str, usize> = graph
        .nodes
        .iter()
        .enumerate()
        .map(|(i, n)| (n.id.as_str(), i))
        .collect();
    let nodes = graph
        .nodes
        .iter()
        .map(|n| (n.kind, n.label.clone(), n.type_name.clone()))
        .collect();
    let mut edges: Vec<EdgeKey> = graph
        .edges
        .iter()
        .map(|e| {
            (
                pos[e.from_node.as_str()],
                e.from_pin.clone(),
                pos[e.to_node.as_str()],
                e.to_pin.clone(),
            )
        })
        .collect();
    edges.sort();
    (nodes, edges)
}

type StepKey = (String, bool, Vec<String>);

fn sfc_signature(chart: &SfcChart) -> (Vec<StepKey>, Vec<(String, String, String)>) {
    let name: BTreeMap<&str, &str> = chart
        .steps
        .iter()
        .map(|s| (s.id.as_str(), s.name.as_str()))
        .collect();
    let steps = chart
        .steps
        .iter()
        .map(|s| (s.name.clone(), s.initial, s.actions.clone()))
        .collect();
    let mut transitions: Vec<(String, String, String)> = chart
        .transitions
        .iter()
        .map(|t| {
            (
                name[t.from_step.as_str()].to_string(),
                name[t.to_step.as_str()].to_string(),
                t.condition.clone(),
            )
        })
        .collect();
    transitions.sort();
    (steps, transitions)
}

fn pou<'a>(project: &'a Project, name: &str) -> &'a Pou {
    project
        .pous
        .iter()
        .find(|p| p.name == name)
        .unwrap_or_else(|| panic!("missing POU {name}"))
}

fn has_warning(project: &Project, code: &str) -> bool {
    project.warnings.iter().any(|w| w.code == code)
}

/// Assert `a` and `b` are semantically equal for every POU and global tag.
fn assert_equivalent(a: &Project, b: &Project) {
    assert_eq!(a.name, b.name);
    let names = |p: &Project| p.pous.iter().map(|x| x.name.clone()).collect::<Vec<_>>();
    assert_eq!(names(a), names(b));
    let globals = |p: &Project| {
        p.global_tags
            .iter()
            .map(|t| {
                (
                    t.name.clone(),
                    t.data_type.to_ascii_uppercase(),
                    t.scope,
                    t.address.clone(),
                    t.initial_value.clone(),
                )
            })
            .collect::<Vec<_>>()
    };
    assert_eq!(globals(a), globals(b));
    for pa in &a.pous {
        let pb = pou(b, &pa.name);
        assert_eq!(pa.kind, pb.kind, "kind of {}", pa.name);
        assert_eq!(pa.language, pb.language, "language of {}", pa.name);
        assert_eq!(pa.return_type, pb.return_type, "return type of {}", pa.name);
        assert_eq!(vars(pa), vars(pb), "variables of {}", pa.name);
        match (&pa.body, &pb.body) {
            (PouBody::Fbd(ga), PouBody::Fbd(gb)) => {
                assert_eq!(fbd_signature(ga), fbd_signature(gb), "FBD of {}", pa.name);
            }
            (PouBody::Sfc(ca), PouBody::Sfc(cb)) => {
                assert_eq!(sfc_signature(ca), sfc_signature(cb), "SFC of {}", pa.name);
            }
            (PouBody::Ladder(_), PouBody::Ladder(_)) => {}
            (x, y) => assert_eq!(x, y, "body of {}", pa.name),
        }
    }
}

/// XML → IR → XML → IR → XML; returns `(ir1, ir2, xml1)`.
fn round_trip(xml: &str) -> (Project, Project, String) {
    let ir1 = import_plcopen_xml(xml, "fixture").expect("import fixture");
    let xml1 = export_plcopen_xml(&ir1).expect("export ir1");
    let ir2 = import_plcopen_xml(&xml1, "fixture").expect("re-import xml1");
    let xml2 = export_plcopen_xml(&ir2).expect("export ir2");
    assert_eq!(xml1, xml2, "exporter must reach a fixpoint after one cycle");
    assert!(
        !has_warning(&ir2, "PLCOPEN_SCHEMA_NOTE"),
        "exported XML must deserialize with the strict plcopen model: {:?}",
        ir2.warnings
    );
    (ir1, ir2, xml1)
}

#[test]
fn base_fixture_fbd_and_sfc_survive_a_round_trip() {
    let (ir1, ir2, xml) = round_trip(BASE);
    assert_equivalent(&ir1, &ir2);

    // FBD: negated GT output is written back as negated="true", not as a NOT block.
    assert!(
        xml.contains(r#"<variable formalParameter="OUT" negated="true">"#),
        "{xml}"
    );
    assert!(!xml.contains(r#"typeName="NOT""#), "{xml}");
    let PouBody::Fbd(graph) = &pou(&ir2, "CalcFBD").body else {
        panic!("CalcFBD must stay FBD");
    };
    assert_eq!(graph.nodes.len(), 8);
    assert_eq!(graph.edges.len(), 7);

    // SFC: initial step, qualified actions, selection divergence and jump.
    let PouBody::Sfc(chart) = &pou(&ir2, "SeqSFC").body else {
        panic!("SeqSFC must stay SFC");
    };
    let (steps, transitions) = sfc_signature(chart);
    assert_eq!(
        steps,
        vec![
            ("Init".to_string(), true, vec![]),
            (
                "Run".to_string(),
                false,
                vec!["MotorOn".to_string(), "S:LatchAlarm".to_string()]
            ),
            ("Fault".to_string(), false, vec![]),
        ]
    );
    assert_eq!(
        transitions,
        vec![
            ("Init".into(), "Run".into(), "StartCmd".into()),
            ("Run".into(), "Fault".into(), "FaultCond".into()),
            ("Run".into(), "Init".into(), "StopCmd".into()),
        ]
    );
    assert!(xml.contains("<selectionDivergence"), "{xml}");
    assert!(
        xml.contains(r#"<jumpStep localId="8" targetName="Init">"#),
        "{xml}"
    );
}

#[test]
fn edge_fixture_negations_fold_back_into_negated_attributes() {
    let (ir1, ir2, xml) = round_trip(EDGE);
    assert_equivalent(&ir1, &ir2);
    assert_eq!(ir1.name, "EdgeCases & Friends");

    let PouBody::Fbd(graph) = &pou(&ir1, "EdgeFBD").body else {
        panic!("EdgeFBD must be FBD");
    };
    let nots: Vec<&str> = graph
        .nodes
        .iter()
        .filter(|n| n.type_name.as_deref() == Some("NOT"))
        .map(|n| n.id.as_str())
        .collect();
    assert_eq!(nots, vec!["1~nvar", "5~nin:IN2", "7~nout:Q", "11~nvar"]);
    // Connector/continuation is collapsed: Alarm reads the inverted TON.Q.
    assert!(graph
        .edges
        .iter()
        .any(|e| e.from_node == "7~nout:Q" && e.to_node == "10"));
    // Done is written through two inverters: NOT(NOT Delay.Q).
    assert!(graph
        .edges
        .iter()
        .any(|e| e.from_node == "7~nout:Q" && e.to_node == "11~nvar"));
    let ton = graph.nodes.iter().find(|n| n.id == "7").expect("TON");
    assert_eq!(ton.label, "Delay");
    assert_eq!(ton.type_name.as_deref(), Some("TON"));

    // Every negation is a negated attribute again; no NOT block survives.
    assert_eq!(xml.matches(r#"negated="true""#).count(), 4, "{xml}");
    assert!(!xml.contains(r#"typeName="NOT""#), "{xml}");
    assert!(
        xml.contains(r#"typeName="TON" instanceName="Delay""#),
        "{xml}"
    );
    assert!(!xml.contains("<connector"), "{xml}");
    // XML escaping of expressions, documentation and initial values.
    assert!(
        xml.contains("<expression>SEL(Level &lt; LIMIT &amp; En, 0, &quot;x&quot;)</expression>"),
        "{xml}"
    );
    let fbd = pou(&ir2, "EdgeFBD");
    let level = fbd
        .variables
        .iter()
        .find(|v| v.name == "Level")
        .expect("Level");
    assert_eq!(level.comment.as_deref(), Some("level <mm> & 'raw'"));
    assert_eq!(level.initial_value.as_deref(), Some("5"));
    let label = fbd
        .variables
        .iter()
        .find(|v| v.name == "Label")
        .expect("Label");
    assert_eq!(label.data_type, "STRING");
    assert_eq!(label.initial_value.as_deref(), Some("'a&b'"));
    let scope = |name: &str| {
        fbd.variables
            .iter()
            .find(|v| v.name == name)
            .map(|v| v.scope)
    };
    assert_eq!(scope("En"), Some(VarScope::Input));
    assert_eq!(scope("Alarm"), Some(VarScope::Output));
    assert_eq!(scope("Cnt"), Some(VarScope::InOut));
    assert_eq!(scope("Delay"), Some(VarScope::Local));
    assert_eq!(scope("tmp"), Some(VarScope::Temp));
    assert_eq!(scope("LIMIT"), Some(VarScope::Constant));
    let max = ir2
        .global_tags
        .iter()
        .find(|t| t.name == "MAX_LEVEL")
        .expect("constant global");
    assert_eq!(max.scope, VarScope::Constant);
    assert_eq!(max.initial_value.as_deref(), Some("900"));
}

#[test]
fn edge_fixture_sfc_branches_survive_a_round_trip() {
    let (ir1, ir2, xml) = round_trip(EDGE);
    let PouBody::Sfc(chart) = &pou(&ir2, "EdgeSFC").body else {
        panic!("EdgeSFC must be SFC");
    };
    let (steps, transitions) = sfc_signature(chart);
    assert_eq!(
        steps,
        vec![
            ("Init".to_string(), true, vec![]),
            (
                "Fill & Heat".to_string(),
                false,
                vec!["FillValve".to_string(), "L:Heater".to_string()]
            ),
            ("Mix".to_string(), false, vec![]),
            (
                "Settle".to_string(),
                false,
                vec!["P1:LogSettle".to_string()]
            ),
            ("Done".to_string(), false, vec![]),
        ]
    );
    let t = |f: &str, to: &str, c: &str| (f.to_string(), to.to_string(), c.to_string());
    assert_eq!(
        transitions,
        vec![
            t("Done", "Init", "Reset"),
            t("Fill & Heat", "Done", "Ack"),
            t("Init", "Fill & Heat", "Start AND Level < 10"),
            t("Init", "Mix", "Start AND Level < 10"),
            t("Mix", "Settle", "AbortMix"),
            t("Mix", "Settle", "MixDone"),
            t("Settle", "Done", "Ack"),
        ]
    );
    for element in [
        "<simultaneousDivergence",
        "<simultaneousConvergence",
        "<selectionDivergence",
        "<selectionConvergence",
        r#"<jumpStep localId="16" targetName="Init">"#,
        r#"<step localId="1" name="Init" initialStep="true">"#,
        r#"name="Fill &amp; Heat""#,
        r#"qualifier="P1""#,
        "<xhtml:p>Start AND Level &lt; 10</xhtml:p>",
    ] {
        assert!(xml.contains(element), "missing {element} in {xml}");
    }
    assert_eq!(xml.matches("<simultaneousDivergence").count(), 1);
    assert_eq!(xml.matches("<simultaneousConvergence").count(), 1);
    assert_eq!(xml.matches("<transition ").count(), 5);
    // Both cycles flatten the simultaneous branches the same way.
    assert!(has_warning(&ir1, "PLCOPEN_SFC_SIMULTANEOUS_FLATTENED"));
    assert!(has_warning(&ir2, "PLCOPEN_SFC_SIMULTANEOUS_FLATTENED"));
    // The L qualifier lost its duration on import and is reported on export.
    assert!(has_warning(&ir1, "PLCOPEN_SFC_ACTION_TIMING_DROPPED"));
    let (_, warnings) = export_plcopen_xml_with_warnings(&ir1).expect("export");
    assert!(warnings
        .iter()
        .any(|w| w.code == "PLCOPEN_EXPORT_SFC_ACTION_DURATION_MISSING"
            && w.message.contains("Heater")));
}

// ---------------------------------------------------------------------------
// IR → XML → IR for hand-built graphs (ids chosen by an IR producer)
// ---------------------------------------------------------------------------

fn project_with(name: &str, language: PouLanguage, body: PouBody) -> Project {
    let mut p = Project::new("hand_built", SourceFormat::IrJson);
    p.pous.push(Pou {
        name: name.into(),
        kind: PouKind::Program,
        language,
        return_type: None,
        variables: vec![],
        body,
        span: None,
    });
    p
}

fn node(id: &str, kind: FbdNodeKind, label: &str, type_name: Option<&str>) -> FbdNode {
    FbdNode {
        id: id.into(),
        kind,
        label: label.into(),
        type_name: type_name.map(Into::into),
    }
}

fn edge(from: &str, from_pin: Option<&str>, to: &str, to_pin: Option<&str>) -> FbdEdge {
    FbdEdge {
        from_node: from.into(),
        from_pin: from_pin.map(Into::into),
        to_node: to.into(),
        to_pin: to_pin.map(Into::into),
    }
}

#[test]
fn hand_built_fbd_gets_sequential_ids_and_reports_invalid_edges() {
    let graph = FbdGraph {
        nodes: vec![
            node("in_a", FbdNodeKind::VariableRead, "A & B", None),
            node("k", FbdNodeKind::Constant, "3", None),
            node("add", FbdNodeKind::Block, "ADD", Some("ADD")),
            // A real user NOT (not one of the importer's inverters) is kept.
            node("inv", FbdNodeKind::Block, "NOT", Some("NOT")),
            node("out", FbdNodeKind::VariableWrite, "Q", None),
            node("anon", FbdNodeKind::Block, "SEL", None),
        ],
        edges: vec![
            edge("in_a", None, "add", Some("IN1")),
            edge("k", None, "add", Some("IN2")),
            edge("add", Some("OUT"), "inv", Some("IN")),
            edge("inv", Some("OUT"), "out", None),
            edge("out", None, "add", Some("IN3")),
            edge("add", Some("OUT"), "k", None),
            edge("ghost", None, "add", Some("IN4")),
            edge("k", None, "anon", None),
        ],
    };
    let ir = project_with("Hand", PouLanguage::Fbd, PouBody::Fbd(graph));
    let (xml, warnings) = export_plcopen_xml_with_warnings(&ir).expect("export");
    let codes: Vec<&str> = warnings.iter().map(|w| w.code.as_str()).collect();
    assert_eq!(
        codes
            .iter()
            .filter(|c| **c == "PLCOPEN_EXPORT_FBD_EDGE_INVALID")
            .count(),
        2,
        "{codes:?}"
    );
    assert!(
        codes.contains(&"PLCOPEN_EXPORT_FBD_DANGLING_EDGE"),
        "{codes:?}"
    );
    assert!(
        codes.contains(&"PLCOPEN_EXPORT_FBD_TYPE_MISSING"),
        "{codes:?}"
    );
    assert!(
        codes.contains(&"PLCOPEN_EXPORT_FBD_PIN_UNNAMED"),
        "{codes:?}"
    );
    assert!(
        xml.contains(r#"<block localId="4" typeName="NOT">"#),
        "{xml}"
    );
    assert!(xml.contains("<expression>A &amp; B</expression>"), "{xml}");

    let back = import_plcopen_xml(&xml, "x").expect("re-import");
    let PouBody::Fbd(graph) = &back.pous[0].body else {
        panic!("FBD expected");
    };
    let ids: Vec<&str> = graph.nodes.iter().map(|n| n.id.as_str()).collect();
    assert_eq!(ids, vec!["1", "2", "3", "4", "5", "6"]);
    assert_eq!(graph.edges.len(), 5);
    assert!(graph.edges.iter().any(|e| e.from_node == "3"
        && e.from_pin.as_deref() == Some("OUT")
        && e.to_node == "4"
        && e.to_pin.as_deref() == Some("IN")));
    assert!(graph
        .edges
        .iter()
        .any(|e| e.from_node == "2" && e.to_node == "6" && e.to_pin.as_deref() == Some("IN1")));
    // Same IR → same XML.
    assert_eq!(export_plcopen_xml(&ir).expect("export again"), xml);
}

#[test]
fn stale_inverter_ids_are_written_as_plain_not_blocks() {
    // `b~nin:IN1` no longer feeds its owner's IN1, so it cannot be folded.
    let graph = FbdGraph {
        nodes: vec![
            node("a", FbdNodeKind::VariableRead, "X", None),
            node("b", FbdNodeKind::Block, "AND", Some("AND")),
            node("b~nin:IN1", FbdNodeKind::Block, "NOT", Some("NOT")),
            node("q", FbdNodeKind::VariableWrite, "Y", None),
        ],
        edges: vec![
            edge("a", None, "b~nin:IN1", Some("IN")),
            edge("b~nin:IN1", Some("OUT"), "b", Some("IN2")),
            edge("b", Some("OUT"), "q", None),
        ],
    };
    let ir = project_with("Stale", PouLanguage::Fbd, PouBody::Fbd(graph));
    let (xml, warnings) = export_plcopen_xml_with_warnings(&ir).expect("export");
    assert!(warnings
        .iter()
        .any(|w| w.code == "PLCOPEN_EXPORT_FBD_NOT_KEPT"));
    assert!(xml.contains(r#"typeName="NOT""#), "{xml}");
    assert!(!xml.contains("negated"), "{xml}");
}

/// Issue #57: a reading connection that omits `formalParameter`.
const FBD_IMPLICIT_OUTPUT: &str = r#"<?xml version="1.0" encoding="utf-8"?>
<project xmlns="http://www.plcopen.org/xml/tc6_0201">
  <fileHeader companyName="x" productName="x" productVersion="1" creationDateTime="2027-01-01T00:00:00"/>
  <contentHeader name="FbdOutPin"/>
  <types><dataTypes/><pous>
    <pou name="Calc" pouType="program">
      <interface><localVars>
        <variable name="A"><type><INT/></type></variable>
        <variable name="B"><type><INT/></type></variable>
        <variable name="Diff"><type><INT/></type></variable>
        <variable name="Done"><type><BOOL/></type></variable>
      </localVars></interface>
      <body><FBD>
        <inVariable localId="1"><position x="0" y="0"/><connectionPointOut/><expression>A</expression></inVariable>
        <inVariable localId="2"><position x="0" y="40"/><connectionPointOut/><expression>B</expression></inVariable>
        <block localId="3" typeName="SUB"><position x="100" y="0"/>
          <inputVariables>
            <variable formalParameter="IN1"><connectionPointIn><connection refLocalId="1"/></connectionPointIn></variable>
            <variable formalParameter="IN2"><connectionPointIn><connection refLocalId="2"/></connectionPointIn></variable>
          </inputVariables><inOutVariables/>
          <outputVariables><variable formalParameter="OUT"><connectionPointOut/></variable></outputVariables>
        </block>
        <outVariable localId="4"><position x="200" y="0"/>
          <connectionPointIn><connection refLocalId="3"/></connectionPointIn>
          <expression>Diff</expression></outVariable>
        <block localId="5" typeName="GE_FLAG"><position x="100" y="80"/>
          <inputVariables>
            <variable formalParameter="IN"><connectionPointIn><connection refLocalId="3"/></connectionPointIn></variable>
          </inputVariables><inOutVariables/>
          <outputVariables><variable formalParameter="Q"><connectionPointOut/></variable></outputVariables>
        </block>
        <outVariable localId="6"><position x="200" y="80"/>
          <connectionPointIn><connection refLocalId="5"/></connectionPointIn>
          <expression>Done</expression></outVariable>
      </FBD></body>
    </pou>
  </pous></types>
  <instances><configurations/></instances>
</project>
"#;

#[test]
fn implicit_block_output_pin_survives_a_plcopen_round_trip() {
    let (ir1, ir2, xml) = round_trip(FBD_IMPLICIT_OUTPUT);
    assert_equivalent(&ir1, &ir2);
    let PouBody::Fbd(graph) = &ir1.pous[0].body else {
        panic!("FBD expected");
    };
    // The block's only declared output names the implicit pin on import.
    for (from, pin, to) in [("3", "OUT", "4"), ("3", "OUT", "5"), ("5", "Q", "6")] {
        assert!(
            graph.edges.iter().any(|e| e.from_node == from
                && e.from_pin.as_deref() == Some(pin)
                && e.to_node == to),
            "{from}.{pin} -> {to} missing: {:?}",
            graph.edges
        );
    }
    assert_eq!(
        xml.matches(r#"<variable formalParameter="OUT">"#).count(),
        1,
        "{xml}"
    );
    assert_eq!(
        xml.matches(r#"<variable formalParameter="Q">"#).count(),
        1,
        "{xml}"
    );
    assert!(!xml.contains("<outputVariables/>"), "{xml}");
    assert_eq!(
        xml.matches(r#"formalParameter="OUT"/>"#).count(),
        2,
        "{xml}"
    );
    assert_eq!(xml.matches(r#"formalParameter="Q"/>"#).count(), 1, "{xml}");
    // Nothing had to be guessed.
    let (_, warnings) = export_plcopen_xml_with_warnings(&ir1).expect("export");
    assert!(
        !warnings
            .iter()
            .any(|w| w.code == "PLCOPEN_EXPORT_FBD_PIN_UNNAMED"),
        "{warnings:?}"
    );
}

#[test]
fn unnamed_block_output_edges_are_written_with_a_reported_pin() {
    let graph = FbdGraph {
        nodes: vec![
            node("a", FbdNodeKind::VariableRead, "A", None),
            node("b", FbdNodeKind::VariableRead, "B", None),
            // Only unnamed readers: falls back to OUT.
            node("sub", FbdNodeKind::Block, "SUB", Some("SUB")),
            // One named reader (Q): the unnamed reader reuses it.
            node("tmr", FbdNodeKind::Block, "T1", Some("TON")),
            // Two named outputs: ambiguous, falls back to OUT.
            node("div", FbdNodeKind::Block, "D1", Some("DIVMOD")),
            node("q1", FbdNodeKind::VariableWrite, "Diff", None),
            node("q2", FbdNodeKind::VariableWrite, "Done", None),
            node("q3", FbdNodeKind::VariableWrite, "Done2", None),
            node("q4", FbdNodeKind::VariableWrite, "Quot", None),
            node("q5", FbdNodeKind::VariableWrite, "Rem", None),
            node("q6", FbdNodeKind::VariableWrite, "Any", None),
        ],
        edges: vec![
            edge("a", None, "sub", Some("IN1")),
            edge("b", None, "sub", Some("IN2")),
            edge("sub", None, "q1", None),
            edge("sub", Some(" "), "tmr", Some("IN")),
            edge("sub", None, "div", Some("IN1")),
            edge("tmr", Some("Q"), "q2", None),
            edge("tmr", None, "q3", None),
            edge("div", Some("QUOT"), "q4", None),
            edge("div", Some("REM"), "q5", None),
            edge("div", None, "q6", None),
        ],
    };
    let ir = project_with("Unnamed", PouLanguage::Fbd, PouBody::Fbd(graph));
    let (xml, warnings) = export_plcopen_xml_with_warnings(&ir).expect("export");
    assert!(!xml.contains("<outputVariables/>"), "{xml}");
    assert!(!xml.contains(r#"formalParameter="""#), "{xml}");
    let unnamed: Vec<&str> = warnings
        .iter()
        .filter(|w| w.code == "PLCOPEN_EXPORT_FBD_PIN_UNNAMED")
        .map(|w| w.message.as_str())
        .collect();
    assert_eq!(unnamed.len(), 3, "{warnings:?}");
    assert!(warnings
        .iter()
        .filter(|w| w.code == "PLCOPEN_EXPORT_FBD_PIN_UNNAMED")
        .all(|w| w.severity == plc_ir::Severity::Warning));
    assert!(unnamed
        .iter()
        .any(|m| m.starts_with("3 edge(s) out of block id=sub") && m.contains("'OUT'")));
    assert!(unnamed
        .iter()
        .any(|m| m.starts_with("1 edge(s) out of block id=tmr") && m.contains("'Q'")));
    assert!(unnamed
        .iter()
        .any(|m| m.starts_with("1 edge(s) out of block id=div") && m.contains("'OUT'")));

    let back = import_plcopen_xml(&xml, "x").expect("re-import");
    let PouBody::Fbd(graph) = &back.pous[0].body else {
        panic!("FBD expected");
    };
    assert_eq!(graph.edges.len(), 10);
    // Node ids are positions + 1 in IR order.
    for (from, pin, to) in [
        ("3", "OUT", "6"),
        ("3", "OUT", "4"),
        ("3", "OUT", "5"),
        ("4", "Q", "7"),
        ("4", "Q", "8"),
        ("5", "QUOT", "9"),
        ("5", "REM", "10"),
        ("5", "OUT", "11"),
    ] {
        assert!(
            graph.edges.iter().any(|e| e.from_node == from
                && e.from_pin.as_deref() == Some(pin)
                && e.to_node == to),
            "{from}.{pin} -> {to} missing: {:?}",
            graph.edges
        );
    }
    assert!(graph.edges.iter().all(|e| {
        let from_block = matches!(e.from_node.as_str(), "3" | "4" | "5");
        !from_block || e.from_pin.is_some()
    }));
    // Declared once per block, in first-appearance order.
    assert_eq!(
        xml.matches(r#"<variable formalParameter="OUT">"#).count(),
        2,
        "{xml}"
    );
    assert_eq!(
        xml.matches(r#"<variable formalParameter="Q">"#).count(),
        1,
        "{xml}"
    );
    // A second cycle needs no more guessing and is byte-identical.
    let (xml2, warnings2) = export_plcopen_xml_with_warnings(&back).expect("export again");
    assert_eq!(xml2, xml);
    assert!(!warnings2
        .iter()
        .any(|w| w.code == "PLCOPEN_EXPORT_FBD_PIN_UNNAMED"));
}

fn step(id: &str, name: &str, initial: bool, actions: &[&str]) -> SfcStep {
    SfcStep {
        id: id.into(),
        name: name.into(),
        initial,
        actions: actions.iter().map(|a| (*a).to_string()).collect(),
    }
}

fn trans(id: &str, from: &str, to: &str, condition: &str) -> SfcTransition {
    SfcTransition {
        id: id.into(),
        from_step: from.into(),
        to_step: to.into(),
        condition: condition.into(),
    }
}

#[test]
fn hand_built_sfc_regroups_branches_and_reports_lossy_parts() {
    let chart = SfcChart {
        steps: vec![
            step("s0", "Idle", true, &["N:Lamp", "SD:Delay", "X:Odd"]),
            step("s1", "Left", false, &[]),
            step("s2", "Right", false, &[]),
            step("s3", "Join", false, &[]),
            step("s3", "DuplicateId", false, &[]),
        ],
        transitions: vec![
            // Pairwise product of a simultaneous divergence: s0 → {s1, s2}.
            trans("t0", "s0", "s1", "Go"),
            trans("t0.1", "s0", "s2", "Go"),
            // Simultaneous convergence: {s1, s2} → s3.
            trans("t1", "s1", "s3", "Both"),
            trans("t1.1", "s2", "s3", "Both"),
            // Back edge with an empty condition.
            trans("t2", "s3", "s0", ""),
            // Not a full product: s1 → s0 and s2 → s3 under one id.
            trans("t3", "s1", "s0", "Odd"),
            trans("t3.1", "s2", "s3", "Odd"),
            trans("t4", "s3", "nowhere", "Never"),
        ],
    };
    let ir = project_with("Seq", PouLanguage::Sfc, PouBody::Sfc(chart));
    let (xml, warnings) = export_plcopen_xml_with_warnings(&ir).expect("export");
    let codes: Vec<&str> = warnings.iter().map(|w| w.code.as_str()).collect();
    for code in [
        "PLCOPEN_EXPORT_SFC_DUPLICATE_STEP",
        "PLCOPEN_EXPORT_SFC_DANGLING_TRANSITION",
        "PLCOPEN_EXPORT_SFC_GROUP_SPLIT",
        "PLCOPEN_EXPORT_SFC_CONDITION_EMPTY",
        "PLCOPEN_EXPORT_SFC_ACTION_DURATION_MISSING",
    ] {
        assert!(codes.contains(&code), "missing {code} in {codes:?}");
    }
    assert_eq!(xml.matches("<simultaneousDivergence").count(), 1, "{xml}");
    assert_eq!(xml.matches("<simultaneousConvergence").count(), 1, "{xml}");
    // "X:Odd" has no valid qualifier, so the whole text is the action name.
    assert!(xml.contains(r#"<reference name="X:Odd"/>"#), "{xml}");
    assert!(xml.contains(r#"qualifier="SD""#), "{xml}");

    let back = import_plcopen_xml(&xml, "x").expect("re-import");
    let PouBody::Sfc(chart) = &back.pous[0].body else {
        panic!("SFC expected");
    };
    let (steps, transitions) = sfc_signature(chart);
    assert_eq!(steps.len(), 4);
    assert_eq!(
        steps[0],
        (
            "Idle".to_string(),
            true,
            vec![
                "Lamp".to_string(),
                "SD:Delay".to_string(),
                "X:Odd".to_string()
            ]
        )
    );
    let t = |f: &str, to: &str, c: &str| (f.to_string(), to.to_string(), c.to_string());
    assert_eq!(
        transitions,
        vec![
            t("Idle", "Left", "Go"),
            t("Idle", "Right", "Go"),
            t("Join", "Idle", "FALSE"),
            t("Left", "Idle", "Odd"),
            t("Left", "Join", "Both"),
            t("Right", "Join", "Both"),
            t("Right", "Join", "Odd"),
        ]
    );
    assert_eq!(export_plcopen_xml(&ir).expect("export again"), xml);
}

#[test]
fn interface_scopes_and_invalid_xml_characters() {
    let mut p = Project::new("scopes", SourceFormat::IrJson);
    let tag = |name: &str, ty: &str, scope: VarScope| Tag {
        name: name.into(),
        data_type: ty.into(),
        scope,
        address: None,
        initial_value: None,
        comment: None,
    };
    p.pous.push(Pou {
        name: "Calc".into(),
        kind: PouKind::Function,
        language: PouLanguage::St,
        return_type: Some("LREAL".into()),
        variables: vec![
            tag("a", "lreal", VarScope::Input),
            tag("ext", "BOOL", VarScope::External),
            tag("g", "BOOL", VarScope::Global),
            Tag {
                comment: Some("bell\u{7} char".into()),
                ..tag("w", "WSTRING", VarScope::Temp)
            },
        ],
        body: PouBody::StructuredText("Calc := a * 2.0; (* a < b && c *)".into()),
        span: None,
    });
    let (xml, warnings) = export_plcopen_xml_with_warnings(&p).expect("export");
    assert!(warnings
        .iter()
        .any(|w| w.code == "PLCOPEN_EXPORT_VAR_SCOPE"));
    assert!(warnings
        .iter()
        .any(|w| w.code == "PLCOPEN_EXPORT_INVALID_XML_CHAR"));
    assert!(xml.contains("<returnType>"), "{xml}");
    assert!(xml.contains("<wstring/>"), "{xml}");
    assert!(xml.contains("a &lt; b &amp;&amp; c"), "{xml}");
    let back = import_plcopen_xml(&xml, "x").expect("re-import");
    let calc = &back.pous[0];
    assert_eq!(calc.return_type.as_deref(), Some("LREAL"));
    let scope = |n: &str| calc.variables.iter().find(|v| v.name == n).map(|v| v.scope);
    assert_eq!(scope("a"), Some(VarScope::Input));
    assert_eq!(scope("ext"), Some(VarScope::External));
    assert_eq!(scope("g"), Some(VarScope::External));
    assert_eq!(scope("w"), Some(VarScope::Temp));
    assert_eq!(
        calc.body,
        PouBody::StructuredText("Calc := a * 2.0; (* a < b && c *)".into())
    );
    let w = calc.variables.iter().find(|v| v.name == "w").expect("w");
    assert_eq!(w.data_type, "WSTRING");
    assert_eq!(w.comment.as_deref(), Some("bell\u{fffd} char"));
}

#[test]
fn empty_graphs_export_to_valid_bodies() {
    for (language, body) in [
        (PouLanguage::Fbd, PouBody::Fbd(FbdGraph::default())),
        (PouLanguage::Sfc, PouBody::Sfc(SfcChart::default())),
        (
            PouLanguage::Il,
            PouBody::InstructionList("LD A\nST B".into()),
        ),
    ] {
        let ir = project_with("Empty", language, body.clone());
        let (xml, warnings) = export_plcopen_xml_with_warnings(&ir).expect("export");
        assert!(warnings.is_empty(), "{warnings:?}");
        let back = import_plcopen_xml(&xml, "x").expect("re-import");
        assert_eq!(back.pous[0].language, language, "{xml}");
        assert_eq!(back.pous[0].body, body, "{xml}");
    }
}

// ---------------------------------------------------------------------------
// L3 semantic round trip (golden spec §8.2): XML → ProjIR → SemIR → XML →
// ProjIR → SemIR compared through `SemIR::semantic_fingerprint()`.
// ---------------------------------------------------------------------------

use plc_io::{load_project_ir, LoadOpts, LoadSource};
use plc_ir::{freeze, DialectProfile, FreezeOpts, FuelBudget, ProjIR, SemIR};

fn load_ir(xml: &str, opts: &LoadOpts) -> ProjIR {
    match load_project_ir(LoadSource::named(xml.as_bytes(), "rt.xml"), opts) {
        Ok(ir) => {
            assert!(ir.ledger.is_conserved(), "ledger: {:?}", ir.ledger);
            ir
        }
        Err(e) => panic!("load_project_ir failed: {e}"),
    }
}

fn sem(ir: &ProjIR) -> SemIR {
    let mut budget = FuelBudget::default();
    freeze(ir, &FreezeOpts::default(), &mut budget).unwrap_or_else(|e| panic!("freeze: {e}"))
}

fn export_ir(ir: &ProjIR) -> String {
    export_plcopen_xml(&ir.to_project()).unwrap_or_else(|e| panic!("export: {e}"))
}

/// `(fingerprint of the first normalized import, of the re-import, exported XML twice)`.
fn fingerprint_cycle(xml: &str, opts: &LoadOpts) -> ([u8; 32], [u8; 32], String, String) {
    let first = load_ir(xml, opts);
    let xml1 = export_ir(&first);
    let second = load_ir(&xml1, opts);
    let xml2 = export_ir(&second);
    let third = load_ir(&xml2, opts);
    (
        sem(&second).semantic_fingerprint(),
        sem(&third).semantic_fingerprint(),
        xml1,
        xml2,
    )
}

#[test]
fn semantic_fingerprint_survives_plcopen_round_trips() {
    for (label, xml) in [("base", BASE), ("edge", EDGE)] {
        let opts = LoadOpts::default();
        let (fp2, fp3, xml1, xml2) = fingerprint_cycle(xml, &opts);
        assert_eq!(xml1, xml2, "{label}: exporter fixpoint");
        assert_eq!(fp2, fp3, "{label}: semantic fingerprint drifted");
        // Legacy structural equivalence still holds for the first hop.
        let original = load_ir(xml, &opts).to_project();
        let back = load_ir(&xml1, &opts).to_project();
        assert_equivalent(&original, &back);
    }
}

#[test]
fn semantic_fingerprint_is_dialect_sensitive_and_deterministic() {
    let s7 = LoadOpts {
        dialect: Some(DialectProfile::SiemensS7),
        ..LoadOpts::default()
    };
    let (iec2, iec3, _, _) = fingerprint_cycle(BASE, &LoadOpts::default());
    let (s72, s73, _, _) = fingerprint_cycle(BASE, &s7);
    assert_eq!(iec2, iec3);
    assert_eq!(s72, s73);
    // The dialect is part of the semantics: the same XML under S7 differs.
    assert_ne!(iec2, s72);
    // Two independent loads give the same fingerprint (no HashMap jitter).
    let a = sem(&load_ir(BASE, &LoadOpts::default())).semantic_fingerprint();
    let b = sem(&load_ir(BASE, &LoadOpts::default())).semantic_fingerprint();
    assert_eq!(a, b);
}

#[test]
fn semantic_fingerprint_detects_a_real_edit() {
    let opts = LoadOpts::default();
    let mut ir = load_ir(BASE, &opts);
    let before = sem(&ir).semantic_fingerprint();
    let target = ir.pous[0].name.clone();
    assert!(ir.edit_pou(&target, |p| p.body = PouBody::Empty));
    assert_ne!(before, sem(&ir).semantic_fingerprint());
}
