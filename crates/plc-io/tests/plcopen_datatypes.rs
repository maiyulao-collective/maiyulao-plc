//! PLCopen TC6 `<types><dataTypes>` import (Issue #40): user data types reach
//! `Project::data_types`, and a type the importer cannot map is booked in the
//! L0 ledger as degraded so `--strict-lossy` refuses it.

use plc_io::{import_plcopen_xml, load_project_ir, LoadOpts, LoadSource};
use plc_ir::{DataTypeDef, PlcErrorCode, VarScope};

fn tc6(data_types: &str) -> String {
    format!(
        r#"<?xml version="1.0" encoding="utf-8"?>
<project xmlns="http://www.plcopen.org/xml/tc6_0201">
  <fileHeader companyName="x" productName="x" productVersion="1" creationDateTime="2027-01-01T00:00:00"/>
  <contentHeader name="DtRepro"/>
  <types>
    <dataTypes>{data_types}</dataTypes>
    <pous>
      <pou name="Main" pouType="program">
        <interface><localVars>
          <variable name="M"><type><derived name="ST_Motor"/></type></variable>
          <variable name="Buf"><type><array><dimension lower="1" upper="4"/><baseType><INT/></baseType></array></type></variable>
        </localVars></interface>
        <body><ST><xhtml xmlns="http://www.w3.org/1999/xhtml">M.Run := TRUE;</xhtml></ST></body>
      </pou>
    </pous>
  </types>
  <instances><configurations/></instances>
</project>"#
    )
}

const MAPPED: &str = r#"
  <dataType name="ST_Motor"><baseType><struct>
    <variable name="Speed"><type><INT/></type><initialValue><simpleValue value="10"/></initialValue></variable>
    <variable name="Run"><type><BOOL/></type><documentation><xhtml xmlns="http://www.w3.org/1999/xhtml">running</xhtml></documentation></variable>
    <variable name="Name"><type><string length="20"/></type></variable>
  </struct></baseType></dataType>
  <dataType name="E_State"><baseType><enum><values><value name="Idle"/><value name="Busy" value="5"/></values></enum></baseType></dataType>
  <dataType name="E_Big"><baseType><enum><values><value name="A"/></values><baseType><DINT/></baseType></enum></baseType></dataType>
  <dataType name="T_Buf"><baseType><array><dimension lower="0" upper="9"/><dimension lower="1" upper="2"/><baseType><derived name="ST_Motor"/></baseType></array></baseType></dataType>
  <dataType name="T_Pct"><baseType><subrangeSigned><range lower="0" upper="100"/><baseType><INT/></baseType></subrangeSigned></baseType></dataType>
  <dataType name="T_Alias"><baseType><derived name="ST_Motor"/></baseType></dataType>
  <dataType name="T_Real"><baseType><LREAL/></baseType></dataType>
"#;

fn by_name<'a>(dts: &'a [DataTypeDef], name: &str) -> &'a DataTypeDef {
    dts.iter()
        .find(|d| d.name == name)
        .unwrap_or_else(|| panic!("data type {name} missing: {dts:#?}"))
}

#[test]
fn plcopen_data_types_are_imported() {
    let p = import_plcopen_xml(&tc6(MAPPED), "fb").expect("import");
    let names: Vec<&str> = p.data_types.iter().map(|d| d.name.as_str()).collect();
    assert_eq!(
        names,
        ["ST_Motor", "E_State", "E_Big", "T_Buf", "T_Pct", "T_Alias", "T_Real"]
    );
    assert!(
        p.warnings
            .iter()
            .all(|w| !w.code.starts_with("PLCOPEN_DATATYPE")),
        "{:#?}",
        p.warnings
    );

    let motor = by_name(&p.data_types, "ST_Motor");
    assert_eq!(motor.base_type, "STRUCT");
    let fields: Vec<(&str, &str, Option<&str>)> = motor
        .fields
        .iter()
        .map(|f| {
            (
                f.name.as_str(),
                f.data_type.as_str(),
                f.initial_value.as_deref(),
            )
        })
        .collect();
    assert_eq!(
        fields,
        [
            ("Speed", "INT", Some("10")),
            ("Run", "BOOL", None),
            ("Name", "STRING(20)", None)
        ]
    );
    assert_eq!(motor.fields[1].comment.as_deref(), Some("running"));

    let state = by_name(&p.data_types, "E_State");
    assert_eq!(state.base_type, "ENUM");
    assert!(state.fields.iter().all(|f| f.scope == VarScope::Constant));
    let members: Vec<(&str, Option<&str>)> = state
        .fields
        .iter()
        .map(|f| (f.name.as_str(), f.initial_value.as_deref()))
        .collect();
    assert_eq!(members, [("Idle", None), ("Busy", Some("5"))]);
    assert_eq!(state.fields[0].data_type, "INT");
    assert_eq!(by_name(&p.data_types, "E_Big").fields[0].data_type, "DINT");

    assert_eq!(
        by_name(&p.data_types, "T_Buf").base_type,
        "ARRAY [0..9, 1..2] OF ST_Motor"
    );
    assert_eq!(by_name(&p.data_types, "T_Pct").base_type, "INT (0..100)");
    assert_eq!(by_name(&p.data_types, "T_Alias").base_type, "ST_Motor");
    assert_eq!(by_name(&p.data_types, "T_Real").base_type, "LREAL");

    // Variables keep their type reference; an inline array is spelled in ST.
    let main = &p.pous[0];
    assert_eq!(main.variables[0].data_type, "ST_Motor");
    assert_eq!(main.variables[1].data_type, "ARRAY [1..4] OF INT");
}

