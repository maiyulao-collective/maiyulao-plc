//! Declaration-section reader for Beckhoff TwinCAT `<Declaration>` blocks
//! (`.TcPOU` variable sections, `.TcGVL` global lists, `.TcDUT` data types).
//!
//! `iec61131::Parser` only accepts complete compilation units and rejects
//! several constructs TwinCAT emits in every project (`{attribute ...}`
//! pragmas, `PERSISTENT`, multi-name `a, b : INT;` lines, enumerations,
//! `STRING(80)` and `END_STRUCT END_TYPE` without a `;`). It also exposes no
//! way to print initial-value expressions back to text. This module therefore
//! recognises only the declaration grammar subset — `VAR*` sections,
//! `name [AT %addr] : type [:= init];`, `STRUCT` / `UNION`, enumerations and
//! aliases — and reports everything it drops through [`ConversionWarning`].

use plc_ir::{ConversionWarning, DataTypeDef, PouKind, Tag, VarScope};

fn is_ident_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

fn is_identifier(s: &str) -> bool {
    let bytes = s.as_bytes();
    !bytes.is_empty()
        && (bytes[0].is_ascii_alphabetic() || bytes[0] == b'_')
        && bytes.iter().all(|b| is_ident_byte(*b))
}

/// Declaration text with comments and pragmas removed, keeping per-line comments
/// so they can be attached to the declaration that ends on that line.
struct Stripped {
    code: String,
    /// `(start, end, comment)` byte range of every source line inside `code`.
    lines: Vec<(usize, usize, Option<String>)>,
    saw_pragma: bool,
}

impl Stripped {
    fn new(decl: &str) -> Self {
        let mut code = String::new();
        let mut lines = Vec::new();
        let mut in_block = false;
        let mut saw_pragma = false;
        for line in decl.lines() {
            let (line_code, comment) = split_code_comment(line, &mut in_block, &mut saw_pragma);
            let start = code.len();
            code.push_str(&line_code);
            lines.push((start, code.len(), comment));
            code.push('\n');
        }
        Self {
            code,
            lines,
            saw_pragma,
        }
    }

    fn comment_at(&self, pos: usize) -> Option<String> {
        self.lines
            .iter()
            .find(|(start, end, _)| pos >= *start && pos <= *end)
            .and_then(|(_, _, comment)| comment.clone())
    }
}

fn split_code_comment(
    line: &str,
    in_block: &mut bool,
    saw_pragma: &mut bool,
) -> (String, Option<String>) {
    let chars: Vec<char> = line.chars().collect();
    let mut code = String::new();
    let mut comment = String::new();
    let mut quote: Option<char> = None;
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        let next = chars.get(i + 1).copied();
        if *in_block {
            if c == '*' && next == Some(')') {
                *in_block = false;
                i += 2;
            } else {
                comment.push(c);
                i += 1;
            }
            continue;
        }
        if let Some(q) = quote {
            code.push(c);
            if c == q {
                quote = None;
            }
            i += 1;
            continue;
        }
        match (c, next) {
            ('\'' | '"', _) => {
                quote = Some(c);
                code.push(c);
                i += 1;
            }
            ('/', Some('/')) => {
                comment.push_str(&chars[i + 2..].iter().collect::<String>());
                break;
            }
            ('(', Some('*')) => {
                *in_block = true;
                comment.push(' ');
                i += 2;
            }
            ('{', _) => {
                *saw_pragma = true;
                match chars[i..].iter().position(|&ch| ch == '}') {
                    Some(off) => i += off + 1,
                    None => break,
                }
            }
            _ => {
                code.push(c);
                i += 1;
            }
        }
    }
    let comment = comment.split_whitespace().collect::<Vec<_>>().join(" ");
    (code, (!comment.is_empty()).then_some(comment))
}

/// Byte offset of `word` (ASCII, upper case) in `upper` at identifier boundaries.
fn find_word(upper: &str, word: &str, from: usize) -> Option<usize> {
    let bytes = upper.as_bytes();
    let mut start = from;
    while let Some(off) = upper.get(start..)?.find(word) {
        let pos = start + off;
        let end = pos + word.len();
        let before_ok = pos == 0 || !is_ident_byte(bytes[pos - 1]);
        let after_ok = end >= bytes.len() || !is_ident_byte(bytes[end]);
        if before_ok && after_ok {
            return Some(pos);
        }
        start = end;
    }
    None
}

