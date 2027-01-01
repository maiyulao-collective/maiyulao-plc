#!/usr/bin/env python3
"""Mechanical architecture gates for maiyulao-plc (docs/ARCHITECTURE_SPEC_V1.md §8.2).

Eight red lines:
  G1 business crates (plc-io / plc-render / plc-lint / plc-sim) never depend on each other;
     plc-ir has no workspace-internal dependency.
  G2 XML / L5X / ST parsing libraries only inside plc-io.
  G3 qa_agent_vm / swc only inside crates/plc-vm/src/engine.rs.
  G4 non-test code never unwraps / expects / silently defaults a FieldValue.
  G5 public recursion / expansion / simulation / decompile entry points take `&mut FuelBudget`.
  G6 plc-ir never touches std::fs / std::process / std::time::{Instant, SystemTime}.
  G7 plc-lint / plc-sim / plc-render public API never mentions ProjIR, and production
     code has no bare `.unwrap()` / `.expect(`.
  G8 deterministic-output code (plc-ir, ledgers, SMT, decompile, exporters, renderers)
     never uses unordered HashMap / HashSet.

LEGACY_ALLOWLIST is the ratchet for frozen legacy debt: counts may only go down (a
higher count fails) and crates/plc-ir can never be exempted. Since M12b it is empty:
the whole workspace passes with zero exemptions. Pure standard library, no third-party imports.

Usage:
  python3 scripts/ci/verify_architecture_gates.py            # run the gates
  python3 scripts/ci/verify_architecture_gates.py --self-test
  python3 scripts/ci/verify_architecture_gates.py --print-baseline
  python3 scripts/ci/verify_architecture_gates.py --strict-ratchet   # stale baselines fail too
"""

from __future__ import annotations

import argparse
import re
import sys
import tomllib
from dataclasses import dataclass
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
CRATES = ROOT / "crates"

BUSINESS_CRATES = ("plc-io", "plc-render", "plc-lint", "plc-sim")
WORKSPACE_CRATES = ("plc-ir", "plc-io", "plc-render", "plc-lint", "plc-sim", "plc-vm", "plc-cli")
ZERO_EXEMPTION_PREFIX = "crates/plc-ir/"

# G2: parsing libraries (Cargo names and Rust paths).
PARSER_CRATES = ("quick-xml", "roxmltree", "plcopen", "l5x", "iec61131", "xml-rs", "serde-xml-rs", "xmltree", "minidom")
PARSER_PATHS = ("quick_xml", "roxmltree", "plcopen", "l5x", "iec61131", "xml", "serde_xml_rs", "xmltree", "minidom")
# G3
VM_CRATES = ("qa-agent-vm", "swc", "swc_core", "swc_ecma_parser")
VM_PATH_RE = re.compile(r"\b(qa_agent_vm|swc_[a-z_]+|swc)\s*::")
VM_ENGINE = "crates/plc-vm/src/engine.rs"
# G5: public entry points that recurse / expand / simulate.
BUDGET_ENTRY_RE = re.compile(
    r"^(freeze|freeze_\w+|lower_\w+|expand\w*|unfold\w*|inline_\w+|simulate\w*|sim_run\w*|"
    r"run_scan\w*|run_\w*scenario\w*|scan|scan_cycle\w*|step|prescan\w*|eval_pous?|eval_rung\w*|"
    r"traverse\w*|walk_\w+|recurse\w*|decompile\w*)$"
)
# G6
WASM_FORBIDDEN = (
    (re.compile(r"\bstd\s*::\s*fs\b"), "std::fs"),
    (re.compile(r"\bstd\s*::\s*process\b"), "std::process"),
    (re.compile(r"\bstd\s*::\s*time\s*::\s*(Instant|SystemTime)\b"), "std::time::{Instant,SystemTime}"),
    (re.compile(r"\bstd\s*::\s*time\s*::\s*\{[^}]*\b(Instant|SystemTime)\b"), "std::time::{Instant,SystemTime}"),
    (re.compile(r"\b(Instant|SystemTime)\s*::\s*now\b"), "Instant/SystemTime::now"),
)
# G7
UNWRAP_RE = re.compile(r"\.\s*(unwrap|expect)\s*\(")
PROJIR_API_CRATES = ("plc-lint", "plc-sim", "plc-render")
# G8
HASH_RE = re.compile(r"\b(HashMap|HashSet)\b")
DETERMINISTIC_FILE_RE = re.compile(
    r"^crates/(plc-ir/.*|[^/]+/src/(.*/)?(smt|ledger|decompiler?|.*export.*)\.rs|plc-render/src/.*\.rs)$"
)
# G4
FIELD_HINT_RE = re.compile(r"\bFieldValue\b|\.as_explicit\s*\(|\.into_option\s*\(")
FIELD_DEFAULT_RE = re.compile(r"\.\s*(unwrap|expect|unwrap_or|unwrap_or_default|unwrap_or_else)\s*\(")

