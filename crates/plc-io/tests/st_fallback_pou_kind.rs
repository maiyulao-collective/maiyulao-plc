//! Issue #24: when `iec61131::Parser` rejects a Structured Text unit, the
//! fallback POU must keep the kind the source declares (first code keyword
//! after leading comments / pragmas) instead of defaulting to `Program`.
//! Only an unrecognisable head may default, and it must say so.
//!
//! Issue #42: a multi-POU unit must keep every POU it declares (in source
//! order), not collapse into its first header and lose a later `PROGRAM`.

use plc_io::{import_structured_text, parse_project};
use plc_ir::{PouBody, PouKind, Project, SourceFormat};

/// A token no IEC 61131-3 parser accepts, so every case below takes the fallback.
const BROKEN: &str = "x := @@@ ;";

fn import(src: &str) -> Project {
    import_structured_text(src, "fallback").unwrap_or_else(|e| panic!("{e}"))
}

fn has_warning(p: &Project, code: &str) -> bool {
    p.warnings.iter().any(|w| w.code == code)
}

fn only_pou(p: &Project) -> (PouKind, &str) {
    assert_eq!(p.pous.len(), 1, "fallback yields exactly one POU");
    (p.pous[0].kind, p.pous[0].name.as_str())
}

fn kinds(p: &Project) -> Vec<(PouKind, &str)> {
    p.pous.iter().map(|x| (x.kind, x.name.as_str())).collect()
}

const MAIN: (PouKind, &str) = (PouKind::Program, "Main");

fn assert_fallback_kind(src: &str, kind: PouKind, name: &str) {
    let p = import(src);
    assert!(
        has_warning(&p, "ST_PARSE_WARNING"),
        "must take the fallback path"
    );
    assert!(
        !has_warning(&p, "ST_POU_KIND_DEFAULTED"),
        "kind was recognised"
    );
    assert_eq!(only_pou(&p), (kind, name));
}

fn assert_defaulted(src: &str) {
    let p = import(src);
    assert!(has_warning(&p, "ST_PARSE_WARNING"));
    assert!(has_warning(&p, "ST_POU_KIND_DEFAULTED"));
    assert_eq!(only_pou(&p), (PouKind::Program, "fallback"));
}

#[test]
fn function_block_with_time_literal_is_not_reported_as_program() {
    // Shape of `cds-text-sync/.../FB_Motor.st` from the 1,800-file stress run.
    let src = "FUNCTION_BLOCK FB_Motor\nVAR\n    tDelay : TON;\nEND_VAR\n\
               tDelay(IN := TRUE, PT := T#3S);\nEND_FUNCTION_BLOCK\n";
    let p = import(src);
    assert!(!has_warning(&p, "ST_POU_KIND_DEFAULTED"));
    assert_eq!(only_pou(&p), (PouKind::FunctionBlock, "FB_Motor"));
    assert!(p.pous.iter().all(|pou| pou.kind != PouKind::Program));
}

#[test]
fn function_block_after_comments_and_pragmas() {
    let src = format!(
        "// header line\n(* multi\n   line *)\n{{attribute 'qualified_only'}}\n\
         FUNCTION_BLOCK FB_Motor\n{BROKEN}\nEND_FUNCTION_BLOCK\n"
    );
    assert_fallback_kind(&src, PouKind::FunctionBlock, "FB_Motor");
}

#[test]
fn inline_comment_before_keyword_on_same_line() {
    let src = format!("(* c *) FUNCTION_BLOCK FB_A\n{BROKEN}\nEND_FUNCTION_BLOCK\n");
    assert_fallback_kind(&src, PouKind::FunctionBlock, "FB_A");
}

#[test]
fn function_with_return_type_and_lowercase_keyword() {
    let src = format!("function CombineBytesToUint: UINT\n{BROKEN}\nend_function\n");
    assert_fallback_kind(&src, PouKind::Function, "CombineBytesToUint");
    let spaced = format!("FUNCTION SIGN : INT\n{BROKEN}\nEND_FUNCTION\n");
    assert_fallback_kind(&spaced, PouKind::Function, "SIGN");
}

