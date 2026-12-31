//! Industrial-safety rule pack `PLC013`–`PLC017` (PLCopen Coding Guidelines v1.0).
//!
//! * `PLC013` (warning, PLCopen N5): a POU-local variable shadows a global tag.
//! * `PLC014` (warning, PLCopen N3): identifier collides with an IEC 61131-3 keyword /
//!   standard data type name, or is a meaningless name (`Temp`, `Data`, ...).
//! * `PLC015` (info): magic numbers in Structured Text code.
//! * `PLC016` (info): POU written in the deprecated Instruction List (`IL`) language.
//! * `PLC017` (warning): a stateful timer / counter / bistable instance is invoked more
//!   than once in the same POU (torn state).
//!
//! All identifier comparisons are ASCII case-insensitive, as IEC 61131-3 identifiers are.

use super::{
    is_ident_char, line_of, parse_numeric_literal, scan_while, skip_ws, st_words,
    strip_st_comments_and_strings, LintFinding, GLOBAL_SCOPE, NUMERIC_TYPE_PREFIXES,
};
use plc_ir::{FbdNodeKind, LdNode, Pou, PouBody, PouLanguage, Project, Severity, Tag, VarScope};
use std::collections::BTreeMap;

/// IEC 61131-3 (Ed.3) reserved keywords that must not be used as identifiers (`PLC014`).
pub(crate) const IEC_RESERVED_KEYWORDS: &[&str] = &[
    "ABSTRACT",
    "ACTION",
    "END_ACTION",
    "AND",
    "ARRAY",
    "AT",
    "BY",
    "CASE",
    "END_CASE",
    "CLASS",
    "END_CLASS",
    "CONFIGURATION",
    "END_CONFIGURATION",
    "CONSTANT",
    "CONTINUE",
    "DO",
    "ELSE",
    "ELSIF",
    "EN",
    "ENO",
    "EXIT",
    "EXTENDS",
    "F_EDGE",
    "FALSE",
    "FINAL",
    "FOR",
    "END_FOR",
    "FROM",
    "FUNCTION",
    "END_FUNCTION",
    "FUNCTION_BLOCK",
    "END_FUNCTION_BLOCK",
    "IF",
    "END_IF",
    "IMPLEMENTS",
    "INITIAL_STEP",
    "INTERFACE",
    "END_INTERFACE",
    "INTERNAL",
    "INTERVAL",
    "METHOD",
    "END_METHOD",
    "MOD",
    "NAMESPACE",
    "END_NAMESPACE",
    "NON_RETAIN",
    "NOT",
    "NULL",
    "OF",
    "ON",
    "OR",
    "OVERLAP",
    "OVERRIDE",
    "PRIORITY",
    "PRIVATE",
    "PROGRAM",
    "END_PROGRAM",
    "PROPERTY",
    "END_PROPERTY",
    "PROTECTED",
    "PUBLIC",
    "R_EDGE",
    "READ_ONLY",
    "READ_WRITE",
    "REF",
    "REF_TO",
    "REPEAT",
    "END_REPEAT",
    "RESOURCE",
    "END_RESOURCE",
    "RETAIN",
    "RETURN",
    "SINGLE",
    "STEP",
    "END_STEP",
    "STRUCT",
    "END_STRUCT",
    "SUPER",
    "TASK",
    "THEN",
    "THIS",
    "TO",
    "TRANSITION",
    "END_TRANSITION",
    "TRUE",
    "TYPE",
    "END_TYPE",
    "UNTIL",
    "USING",
    "VAR",
    "VAR_ACCESS",
    "VAR_CONFIG",
    "VAR_EXTERNAL",
    "VAR_GLOBAL",
    "VAR_INPUT",
    "VAR_IN_OUT",
    "VAR_OUTPUT",
    "VAR_TEMP",
    "END_VAR",
    "WHILE",
    "END_WHILE",
    "WITH",
    "XOR",
];