# ---------------------------------------------------------------------------
# LEGACY_ALLOWLIST — ratchet baseline for crates not yet migrated (Wave 2).
#
# Key: (gate, repo-relative file). Value: maximum tolerated violation count.
# Rules:
#   * a count above the baseline fails (new debt is red);
#   * a count below the baseline is reported as "ratchet can tighten" (fails with
#     --strict-ratchet); lower the number in the same PR that pays the debt;
#   * entries under crates/plc-ir/ are forbidden (zero exemptions).
# ---------------------------------------------------------------------------
LEGACY_ALLOWLIST: dict[tuple[str, str], int] = {
    # BEGIN LEGACY_ALLOWLIST (empty since M12b: the last shim `plc_sim::run_ld_scenario`
    # was removed; every crate passes with zero frozen exemptions — keep it empty)
    # END LEGACY_ALLOWLIST
}


@dataclass(frozen=True)
class Violation:
    gate: str
    path: str
    line: int
    detail: str


# ---------------------------------------------------------------------------
# Rust lexing helpers
# ---------------------------------------------------------------------------

def strip_rust(src: str) -> str:
    """Blank out comments, string / char literals (incl. raw strings), keeping
    newlines and column positions so line numbers stay valid."""
    out = []
    i, n = 0, len(src)

    def blank(chunk: str) -> str:
        return "".join("\n" if c == "\n" else " " for c in chunk)

    while i < n:
        c = src[i]
        nxt = src[i + 1] if i + 1 < n else ""
        if c == "/" and nxt == "/":
            j = src.find("\n", i)
            j = n if j < 0 else j
            out.append(blank(src[i:j]))
            i = j
        elif c == "/" and nxt == "*":
            depth, j = 1, i + 2
            while j < n and depth:
                if src.startswith("/*", j):
                    depth, j = depth + 1, j + 2
                elif src.startswith("*/", j):
                    depth, j = depth - 1, j + 2
                else:
                    j += 1
            out.append(blank(src[i:j]))
            i = j
        elif c == "r" and re.match(r'r#*"', src[i:]) and (i == 0 or not (src[i - 1].isalnum() or src[i - 1] == "_")):
            m = re.match(r'r(#*)"', src[i:])
            hashes = m.group(1) if m else ""
            end = src.find('"' + hashes, i + len(hashes) + 2)
            j = n if end < 0 else end + 1 + len(hashes)
            out.append(blank(src[i:j]))
            i = j
        elif c == "b" and nxt == '"':
            out.append(" ")
            i += 1
        elif c == '"':
            j = i + 1
            while j < n and src[j] != '"':
                j += 2 if src[j] == "\\" else 1
            j = min(j + 1, n)
            out.append(blank(src[i:j]))
            i = j
        elif c == "'":
            m = re.match(r"'(\\(x[0-9a-fA-F]{2}|u\{[0-9a-fA-F]+\}|.)|[^\\'\n])'", src[i:])
            if m:
                out.append(blank(m.group(0)))
                i += len(m.group(0))
            else:  # lifetime
                out.append(c)
                i += 1
        else:
            out.append(c)
            i += 1
    return "".join(out)