#[test]
fn mapped_data_types_are_counted_exact_in_the_ledger() {
    let xml = tc6(MAPPED);
    let strict = LoadOpts {
        strict_lossy: true,
        ..LoadOpts::default()
    };
    let ir = load_project_ir(LoadSource::named(xml.as_bytes(), "dt.xml"), &strict)
        .expect("lossless data types pass --strict-lossy");
    assert_eq!(ir.data_types.len(), 7);
    let l = &ir.ledger;
    assert!(l.is_conserved(), "{l:?}");
    // 7 data types + 1 POU + 2 variables.
    assert!(l.exact_preserved >= 10, "{l:?}");
}

const UNMAPPED: &str = r#"
  <dataType name="ST_Motor"><baseType><struct>
    <variable name="Speed"><type><INT/></type></variable>
    <variable name="Inner"><type><struct><variable name="X"><type><BOOL/></type></variable></struct></type></variable>
    <variable name="Arr"><type><array><dimension lower="0" upper="1"/><baseType><INT/></baseType></array></type>
      <initialValue><arrayValue><value><simpleValue value="1"/></value></arrayValue></initialValue></variable>
  </struct></baseType></dataType>
  <dataType name="P_Int"><baseType><pointer><baseType><INT/></baseType></pointer></baseType></dataType>
  <dataType name="E_Empty"><baseType><enum><values/></enum></baseType></dataType>
  <dataType name="T_Def"><baseType><INT/></baseType><initialValue><simpleValue value="3"/></initialValue></dataType>
  <dataType><baseType><INT/></baseType></dataType>
"#;

#[test]
fn unmappable_data_types_warn_and_are_booked_degraded() {
    let xml = tc6(UNMAPPED);
    let p = import_plcopen_xml(&xml, "fb").expect("import");
    let names: Vec<&str> = p.data_types.iter().map(|d| d.name.as_str()).collect();
    assert_eq!(names, ["ST_Motor", "T_Def"]);
    let motor = by_name(&p.data_types, "ST_Motor");
    let fields: Vec<&str> = motor.fields.iter().map(|f| f.name.as_str()).collect();
    assert_eq!(fields, ["Speed", "Arr"]);
    assert_eq!(motor.fields[1].data_type, "ARRAY [0..1] OF INT");
    assert_eq!(motor.fields[1].initial_value, None);

    let codes: Vec<(&str, &str)> = p
        .warnings
        .iter()
        .filter(|w| w.code.starts_with("PLCOPEN_DATATYPE"))
        .map(|w| (w.code.as_str(), w.path.as_str()))
        .collect();
    assert_eq!(
        codes,
        [
            ("PLCOPEN_DATATYPE_FIELD_UNSUPPORTED", "data_types/ST_Motor"),
            ("PLCOPEN_DATATYPE_DEFAULT_DROPPED", "data_types/ST_Motor"),
            ("PLCOPEN_DATATYPE_UNSUPPORTED", "data_types/P_Int"),
            ("PLCOPEN_DATATYPE_UNSUPPORTED", "data_types/E_Empty"),
            ("PLCOPEN_DATATYPE_DEFAULT_DROPPED", "data_types/T_Def"),
            ("PLCOPEN_DATATYPE_SKIPPED", "data_types"),
        ]
    );

    let ir = load_project_ir(
        LoadSource::named(xml.as_bytes(), "dt.xml"),
        &LoadOpts::default(),
    )
    .expect("permissive load");
    let l = &ir.ledger;
    assert!(l.is_conserved(), "{l:?}");
    let degraded: Vec<&str> = l
        .degraded_or_dropped
        .iter()
        .map(|e| e.path.as_str())
        .filter(|p| p.starts_with("data_types"))
        .collect();
    assert_eq!(degraded.len(), 6, "{l:?}");

    let strict = LoadOpts {
        strict_lossy: true,
        ..LoadOpts::default()
    };
    let err = load_project_ir(LoadSource::named(xml.as_bytes(), "dt.xml"), &strict)
        .expect_err("--strict-lossy must refuse a dropped data type");
    assert_eq!(err.code, PlcErrorCode::LossyRefused, "{err:?}");
}
