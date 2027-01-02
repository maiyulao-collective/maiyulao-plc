//! `export-st` on a PLCopen TC6 project with `<dataTypes>` (Issue #40): the
//! user types are declared before the POU that uses them, and a type the
//! importer cannot map makes `--strict-lossy` refuse the export.

use std::path::Path;
use std::process::{Command, Output};

const BIN: &str = env!("CARGO_BIN_EXE_maiyulao-plc");

fn xml(extra_types: &str) -> String {
    format!(
        r#"<?xml version="1.0" encoding="utf-8"?>
<project xmlns="http://www.plcopen.org/xml/tc6_0201">
  <fileHeader companyName="x" productName="x" productVersion="1" creationDateTime="2027-01-01T00:00:00"/>
  <contentHeader name="DtRepro"/>
  <types>
    <dataTypes>
      <dataType name="ST_Motor"><baseType><struct>
        <variable name="Speed"><type><INT/></type><initialValue><simpleValue value="10"/></initialValue></variable>
        <variable name="Run"><type><BOOL/></type></variable>
      </struct></baseType></dataType>
      <dataType name="E_State"><baseType><enum><values><value name="Idle"/><value name="Busy"/></values></enum></baseType></dataType>
      {extra_types}
    </dataTypes>
    <pous>
      <pou name="Prog" pouType="program">
        <interface><localVars>
          <variable name="M"><type><derived name="ST_Motor"/></type></variable>
          <variable name="S"><type><derived name="E_State"/></type></variable>
        </localVars></interface>
        <body><ST><xhtml xmlns="http://www.w3.org/1999/xhtml">M.Run := TRUE;</xhtml></ST></body>
      </pou>
    </pous>
  </types>
  <instances><configurations/></instances>
</project>"#
    )
}

fn run(args: &[&str], file: &Path) -> Output {
    Command::new(BIN)
        .args(["--log-level", "error"])
        .args(args)
        .arg(file)
        .output()
        .expect("spawn maiyulao-plc")
}

fn write(dir: &Path, name: &str, text: &str) -> std::path::PathBuf {
    let p = dir.join(name);
    std::fs::write(&p, text).expect("write fixture");
    p
}

#[test]
fn export_st_declares_plcopen_user_types() {
    let dir = std::env::temp_dir().join(format!("plc-dt-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("tmp dir");
    let file = write(&dir, "dt.xml", &xml(""));

    let out = run(&["export-st"], &file);
    assert_eq!(
        out.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let st = String::from_utf8(out.stdout).expect("UTF-8");
    let motor = st.find("TYPE ST_Motor :\nSTRUCT\n").unwrap_or(usize::MAX);
    let state = st
        .find("TYPE E_State : (Idle, Busy); END_TYPE")
        .unwrap_or(usize::MAX);
    let used = st.find("M : ST_Motor;").unwrap_or(0);
    assert!(motor < used && state < used, "{st}");
    assert!(st.contains("Speed : INT := 10;"), "{st}");

    let strict = run(&["--strict-lossy", "export-st"], &file);
    assert_eq!(
        strict.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&strict.stderr)
    );

    let ins = run(&["inspect"], &file);
    assert_eq!(ins.status.code(), Some(0));
    let report: serde_json::Value = serde_json::from_slice(&ins.stdout).expect("inspect JSON");
    assert_eq!(report["ledger"]["degraded_or_dropped"], 0, "{report:#}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn strict_lossy_refuses_unmappable_plcopen_type() {
    let dir = std::env::temp_dir().join(format!("plc-dt-bad-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("tmp dir");
    let extra = r#"<dataType name="P_Int"><baseType><pointer><baseType><INT/></baseType></pointer></baseType></dataType>"#;
    let file = write(&dir, "dt_bad.xml", &xml(extra));

    let ins = run(&["inspect"], &file);
    assert_eq!(ins.status.code(), Some(0));
    let report: serde_json::Value = serde_json::from_slice(&ins.stdout).expect("inspect JSON");
    assert!(
        report["ledger"]["degraded_or_dropped"].as_u64() >= Some(1),
        "{report:#}"
    );
    assert!(
        report["warnings"]
            .as_array()
            .expect("warnings")
            .iter()
            .any(|w| w["code"] == "PLCOPEN_DATATYPE_UNSUPPORTED"),
        "{report:#}"
    );

    let strict = run(&["--strict-lossy", "export-st"], &file);
    assert_eq!(
        strict.status.code(),
        Some(2),
        "{}",
        String::from_utf8_lossy(&strict.stderr)
    );
    assert!(String::from_utf8_lossy(&strict.stderr).contains("LOSSY_REFUSED"));
    let _ = std::fs::remove_dir_all(&dir);
}