def test_line_mask(code: str) -> list[bool]:
    """Per line: True when inside a `#[cfg(test)]` / `#[test]` item."""
    lines = code.split("\n")
    mask = [False] * len(lines)
    offsets, pos = [], 0
    for ln in lines:
        offsets.append(pos)
        pos += len(ln) + 1

    def line_of(off: int) -> int:
        lo, hi = 0, len(offsets) - 1
        while lo < hi:
            mid = (lo + hi + 1) // 2
            if offsets[mid] <= off:
                lo = mid
            else:
                hi = mid - 1
        return lo

    for m in re.finditer(r"#\s*\[\s*(cfg\s*\(\s*test\s*\)|test)\s*\]", code):
        start = m.start()
        brace = code.find("{", m.end())
        semi = code.find(";", m.end())
        if brace < 0 or (0 <= semi < brace):
            end = semi if semi >= 0 else m.end()
        else:
            depth, j = 0, brace
            while j < len(code):
                if code[j] == "{":
                    depth += 1
                elif code[j] == "}":
                    depth -= 1
                    if depth == 0:
                        break
                j += 1
            end = j
        for k in range(line_of(start), line_of(end) + 1):
            mask[k] = True
    return mask


def is_test_file(rel: str) -> bool:
    parts = rel.split("/")
    name = parts[-1]
    return (
        "tests" in parts[2:]
        or "benches" in parts[2:]
        or "examples" in parts[2:]
        or name.endswith("_tests.rs")
        or name == "tests.rs"
    )


def rust_files() -> list[Path]:
    return sorted(p for p in CRATES.glob("*/**/*.rs") if "target" not in p.parts)


def crate_of(rel: str) -> str:
    parts = rel.split("/")
    return parts[1] if len(parts) > 1 and parts[0] == "crates" else ""


def pub_fn_signatures(code: str):
    """Yield (name, signature_text, offset) for `pub fn` items (signature up to `{` or `;`)."""
    for m in re.finditer(r"\bpub(\s*\([^)]*\))?\s+(const\s+|async\s+|unsafe\s+)*fn\s+([A-Za-z_]\w*)", code):
        if m.group(1) and "crate" in m.group(1) or (m.group(1) and "super" in m.group(1)):
            continue
        depth, j = 0, m.end()
        while j < len(code):
            ch = code[j]
            if ch in "(<[":
                depth += 1
            elif ch in ")>]":
                depth -= 1
            elif ch in "{;" and depth <= 0:
                break
            j += 1
        yield m.group(3), code[m.start():j], m.start()


# ---------------------------------------------------------------------------
# Gates
# ---------------------------------------------------------------------------

def load_manifest(crate: str) -> dict:
    path = CRATES / crate / "Cargo.toml"
    if not path.exists():
        return {}
    with path.open("rb") as fh:
        return tomllib.load(fh)


def manifest_deps(manifest: dict) -> dict[str, str]:
    """dep name -> section, over [dependencies] / [dev-dependencies] / [build-dependencies]
    and target-specific tables."""
    found: dict[str, str] = {}
    tables = [manifest]
    tables += list((manifest.get("target") or {}).values())
    for table in tables:
        for section in ("dependencies", "dev-dependencies", "build-dependencies"):
            for name, spec in (table.get(section) or {}).items():
                real = spec.get("package", name) if isinstance(spec, dict) else name
                found[real] = section
    return found


def gate_manifests() -> list[Violation]:
    out: list[Violation] = []
    crates = sorted(p.name for p in CRATES.iterdir() if (p / "Cargo.toml").exists())
    for crate in crates:
        rel = f"crates/{crate}/Cargo.toml"
        deps = manifest_deps(load_manifest(crate))
        internal = [d for d in deps if d in WORKSPACE_CRATES]
        if crate == "plc-ir" and internal:
            out.append(Violation("G1", rel, 0, f"plc-ir must not depend on {internal}"))
        if crate in BUSINESS_CRATES:
            bad = [d for d in internal if d in BUSINESS_CRATES and d != crate]
            for d in bad:
                out.append(Violation("G1", rel, 0, f"business crate {crate} depends on {d}"))
        if crate != "plc-io":
            for d in deps:
                if d in PARSER_CRATES:
                    out.append(Violation("G2", rel, 0, f"parser library `{d}` outside plc-io"))
        if crate != "plc-vm":
            for d in deps:
                if d in VM_CRATES:
                    out.append(Violation("G3", rel, 0, f"VM crate `{d}` outside plc-vm"))
    return out


