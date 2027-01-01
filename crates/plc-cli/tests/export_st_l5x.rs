//! `export-st` on a Rockwell L5X project (Issue #23): the Logix predefined
//! `TIMER` used by a program tag is declared as an IEC struct, so the exported
//! unit no longer references an undeclared type.

use std::path::Path;
use std::process::Command;

const BIN: &str = env!("CARGO_BIN_EXE_maiyulao-plc");

#[test]
fn export_st_declares_logix_timer_for_l5x_projects() {
    let input =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../plc-io/tests/fixtures/vendor_plant.L5X");
    let out = Command::new(BIN)
        .arg("export-st")
        .arg(&input)
        .output()
        .expect("spawn maiyulao-plc");
    assert_eq!(
        out.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let st = String::from_utf8(out.stdout).expect("ST is UTF-8");
    let decl = st.find("TYPE TIMER :\nSTRUCT\n").unwrap_or(usize::MAX);
    let used = st.find("T1 : TIMER;").unwrap_or(0);
    assert!(decl < used, "{st}");
    assert!(!st.contains("UNKNOWN"), "{st}");
    let report: serde_json::Value =
        serde_json::from_slice(&out.stderr).expect("JSON report on stderr");
    assert_eq!(report["ok"], true, "{report:#}");
}