/// Split `code` at top-level `;` (outside quotes), yielding `(text, end_offset)`.
fn split_statements(code: &str) -> Vec<(&str, usize)> {
    let mut out = Vec::new();
    let mut quote: Option<u8> = None;
    let mut start = 0;
    for (pos, b) in code.bytes().enumerate() {
        match quote {
            Some(q) => {
                if b == q {
                    quote = None;
                }
            }
            None => {
                if b == b'\'' || b == b'"' {
                    quote = Some(b);
                } else if b == b';' {
                    out.push((&code[start..pos], pos));
                    start = pos + 1;
                }
            }
        }
    }
    out.push((&code[start..], code.len()));
    out
}

fn section_scope(word: &str) -> Option<VarScope> {
    Some(match word {
        "VAR" | "VAR_STAT" | "VAR_INST" => VarScope::Local,
        "VAR_INPUT" => VarScope::Input,
        "VAR_OUTPUT" => VarScope::Output,
        "VAR_IN_OUT" => VarScope::InOut,
        "VAR_GLOBAL" => VarScope::Global,
        "VAR_TEMP" => VarScope::Temp,
        "VAR_EXTERNAL" => VarScope::External,
        _ => return None,
    })
}

/// Mutable reader state while walking `VAR ... END_VAR` sections.
struct VarReader<'w> {
    scope: VarScope,
    in_section: bool,
    path: String,
    warnings: &'w mut Vec<ConversionWarning>,
    tags: Vec<Tag>,
}

impl VarReader<'_> {
    /// Consume section keywords inside one `;`-terminated chunk and return the
    /// byte offset where the actual declaration starts.
    fn consume_keywords(&mut self, text: &str) -> usize {
        let bytes = text.as_bytes();
        let mut i = 0;
        let mut stmt_from = 0;
        let mut after_section = false;
        let mut quote: Option<u8> = None;
        while i < bytes.len() {
            let b = bytes[i];
            if let Some(q) = quote {
                if b == q {
                    quote = None;
                }
                i += 1;
                continue;
            }
            if b == b'\'' || b == b'"' {
                quote = Some(b);
                after_section = false;
                i += 1;
                continue;
            }
            if !is_ident_byte(b) {
                if !b.is_ascii_whitespace() {
                    after_section = false;
                }
                i += 1;
                continue;
            }
            let start = i;
            while i < bytes.len() && is_ident_byte(bytes[i]) {
                i += 1;
            }
            let word = text[start..i].to_ascii_uppercase();
            if let Some(scope) = section_scope(&word) {
                self.scope = scope;
                self.in_section = true;
                after_section = true;
                stmt_from = i;
            } else if word == "END_VAR" {
                self.in_section = false;
                after_section = false;
                stmt_from = i;
            } else if after_section && word == "CONSTANT" {
                self.scope = VarScope::Constant;
                stmt_from = i;
            } else if after_section && matches!(word.as_str(), "RETAIN" | "PERSISTENT") {
                self.warnings.push(ConversionWarning::warn(
                    "TWINCAT_VAR_QUALIFIER_DROPPED",
                    self.path.as_str(),
                    format!("{word} qualifier on a variable section has no IR equivalent"),
                ));
                stmt_from = i;
            } else if after_section && word == "NON_RETAIN" {
                stmt_from = i;
            } else {
                after_section = false;
            }
        }
        stmt_from
    }

    fn read_chunk(&mut self, text: &str, comment: Option<String>) {
        let from = self.consume_keywords(text);
        let stmt = text[from..].trim();
        if stmt.is_empty() || !self.in_section {
            return;
        }
        self.read_declaration(stmt, comment);
    }

    fn read_declaration(&mut self, stmt: &str, comment: Option<String>) {
        let colon = stmt
            .char_indices()
            .find(|(i, c)| *c == ':' && !stmt[i + 1..].starts_with('='))
            .map(|(i, _)| i);
        let Some(colon) = colon else {
            self.unparsed(stmt);
            return;
        };
        let lhs = stmt[..colon].trim();
        let rhs = stmt[colon + 1..].trim();
        let (type_part, init) = match rhs.find(":=") {
            Some(p) => (rhs[..p].trim(), Some(rhs[p + 2..].trim().to_string())),
            None => (rhs, None),
        };
        let data_type = type_part.split_whitespace().collect::<Vec<_>>().join(" ");
        if data_type.is_empty() {
            self.unparsed(stmt);
            return;
        }
        let upper = lhs.to_ascii_uppercase();
        let (names, address) = match find_word(&upper, "AT", 0) {
            Some(p) => {
                let addr = lhs[p + 2..].trim();
                (
                    lhs[..p].trim(),
                    (!addr.is_empty()).then(|| addr.to_string()),
                )
            }
            None => (lhs, None),
        };
        for name in names.split(',').map(str::trim) {
            if !is_identifier(name) {
                self.unparsed(stmt);
                continue;
            }
            self.tags.push(Tag {
                name: name.to_string(),
                data_type: data_type.clone(),
                scope: self.scope,
                address: address.clone(),
                initial_value: init.clone().filter(|s| !s.is_empty()),
                comment: comment.clone(),
            });
        }
    }

    fn unparsed(&mut self, stmt: &str) {
        self.warnings.push(ConversionWarning::warn(
            "TWINCAT_DECL_UNPARSED",
            self.path.as_str(),
            format!("declaration '{stmt}' could not be parsed; skipped"),
        ));
    }
}

