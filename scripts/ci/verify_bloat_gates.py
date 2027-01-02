#!/usr/bin/env python3
"""Preventive anti-bloat gates for maiyulao-plc (G9-G12), the "GC audit" companion of
scripts/ci/verify_architecture_gates.py (G1-G8).

  G9  production line-count ratchet. Production lines of a non-test `.rs` file under
      crates/ = physical lines minus every inline `#[cfg(test)]` item (usually the
      `mod tests { ... }` block; comments / string literals are lexed away first, so a `{`
      inside a string never confuses the brace matching). A file not listed in the
      baseline may have at most `limits.new_prod_file_max_lines` (1200) production lines;
      a listed (frozen) file may only shrink.
  G10 copy-paste ratchet over a jscpd JSON report (`--check-jscpd REPORT`): total clones
      and duplicated-line percentage may not exceed the baseline caps.
  G11 crate contract + dependency hygiene: every crate under crates/ must have a
      `## <crate>` card in docs/CRATE_CONTRACTS.md carrying every required field (single
      purpose, public entry points, invariants, forbidden imports, caveats); and
      `--check-machete REPORT` ratchets a `cargo machete --json` report: any unused
      dependency not frozen in `machete.known_unused` fails (cargo-machete is run by
      .github/workflows/gc-audit.yml; it needs cargo, so it is not run here).
  G12 inline-test bloat. Inline test lines of a file = lines inside its `#[cfg(test)]`
      items. A file not listed in the baseline may carry at most
      `limits.new_inline_test_max_lines` (400); a listed file may only shrink. Big test
      suites belong in `tests/` or a sibling `*_tests.rs` file.

Ratchet semantics (same as G1-G8's LEGACY_ALLOWLIST): growth above the frozen value fails;
a frozen value above the measured one is "stale" — reported as a NOTE, and a failure with
--strict-ratchet, so the baseline is lowered in the same PR that paid the debt. A frozen
file that was deleted is stale as well. Frozen values are never allowed to go *up*: raise
a file above its cap only by splitting it.

Baseline (sharded so parallel per-crate PRs do not collide on one hot file):
  scripts/ci/bloat_baseline.json          workspace-wide values only: limits, jscpd caps,
                                          cargo-machete version, measurement notes.
  scripts/ci/bloat_baseline/<crate>.json  one shard per crate: its G9/G12 frozen files and
                                          its `machete_known_unused` list. Every path in a
                                          shard must live under `crates/<crate>/`.
`load_baseline()` aggregates the shards back into the single flat dict the gates consume
and rejects any shard that is malformed, names another crate, or reaches into another
crate's files, and a global file that still carries per-crate keys. Pure standard library;
the Rust lexer is reused from verify_architecture_gates.py (single authority, no second copy).

Usage:
  python3 scripts/ci/verify_bloat_gates.py                     # G9 + G11 + G12
  python3 scripts/ci/verify_bloat_gates.py --strict-ratchet    # stale baselines fail too
  python3 scripts/ci/verify_bloat_gates.py --self-test
  python3 scripts/ci/verify_bloat_gates.py --print-baseline    # measured values as JSON
  python3 scripts/ci/verify_bloat_gates.py --check-jscpd jscpd-report/jscpd-report.json
  python3 scripts/ci/verify_bloat_gates.py --check-machete machete.json
  python3 scripts/ci/verify_bloat_gates.py --summary-json out/bloat-summary.json
"""

from __future__ import annotations

import argparse
import json
import re
import sys
from dataclasses import dataclass, field
from pathlib import Path

HERE = Path(__file__).resolve().parent
if str(HERE) not in sys.path:
    sys.path.insert(0, str(HERE))

from verify_architecture_gates import is_test_file, strip_rust  # noqa: E402

ROOT = HERE.parents[1]
BASELINE_PATH = HERE / "bloat_baseline.json"
SHARDS_DIR = HERE / "bloat_baseline"  # == BASELINE_PATH.with_suffix("")
CONTRACTS_PATH = ROOT / "docs" / "CRATE_CONTRACTS.md"

# Required fields of one contract card: (label shown in errors, accepted spellings).
CARD_FIELDS: tuple[tuple[str, tuple[str, ...]], ...] = (
    ("single purpose", ("单一职责",)),
    ("public entry points", ("公开入口",)),
    ("invariants", ("不变量",)),
    ("forbidden imports", ("禁止依赖",)),
    ("caveats", ("已知坑",)),
)

CFG_TEST_RE = re.compile(r"#\s*\[\s*cfg\s*\(\s*(?:test|all\s*\(\s*test\s*(?:,[^\]]*)?\))\s*\)\s*\]")


