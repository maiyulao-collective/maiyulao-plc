//! Opt-in naming-convention profiles (`PLC018`).
//!
//! [`NamingProfile::None`] (the default used by [`crate::lint_project`]) performs no
//! naming checks. The other profiles are selected through
//! [`crate::lint_project_with_profile`]:
//!
//! | Profile | POUs | Data types | Variables / global tags | Constants |
//! |---|---|---|---|---|
//! | `PlcOpen` | PascalCase | PascalCase | camelCase | `UPPER_SNAKE_CASE` |
//! | `TwinCat` | `PRG_`/`P_`, `FB_`, `F_`/`FC_` + PascalCase | `ST_` (STRUCT), `E_` (ENUM), `U_` (UNION), `T_` (alias) | Hungarian type prefix (`b`, `n`, `f`, `s`, `t`, `fb`, `st`, `e`, `a`/`arr`, ...) + PascalCase | Hungarian or `UPPER_SNAKE_CASE` |
//!
//! `VAR_EXTERNAL` declarations are skipped (they must repeat the global's name).

use super::{LintFinding, GLOBAL_SCOPE};
use plc_ir::{PouKind, Project, Severity, Tag, VarScope};
use serde::{Deserialize, Serialize};
use std::fmt;
use std::str::FromStr;

/// Naming convention profile checked by `PLC018`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NamingProfile {
    /// No naming checks (default; keeps [`crate::lint_project`] output unchanged).
    #[default]
    None,
    /// PLCopen Coding Guidelines v1.0 style: PascalCase POUs/types, camelCase variables.
    PlcOpen,
    /// Beckhoff TwinCAT 3 style: `FB_`/`PRG_`/`ST_`/`E_` prefixes and Hungarian variables.
    TwinCat,
}

impl NamingProfile {
    /// Stable lowercase identifier (`none`, `plc_open`, `twin_cat`), matching serde.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::PlcOpen => "plc_open",
            Self::TwinCat => "twin_cat",
        }
    }
}

impl fmt::Display for NamingProfile {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Error returned when parsing an unknown [`NamingProfile`] name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParseNamingProfileError(pub String);

impl fmt::Display for ParseNamingProfileError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "unknown naming profile '{}' (expected none, plcopen or twincat)",
            self.0
        )
    }
}

impl std::error::Error for ParseNamingProfileError {}

impl FromStr for NamingProfile {
    type Err = ParseNamingProfileError;

    /// Case-insensitive; `-` / `_` separators are ignored (`PLCopen`, `plc_open`, `twin-cat`).
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let key: String = s
            .trim()
            .chars()
            .filter(|c| !matches!(c, '-' | '_'))
            .collect::<String>()
            .to_ascii_lowercase();
        match key.as_str() {
            "none" | "off" => Ok(Self::None),
            "plcopen" => Ok(Self::PlcOpen),
            "twincat" => Ok(Self::TwinCat),
            _ => Err(ParseNamingProfileError(s.to_string())),
        }
    }
}

/// Run `PLC018` for `profile` over every POU, POU variable, global tag and data type.
pub(crate) fn check_naming(
    project: &Project,
    profile: NamingProfile,
    findings: &mut Vec<LintFinding>,
) {
    if profile == NamingProfile::None {
        return;
    }
    for dt in &project.data_types {
        if let Some(expected) = check_data_type(profile, &dt.name, &dt.base_type) {
            push(
                findings,
                profile,
                GLOBAL_SCOPE,
                format!("{GLOBAL_SCOPE}:{}", dt.name),
                "Data type",
                &dt.name,
                expected,
            );
        }
    }
    for g in &project.global_tags {
        if let Some(expected) = check_variable(profile, g) {
            push(
                findings,
                profile,
                GLOBAL_SCOPE,
                format!("{GLOBAL_SCOPE}:{}", g.name),
                "Global tag",
                &g.name,
                expected,
            );
        }
    }
    for pou in &project.pous {
        if let Some(expected) = check_pou_name(profile, pou.kind, &pou.name) {
            push(
                findings,
                profile,
                &pou.name,
                pou.name.clone(),
                "POU",
                &pou.name,
                expected,
            );
        }
        for v in &pou.variables {
            if let Some(expected) = check_variable(profile, v) {
                push(
                    findings,
                    profile,
                    &pou.name,
                    format!("{}:{}", pou.name, v.name),
                    "Variable",
                    &v.name,
                    expected,
                );
            }
        }
    }
}

fn push(
    findings: &mut Vec<LintFinding>,
    profile: NamingProfile,
    pou: &str,
    location: String,
    kind: &str,
    name: &str,
    expected: String,
) {
    findings.push(LintFinding {
        rule: "PLC018".into(),
        severity: Severity::Info,
        pou: pou.into(),
        location,
        message: format!(
            "{kind} '{}' does not follow the {profile} naming convention: expected {expected}",
            name.trim()
        ),
    });
}

/// `Abc`, `MotorCtrl2`: starts upper-case, letters/digits only.
pub(crate) fn is_pascal_case(s: &str) -> bool {
    let mut chars = s.chars();
    chars.next().is_some_and(|c| c.is_ascii_uppercase()) && chars.all(|c| c.is_ascii_alphanumeric())
}

/// `abc`, `motorSpeed2`: starts lower-case, letters/digits only.
pub(crate) fn is_camel_case(s: &str) -> bool {
    let mut chars = s.chars();
    chars.next().is_some_and(|c| c.is_ascii_lowercase()) && chars.all(|c| c.is_ascii_alphanumeric())
}