#[test]
fn program_head_stays_program_without_default_warning() {
    let src = format!("PROGRAM Main\n{BROKEN}\nEND_PROGRAM\n");
    assert_fallback_kind(&src, PouKind::Program, "Main");
}

#[test]
fn access_modifiers_are_skipped_for_the_name() {
    let src =
        format!("FUNCTION_BLOCK PUBLIC FB_Child EXTENDS FB_Base\n{BROKEN}\nEND_FUNCTION_BLOCK\n");
    assert_fallback_kind(&src, PouKind::FunctionBlock, "FB_Child");
}

#[test]
fn non_identifier_name_keeps_kind_and_fallback_name() {
    let src = format!("FUNCTION_BLOCK 9bad\n{BROKEN}\nEND_FUNCTION_BLOCK\n");
    assert_fallback_kind(&src, PouKind::FunctionBlock, "fallback");
    let bare = format!("FUNCTION_BLOCK\n{BROKEN}\n");
    assert_fallback_kind(&bare, PouKind::FunctionBlock, "fallback");
}

#[test]
fn keyword_prefix_or_other_head_defaults_with_warning() {
    assert_defaulted(&format!("FUNCTION_BLOCKX FB_A\n{BROKEN}\n"));
    assert_defaulted(&format!("PROGRAMS Main\n{BROKEN}\n"));
    assert_defaulted(&format!(
        "TYPE E : (A, B); END_TYPE\nFUNCTION_BLOCK FB_A\n{BROKEN}\n"
    ));
    assert_defaulted(&format!("VAR_GLOBAL g : INT; END_VAR\n{BROKEN}\n"));
    assert_defaulted(BROKEN);
    assert_defaulted(&format!("(* only a comment *)\n{{pragma}}\n{BROKEN}\n"));
}

#[test]
fn keyword_inside_comment_or_string_does_not_count() {
    assert_defaulted(&format!("// FUNCTION_BLOCK FB_Fake\n{BROKEN}\n"));
    assert_defaulted(&format!("(* FUNCTION F : INT *)\n{BROKEN}\n"));
}

#[test]
fn parse_project_routes_st_fallback_with_real_kind() {
    let src = format!("FUNCTION_BLOCK FB_Motor\n{BROKEN}\nEND_FUNCTION_BLOCK\n");
    let p = parse_project(&src, SourceFormat::StructuredText, "FB_Motor")
        .unwrap_or_else(|e| panic!("{e}"));
    assert_eq!(only_pou(&p), (PouKind::FunctionBlock, "FB_Motor"));
}

/// `iec61131` 0.7.0 lexes unknown characters such as `{` as end of input and
/// returns `Ok` with the rest of the unit dropped; that must not pass as a
/// clean parse (leading pragma => zero declarations => silent `Program`).
#[test]
fn leading_pragma_on_valid_unit_is_not_a_silent_program() {
    let src = "{attribute 'qualified_only'}\nFUNCTION_BLOCK FB_Motor\nVAR\n    a : INT;\n\
               END_VAR\na := 1;\nEND_FUNCTION_BLOCK\n";
    assert_fallback_kind(src, PouKind::FunctionBlock, "FB_Motor");
}

#[test]
fn code_after_a_mid_unit_pragma_is_not_silently_dropped() {
    let src =
        "FUNCTION_BLOCK FB_A\nEND_FUNCTION_BLOCK\n{attribute 'x'}\nPROGRAM Main\nEND_PROGRAM\n";
    let p = import(src);
    assert!(has_warning(&p, "ST_PARSE_WARNING"));
    assert!(!has_warning(&p, "ST_POU_KIND_DEFAULTED"));
    assert_eq!(kinds(&p), [(PouKind::FunctionBlock, "FB_A"), MAIN]);
}

