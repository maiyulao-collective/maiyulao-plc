//! Headless Boolean Ladder evaluator and optional external IronPLC CLI adapter.
//!
//! Never fakes readiness: [`probe_ironplc`] checks the real filesystem/PATH and
//! executes `--version` when present.

use plc_ir::{CoilKind, ContactKind, LdNode, Rung};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::env;
use std::path::PathBuf;
use std::process::Command;

/// Real availability report for optional external IronPLC toolchain (`ironplcc`/`ironplcvm`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IronPlcProbe {
    pub available: bool,
    pub compiler_path: Option<String>,
    pub compiler_version: Option<String>,
    pub vm_path: Option<String>,
    pub vm_version: Option<String>,
    pub detail: String,
}

fn find_binary(env_override: &str, name: &str) -> Option<PathBuf> {
    if let Ok(explicit) = env::var(env_override) {
        let p = PathBuf::from(explicit.trim());
        if p.is_file() {
            return Some(p);
        }
    }
    let path_var = env::var_os("PATH")?;
    for dir in env::split_paths(&path_var) {
        let cand = dir.join(name);
        if cand.is_file() {
            return Some(cand);
        }
    }
    None
}

fn query_version(path: &PathBuf) -> Option<String> {
    let out = Command::new(path).arg("--version").output().ok()?;
    let txt = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if txt.is_empty() {
        let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
        if err.is_empty() {
            None
        } else {
            Some(err)
        }
    } else {
        Some(txt)
    }
}

/// Probe host for real `ironplcc` and `ironplcvm` executables.
pub fn probe_ironplc() -> IronPlcProbe {
    let cc = find_binary("IRONPLCC_BIN", "ironplcc");
    let vm = find_binary("IRONPLCVM_BIN", "ironplcvm");
    let cc_ver = cc.as_ref().and_then(query_version);
    let vm_ver = vm.as_ref().and_then(query_version);
    let available = cc.is_some();
    let detail = if available && vm.is_some() {
        "ironplcc and ironplcvm detected".to_string()
    } else if available {
        "ironplcc detected; ironplcvm not found on PATH".to_string()
    } else {
        "ironplcc not installed (optional external adapter; install IronPLC v0.266.0+ or set IRONPLCC_BIN)".to_string()
    };
    IronPlcProbe {
        available,
        compiler_path: cc.map(|p| p.display().to_string()),
        compiler_version: cc_ver,
        vm_path: vm.map(|p| p.display().to_string()),
        vm_version: vm_ver,
        detail,
    }
}

/// Evaluate one Boolean Ladder rung for a single scan cycle.
///
/// Updates coil outputs in `state` in left-to-right rung order. Function blocks
/// pass through power flow without side effects in this lightweight evaluator;
/// use IronPLC VM for full IEC 61131-3 ST/timer/counter execution.
pub fn eval_rung_bool(rung: &Rung, state: &mut BTreeMap<String, bool>) -> bool {
    eval_node(&rung.root, true, state)
}

fn eval_node(node: &LdNode, power_in: bool, state: &mut BTreeMap<String, bool>) -> bool {
    match node {
        LdNode::Empty => power_in,
        LdNode::Series { items } => {
            let mut power = power_in;
            for item in items {
                power = eval_node(item, power, state);
            }
            power
        }
        LdNode::Parallel { branches } => {
            if branches.is_empty() {
                return power_in;
            }
            let mut any_on = false;
            for br in branches {
                if eval_node(br, power_in, state) {
                    any_on = true;
                }
            }
            any_on
        }
        LdNode::Contact {
            operand,
            contact_kind,
            ..
        } => {
            let val = *state.get(operand).unwrap_or(&false);
            power_in
                && match contact_kind {
                    ContactKind::Normal | ContactKind::RisingEdge => val,
                    ContactKind::Negated | ContactKind::FallingEdge => !val,
                }
        }
        LdNode::Coil {
            operand, coil_kind, ..
        } => {
            match coil_kind {
                CoilKind::Normal => {
                    state.insert(operand.clone(), power_in);
                }
                CoilKind::Negated => {
                    state.insert(operand.clone(), !power_in);
                }
                CoilKind::Set => {
                    if power_in {
                        state.insert(operand.clone(), true);
                    }
                }
                CoilKind::Reset => {
                    if power_in {
                        state.insert(operand.clone(), false);
                    }
                }
            }
            power_in
        }
        LdNode::Block { .. } => power_in,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn seal_in_rung_latches_and_breaks() {
        let rung = Rung {
            number: 0,
            comment: None,
            raw_text: None,
            root: LdNode::Series {
                items: vec![
                    LdNode::Parallel {
                        branches: vec![
                            LdNode::Contact {
                                id: "c1".into(),
                                operand: "Start".into(),
                                contact_kind: ContactKind::Normal,
                            },
                            LdNode::Contact {
                                id: "c2".into(),
                                operand: "Motor".into(),
                                contact_kind: ContactKind::Normal,
                            },
                        ],
                    },
                    LdNode::Contact {
                        id: "c3".into(),
                        operand: "Stop".into(),
                        contact_kind: ContactKind::Negated,
                    },
                    LdNode::Coil {
                        id: "q1".into(),
                        operand: "Motor".into(),
                        coil_kind: CoilKind::Normal,
                    },
                ],
            },
        };
        let mut s = BTreeMap::new();
        // Scan 1: Start pressed -> Motor ON
        s.insert("Start".into(), true);
        s.insert("Stop".into(), false);
        eval_rung_bool(&rung, &mut s);
        assert_eq!(s.get("Motor"), Some(&true));

        // Scan 2: Start released -> sealed in via Motor
        s.insert("Start".into(), false);
        eval_rung_bool(&rung, &mut s);
        assert_eq!(s.get("Motor"), Some(&true));

        // Scan 3: Stop pressed -> Motor OFF
        s.insert("Stop".into(), true);
        eval_rung_bool(&rung, &mut s);
        assert_eq!(s.get("Motor"), Some(&false));
    }
}