class BaselineError(ValueError):
    """The (sharded) bloat baseline is malformed or breaks the per-crate shard layout."""


# Per-crate ratchet maps: they live only in scripts/ci/bloat_baseline/<crate>.json.
SHARD_MAPS = ("g9_frozen_prod_lines", "g12_frozen_inline_test_lines")
SHARD_FIELDS = frozenset({"schema_version", "crate", "_doc", "machete_known_unused", *SHARD_MAPS})


@dataclass(frozen=True)
class TestBlock:
    start: int  # 1-based, inclusive (the `#[cfg(test)]` line)
    end: int  # 1-based, inclusive (the closing `}` / `;` line)

    @property
    def lines(self) -> int:
        return self.end - self.start + 1


@dataclass
class FileStats:
    path: str
    total_lines: int
    prod_lines: int
    inline_test_lines: int
    blocks: list[TestBlock] = field(default_factory=list)


@dataclass(frozen=True)
class Finding:
    gate: str
    path: str
    kind: str  # "fail" | "stale"
    detail: str


# ---------------------------------------------------------------------------
# Measuring
# ---------------------------------------------------------------------------

def physical_lines(src: str) -> int:
    """`wc -l` semantics, plus a last line without a trailing newline."""
    if not src:
        return 0
    return src.count("\n") + (0 if src.endswith("\n") else 1)


def _match_item_end(code: str, pos: int) -> int:
    """Offset of the `}` closing the item that starts after `pos`, or of its `;`.

    Skips further attributes (`#[allow(..)]`) and brackets, so `#[cfg(test)] mod t;`,
    `#[cfg(test)] use a::{b, c};`, `#[cfg(test)] #[allow(x)] mod tests { .. }` and
    `#[cfg(test)] impl X { .. }` all resolve to their real end."""
    n = len(code)
    j = pos
    paren = 0
    while j < n:
        ch = code[j]
        if ch in "([":
            paren += 1
        elif ch in ")]":
            paren -= 1
        elif ch == ";" and paren <= 0:
            return j
        elif ch == "{" and paren <= 0:
            depth = 0
            while j < n:
                if code[j] == "{":
                    depth += 1
                elif code[j] == "}":
                    depth -= 1
                    if depth == 0:
                        # `use a::{b};` style: the item continues to its `;`.
                        k = j + 1
                        while k < n and code[k] in " \t\r\n":
                            k += 1
                        if k < n and code[k] == ";":
                            return k
                        return j
                j += 1
            return n - 1
        j += 1
    return n - 1


def cfg_test_blocks(src: str) -> list[TestBlock]:
    """Top-level-or-nested `#[cfg(test)]` items, merged so nested ones count once."""
    code = strip_rust(src)
    spans: list[tuple[int, int]] = []
    for m in CFG_TEST_RE.finditer(code):
        end = _match_item_end(code, m.end())
        spans.append((code.count("\n", 0, m.start()) + 1, code.count("\n", 0, end) + 1))
    spans.sort()
    merged: list[list[int]] = []
    for s, e in spans:
        if merged and s <= merged[-1][1]:
            merged[-1][1] = max(merged[-1][1], e)
        else:
            merged.append([s, e])
    return [TestBlock(s, e) for s, e in merged]


def measure_source(rel: str, src: str) -> FileStats:
    total = physical_lines(src)
    blocks = cfg_test_blocks(src)
    test_lines = sum(b.lines for b in blocks)
    return FileStats(rel, total, total - test_lines, test_lines, blocks)


def production_rust_files(root: Path) -> list[Path]:
    crates = root / "crates"
    out = []
    for p in sorted(crates.glob("*/**/*.rs")):
        if "target" in p.parts:
            continue
        rel = p.relative_to(root).as_posix()
        if not is_test_file(rel):
            out.append(p)
    return out


def measure_tree(root: Path) -> dict[str, FileStats]:
    stats = {}
    for p in production_rust_files(root):
        rel = p.relative_to(root).as_posix()
        stats[rel] = measure_source(rel, p.read_text(encoding="utf-8"))
    return stats


def crate_names(root: Path) -> list[str]:
    crates = root / "crates"
    if not crates.is_dir():
        return []
    return sorted(p.name for p in crates.iterdir() if (p / "Cargo.toml").is_file())


# ---------------------------------------------------------------------------
# Gates
# ---------------------------------------------------------------------------

def crate_of(path: str) -> str | None:
    """`crates/<crate>/...` -> `<crate>`; None for anything outside crates/."""
    parts = path.split("/")
    return parts[1] if len(parts) >= 3 and parts[0] == "crates" and parts[1] else None