/// IEC 61131-3 (Ed.3) elementary and generic data type names (`PLC014`).
pub(crate) const IEC_STANDARD_TYPES: &[&str] = &[
    "BOOL",
    "SINT",
    "INT",
    "DINT",
    "LINT",
    "USINT",
    "UINT",
    "UDINT",
    "ULINT",
    "REAL",
    "LREAL",
    "TIME",
    "LTIME",
    "DATE",
    "LDATE",
    "TIME_OF_DAY",
    "TOD",
    "LTIME_OF_DAY",
    "LTOD",
    "DATE_AND_TIME",
    "DT",
    "LDATE_AND_TIME",
    "LDT",
    "STRING",
    "WSTRING",
    "CHAR",
    "WCHAR",
    "BYTE",
    "WORD",
    "DWORD",
    "LWORD",
    "ANY",
    "ANY_DERIVED",
    "ANY_ELEMENTARY",
    "ANY_MAGNITUDE",
    "ANY_NUM",
    "ANY_REAL",
    "ANY_INT",
    "ANY_UNSIGNED",
    "ANY_SIGNED",
    "ANY_DURATION",
    "ANY_BIT",
    "ANY_CHARS",
    "ANY_STRING",
    "ANY_CHAR",
    "ANY_DATE",
];

/// Names that carry no meaning and are banned by PLCopen Rule N3 (`PLC014`).
pub(crate) const MEANINGLESS_NAMES: &[&str] = &["TEMP", "DATA", "INFO", "BUF", "STR"];

/// Standard stateful FB types whose instances must be invoked once per scan (`PLC017`).
pub(crate) const STATEFUL_FB_TYPES: &[&str] =
    &["TON", "TOF", "TP", "CTU", "CTD", "CTUD", "RS", "SR"];

/// ST declaration-section headers that open a `VAR ... END_VAR` block.
const VAR_BLOCK_HEADERS: &[&str] = &[
    "VAR",
    "VAR_INPUT",
    "VAR_OUTPUT",
    "VAR_IN_OUT",
    "VAR_GLOBAL",
    "VAR_TEMP",
    "VAR_EXTERNAL",
    "VAR_STAT",
    "VAR_INST",
    "VAR_CONFIG",
    "VAR_ACCESS",
];

/// Qualifiers that may follow a `VAR*` header (`VAR RETAIN CONSTANT`).
const VAR_BLOCK_QUALIFIERS: &[&str] = &["CONSTANT", "RETAIN", "NON_RETAIN", "PERSISTENT"];

/// Words after which a `-` is a unary sign rather than a binary minus.
const UNARY_CONTEXT_KEYWORDS: &[&str] = &[
    "THEN", "ELSE", "DO", "RETURN", "OF", "TO", "BY", "UNTIL", "AND", "OR", "XOR", "NOT", "MOD",
];

fn contains_ci(list: &[&str], word: &str) -> bool {
    list.iter().any(|k| k.eq_ignore_ascii_case(word))
}

/// Per-POU rules `PLC013`, `PLC014` (POU name + POU variables), `PLC015`, `PLC016`, `PLC017`.
pub(crate) fn check_pou(project: &Project, pou: &Pou, findings: &mut Vec<LintFinding>) {
    check_shadowing(project, pou, findings);
    push_identifier_finding(&pou.name, &pou.name, "POU", &pou.name, findings);
    for v in &pou.variables {
        // VAR_EXTERNAL must repeat the global's name; it is checked at the global itself.
        if v.scope == VarScope::External {
            continue;
        }
        push_identifier_finding(
            &pou.name,
            &format!("{}:{}", pou.name, v.name),
            "Variable",
            &v.name,
            findings,
        );
    }
    if let PouBody::StructuredText(src) = &pou.body {
        let clean = strip_st_comments_and_strings(src);
        check_st_magic_numbers(&pou.name, &clean, findings);
    }
    if pou.language == PouLanguage::Il || matches!(pou.body, PouBody::InstructionList(_)) {
        findings.push(LintFinding {
            rule: "PLC016".into(),
            severity: Severity::Info,
            pou: pou.name.clone(),
            location: pou.name.clone(),
            message: format!(
                "POU '{}' is written in Instruction List (IL), which IEC 61131-3 Ed.3 deprecates; migrate it to ST, LD or FBD",
                pou.name
            ),
        });
    }
    check_stateful_instance_reuse(project, pou, findings);
}

/// Project-level `PLC014`: global tags and user data types (and their fields).
pub(crate) fn check_project_identifiers(project: &Project, findings: &mut Vec<LintFinding>) {
    for g in &project.global_tags {
        push_identifier_finding(
            GLOBAL_SCOPE,
            &format!("{GLOBAL_SCOPE}:{}", g.name),
            "Global tag",
            &g.name,
            findings,
        );
    }
    for dt in &project.data_types {
        push_identifier_finding(
            GLOBAL_SCOPE,
            &format!("{GLOBAL_SCOPE}:{}", dt.name),
            "Data type",
            &dt.name,
            findings,
        );
        for f in &dt.fields {
            push_identifier_finding(
                GLOBAL_SCOPE,
                &format!("{GLOBAL_SCOPE}:{}.{}", dt.name, f.name),
                "Field",
                &f.name,
                findings,
            );
        }
    }
}