/// Issue #42 repro: a real parser error (`T#3S`) in the first POU must not
/// drop the `PROGRAM` that follows it from the IR.
#[test]
fn multi_pou_unit_keeps_the_program_after_a_function_block() {
    let src = "FUNCTION_BLOCK FB_Delay\nVAR_INPUT IN : BOOL; END_VAR\n\
               VAR_OUTPUT Q : BOOL; END_VAR\nVAR t : TON; END_VAR\n\
               t(IN := IN, PT := T#3S);\nQ := t.Q;\nEND_FUNCTION_BLOCK\n\n\
               PROGRAM Main\nVAR d : FB_Delay; x : BOOL; END_VAR\nd(IN := x);\nEND_PROGRAM\n";
    let p = import(src);
    assert!(has_warning(&p, "ST_PARSE_WARNING"));
    assert!(!has_warning(&p, "ST_POU_KIND_DEFAULTED"));
    let fb = (PouKind::FunctionBlock, "FB_Delay");
    assert_eq!(kinds(&p), [fb, MAIN]);
    // Same contract as a clean parse: each POU carries the whole unit.
    for pou in &p.pous {
        assert_eq!(pou.body, PouBody::StructuredText(src.to_string()));
    }
}

#[test]
fn every_header_kind_is_kept_in_source_order() {
    let src = format!(
        "FUNCTION Scale : REAL\n{BROKEN}\nEND_FUNCTION\n\
         function_block PUBLIC FB_B EXTENDS FB_Base\nEND_FUNCTION_BLOCK\n\
         (* PROGRAM InComment *)\n// FUNCTION_BLOCK InLineComment\n\
         PROGRAM Main\ns := 'PROGRAM InString';\nEND_PROGRAM\n"
    );
    let p = import(&src);
    assert!(!has_warning(&p, "ST_POU_KIND_DEFAULTED"));
    let f = (PouKind::Function, "Scale");
    let fb = (PouKind::FunctionBlock, "FB_B");
    assert_eq!(kinds(&p), [f, fb, MAIN]);
}

#[test]
fn end_keywords_and_keyword_prefixes_do_not_start_a_pou() {
    let src = format!(
        "PROGRAM Main\n{BROKEN}\nPROGRAMS := 1; FUNCTION_BLOCKX := 2;\nEND_PROGRAM\n\
         END_FUNCTION_BLOCK END_FUNCTION\n"
    );
    assert_fallback_kind(&src, PouKind::Program, "Main");
}

#[test]
fn unnamed_headers_in_a_multi_pou_unit_get_distinct_names() {
    let src = format!("FUNCTION_BLOCK 9bad\n{BROKEN}\nPROGRAM\n");
    let p = import(&src);
    let fb = (PouKind::FunctionBlock, "fallback_0");
    let prog = (PouKind::Program, "fallback_1");
    assert_eq!(kinds(&p), [fb, prog]);
}

#[test]
fn code_before_the_first_keyword_still_defaults_to_one_program() {
    assert_defaulted("@@@ FUNCTION_BLOCK FB_A\nPROGRAM Main\n");
    assert_defaulted(&format!("@@@\nFUNCTION_BLOCK FB_A\n{BROKEN}\n"));
}

#[test]
fn trailing_trivia_after_a_clean_parse_keeps_the_parsed_pous() {
    for tail in [
        "",
        "\n// trailing line comment",
        "\n(* block *)\n/* c-style */\n",
        "\n{attribute 'x'}\n",
        "\n{unterminated pragma",
    ] {
        let src =
            format!("FUNCTION_BLOCK FB_A\nEND_FUNCTION_BLOCK\nPROGRAM Main\nEND_PROGRAM{tail}");
        let p = import(&src);
        assert!(!has_warning(&p, "ST_PARSE_WARNING"), "tail {tail:?}");
        let kinds: Vec<_> = p
            .pous
            .iter()
            .map(|pou| (pou.kind, pou.name.as_str()))
            .collect();
        assert_eq!(
            kinds,
            [(PouKind::FunctionBlock, "FB_A"), (PouKind::Program, "Main")],
            "tail {tail:?}"
        );
    }
}

#[test]
fn trivia_only_or_empty_input_is_not_a_parse_failure() {
    for src in ["", "  \n\t", "// only\n(* comments *)\n{pragma}\n/* c */"] {
        let p = import(src);
        assert!(!has_warning(&p, "ST_PARSE_WARNING"), "src {src:?}");
        assert!(!has_warning(&p, "ST_POU_KIND_DEFAULTED"), "src {src:?}");
        assert_eq!(only_pou(&p), (PouKind::Program, "fallback"));
    }
}