def shard_rel(path: str) -> str:
    """Repo-relative shard file that owns the baseline entry of `path`."""
    crate = crate_of(path)
    return f"scripts/ci/bloat_baseline/{crate}.json" if crate else "scripts/ci/bloat_baseline/<crate>.json"


def ratchet(gate: str, measured: dict[str, int], frozen: dict[str, int], cap: int, unit: str) -> list[Finding]:
    out: list[Finding] = []
    for path in sorted(measured):
        have = measured[path]
        if path in frozen:
            base = frozen[path]
            if have > base:
                out.append(Finding(gate, path, "fail", f"{have} {unit} > frozen {base} (frozen files are shrink-only; split it)"))
            elif have < base:
                out.append(Finding(gate, path, "stale", f"{have} {unit} < frozen {base}: lower {shard_rel(path)} to {have}"
                                   + (" (or drop the entry: it is back under the cap)" if have <= cap else "")))
        elif have > cap:
            out.append(Finding(gate, path, "fail", f"{have} {unit} > cap {cap} for unfrozen files"))
    for path in sorted(set(frozen) - set(measured)):
        out.append(Finding(gate, path, "stale", "frozen file no longer exists (or became a test file): "
                                                f"drop the entry from {shard_rel(path)}"))
    return out


def gate_g9(stats: dict[str, FileStats], baseline: dict) -> list[Finding]:
    return ratchet("G9", {p: s.prod_lines for p, s in stats.items()},
                   baseline.get("g9_frozen_prod_lines", {}),
                   int(baseline["limits"]["new_prod_file_max_lines"]), "production lines")


def gate_g12(stats: dict[str, FileStats], baseline: dict) -> list[Finding]:
    measured = {p: s.inline_test_lines for p, s in stats.items() if s.inline_test_lines}
    return ratchet("G12", measured, baseline.get("g12_frozen_inline_test_lines", {}),
                   int(baseline["limits"]["new_inline_test_max_lines"]), "inline #[cfg(test)] lines")


def contract_cards(text: str) -> dict[str, str]:
    """`## <name>` heading -> body up to the next `## ` heading."""
    cards: dict[str, str] = {}
    current = None
    buf: list[str] = []
    for line in text.splitlines():
        m = re.match(r"^##\s+`?([A-Za-z0-9_-]+)`?\s*(?:[—(:-].*)?$", line)
        if m and not line.startswith("###"):
            if current is not None:
                cards[current] = "\n".join(buf)
            current, buf = m.group(1), []
        elif current is not None:
            buf.append(line)
    if current is not None:
        cards[current] = "\n".join(buf)
    return cards


def gate_g11(crates: list[str], contracts_text: str | None) -> list[Finding]:
    rel = "docs/CRATE_CONTRACTS.md"
    if contracts_text is None:
        return [Finding("G11", rel, "fail", "contract card document is missing")]
    cards = contract_cards(contracts_text)
    out: list[Finding] = []
    for crate in crates:
        body = cards.get(crate)
        if body is None:
            out.append(Finding("G11", rel, "fail", f"missing contract card `## {crate}`"))
            continue
        for label, words in CARD_FIELDS:
            if not any(w in body for w in words):
                out.append(Finding("G11", rel, "fail", f"card `{crate}` lacks field '{label}' ({'/'.join(words)})"))
    return out


def gate_g10(report: dict, baseline: dict, strict: bool) -> tuple[list[Finding], dict]:
    cfg = baseline["jscpd"]
    total = (report.get("statistics") or {}).get("total") or {}
    clones = int(total.get("clones", 0))
    pct = float(total.get("percentage", 0.0))
    dup = int(total.get("duplicatedLines", 0))
    out: list[Finding] = []
    if "clones" not in total or "percentage" not in total:
        out.append(Finding("G10", "jscpd", "fail", "report has no statistics.total.{clones,percentage} (jscpd schema changed?)"))
    if clones > int(cfg["max_clones"]):
        out.append(Finding("G10", "jscpd", "fail", f"{clones} clones > cap {cfg['max_clones']}"))
    if pct > float(cfg["max_percentage"]):
        out.append(Finding("G10", "jscpd", "fail", f"{pct:.2f}% duplicated lines > cap {cfg['max_percentage']}%"))
    if clones < int(cfg["max_clones"]):
        out.append(Finding("G10", "jscpd", "stale", f"{clones} clones < cap {cfg['max_clones']}: lower jscpd.max_clones"))
    summary = {"clones": clones, "duplicated_lines": dup, "percentage": pct,
               "max_clones": cfg["max_clones"], "max_percentage": cfg["max_percentage"],
               "clone_locations": [
                   [f"{d.get('firstFile', {}).get('name')}:{d.get('firstFile', {}).get('start')}",
                    f"{d.get('secondFile', {}).get('name')}:{d.get('secondFile', {}).get('start')}",
                    d.get("lines")]
                   for d in report.get("duplicates", [])[:50]]}
    return out, summary


