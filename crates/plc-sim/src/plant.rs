//! Deterministic closed-loop plant coupling (`plant_rules`).
//!
//! Modelled after the closed-loop factory models used to evaluate PLC agents
//! (PLCWorld): after every scan the plant looks at the process image the
//! program produced and, when an output has held a value long enough, writes a
//! feedback value into an input tag that the *next* scan sees. There is no
//! randomness: the same scenario always yields the same trace.

use plc_ir::{FuelBudget, PlcError};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

fn default_true() -> bool {
    true
}

/// One actuator → sensor feedback rule.
///
/// ```json
/// {"name": "conveyor", "when": "Motor", "after_ms": 300, "set": "AtEnd"}
/// ```
///
/// * `when` / `equals`: the condition tag and the value it must hold
///   (`equals` defaults to `true`; a missing tag reads `FALSE`).
/// * `after_scans` / `after_ms`: how long the condition must keep holding
///   after the scan where it was first observed. `after_scans: 0` (or no delay
///   at all) writes the feedback at the end of that same scan, so the program
///   sees it one scan later; `after_scans: 2` waits two further scans. When both
///   are given both must be satisfied. `after_ms` counts the virtual time
///   (`dt_ms`) of the scans that followed the first observation.
/// * `set` / `value`: the input tag written while the rule fires (`value`
///   defaults to `true`).
/// * `otherwise`: optional value written to `set` whenever the condition does
///   not hold (e.g. the sensor drops as soon as the motor stops).
///
/// Feedback is written between scans; an explicit scenario `inputs` value for
/// the same tag in the next scan overrides it. Rules are evaluated against the
/// same post-scan image, then written in declaration order (later rules win on
/// the same tag).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlantRule {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    pub when: String,
    #[serde(default = "default_true")]
    pub equals: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub after_scans: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub after_ms: Option<u64>,
    pub set: String,
    #[serde(default = "default_true")]
    pub value: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub otherwise: Option<bool>,
}

impl PlantRule {
    pub(crate) fn label(&self, index: usize) -> String {
        match self
            .name
            .as_deref()
            .map(str::trim)
            .filter(|n| !n.is_empty())
        {
            Some(n) => format!("plant rule '{n}'"),
            None => format!("plant rule #{index}"),
        }
    }

    pub(crate) fn is_valid(&self) -> bool {
        !self.when.trim().is_empty() && !self.set.trim().is_empty()
    }
}

#[derive(Debug, Clone, Copy, Default)]
struct RuleState {
    active: bool,
    held_scans: u64,
    held_ms: u64,
}

/// Runtime state of every plant rule of one scenario.
#[derive(Debug, Clone)]
pub(crate) struct Plant {
    rules: Vec<PlantRule>,
    states: Vec<RuleState>,
}

impl Plant {
    pub(crate) fn new(rules: &[PlantRule]) -> Self {
        let rules: Vec<PlantRule> = rules.iter().filter(|r| r.is_valid()).cloned().collect();
        let states = vec![RuleState::default(); rules.len()];
        Self { rules, states }
    }

    /// Evaluate every rule against the post-scan image; return the writes.
    ///
    /// `read` resolves a `when` tag in the committed output image (a missing tag
    /// reads `FALSE`). One step of `budget` is charged per rule.
    pub(crate) fn step(
        &mut self,
        read: &dyn Fn(&str) -> Result<bool, PlcError>,
        dt_ms: u64,
        budget: &mut FuelBudget,
    ) -> Result<BTreeMap<String, bool>, PlcError> {
        let mut writes = BTreeMap::new();
        for (rule, st) in self.rules.iter().zip(self.states.iter_mut()) {
            budget.consume(1, "plant rule")?;
            let current = read(rule.when.trim())?;
            if current == rule.equals {
                if st.active {
                    st.held_scans = st.held_scans.saturating_add(1);
                    st.held_ms = st.held_ms.saturating_add(dt_ms);
                } else {
                    *st = RuleState {
                        active: true,
                        held_scans: 0,
                        held_ms: 0,
                    };
                }
                let fire = st.held_scans >= rule.after_scans.unwrap_or(0)
                    && st.held_ms >= rule.after_ms.unwrap_or(0);
                if fire {
                    writes.insert(rule.set.trim().to_string(), rule.value);
                }
            } else {
                *st = RuleState::default();
                if let Some(v) = rule.otherwise {
                    writes.insert(rule.set.trim().to_string(), v);
                }
            }
        }
        Ok(writes)
    }
}