def scan_source(rel: str, src: str) -> list[Violation]:
    """All source-level gates for one Rust file."""
    out: list[Violation] = []
    crate = crate_of(rel)
    code = strip_rust(src)
    lines = code.split("\n")
    mask = test_line_mask(code)
    test_file = is_test_file(rel)

    def prod(idx: int) -> bool:
        return not test_file and not mask[idx]

    for idx, line in enumerate(lines):
        lno = idx + 1
        # G1: business crates referencing each other in code.
        if crate in BUSINESS_CRATES:
            for other in BUSINESS_CRATES:
                if other != crate and re.search(rf"\b{other.replace('-', '_')}\s*::", line):
                    out.append(Violation("G1", rel, lno, f"references {other}"))
        if crate == "plc-ir" and re.search(r"\bplc_(io|render|lint|sim|vm|cli)\s*::", line):
            out.append(Violation("G1", rel, lno, "plc-ir references a downstream crate"))
        # G2
        if crate != "plc-io":
            for p in PARSER_PATHS:
                if re.search(rf"(?<![\w:]){p}\s*::", line):
                    out.append(Violation("G2", rel, lno, f"parser path `{p}::` outside plc-io"))
        # G3
        if rel != VM_ENGINE and VM_PATH_RE.search(line):
            out.append(Violation("G3", rel, lno, "qa_agent_vm / swc outside plc-vm/src/engine.rs"))
        # G4
        if prod(idx) and FIELD_HINT_RE.search(line) and FIELD_DEFAULT_RE.search(line):
            out.append(Violation("G4", rel, lno, "FieldValue unwrapped / silently defaulted"))
        # G6 (plc-ir, including its tests: zero exemption)
        if crate == "plc-ir":
            for rx, what in WASM_FORBIDDEN:
                if rx.search(line):
                    out.append(Violation("G6", rel, lno, f"{what} in plc-ir"))
        # G7b
        if prod(idx) and UNWRAP_RE.search(line):
            out.append(Violation("G7", rel, lno, "bare .unwrap()/.expect() in production code"))
        # G8
        if DETERMINISTIC_FILE_RE.match(rel) and HASH_RE.search(line):
            out.append(Violation("G8", rel, lno, "unordered HashMap/HashSet in deterministic-output code"))

    # G4: FieldValue must not grow unwrap/expect-style accessors.
    if crate == "plc-ir":
        for m in re.finditer(r"impl\s*<[^>]*>\s*FieldValue\s*<[^>]*>\s*\{", code):
            body_start = m.end()
            depth, j = 1, body_start
            while j < len(code) and depth:
                depth += {"{": 1, "}": -1}.get(code[j], 0)
                j += 1
            for fm in re.finditer(r"\bfn\s+(unwrap\w*|expect\w*|unwrap_or_default)\b", code[body_start:j]):
                lno = code.count("\n", 0, body_start + fm.start()) + 1
                out.append(Violation("G4", rel, lno, f"FieldValue::{fm.group(1)} accessor"))

    # G5 / G7a: public signatures.
    for name, sig, off in pub_fn_signatures(code):
        lno = code.count("\n", 0, off) + 1
        if mask[lno - 1] or test_file:
            continue
        if BUDGET_ENTRY_RE.match(name) and not re.search(r"&\s*mut\s+(\w+\s*::\s*)*FuelBudget\b", sig):
            out.append(Violation("G5", rel, lno, f"pub fn {name} lacks `&mut FuelBudget`"))
        if crate in PROJIR_API_CRATES and re.search(r"\bProjIR\b", sig):
            out.append(Violation("G7", rel, lno, f"pub fn {name} accepts ProjIR downstream"))
    if crate in PROJIR_API_CRATES:
        for m in re.finditer(r"\bpub\s+[A-Za-z_]\w*\s*:\s*[^,\n}]*\bProjIR\b", code):
            lno = code.count("\n", 0, m.start()) + 1
            if not mask[lno - 1] and not test_file:
                out.append(Violation("G7", rel, lno, "public field exposes ProjIR downstream"))
    return out