fn pragma_warning(stripped: &Stripped, path: &str, warnings: &mut Vec<ConversionWarning>) {
    if stripped.saw_pragma {
        warnings.push(ConversionWarning::info(
            "TWINCAT_PRAGMA_DROPPED",
            path,
            "{attribute ...} pragmas are not represented in the IR",
        ));
    }
}

fn read_vars(
    stripped: &Stripped,
    region: (usize, usize),
    default_scope: VarScope,
    in_section: bool,
    path: &str,
    warnings: &mut Vec<ConversionWarning>,
) -> Vec<Tag> {
    let mut reader = VarReader {
        scope: default_scope,
        in_section,
        path: path.to_string(),
        warnings,
        tags: Vec::new(),
    };
    let (base, end) = region;
    for (chunk, chunk_end) in split_statements(&stripped.code[base..end]) {
        reader.read_chunk(chunk, stripped.comment_at(base + chunk_end));
    }
    reader.tags
}

/// Extract every variable declared in the `VAR*` sections of `decl`.
pub(crate) fn parse_var_declarations(
    decl: &str,
    default_scope: VarScope,
    path: &str,
    warnings: &mut Vec<ConversionWarning>,
) -> Vec<Tag> {
    let stripped = Stripped::new(decl);
    pragma_warning(&stripped, path, warnings);
    read_vars(
        &stripped,
        (0, stripped.code.len()),
        default_scope,
        false,
        path,
        warnings,
    )
}

/// Read the POU kind and (for functions) the return type from a declaration header.
pub(crate) fn parse_pou_header(decl: &str) -> Option<(PouKind, Option<String>)> {
    let stripped = Stripped::new(decl);
    let line = stripped
        .code
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())?;
    let mut words = line.split_whitespace();
    let kind = match words.next()?.to_ascii_uppercase().as_str() {
        "PROGRAM" => PouKind::Program,
        "FUNCTION_BLOCK" => PouKind::FunctionBlock,
        "FUNCTION" => PouKind::Function,
        _ => return None,
    };
    let return_type = if kind == PouKind::Function {
        line.split_once(':')
            .map(|(_, ty)| ty.trim().trim_end_matches(';').trim().to_string())
            .filter(|s| !s.is_empty())
    } else {
        None
    };
    Some((kind, return_type))
}

/// Exact (case-insensitive) POU keyword of a Structured Text word.
fn st_pou_keyword(word: &str) -> Option<PouKind> {
    match word.to_ascii_uppercase().as_str() {
        "PROGRAM" => Some(PouKind::Program),
        "FUNCTION_BLOCK" => Some(PouKind::FunctionBlock),
        "FUNCTION" => Some(PouKind::Function),
        _ => None,
    }
}

