//! L5X tag types (Issue #23): `Datatype` spelling, aliases and missing types
//! never turn into a fake `UNKNOWN` type.

use plc_io::{export_l5x, import_l5x_xml, load_project_ir, LoadOpts, LoadSource};
use plc_ir::FuelBudget;

const PRINTABLE: &str = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<RSLogix5000Content SchemaRevision="1.0" SoftwareRevision="30.00" TargetType="Routine" TargetName="PB" ContainsContext="true">
  <Controller Use="Context" Name="Ctx">
    <Tags Use="Context">
      <Tag Name="Btn" TagType="Base" Datatype="UDT_Button" Dimension="0"></Tag>
      <Tag Name="Run" TagType="Base" DataType="BOOL"></Tag>
      <Tag Name="RunAlias" TagType="Alias" AliasFor="Run"></Tag>
      <Tag Name="InBit" TagType="Alias" AliasFor="Local:1:I.Data.0"></Tag>
      <Tag Name="Bare" TagType="Base"></Tag>
    </Tags>
    <Programs>
      <Program Name="P" Type="Normal">
        <Tags>
          <Tag Name="T1" TagType="Base" Datatype="TIMER"></Tag>
          <Tag Name="LocalAlias" TagType="Alias" AliasFor="T1"></Tag>
          <Tag Name="GlobalAlias" TagType="Alias" AliasFor="btn"></Tag>
        </Tags>
        <Routines>
          <Routine Name="R" Type="RLL">
            <RLLContent>
              <Rung Number="0" Type="N"><Text><![CDATA[XIC(Run)OTE(Btn.Push);]]></Text></Rung>
            </RLLContent>
          </Routine>
        </Routines>
      </Program>
    </Programs>
  </Controller>
</RSLogix5000Content>
"#;

fn ty<'a>(tags: &'a [plc_ir::Tag], name: &str) -> &'a str {
    match tags.iter().find(|t| t.name == name) {
        Some(t) => t.data_type.as_str(),
        None => panic!("no tag {name}"),
    }
}

#[test]
fn l5x_tag_types_never_fall_back_to_unknown() {
    let p = match import_l5x_xml(PRINTABLE, "pb") {
        Ok(p) => p,
        Err(e) => panic!("import: {e}"),
    };
    assert_eq!(
        ty(&p.global_tags, "Btn"),
        "UDT_Button",
        "lower-case `Datatype` spelling"
    );
    assert_eq!(ty(&p.global_tags, "Run"), "BOOL");
    assert_eq!(
        ty(&p.global_tags, "RunAlias"),
        "BOOL",
        "alias of a whole tag"
    );
    assert_eq!(ty(&p.global_tags, "InBit"), "", "alias of an I/O member");
    assert_eq!(ty(&p.global_tags, "Bare"), "");
    let locals = &p.pous[0].variables;
    assert_eq!(ty(locals, "T1"), "TIMER");
    assert_eq!(ty(locals, "LocalAlias"), "TIMER", "program scope first");
    assert_eq!(
        ty(locals, "GlobalAlias"),
        "UDT_Button",
        "then controller scope, case-insensitive"
    );
    assert!(p
        .global_tags
        .iter()
        .chain(locals)
        .all(|t| t.data_type != "UNKNOWN"));

    let warn = |code: &str| -> Vec<&str> {
        p.warnings
            .iter()
            .filter(|w| w.code == code)
            .map(|w| w.path.as_str())
            .collect()
    };
    assert_eq!(
        warn("L5X_TAG_TYPE_MISSING"),
        vec!["global_tags/InBit", "global_tags/Bare"]
    );
    assert_eq!(
        warn("L5X_TAG_ALIAS_FLATTENED"),
        vec![
            "global_tags/RunAlias",
            "program:P/tags/LocalAlias",
            "program:P/tags/GlobalAlias"
        ]
    );
}

#[test]
fn untyped_l5x_tags_export_without_an_invented_data_type() {
    let ir = match load_project_ir(
        LoadSource::named(PRINTABLE.as_bytes(), "pb.L5X"),
        &LoadOpts::default(),
    ) {
        Ok(ir) => ir,
        Err(e) => panic!("load: {e}"),
    };
    assert!(ir.ledger.is_conserved());
    let e = match export_l5x(&ir, &mut FuelBudget::default()) {
        Ok(e) => e,
        Err(e) => panic!("export: {e}"),
    };
    assert!(
        e.xml.contains(r#"<Tag Name="Bare" TagType="Base">"#),
        "{}",
        e.xml
    );
    assert!(!e.xml.contains(r#"DataType="""#), "{}", e.xml);
    assert!(!e.xml.contains("UNKNOWN"), "{}", e.xml);
}