/// `PLC013`: locals (any non-external, non-global scope) whose name equals a global
/// tag name under IEC case-insensitive matching.
fn check_shadowing(project: &Project, pou: &Pou, findings: &mut Vec<LintFinding>) {
    if project.global_tags.is_empty() {
        return;
    }
    let globals: BTreeMap<String, &Tag> = project
        .global_tags
        .iter()
        .map(|g| (g.name.trim().to_ascii_uppercase(), g))
        .collect();
    for v in &pou.variables {
        if matches!(v.scope, VarScope::External | VarScope::Global) {
            continue;
        }
        let Some(g) = globals.get(&v.name.trim().to_ascii_uppercase()) else {
            continue;
        };
        let case_note = if g.name.trim() == v.name.trim() {
            String::new()
        } else {
            " (IEC identifiers are case-insensitive)".to_string()
        };
        findings.push(LintFinding {
            rule: "PLC013".into(),
            severity: Severity::Warning,
            pou: pou.name.clone(),
            location: format!("{}:{}", pou.name, v.name),
            message: format!(
                "Local variable '{}' ({:?}) shadows global tag '{}'{case_note}; reads and writes inside '{}' silently bypass the global (PLCopen N5)",
                v.name, v.scope, g.name, pou.name
            ),
        });
    }
}

/// `PLC014` check for a single identifier.
fn push_identifier_finding(
    pou: &str,
    location: &str,
    kind: &str,
    name: &str,
    findings: &mut Vec<LintFinding>,
) {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        return;
    }
    let reason = if contains_ci(IEC_RESERVED_KEYWORDS, trimmed) {
        "collides with an IEC 61131-3 reserved keyword"
    } else if contains_ci(IEC_STANDARD_TYPES, trimmed) {
        "collides with an IEC 61131-3 standard data type name"
    } else if contains_ci(MEANINGLESS_NAMES, trimmed) {
        "is a meaningless name; use a name that states the purpose"
    } else {
        return;
    };
    findings.push(LintFinding {
        rule: "PLC014".into(),
        severity: Severity::Warning,
        pou: pou.into(),
        location: location.into(),
        message: format!("{kind} name '{trimmed}' {reason} (PLCopen N3)"),
    });
}

/// `PLC015`: magic numbers in comment-free Structured Text.
///
/// Exempt: `0`, `1`, `-1`, `0.0`, `1.0` (any literal whose absolute value is 0 or 1,
/// including typed/based forms such as `INT#1` or `16#0`), everything inside a
/// `VAR CONSTANT` block, type specifications inside other `VAR` blocks (only
/// initializers after `:=` are checked there), `CASE` labels and ranges, bit-access
/// indices (`wStatus.3`), and duration / date / enum typed literals (`T#5s`, `E_Mode#Run`).
fn check_st_magic_numbers(pou_name: &str, clean: &str, findings: &mut Vec<LintFinding>) {
    let chars: Vec<char> = clean.chars().collect();
    let mut in_var_block = false;
    let mut const_block = false;
    let mut decl_has_init = false;
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        if c == ';' {
            decl_has_init = false;
            i += 1;
        } else if c == ':' && chars.get(i + 1) == Some(&'=') {
            decl_has_init = true;
            i += 2;
        } else if c.is_ascii_alphabetic() || c == '_' {
            let end = scan_while(&chars, i, is_ident_char);
            let word: String = chars[i..end].iter().collect();
            if chars.get(end) == Some(&'#') {
                if contains_ci(NUMERIC_TYPE_PREFIXES, &word) {
                    // Typed numeric literal (`INT#5`): handled as a number.
                    i = handle_number(
                        pou_name,
                        &chars,
                        i,
                        &mut NumberCtx {
                            in_var_block,
                            const_block,
                            decl_has_init,
                        },
                        findings,
                    );
                } else {
                    // Duration / date / enum / BOOL typed literal: skip it entirely.
                    i = scan_while(&chars, end + 1, |ch| {
                        is_ident_char(ch) || matches!(ch, '.' | ':' | '-' | '+' | '#')
                    });
                }
                continue;
            }
            if contains_ci(VAR_BLOCK_HEADERS, &word) {
                in_var_block = true;
                decl_has_init = false;
                const_block = false;
                let mut j = skip_ws(&chars, end);
                loop {
                    let qend = scan_while(&chars, j, is_ident_char);
                    if qend == j {
                        break;
                    }
                    let q: String = chars[j..qend].iter().collect();
                    if !contains_ci(VAR_BLOCK_QUALIFIERS, &q) {
                        break;
                    }
                    if q.eq_ignore_ascii_case("CONSTANT") {
                        const_block = true;
                    }
                    j = skip_ws(&chars, qend);
                }
            } else if word.eq_ignore_ascii_case("END_VAR") {
                in_var_block = false;
                const_block = false;
                decl_has_init = false;
            }
            i = end;
        } else if c.is_ascii_digit() {
            i = handle_number(
                pou_name,
                &chars,
                i,
                &mut NumberCtx {
                    in_var_block,
                    const_block,
                    decl_has_init,
                },
                findings,
            );
        } else {
            i += 1;
        }
    }
}