/// Declared POU name from the rest of the header line after its keyword,
/// skipping access modifiers; `None` when that word is not an identifier.
fn st_pou_name(rest: &str) -> Option<String> {
    let mut words = rest.split_whitespace();
    words
        .find(|w| {
            !matches!(
                w.to_ascii_uppercase().as_str(),
                "PUBLIC" | "PRIVATE" | "PROTECTED" | "INTERNAL" | "ABSTRACT" | "FINAL"
            )
        })
        .map(|w| w.split([':', ';', '(']).next().unwrap_or_default())
        .filter(|w| is_identifier(w))
        .map(str::to_string)
}

/// `(byte offset, word)` of every identifier-character run in one line of
/// comment-free code, skipping the contents of `'...'` / `"..."` literals.
fn st_code_words(line: &str) -> Vec<(usize, &str)> {
    let bytes = line.as_bytes();
    let mut words = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if b == b'\'' || b == b'"' {
            i = line[i + 1..]
                .find(b as char)
                .map_or(bytes.len(), |off| i + 1 + off + 1);
        } else if is_ident_byte(b) {
            let start = i;
            while i < bytes.len() && is_ident_byte(bytes[i]) {
                i += 1;
            }
            words.push((start, &line[start..i]));
        } else {
            i += 1;
        }
    }
    words
}

/// Read the kind and declared name of every POU header in a whole Structured
/// Text compilation unit, in source order, ignoring comments, pragmas and
/// string literals.
///
/// Used by the ST importer when `iec61131::Parser` rejects the unit, so each
/// POU keeps the kind the source actually declares instead of a default and a
/// `FUNCTION_BLOCK ... END_FUNCTION_BLOCK PROGRAM Main ...` unit still yields
/// its `PROGRAM`. The first code word must be an exact `PROGRAM` /
/// `FUNCTION_BLOCK` / `FUNCTION` keyword; anything else (`TYPE`,
/// `VAR_GLOBAL`, `CONFIGURATION`, bare statements, empty input) yields an
/// empty list. After that every further exact POU keyword starts the next
/// POU (`END_*`, `PROGRAMS`, `FUNCTION_BLOCKX` do not). A name is `None` when
/// the word after the keyword (and any access modifiers) on the header line is
/// not an identifier.
pub(crate) fn parse_st_pou_heads(src: &str) -> Vec<(PouKind, Option<String>)> {
    let stripped = Stripped::new(src);
    let mut heads = Vec::new();
    let mut seen_code = false;
    for line in stripped.code.lines() {
        for (at, word) in st_code_words(line) {
            let kind = st_pou_keyword(word);
            if !seen_code {
                seen_code = true;
                // The unit must open with the keyword itself, not with code
                // such as `@@@ FUNCTION_BLOCK` in front of it.
                if kind.is_none() || !line[..at].trim().is_empty() {
                    return Vec::new();
                }
            }
            if let Some(kind) = kind {
                heads.push((kind, st_pou_name(&line[at + word.len()..])));
            }
        }
        if !seen_code && !line.trim().is_empty() {
            // Code with no identifier at all (e.g. `@@@`) before any keyword.
            return Vec::new();
        }
    }
    heads
}

/// Extract `TYPE ... END_TYPE` definitions (struct, union, enum, alias).
pub(crate) fn parse_dut_declaration(
    decl: &str,
    fallback_name: &str,
    path: &str,
    warnings: &mut Vec<ConversionWarning>,
) -> Vec<DataTypeDef> {
    let stripped = Stripped::new(decl);
    pragma_warning(&stripped, path, warnings);
    let upper = stripped.code.to_ascii_uppercase();
    let mut defs = Vec::new();
    let mut search = 0;
    while let Some(type_pos) = find_word(&upper, "TYPE", search) {
        let body_start = type_pos + "TYPE".len();
        let end = find_word(&upper, "END_TYPE", body_start).unwrap_or(upper.len());
        if let Some(def) =
            parse_type_body(&stripped, (body_start, end), fallback_name, path, warnings)
        {
            defs.push(def);
        }
        search = (end + "END_TYPE".len()).min(upper.len());
    }
    if defs.is_empty() {
        warnings.push(ConversionWarning::warn(
            "TWINCAT_DUT_UNPARSED",
            path,
            "no TYPE ... END_TYPE definition could be extracted from the DUT declaration",
        ));
    }
    defs
}

