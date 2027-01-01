//! Unified, single-source error code registry (`docs/ARCHITECTURE_SPEC_V1.md` §7.4).
//!
//! Every crate in the workspace reports failures through [`PlcError`], whose
//! [`PlcErrorCode`] is the only canonical machine-readable error identifier.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::fmt;
use std::str::FromStr;

/// The 11 canonical error codes. The serialized form is the `SCREAMING_SNAKE_CASE` name.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, JsonSchema,
)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum PlcErrorCode {
    InvalidArgs,
    IoError,
    ParseError,
    UnsupportedConstruct,
    DialectSemanticsDivergence,
    LossyRefused,
    BudgetExceeded,
    VerifyFailed,
    SimAssertFailed,
    SandboxViolation,
    ToolUnavailable,
}

impl PlcErrorCode {
    /// All codes in registry order.
    pub const ALL: [PlcErrorCode; 11] = [
        Self::InvalidArgs,
        Self::IoError,
        Self::ParseError,
        Self::UnsupportedConstruct,
        Self::DialectSemanticsDivergence,
        Self::LossyRefused,
        Self::BudgetExceeded,
        Self::VerifyFailed,
        Self::SimAssertFailed,
        Self::SandboxViolation,
        Self::ToolUnavailable,
    ];

    /// Canonical wire name, e.g. `BUDGET_EXCEEDED`.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::InvalidArgs => "INVALID_ARGS",
            Self::IoError => "IO_ERROR",
            Self::ParseError => "PARSE_ERROR",
            Self::UnsupportedConstruct => "UNSUPPORTED_CONSTRUCT",
            Self::DialectSemanticsDivergence => "DIALECT_SEMANTICS_DIVERGENCE",
            Self::LossyRefused => "LOSSY_REFUSED",
            Self::BudgetExceeded => "BUDGET_EXCEEDED",
            Self::VerifyFailed => "VERIFY_FAILED",
            Self::SimAssertFailed => "SIM_ASSERT_FAILED",
            Self::SandboxViolation => "SANDBOX_VIOLATION",
            Self::ToolUnavailable => "TOOL_UNAVAILABLE",
        }
    }

    /// Deterministic CLI exit code contract (§7.2): assertion / verification
    /// failures map to `1`, every other failure maps to `2`.
    pub fn cli_exit_code(self) -> i32 {
        match self {
            Self::SimAssertFailed | Self::VerifyFailed => 1,
            _ => 2,
        }
    }
}

impl fmt::Display for PlcErrorCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for PlcErrorCode {
    type Err = PlcError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::ALL
            .iter()
            .copied()
            .find(|c| c.as_str() == s)
            .ok_or_else(|| PlcError::invalid_args(format!("unknown error code `{s}`")))
    }
}

/// Unified workspace error: a canonical code, a human message and an optional IR path.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema, thiserror::Error)]
#[error("{code}: {message}")]
pub struct PlcError {
    pub code: PlcErrorCode,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
}

impl PlcError {
    pub fn new(code: PlcErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            path: None,
        }
    }

    /// Attach the IR/document path the error refers to.
    pub fn with_path(mut self, path: impl Into<String>) -> Self {
        self.path = Some(path.into());
        self
    }

    pub fn is(&self, code: PlcErrorCode) -> bool {
        self.code == code
    }

    pub fn invalid_args(message: impl Into<String>) -> Self {
        Self::new(PlcErrorCode::InvalidArgs, message)
    }

    pub fn budget_exceeded(message: impl Into<String>) -> Self {
        Self::new(PlcErrorCode::BudgetExceeded, message)
    }

    pub fn lossy_refused(message: impl Into<String>) -> Self {
        Self::new(PlcErrorCode::LossyRefused, message)
    }

    pub fn verify_failed(message: impl Into<String>) -> Self {
        Self::new(PlcErrorCode::VerifyFailed, message)
    }

    pub fn unsupported(message: impl Into<String>) -> Self {
        Self::new(PlcErrorCode::UnsupportedConstruct, message)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn registry_has_eleven_unique_codes_with_stable_wire_names() {
        let names: std::collections::BTreeSet<&str> =
            PlcErrorCode::ALL.iter().map(|c| c.as_str()).collect();
        assert_eq!(names.len(), 11);
        for code in PlcErrorCode::ALL {
            let json = serde_json::to_string(&code).unwrap_or_default();
            assert_eq!(json, format!("\"{}\"", code.as_str()));
            assert_eq!(code.as_str().parse::<PlcErrorCode>(), Ok(code));
        }
        assert!("budget_exceeded".parse::<PlcErrorCode>().is_err());
    }

    #[test]
    fn exit_codes_follow_cli_contract() {
        assert_eq!(PlcErrorCode::SimAssertFailed.cli_exit_code(), 1);
        assert_eq!(PlcErrorCode::LossyRefused.cli_exit_code(), 2);
        assert_eq!(PlcErrorCode::BudgetExceeded.cli_exit_code(), 2);
    }

    #[test]
    fn error_display_and_path() {
        let e = PlcError::budget_exceeded("out of fuel").with_path("pous/Main");
        assert_eq!(e.to_string(), "BUDGET_EXCEEDED: out of fuel");
        assert!(e.is(PlcErrorCode::BudgetExceeded));
        assert_eq!(e.path.as_deref(), Some("pous/Main"));
    }
}