struct NumberCtx {
    in_var_block: bool,
    const_block: bool,
    decl_has_init: bool,
}

/// Examine the numeric literal starting at `start`; returns the index after it.
fn handle_number(
    pou_name: &str,
    chars: &[char],
    start: usize,
    ctx: &mut NumberCtx,
    findings: &mut Vec<LintFinding>,
) -> usize {
    let Some((end, _)) = parse_numeric_literal(chars, start) else {
        return scan_while(chars, start, is_ident_char).max(start + 1);
    };
    // Glued to an identifier character (malformed / unknown token): skip it.
    if chars
        .get(end)
        .is_some_and(|&c| is_ident_char(c) || c == '#')
    {
        return scan_while(chars, end, is_ident_char).max(end);
    }
    let text: String = chars[start..end].iter().collect();
    if ctx.const_block || (ctx.in_var_block && !ctx.decl_has_init) {
        return end;
    }
    // Bit access (`w.3`) or the start of a range (`1..5`): not a magic number.
    if start > 0 && chars[start - 1] == '.' {
        return end;
    }
    if chars.get(end) == Some(&'.') && chars.get(end + 1) == Some(&'.') {
        return end;
    }
    let after = skip_ws(chars, end);
    if chars.get(after) == Some(&'.') && chars.get(after + 1) == Some(&'.') {
        return end;
    }
    // CASE label (`5:` but not `5 :=`).
    if chars.get(after) == Some(&':') && chars.get(after + 1) != Some(&'=') {
        return end;
    }
    let Some(value) = literal_abs_value(&text) else {
        return end;
    };
    if value == 0.0 || value == 1.0 {
        return end;
    }
    let negative = is_unary_minus_before(chars, start);
    let shown = if negative { format!("-{text}") } else { text };
    let line = line_of(chars, start);
    findings.push(LintFinding {
        rule: "PLC015".into(),
        severity: Severity::Info,
        pou: pou_name.into(),
        location: format!("{pou_name}:line{line}"),
        message: format!(
            "Magic number `{shown}` at line {line}; declare it as a named VAR CONSTANT instead"
        ),
    });
    end
}

/// Absolute numeric value of a decimal, based, or typed literal.
fn literal_abs_value(text: &str) -> Option<f64> {
    let body = match text.rsplit_once('#') {
        // `INT#5` / `INT#16#FF` / `16#FF`
        Some((prefix, digits)) => {
            let radix_part = prefix.rsplit('#').next().unwrap_or(prefix);
            let radix = match radix_part {
                "2" => Some(2),
                "8" => Some(8),
                "16" => Some(16),
                _ => None,
            };
            let digits: String = digits.chars().filter(|&c| c != '_').collect();
            return match radix {
                Some(r) => u128::from_str_radix(&digits, r).ok().map(|v| v as f64),
                None => digits.parse::<f64>().ok(),
            };
        }
        None => text,
    };
    let cleaned: String = body.chars().filter(|&c| c != '_').collect();
    cleaned.parse::<f64>().ok().map(f64::abs)
}

/// True when the literal at `start` is directly preceded by a unary `-`.
fn is_unary_minus_before(chars: &[char], start: usize) -> bool {
    let Some(minus) = prev_non_ws(chars, start) else {
        return false;
    };
    if chars[minus] != '-' {
        return false;
    }
    let Some(prev) = prev_non_ws(chars, minus) else {
        return true;
    };
    let pc = chars[prev];
    if matches!(
        pc,
        '(' | ',' | ':' | '=' | '<' | '>' | '+' | '-' | '*' | '/' | '['
    ) {
        return true;
    }
    if is_ident_char(pc) {
        let mut s = prev + 1;
        while s > 0 && is_ident_char(chars[s - 1]) {
            s -= 1;
        }
        let word: String = chars[s..=prev].iter().collect();
        return contains_ci(UNARY_CONTEXT_KEYWORDS, &word);
    }
    false
}