def parse_machete_report(text: str) -> dict:
    """Parse `cargo machete --json` stdout. A clean run prints `{}`, so empty or non-JSON
    output means cargo-machete did not finish: raise instead of passing it off as clean.
    Tolerates pretty-printed JSON and stray non-JSON lines before the object."""
    text = text.strip()
    if not text:
        raise ValueError("empty cargo-machete report (a clean run prints `{}`)")
    try:
        report = json.loads(text)
    except json.JSONDecodeError:
        report, dec = None, json.JSONDecoder()
        for i in (m.start() for m in re.finditer(r"(?m)^\{", text)):
            try:
                obj, end = dec.raw_decode(text, i)
            except json.JSONDecodeError:
                continue
            if not text[end:].strip():
                report = obj
                break
        if report is None:
            raise ValueError("cargo-machete report is not JSON") from None
    if not isinstance(report, dict) or not isinstance(report.get("crates", []), list):
        raise ValueError("unexpected cargo-machete report schema")
    return report


def gate_machete(report: dict, baseline: dict) -> tuple[list[Finding], dict]:
    """`cargo machete --json` prints `{}` when clean, else `{"crates": [{package_name,
    manifest_path, unused, ignored_used}]}` (cargo-machete 0.10 src/printers/json.rs)."""
    known = {k: set(v) for k, v in (baseline.get("machete") or {}).get("known_unused", {}).items()}
    found: dict[str, set[str]] = {}
    for c in report.get("crates", []) if isinstance(report, dict) else []:
        found.setdefault(str(c.get("package_name")), set()).update(c.get("unused") or [])
    out: list[Finding] = []
    for crate in sorted(found):
        for dep in sorted(found[crate] - known.get(crate, set())):
            out.append(Finding("G11", f"crates/{crate}/Cargo.toml", "fail",
                               f"unused dependency `{dep}` (remove it, or if cargo-machete is wrong add "
                               f"[package.metadata.cargo-machete] ignored = [\"{dep}\"] with a comment)"))
    for crate in sorted(known):
        for dep in sorted(known[crate] - found.get(crate, set())):
            out.append(Finding("G11", f"crates/{crate}/Cargo.toml", "stale",
                               f"`{dep}` is no longer reported unused: drop it from "
                               f"scripts/ci/bloat_baseline/{crate}.json machete_known_unused"))
    summary = {"unused": {k: sorted(v) for k, v in sorted(found.items())},
               "known_unused": {k: sorted(v) for k, v in sorted(known.items())}}
    return out, summary


def evaluate(findings: list[Finding], strict: bool, quiet: bool = False, title: str = "bloat gates G9 G11 G12") -> int:
    def say(msg: str) -> None:
        if not quiet:
            print(msg)

    failures = 0
    for f in findings:
        if f.kind == "fail":
            failures += 1
            say(f"[FAIL] {f.gate} {f.path}: {f.detail}")
        elif strict:
            failures += 1
            say(f"[FAIL] stale ratchet {f.gate} {f.path}: {f.detail}")
        else:
            say(f"[NOTE] ratchet can tighten: {f.gate} {f.path}: {f.detail}")
    say(f"{title}: {'FAILED' if failures else 'OK'} ({len(findings)} finding(s))")
    return 1 if failures else 0


def measured_baseline(stats: dict[str, FileStats], limits: dict) -> dict:
    prod_cap = int(limits["new_prod_file_max_lines"])
    test_cap = int(limits["new_inline_test_max_lines"])
    return {
        "g9_frozen_prod_lines": {p: s.prod_lines for p, s in sorted(stats.items()) if s.prod_lines > prod_cap},
        "g12_frozen_inline_test_lines": {p: s.inline_test_lines for p, s in sorted(stats.items())
                                         if s.inline_test_lines > test_cap},
    }


def _read_json_object(path: Path) -> dict:
    try:
        data = json.loads(path.read_text(encoding="utf-8"))
    except (OSError, json.JSONDecodeError) as exc:
        raise BaselineError(f"{path}: cannot load ({exc})") from exc
    if not isinstance(data, dict):
        raise BaselineError(f"{path}: top level must be a JSON object")
    if data.get("schema_version") != 1:
        raise BaselineError(f"{path}: unsupported schema_version {data.get('schema_version')!r}")
    return data