/// `MAX_SPEED`, `K2`: upper-case letters, digits and single inner underscores.
pub(crate) fn is_upper_snake_case(s: &str) -> bool {
    s.chars().next().is_some_and(|c| c.is_ascii_uppercase())
        && s.chars()
            .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_')
        && !s.ends_with('_')
        && !s.contains("__")
}

/// `<prefix><Pascal>` where the remainder may also start with a digit (`FB_Motor`, `bStart`).
fn has_prefix_then_pascal(name: &str, prefix: &str) -> bool {
    name.strip_prefix(prefix).is_some_and(|rest| {
        let mut chars = rest.chars();
        chars
            .next()
            .is_some_and(|c| c.is_ascii_uppercase() || c.is_ascii_digit())
            && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
    })
}

fn check_pou_name(profile: NamingProfile, kind: PouKind, name: &str) -> Option<String> {
    let name = name.trim();
    match profile {
        NamingProfile::None => None,
        NamingProfile::PlcOpen => (!is_pascal_case(name)).then(|| "PascalCase".to_string()),
        NamingProfile::TwinCat => {
            let prefixes: &[&str] = match kind {
                PouKind::Program => &["PRG_", "P_"],
                PouKind::FunctionBlock => &["FB_"],
                PouKind::Function => &["F_", "FC_"],
            };
            (!prefixes.iter().any(|p| has_prefix_then_pascal(name, p))).then(|| {
                format!(
                    "{} prefix followed by PascalCase",
                    prefixes
                        .iter()
                        .map(|p| format!("`{p}`"))
                        .collect::<Vec<_>>()
                        .join(" or ")
                )
            })
        }
    }
}

fn check_data_type(profile: NamingProfile, name: &str, base_type: &str) -> Option<String> {
    let name = name.trim();
    match profile {
        NamingProfile::None => None,
        NamingProfile::PlcOpen => (!is_pascal_case(name)).then(|| "PascalCase".to_string()),
        NamingProfile::TwinCat => {
            let base = base_type.trim().to_ascii_uppercase();
            let prefix = match base.as_str() {
                "STRUCT" => "ST_",
                "ENUM" => "E_",
                "UNION" => "U_",
                _ => "T_",
            };
            (!has_prefix_then_pascal(name, prefix))
                .then(|| format!("`{prefix}` prefix followed by PascalCase for a {base} type"))
        }
    }
}

fn check_variable(profile: NamingProfile, tag: &Tag) -> Option<String> {
    if tag.scope == VarScope::External {
        return None;
    }
    let name = tag.name.trim();
    let is_constant = tag.scope == VarScope::Constant;
    match profile {
        NamingProfile::None => None,
        NamingProfile::PlcOpen => {
            if is_constant {
                (!is_upper_snake_case(name)).then(|| "UPPER_SNAKE_CASE for a constant".into())
            } else {
                (!is_camel_case(name)).then(|| "camelCase".into())
            }
        }
        NamingProfile::TwinCat => {
            if is_constant && is_upper_snake_case(name) {
                return None;
            }
            match twincat_type_prefixes(&tag.data_type) {
                Some(prefixes) => {
                    (!prefixes.iter().any(|p| has_prefix_then_pascal(name, p))).then(|| {
                        format!(
                            "Hungarian prefix {} for type {} followed by PascalCase",
                            prefixes
                                .iter()
                                .map(|p| format!("`{p}`"))
                                .collect::<Vec<_>>()
                                .join(" or "),
                            tag.data_type.trim()
                        )
                    })
                }
                None => (!is_generic_hungarian(name))
                    .then(|| "a lower-case Hungarian prefix followed by PascalCase".into()),
            }
        }
    }
}

/// `xyzName`: one or more lower-case letters followed by an upper-case letter or digit.
fn is_generic_hungarian(name: &str) -> bool {
    let lower = name.chars().take_while(|c| c.is_ascii_lowercase()).count();
    lower > 0 && has_prefix_then_pascal(name, &name[..lower])
}

/// TwinCAT Hungarian prefixes for a declared data type, or `None` when unknown.
fn twincat_type_prefixes(data_type: &str) -> Option<&'static [&'static str]> {
    let ty = data_type.trim().to_ascii_uppercase();
    let head = ty
        .split(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
        .next()
        .unwrap_or("");
    let prefixes: &'static [&'static str] = match head {
        "BOOL" => &["b"],
        "BYTE" | "WORD" | "DWORD" | "LWORD" | "SINT" | "USINT" | "INT" | "UINT" | "DINT"
        | "UDINT" | "LINT" | "ULINT" => &["n"],
        "REAL" | "LREAL" => &["f"],
        "STRING" => &["s"],
        "WSTRING" => &["ws"],
        "TIME" | "LTIME" => &["t"],
        "TOD" | "TIME_OF_DAY" | "LTOD" => &["td", "tod"],
        "DATE" | "LDATE" => &["d"],
        "DT" | "DATE_AND_TIME" | "LDT" => &["dt"],
        "ARRAY" => &["a", "arr"],
        "POINTER" => &["p"],
        "REFERENCE" => &["ref"],
        "TON" | "TOF" | "TP" | "CTU" | "CTD" | "CTUD" | "RS" | "SR" | "R_TRIG" | "F_TRIG" => {
            &["fb"]
        }
        h if h.starts_with("FB_") => &["fb"],
        h if h.starts_with("ST_") => &["st"],
        h if h.starts_with("E_") => &["e"],
        h if h.starts_with("I_") => &["i", "ip"],
        _ => return None,
    };
    Some(prefixes)
}