fn prev_non_ws(chars: &[char], pos: usize) -> Option<usize> {
    (0..pos).rev().find(|&k| !chars[k].is_whitespace())
}

/// `PLC017`: stateful timer / counter / bistable instance invoked more than once.
fn check_stateful_instance_reuse(project: &Project, pou: &Pou, findings: &mut Vec<LintFinding>) {
    // Upper-cased instance name -> (declared name, upper-cased type); locals shadow globals.
    let mut declared: BTreeMap<String, (String, String)> = BTreeMap::new();
    for tag in project.global_tags.iter().chain(pou.variables.iter()) {
        let ty = tag.data_type.trim().to_ascii_uppercase();
        let key = tag.name.trim().to_ascii_uppercase();
        if contains_ci(STATEFUL_FB_TYPES, &ty) {
            declared.insert(key, (tag.name.trim().to_string(), ty));
        } else {
            declared.remove(&key);
        }
    }
    // Upper-cased instance -> (display name, type, call sites).
    let mut calls: BTreeMap<String, (String, String, Vec<String>)> = BTreeMap::new();
    let mut record = |inst: &str, block_type: Option<&str>, site: String| {
        let inst = inst.trim();
        if inst.is_empty() {
            return;
        }
        let key = inst.to_ascii_uppercase();
        let ty = match block_type.map(|t| t.trim().to_ascii_uppercase()) {
            Some(t) if contains_ci(STATEFUL_FB_TYPES, &t) => t,
            _ => match declared.get(&key) {
                Some((_, t)) => t.clone(),
                None => return,
            },
        };
        let display = declared
            .get(&key)
            .map(|(n, _)| n.clone())
            .unwrap_or_else(|| inst.to_string());
        calls
            .entry(key)
            .or_insert_with(|| (display, ty, Vec::new()))
            .2
            .push(site);
    };
    match &pou.body {
        PouBody::Ladder(rungs) => {
            for rung in rungs {
                let mut blocks = Vec::new();
                collect_ld_blocks(&rung.root, &mut blocks);
                for (name, inst) in blocks {
                    record(inst, Some(name), format!("rung {}", rung.number));
                }
            }
        }
        PouBody::Fbd(graph) => {
            for node in &graph.nodes {
                if node.kind != FbdNodeKind::Block {
                    continue;
                }
                let ty = node.type_name.as_deref().unwrap_or(&node.label);
                // An FBD block whose label is just its type name is an anonymous call.
                if node.label.trim().eq_ignore_ascii_case(ty.trim()) {
                    continue;
                }
                record(&node.label, Some(ty), format!("node {}", node.id));
            }
        }
        PouBody::StructuredText(src) => {
            let clean = strip_st_comments_and_strings(src);
            let chars: Vec<char> = clean.chars().collect();
            for word in st_words(&chars) {
                if !declared.contains_key(&word.upper) {
                    continue;
                }
                let preceded_by_dot = word.start > 0 && chars[word.start - 1] == '.';
                let next = chars[word.end..].iter().find(|c| !c.is_whitespace());
                if !preceded_by_dot && next == Some(&'(') {
                    let inst: String = chars[word.start..word.end].iter().collect();
                    record(&inst, None, format!("line {}", line_of(&chars, word.start)));
                }
            }
        }
        PouBody::Sfc(_) | PouBody::InstructionList(_) | PouBody::Empty => {}
    }
    for (_, (name, ty, sites)) in calls {
        if sites.len() > 1 {
            findings.push(LintFinding {
                rule: "PLC017".into(),
                severity: Severity::Warning,
                pou: pou.name.clone(),
                location: format!("{}:{name}", pou.name),
                message: format!(
                    "Stateful {ty} instance '{name}' is invoked {} times in one scan ({}); every call advances its timer/counter/latch state, so later calls see torn state",
                    sites.len(),
                    sites.join(", ")
                ),
            });
        }
    }
}

fn collect_ld_blocks<'a>(node: &'a LdNode, out: &mut Vec<(&'a str, &'a str)>) {
    match node {
        LdNode::Series { items } => items.iter().for_each(|i| collect_ld_blocks(i, out)),
        LdNode::Parallel { branches } => branches.iter().for_each(|b| collect_ld_blocks(b, out)),
        LdNode::Block {
            name,
            instance: Some(inst),
            ..
        } => out.push((name.as_str(), inst.as_str())),
        _ => {}
    }
}
