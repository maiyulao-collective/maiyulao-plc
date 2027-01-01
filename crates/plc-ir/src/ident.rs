//! The single identifier normalization module of the workspace.
//!
//! IEC 61131-3 identifiers are case-insensitive: [`IdentKey`] is the folded
//! (ASCII upper-case) lookup key, while the original spelling is kept for output.
//! [`validate`] performs the character-set check.

use crate::dialect::DialectProfile;
use crate::errors::PlcError;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::fmt;

/// Case-folded identifier key used for every symbol-table lookup (`Ord` => deterministic maps).
#[derive(
    Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, JsonSchema,
)]
#[serde(transparent)]
pub struct IdentKey(String);

impl IdentKey {
    /// Fold `raw` under the dialect's case rules (all supported dialects are case-insensitive).
    pub fn new(raw: &str, dialect: DialectProfile) -> Self {
        if dialect.meta().case_insensitive_identifiers {
            Self(fold(raw))
        } else {
            Self(raw.trim().to_string())
        }
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for IdentKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// IEC case folding: trim, then ASCII upper-case (non-ASCII is left untouched, never lowered lossy).
pub fn fold(raw: &str) -> String {
    raw.trim().to_ascii_uppercase()
}

/// Case-insensitive identifier equality.
pub fn eq_ignore_case(a: &str, b: &str) -> bool {
    a.trim().eq_ignore_ascii_case(b.trim())
}

/// Whether `raw` is an IEC 61131-3 reserved keyword / elementary type name.
pub fn is_keyword(raw: &str) -> bool {
    let folded = fold(raw);
    crate::IEC_KEYWORDS.contains(&folded.as_str())
}

/// Identifier character-set check.
///
/// * all dialects: non-empty, first char `A-Z a-z _`, then `A-Z a-z 0-9 _`, not a keyword;
/// * `IecStrict` additionally forbids consecutive `__` and a trailing `_` (IEC 61131-3 §6.1.2).
pub fn validate(raw: &str, dialect: DialectProfile) -> Result<(), PlcError> {
    let bad = |why: &str| PlcError::invalid_args(format!("invalid identifier `{raw}`: {why}"));
    let mut chars = raw.chars();
    let Some(first) = chars.next() else {
        return Err(bad("empty"));
    };
    if !(first.is_ascii_alphabetic() || first == '_') {
        return Err(bad("must start with a letter or `_`"));
    }
    if let Some(c) = chars.find(|c| !(c.is_ascii_alphanumeric() || *c == '_')) {
        return Err(bad(&format!(
            "character `{c}` outside the IEC identifier set"
        )));
    }
    if is_keyword(raw) {
        return Err(bad("reserved keyword"));
    }
    if dialect == DialectProfile::IecStrict {
        if raw.contains("__") {
            return Err(bad("consecutive underscores"));
        }
        if raw.len() > 1 && raw.ends_with('_') {
            return Err(bad("trailing underscore"));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn folding_collides_case_variants() {
        let d = DialectProfile::IecStrict;
        assert_eq!(
            IdentKey::new("Motor_Run", d),
            IdentKey::new(" MOTOR_run ", d)
        );
        assert!(eq_ignore_case("start", "START"));
        assert_eq!(IdentKey::new("Ä", d).as_str(), "Ä");
    }

    #[test]
    fn charset_and_keyword_validation() {
        let d = DialectProfile::IecStrict;
        assert!(validate("Motor_1", d).is_ok());
        assert!(validate("_x", d).is_ok());
        assert!(validate("", d).is_err());
        assert!(validate("1abc", d).is_err());
        assert!(validate("a-b", d).is_err());
        assert!(validate("Mötor", d).is_err());
        assert!(validate("end_if", d).is_err());
        assert!(validate("a__b", d).is_err());
        assert!(validate("a_", d).is_err());
        assert!(validate("a__b", DialectProfile::TwinCat3).is_ok());
        assert!(is_keyword("Bool"));
    }
}