def load_shard(path: Path) -> dict:
    """Validate one `bloat_baseline/<crate>.json` shard and return it."""
    data = _read_json_object(path)
    crate = path.stem
    if data.get("crate") != crate:
        raise BaselineError(f"{path}: `crate` must be {crate!r} (the file name), got {data.get('crate')!r}")
    unknown = sorted(set(data) - SHARD_FIELDS)
    if unknown:
        raise BaselineError(f"{path}: unknown key(s) {unknown}; a shard carries only {sorted(SHARD_FIELDS)}")
    prefix = f"crates/{crate}/"
    for key in SHARD_MAPS:
        entries = data.get(key, {})
        if not isinstance(entries, dict):
            raise BaselineError(f"{path}: `{key}` must be an object of path -> line count")
        for rel, value in entries.items():
            if not rel.startswith(prefix):
                raise BaselineError(f"{path}: `{key}` entry {rel!r} is outside {prefix} "
                                    f"(move it to its own crate's shard)")
            if isinstance(value, bool) or not isinstance(value, int) or value < 0:
                raise BaselineError(f"{path}: `{key}` entry {rel!r} must be a non-negative integer, got {value!r}")
    unused = data.get("machete_known_unused", [])
    if not isinstance(unused, list) or not all(isinstance(d, str) and d for d in unused):
        raise BaselineError(f"{path}: `machete_known_unused` must be a list of dependency names")
    if len(set(unused)) != len(unused):
        raise BaselineError(f"{path}: duplicate entries in `machete_known_unused`")
    return data


def load_baseline(path: Path = BASELINE_PATH, shards_dir: Path | None = None) -> dict:
    """Aggregate the global baseline and every per-crate shard into one flat dict.

    The result has the historical single-file shape (`g9_frozen_prod_lines`,
    `g12_frozen_inline_test_lines`, `machete.known_unused`), so the gates stay unchanged;
    `crate_shards` lists the crates that contributed a shard."""
    data = _read_json_object(path)
    shards_dir = path.with_suffix("") if shards_dir is None else shards_dir
    legacy = [k for k in SHARD_MAPS if k in data]
    if isinstance(data.get("machete"), dict) and "known_unused" in data["machete"]:
        legacy.append("machete.known_unused")
    if legacy:
        raise BaselineError(f"{path}: per-crate key(s) {legacy} belong in {shards_dir.name}/<crate>.json, "
                            "not in the global baseline")
    if not shards_dir.is_dir():
        raise BaselineError(f"{shards_dir}: per-crate shard directory is missing")
    merged = dict(data)
    maps: dict[str, dict[str, int]] = {k: {} for k in SHARD_MAPS}
    known: dict[str, list[str]] = {}
    crates: list[str] = []
    for shard_path in sorted(shards_dir.glob("*.json")):
        shard = load_shard(shard_path)
        crates.append(shard_path.stem)
        for key in SHARD_MAPS:
            maps[key].update(shard.get(key, {}))  # disjoint: every key is prefixed by its crate
        if shard.get("machete_known_unused"):
            known[shard_path.stem] = list(shard["machete_known_unused"])
    for key in SHARD_MAPS:
        merged[key] = dict(sorted(maps[key].items()))
    merged["machete"] = {**(data.get("machete") or {}), "known_unused": known}
    merged["crate_shards"] = crates
    return merged


def run_tree(root: Path, baseline: dict, strict: bool, quiet: bool = False,
             summary_path: Path | None = None) -> int:
    stats = measure_tree(root)
    contracts = root / "docs" / "CRATE_CONTRACTS.md"
    findings = (gate_g9(stats, baseline) + gate_g12(stats, baseline)
                + gate_g11(crate_names(root), contracts.read_text(encoding="utf-8") if contracts.is_file() else None))
    rc = evaluate(findings, strict, quiet)
    if summary_path is not None:
        top = sorted(stats.values(), key=lambda s: -s.prod_lines)[:15]
        summary = {
            "schema_version": 1,
            "gates": "G9 G11 G12",
            "ok": rc == 0,
            "strict_ratchet": strict,
            "limits": baseline["limits"],
            "findings": [f.__dict__ for f in findings],
            "largest_production_files": [{"path": s.path, "prod_lines": s.prod_lines,
                                          "inline_test_lines": s.inline_test_lines} for s in top],
            "measured_frozen": measured_baseline(stats, baseline["limits"]),
        }
        summary_path.parent.mkdir(parents=True, exist_ok=True)
        summary_path.write_text(json.dumps(summary, indent=2, ensure_ascii=False) + "\n", encoding="utf-8")
    return rc


# ---------------------------------------------------------------------------
# Self-test
# ---------------------------------------------------------------------------