fn parse_type_body(
    stripped: &Stripped,
    region: (usize, usize),
    fallback_name: &str,
    path: &str,
    warnings: &mut Vec<ConversionWarning>,
) -> Option<DataTypeDef> {
    let (start, end) = region;
    let body = &stripped.code[start..end];
    let Some(colon) = body.find(':') else {
        warnings.push(ConversionWarning::warn(
            "TWINCAT_DUT_UNPARSED",
            path,
            format!("TYPE header without ':' near '{}'", body.trim()),
        ));
        return None;
    };
    let mut head = body[..colon].split_whitespace();
    let name = head
        .next()
        .filter(|n| is_identifier(n))
        .unwrap_or(fallback_name)
        .to_string();
    let mut comment = None;
    if head
        .next()
        .is_some_and(|w| w.eq_ignore_ascii_case("EXTENDS"))
    {
        let base = head.collect::<Vec<_>>().join(" ");
        warnings.push(ConversionWarning::info(
            "TWINCAT_DUT_EXTENDS",
            path,
            format!("'{name}' EXTENDS {base}: inherited members are not expanded"),
        ));
        comment = Some(format!("EXTENDS {base}"));
    }
    let rest_start = start + colon + 1;
    let rest = &stripped.code[rest_start..end];
    let rest_upper = rest.to_ascii_uppercase();
    let trimmed_upper = rest_upper.trim_start();
    let lead = rest_upper.len() - trimmed_upper.len();

    for (kw, end_kw) in [("STRUCT", "END_STRUCT"), ("UNION", "END_UNION")] {
        if find_word(trimmed_upper, kw, 0) == Some(0) {
            let fields_start = rest_start + lead + kw.len();
            let fields_end = find_word(&rest_upper, end_kw, lead)
                .map(|p| rest_start + p)
                .unwrap_or(end);
            let fields = read_vars(
                stripped,
                (fields_start, fields_end),
                VarScope::Local,
                true,
                path,
                warnings,
            );
            return Some(DataTypeDef {
                name,
                base_type: kw.to_string(),
                fields,
                comment,
            });
        }
    }

    let rest_trim = rest.trim();
    if rest_trim.starts_with('(') {
        let close = rest_trim.rfind(')').unwrap_or(rest_trim.len());
        let underlying = rest_trim
            .get(close + 1..)
            .unwrap_or("")
            .trim()
            .trim_end_matches(';')
            .trim();
        let member_type = if underlying.is_empty() {
            "INT".to_string()
        } else {
            underlying.to_string()
        };
        let mut fields = Vec::new();
        for member in rest_trim[1..close].split(',') {
            let (member_name, value) = match member.split_once(":=") {
                Some((n, v)) => (n.trim(), Some(v.trim().to_string())),
                None => (member.trim(), None),
            };
            if member_name.is_empty() {
                continue;
            }
            if !is_identifier(member_name) {
                warnings.push(ConversionWarning::warn(
                    "TWINCAT_DECL_UNPARSED",
                    path,
                    format!("enumeration member '{member_name}' of '{name}' skipped"),
                ));
                continue;
            }
            fields.push(Tag {
                name: member_name.to_string(),
                data_type: member_type.clone(),
                scope: VarScope::Constant,
                address: None,
                initial_value: value,
                comment: None,
            });
        }
        return Some(DataTypeDef {
            name,
            base_type: "ENUM".to_string(),
            fields,
            comment,
        });
    }

    let alias = rest_trim.trim_end_matches(';').trim();
    let (alias_type, default) = match alias.split_once(":=") {
        Some((t, d)) => (t.trim(), Some(d.trim())),
        None => (alias, None),
    };
    if alias_type.is_empty() {
        warnings.push(ConversionWarning::warn(
            "TWINCAT_DUT_UNPARSED",
            path,
            format!("TYPE '{name}' has no recognisable definition"),
        ));
        return None;
    }
    if let Some(default) = default {
        warnings.push(ConversionWarning::warn(
            "TWINCAT_DUT_DEFAULT_DROPPED",
            path,
            format!("default value '{default}' of alias '{name}' is not kept"),
        ));
    }
    Some(DataTypeDef {
        name,
        base_type: alias_type.split_whitespace().collect::<Vec<_>>().join(" "),
        fields: Vec::new(),
        comment,
    })
}