def collect() -> list[Violation]:
    out = gate_manifests()
    for path in rust_files():
        rel = path.relative_to(ROOT).as_posix()
        out.extend(scan_source(rel, path.read_text(encoding="utf-8")))
    return out


def evaluate(
    violations: list[Violation],
    allowlist: dict[tuple[str, str], int],
    strict_ratchet: bool,
    quiet: bool = False,
) -> int:
    def say(msg: str) -> None:
        if not quiet:
            print(msg)

    failures = 0
    bad_keys = [k for k in allowlist if k[1].startswith(ZERO_EXEMPTION_PREFIX)]
    for k in bad_keys:
        say(f"[FAIL] LEGACY_ALLOWLIST must not exempt plc-ir: {k}")
        failures += 1
    counts: dict[tuple[str, str], list[Violation]] = {}
    for v in violations:
        counts.setdefault((v.gate, v.path), []).append(v)
    for key in sorted(counts):
        vs = counts[key]
        allowed = 0 if key[1].startswith(ZERO_EXEMPTION_PREFIX) else allowlist.get(key, 0)
        if len(vs) > allowed:
            failures += 1
            say(f"[FAIL] {key[0]} {key[1]}: {len(vs)} violation(s), baseline {allowed}")
            for v in vs[:20]:
                say(f"       {v.path}:{v.line}: {v.detail}")
    for key in sorted(allowlist):
        have = len(counts.get(key, []))
        if have < allowlist[key]:
            msg = f"{key[0]} {key[1]}: {have} < baseline {allowlist[key]} — lower LEGACY_ALLOWLIST"
            if strict_ratchet:
                failures += 1
                say(f"[FAIL] stale ratchet {msg}")
            else:
                say(f"[NOTE] ratchet can tighten: {msg}")
    gates = ("G1", "G2", "G3", "G4", "G5", "G6", "G7", "G8")
    legacy = sum(min(len(counts.get(k, [])), v) for k, v in allowlist.items())
    say(f"architecture gates {' '.join(gates)}: "
          f"{'FAILED' if failures else 'OK'} ({len(violations)} finding(s), {legacy} frozen legacy)")
    return 1 if failures else 0


def print_baseline(violations: list[Violation]) -> None:
    counts: dict[tuple[str, str], int] = {}
    for v in violations:
        if not v.path.startswith(ZERO_EXEMPTION_PREFIX):
            counts[(v.gate, v.path)] = counts.get((v.gate, v.path), 0) + 1
    for (gate, path), n in sorted(counts.items()):
        print(f'    ("{gate}", "{path}"): {n},')


# ---------------------------------------------------------------------------
# Self-test
# ---------------------------------------------------------------------------