def _rs(prod: int, test: int = 0, with_tricks: bool = False) -> str:
    lines = [f"pub fn f{i}() -> u32 {{ {i} }}" for i in range(prod)]
    if with_tricks:
        lines[0] = 'pub const S: &str = "#[cfg(test)] mod fake { ";  // } #[cfg(test)]'
    src = "\n".join(lines) + "\n"
    if test:
        body = [f"    #[test] fn t{i}() {{ assert_eq!(1, 1); }}" for i in range(max(test - 3, 0))]
        src += "#[cfg(test)]\nmod tests {\n" + "\n".join(body) + ("\n" if body else "") + "}\n"
    return src


def self_test() -> int:
    import tempfile

    failures = 0

    def check(name: str, cond: bool) -> None:
        nonlocal failures
        if not cond:
            failures += 1
            print(f"[SELF-TEST FAIL] {name}")

    # --- lexer-aware measuring ---------------------------------------------------
    s = measure_source("crates/x/src/a.rs", _rs(10, 50, with_tricks=True))
    check(f"prod lines exclude the cfg(test) block exactly (got {s.prod_lines}/{s.inline_test_lines})",
          s.prod_lines == 10 and s.inline_test_lines == 50)
    s = measure_source("crates/x/src/a.rs", "fn a() {}\n#[cfg(test)]\nmod tests;\nfn b() {}\n")
    check("out-of-line `mod tests;` counts 2 lines", s.inline_test_lines == 2 and s.prod_lines == 2)
    s = measure_source("crates/x/src/a.rs",
                       "fn a() {}\n#[cfg(test)]\n#[allow(dead_code)]\nmod tests {\n  fn x() { let s = \"}\"; }\n}\nfn b() {}\n")
    check(f"attribute stack + brace in string (got {s.inline_test_lines})", s.inline_test_lines == 5 and s.prod_lines == 2)
    s = measure_source("crates/x/src/a.rs", "#[cfg(test)]\nuse std::{a, b};\nfn c() {}\n")
    check("cfg(test) use-group ends at its `;`", s.inline_test_lines == 2 and s.prod_lines == 1)
    s = measure_source("crates/x/src/a.rs", "#[cfg(all(test, feature = \"js-vm\"))]\nmod t {\n}\nfn c() {}\n")
    check("cfg(all(test, ..)) is a test block", s.inline_test_lines == 3)
    s = measure_source("crates/x/src/a.rs", "#[cfg(test)]\nmod t {\n  #[cfg(test)]\n  fn n() {}\n}\n")
    check("nested cfg(test) counted once", s.inline_test_lines == 5)
    s = measure_source("crates/x/src/a.rs", "#[cfg(feature = \"test-utils\")]\nfn helper() {}\n")
    check("cfg(feature=\"test-utils\") is production", s.inline_test_lines == 0)

    # --- ratchets on a synthetic tree ------------------------------------------------
    limits = {"new_prod_file_max_lines": 1200, "new_inline_test_max_lines": 400}
    card = "\n".join(f"- **{w[0]}**：x" for _, w in CARD_FIELDS)
    contracts_ok = "# Contracts\n\n## plc-a\n" + card + "\n\n## plc-b\n" + card + "\n"

    with tempfile.TemporaryDirectory() as tmp:
        root = Path(tmp)

        def put(rel: str, text: str) -> None:
            p = root / rel
            p.parent.mkdir(parents=True, exist_ok=True)
            p.write_text(text, encoding="utf-8")

        put("crates/plc-a/Cargo.toml", "[package]\nname='plc-a'\n")
        put("crates/plc-b/Cargo.toml", "[package]\nname='plc-b'\n")
        put("crates/plc-a/src/lib.rs", _rs(100, 20))
        put("crates/plc-a/src/big.rs", _rs(1300, 450))  # frozen legacy
        put("crates/plc-a/tests/huge.rs", _rs(5000))  # integration tests are exempt
        put("crates/plc-a/src/huge_tests.rs", _rs(5000))  # sibling test files are exempt
        put("crates/plc-b/src/lib.rs", _rs(1195, 399, with_tricks=True))
        put("docs/CRATE_CONTRACTS.md", contracts_ok)
        base = {"schema_version": 1, "limits": limits,
                "g9_frozen_prod_lines": {"crates/plc-a/src/big.rs": 1300},
                "g12_frozen_inline_test_lines": {"crates/plc-a/src/big.rs": 450}}

        def rc(strict: bool = False) -> int:
            return run_tree(root, base, strict, quiet=True)

        check("baseline tree passes (strict)", rc(True) == 0)
        check("measured baseline equals the frozen one",
              measured_baseline(measure_tree(root), limits) == {k: base[k] for k in
                                                                ("g9_frozen_prod_lines", "g12_frozen_inline_test_lines")})

        put("crates/plc-b/src/new_big.rs", _rs(1201))
        check("new oversized production file (1201 > 1200) fails", rc() == 1)
        put("crates/plc-b/src/new_big.rs", _rs(1200, 300))
        check("new file at exactly 1200 prod lines (+ tests) passes", rc(True) == 0)
        (root / "crates/plc-b/src/new_big.rs").unlink()

        put("crates/plc-a/src/big.rs", _rs(1301, 450))
        check("frozen file growth (+1) fails", rc() == 1)
        put("crates/plc-a/src/big.rs", _rs(1250, 450))
        check("frozen file shrink passes by default", rc(False) == 0)
        check("frozen file shrink fails --strict-ratchet (stale baseline)", rc(True) == 1)
        put("crates/plc-a/src/big.rs", _rs(1300, 450))

        put("crates/plc-b/src/lib.rs", _rs(1195, 401))
        check("new inline #[cfg(test)] block > 400 lines caught", rc() == 1)
        put("crates/plc-b/src/lib.rs", _rs(1195, 399))
        put("crates/plc-a/src/big.rs", _rs(1300, 451))
        check("frozen inline-test growth fails", rc() == 1)
        put("crates/plc-a/src/big.rs", _rs(1300, 450))

        put("docs/CRATE_CONTRACTS.md", "# Contracts\n\n## plc-a\n" + card + "\n")
        check("missing crate contract card caught", rc() == 1)
        put("docs/CRATE_CONTRACTS.md", contracts_ok.replace("已知坑", "???", 1))
        check("contract card missing a required field caught", rc() == 1)
        (root / "docs/CRATE_CONTRACTS.md").unlink()
        check("missing contract document caught", rc() == 1)
        put("docs/CRATE_CONTRACTS.md", contracts_ok)

        (root / "crates/plc-a/src/big.rs").unlink()
        check("deleted frozen file is stale under --strict-ratchet", rc(False) == 0 and rc(True) == 1)

    # --- G10 jscpd ratchet ---------------------------------------------------------
    jb = {"jscpd": {"max_clones": 4, "max_percentage": 0.30}}

    def rep(clones: int, pct: float) -> dict:
        return {"statistics": {"total": {"clones": clones, "percentage": pct, "duplicatedLines": 88}}, "duplicates": []}

    check("jscpd at baseline passes strict", evaluate(gate_g10(rep(4, 0.26), jb, True)[0], True, True) == 0)
    check("jscpd clone growth fails", evaluate(gate_g10(rep(5, 0.26), jb, False)[0], False, True) == 1)
    check("jscpd percentage growth fails", evaluate(gate_g10(rep(4, 0.31), jb, False)[0], False, True) == 1)
    check("jscpd fewer clones stale under strict", evaluate(gate_g10(rep(3, 0.2), jb, True)[0], True, True) == 1)
    check("jscpd schema drift fails", evaluate(gate_g10({"statistics": {}}, jb, False)[0], False, True) == 1)

    # --- G11 cargo-machete ratchet ------------------------------------------------------
    mb = {"machete": {"known_unused": {"plc-lint": ["thiserror"]}}}

    def mrep(crates: dict[str, list[str]]) -> dict:
        return {"crates": [{"package_name": k, "manifest_path": f"crates/{k}/Cargo.toml", "unused": v,
                            "ignored_used": []} for k, v in crates.items()]} if crates else {}

    check("machete known debt passes strict",
          evaluate(gate_machete(mrep({"plc-lint": ["thiserror"]}), mb)[0], True, True) == 0)
    check("machete new unused dependency fails",
          evaluate(gate_machete(mrep({"plc-lint": ["thiserror"], "plc-io": ["serde"]}), mb)[0], False, True) == 1)
    check("machete fixed debt is stale under strict",
          evaluate(gate_machete(mrep({}), mb)[0], False, True) == 0
          and evaluate(gate_machete(mrep({}), mb)[0], True, True) == 1)

    check("machete report parses compact, pretty and prefixed JSON",
          parse_machete_report("{}") == {}
          and parse_machete_report('{\n  "crates": []\n}') == {"crates": []}
          and parse_machete_report('Analyzing...\n{"crates": []}\n') == {"crates": []})
    for bad in ("", "   \n", "error: no such flag", "[]", '{"crates": 1}'):
        try:
            parse_machete_report(bad)
            check(f"machete bad report {bad!r} rejected", False)
        except ValueError:
            pass

    # --- sharded baseline aggregation -------------------------------------------------
    with tempfile.TemporaryDirectory() as tmp:
        g = Path(tmp) / "bloat_baseline.json"
        d = Path(tmp) / "bloat_baseline"
        d.mkdir()
        g.write_text(json.dumps({"schema_version": 1, "limits": limits, "machete": {"version": "x"}}), encoding="utf-8")

        def shard(crate: str, **kw: object) -> None:
            (d / f"{crate}.json").write_text(json.dumps({"schema_version": 1, "crate": crate, **kw}), encoding="utf-8")

        shard("plc-a", g9_frozen_prod_lines={"crates/plc-a/src/big.rs": 1300}, machete_known_unused=["x"])
        shard("plc-b", g12_frozen_inline_test_lines={"crates/plc-b/src/lib.rs": 450})
        agg = load_baseline(g)
        check("shards aggregate into the flat shape",
              agg["g9_frozen_prod_lines"] == {"crates/plc-a/src/big.rs": 1300}
              and agg["g12_frozen_inline_test_lines"] == {"crates/plc-b/src/lib.rs": 450}
              and agg["machete"] == {"version": "x", "known_unused": {"plc-a": ["x"]}}
              and agg["crate_shards"] == ["plc-a", "plc-b"])
        shard("plc-b", g12_frozen_inline_test_lines={"crates/plc-a/src/lib.rs": 450})
        try:
            load_baseline(g)
            check("cross-crate shard entry rejected", False)
        except BaselineError:
            pass
        shard("plc-b")
        g.write_text(json.dumps({"schema_version": 1, "limits": limits, "g9_frozen_prod_lines": {}}), encoding="utf-8")
        try:
            load_baseline(g)
            check("per-crate key in the global baseline rejected", False)
        except BaselineError:
            pass

    # --- the real baseline file stays sane -------------------------------------------
    try:
        real = load_baseline()
        check("real limits are 1200 / 400", real["limits"] == limits)
        check("real jscpd caps are <= 4 clones / <= 0.30%",
              real["jscpd"]["max_clones"] <= 4 and real["jscpd"]["max_percentage"] <= 0.30)
        check("real machete known_unused is a crate -> list map",
              all(isinstance(v, list) for v in real["machete"]["known_unused"].values()))
        check("real frozen entries are all above their caps",
              all(v > 1200 for v in real["g9_frozen_prod_lines"].values())
              and all(v > 400 for v in real["g12_frozen_inline_test_lines"].values()))
        check("every real shard belongs to an existing crate",
              set(real["crate_shards"]) <= set(crate_names(ROOT)))
    except (OSError, ValueError, KeyError) as exc:
        check(f"bloat_baseline.json loads ({exc})", False)

    print(f"self-test: {'FAILED' if failures else 'OK'}")
    return 1 if failures else 0