def self_test() -> int:
    cases = [
        # (rel, source, expected gates)
        ("crates/plc-lint/src/a.rs", 'fn f() { let x = y.unwrap(); }', ["G7"]),
        ("crates/plc-lint/src/a.rs", 'fn f() { let s = "a.unwrap()"; } // b.unwrap()', []),
        ("crates/plc-lint/src/a.rs", 'fn f() { let s = r#"x.expect("y")"#; }', []),
        ("crates/plc-lint/src/a.rs", "#[cfg(test)]\nmod t {\n fn g() { a.unwrap(); }\n}\nfn h() { b.expect(\"x\"); }", ["G7"]),
        ("crates/plc-lint/tests/e2e.rs", "fn g() { a.unwrap(); }", []),
        ("crates/plc-lint/src/a.rs", "fn f() { a.unwrap_or(0); }", []),
        ("crates/plc-lint/src/a.rs", "use plc_sim::Sim;", ["G1"]),
        ("crates/plc-render/src/a.rs", "use roxmltree::Document;", ["G2"]),
        ("crates/plc-io/src/a.rs", "use roxmltree::Document;", []),
        ("crates/plc-cli/src/a.rs", "use qa_agent_vm::Vm;", ["G3"]),
        ("crates/plc-vm/src/engine.rs", "use qa_agent_vm::Vm;", []),
        ("crates/plc-lint/src/a.rs", "fn f(t: &Tag) { t.address.as_explicit().unwrap_or(&s); }", ["G4"]),
        ("crates/plc-ir/src/a.rs", "impl<T> FieldValue<T> { pub fn unwrap(self) -> T { todo!() } }", ["G4"]),
        ("crates/plc-sim/src/a.rs", "pub fn simulate(p: &Project) -> R { }", ["G5"]),
        ("crates/plc-sim/src/a.rs", "pub fn simulate(p: &SemIR, b: &mut FuelBudget) -> R { }", []),
        ("crates/plc-sim/src/a.rs", "pub(crate) fn simulate(p: &Project) -> R { }", []),
        ("crates/plc-ir/src/a.rs", "use std::time::{Duration, Instant};", ["G6"]),
        ("crates/plc-ir/src/a.rs", "fn f() { std::fs::read(p); }", ["G6"]),
        ("crates/plc-ir/src/a.rs", "use std::time::Duration;", []),
        ("crates/plc-render/src/a.rs", "pub fn draw(p: &ProjIR) -> String { }", ["G7"]),
        ("crates/plc-lint/src/smt.rs", "use std::collections::HashMap;", ["G8"]),
        ("crates/plc-lint/src/lib.rs", "use std::collections::HashMap;", []),
        ("crates/plc-lint/src/a.rs", "fn f<'a>(x: &'a str) -> char { 'x' }", []),
        ("crates/plc-vm/src/decompiler.rs", "use std::collections::HashSet;", ["G8"]),
        ("crates/plc-vm/src/decompiler.rs", "pub fn decompile(s: &SemIR, o: &DecompileOpts) -> R { }", ["G5"]),
        ("crates/plc-vm/src/decompiler.rs", "pub fn decompile(s: &SemIR, o: &DecompileOpts, b: &mut FuelBudget) -> R { }", []),
        ("crates/plc-sim/src/lib.rs", "pub fn run_ld_scenario(p: &Project, s: &Scenario) -> R { }", ["G5"]),
    ]
    failures = 0
    for rel, src, expected in cases:
        got = sorted({v.gate for v in scan_source(rel, src)})
        if got != sorted(expected):
            failures += 1
            print(f"[SELF-TEST FAIL] {rel}: {src!r} -> {got}, expected {expected}")
    # Ratchet semantics.
    v = [Violation("G7", "crates/plc-lint/src/a.rs", 1, "x")] * 2
    if evaluate(v, {("G7", "crates/plc-lint/src/a.rs"): 2}, False, quiet=True) != 0:
        failures += 1
        print("[SELF-TEST FAIL] baseline equal must pass")
    if evaluate(v, {("G7", "crates/plc-lint/src/a.rs"): 1}, False, quiet=True) != 1:
        failures += 1
        print("[SELF-TEST FAIL] baseline exceeded must fail")
    if evaluate(v, {("G7", "crates/plc-lint/src/a.rs"): 3}, True, quiet=True) != 1:
        failures += 1
        print("[SELF-TEST FAIL] stale ratchet must fail in strict mode")
    pv = [Violation("G7", "crates/plc-ir/src/a.rs", 1, "x")]
    if evaluate(pv, {("G7", "crates/plc-ir/src/a.rs"): 5}, False, quiet=True) != 1:
        failures += 1
        print("[SELF-TEST FAIL] plc-ir exemption must fail")
    if LEGACY_ALLOWLIST:
        failures += 1
        print(f"[SELF-TEST FAIL] LEGACY_ALLOWLIST must stay empty since M12b: {sorted(LEGACY_ALLOWLIST)}")
    print(f"self-test: {'FAILED' if failures else 'OK'} ({len(cases)} detector cases)")
    return 1 if failures else 0


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--self-test", action="store_true")
    ap.add_argument("--print-baseline", action="store_true")
    ap.add_argument("--strict-ratchet", action="store_true")
    args = ap.parse_args()
    if args.self_test:
        return self_test()
    violations = collect()
    if args.print_baseline:
        print_baseline(violations)
        return 0
    return evaluate(violations, LEGACY_ALLOWLIST, args.strict_ratchet)


if __name__ == "__main__":
    sys.exit(main())