def main(argv: list[str] | None = None) -> int:
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--self-test", action="store_true")
    ap.add_argument("--strict-ratchet", action="store_true")
    ap.add_argument("--print-baseline", action="store_true")
    ap.add_argument("--check-jscpd", metavar="REPORT", type=Path)
    ap.add_argument("--check-machete", metavar="REPORT", type=Path)
    ap.add_argument("--summary-json", metavar="PATH", type=Path)
    args = ap.parse_args(argv)
    if args.self_test:
        return self_test()
    try:
        baseline = load_baseline(BASELINE_PATH)
    except BaselineError as exc:
        print(f"bloat baseline: ERROR - {exc}")
        return 2
    if args.print_baseline:
        print(json.dumps(measured_baseline(measure_tree(ROOT), baseline["limits"]), indent=2))
        return 0
    if args.check_jscpd:
        report = json.loads(args.check_jscpd.read_text(encoding="utf-8"))
        findings, summary = gate_g10(report, baseline, args.strict_ratchet)
        rc = evaluate(findings, args.strict_ratchet, title="bloat gate G10 (jscpd)")
        if args.summary_json:
            args.summary_json.parent.mkdir(parents=True, exist_ok=True)
            summary.update({"gates": "G10", "ok": rc == 0, "findings": [f.__dict__ for f in findings]})
            args.summary_json.write_text(json.dumps(summary, indent=2) + "\n", encoding="utf-8")
        return rc
    if args.check_machete:
        try:
            report = parse_machete_report(args.check_machete.read_text(encoding="utf-8"))
        except (OSError, ValueError) as exc:
            print(f"bloat gate G11 (cargo-machete): FAILED - {exc}")
            return 2
        findings, summary = gate_machete(report, baseline)
        rc = evaluate(findings, args.strict_ratchet, title="bloat gate G11 (cargo-machete)")
        if args.summary_json:
            args.summary_json.parent.mkdir(parents=True, exist_ok=True)
            summary.update({"gates": "G11-machete", "ok": rc == 0, "findings": [f.__dict__ for f in findings]})
            args.summary_json.write_text(json.dumps(summary, indent=2) + "\n", encoding="utf-8")
        return rc
    return run_tree(ROOT, baseline, args.strict_ratchet, summary_path=args.summary_json)


if __name__ == "__main__":
    sys.exit(main())
