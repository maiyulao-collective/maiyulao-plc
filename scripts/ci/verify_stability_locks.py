#!/usr/bin/env python3
"""Append-only stability locks for maiyulao-plc public contracts.

docs/OBSERVABILITY_AND_CI_SPEC_V1.md §3.1 / AGENTS.md rule #8.

Two public contracts are frozen in ``scripts/ci/stability_baseline/``, one shard per
source module so a PR touching one contract never edits the other's baseline:

* ``error_codes.json`` — ``PlcErrorCode::ALL`` (``crates/plc-ir/src/errors.rs``): every
  variant, its wire name (``as_str()``) and its ``cli_exit_code()``.
* ``mcp_tools.json`` — the MCP tool names exposed through ``#[tool(name = "...")]`` in
  ``crates/plc-cli/src/mcp.rs``.

Each shard is ``{"schema_version": 1, "source": "<module path>", "<key>": [...]}``; a
missing, unknown or mismatched shard is an error (exit 2), never a silent pass.
``--baseline`` also accepts a single combined JSON file (the pre-split layout).

Static doc check: the ``## MCP 工具（N 个）`` section of ``README.md`` must state the real
tool count and list exactly the tools parsed from ``mcp.rs`` (drift is a violation).

Rules (append-only):

* removing an error code, renaming its wire name or its Rust variant, or changing its
  CLI exit code fails;
* removing or renaming an MCP tool fails;
* new error codes / tools are allowed. They are reported (a GitHub ``::warning::`` under
  Actions) until the baseline is refreshed with ``--update-baseline``; ``--strict-additions``
  turns an unrecorded addition into a failure.

The source parser also cross-checks the Rust file for internal consistency (``ALL`` lists
every enum variant exactly once, the ``[PlcErrorCode; N]`` length matches, every variant
has a wire name and an exit code, wire names / tool names are unique).

Pure standard library, no third-party imports.

Usage:
  python3 scripts/ci/verify_stability_locks.py                    # check against baseline
  python3 scripts/ci/verify_stability_locks.py --self-test
  python3 scripts/ci/verify_stability_locks.py --print-current    # snapshot of the sources
  python3 scripts/ci/verify_stability_locks.py --update-baseline  # append new entries only
  python3 scripts/ci/verify_stability_locks.py --no-readme        # skip the README check
"""

from __future__ import annotations

import argparse
import json
import os
import re
import sys
import tempfile
from dataclasses import dataclass, field
from pathlib import Path
from typing import Dict, List, Optional, Sequence, Tuple

ROOT = Path(__file__).resolve().parents[2]
ERRORS_RS = Path("crates/plc-ir/src/errors.rs")
MCP_RS = Path("crates/plc-cli/src/mcp.rs")
README_MD = Path("README.md")
DEFAULT_BASELINE = Path(__file__).resolve().with_name("stability_baseline")  # directory of module shards
SCHEMA_VERSION = 1
# (shard key == file stem, source module it freezes)
BASELINE_MODULES: Tuple[Tuple[str, Path], ...] = (("error_codes", ERRORS_RS), ("mcp_tools", MCP_RS))


class LockError(Exception):
    """The Rust sources could not be parsed into a consistent contract snapshot."""


@dataclass(frozen=True)
class ErrorCode:
    variant: str
    wire: str
    cli_exit_code: int


@dataclass
class Snapshot:
    error_codes: List[ErrorCode] = field(default_factory=list)
    mcp_tools: List[str] = field(default_factory=list)

    def to_json(self) -> Dict[str, object]:
        return {
            "schema_version": SCHEMA_VERSION,
            "error_codes": [
                {"variant": c.variant, "wire": c.wire, "cli_exit_code": c.cli_exit_code} for c in self.error_codes
            ],
            "mcp_tools": list(self.mcp_tools),
        }


# --------------------------------------------------------------------------- Rust scanning


def strip_comments(src: str) -> str:
    """Blank out // and /* */ comments while keeping string literals and line numbers."""
    out: List[str] = []
    i, n = 0, len(src)
    while i < n:
        ch = src[i]
        nxt = src[i + 1] if i + 1 < n else ""
        if ch == "/" and nxt == "/":
            while i < n and src[i] != "\n":
                i += 1
            continue
        if ch == "/" and nxt == "*":
            depth = 1
            i += 2
            while i < n and depth:
                if src.startswith("/*", i):
                    depth += 1
                    i += 2
                elif src.startswith("*/", i):
                    depth -= 1
                    i += 2
                else:
                    if src[i] == "\n":
                        out.append("\n")
                    i += 1
            continue
        if ch == "r" and re.match(r'r#*"', src[i:]) and (i == 0 or not (src[i - 1].isalnum() or src[i - 1] == "_")):
            m = re.match(r'r(#*)"', src[i:])
            assert m is not None
            end = src.find('"' + m.group(1), i + len(m.group(0)))
            end = n if end < 0 else end + 1 + len(m.group(1))
            out.append(src[i:end])
            i = end
            continue
        if ch == '"':
            j = i + 1
            while j < n and src[j] != '"':
                j += 2 if src[j] == "\\" else 1
            out.append(src[i : j + 1])
            i = j + 1
            continue
        if ch == "'":
            # char literal ('a', '\n', '\'') vs lifetime ('a): only consume a closed literal.
            m = re.match(r"'(?:\\.|\\u\{[0-9a-fA-F]+\}|[^'\\\n])'", src[i:])
            if m:
                out.append(m.group(0))
                i += len(m.group(0))
                continue
        out.append(ch)
        i += 1
    return "".join(out)


def balanced(src: str, open_idx: int) -> int:
    """Index just past the bracket matching src[open_idx] (string-literal aware)."""
    pairs = {"(": ")", "[": "]", "{": "}"}
    stack = [pairs[src[open_idx]]]
    i = open_idx + 1
    while i < len(src):
        ch = src[i]
        if ch == '"':
            i += 1
            while i < len(src) and src[i] != '"':
                i += 2 if src[i] == "\\" else 1
        elif ch in pairs:
            stack.append(pairs[ch])
        elif ch in ")]}":
            if not stack or stack.pop() != ch:
                raise LockError(f"unbalanced `{ch}` at offset {i}")
            if not stack:
                return i + 1
        i += 1
    raise LockError("unterminated bracket")


def block_after(src: str, pattern: str, what: str) -> str:
    m = re.search(pattern, src)
    if not m:
        raise LockError(f"could not find {what}")
    brace = src.find("{", m.end() - 1)
    if brace < 0:
        raise LockError(f"no body for {what}")
    return src[brace + 1 : balanced(src, brace) - 1]


def parse_error_codes(errors_src: str) -> List[ErrorCode]:
    src = strip_comments(errors_src)
    enum_body = block_after(src, r"\bpub\s+enum\s+PlcErrorCode\s*\{", "`pub enum PlcErrorCode`")
    enum_body = re.sub(r"#\[[^\]]*\]", "", enum_body)
    variants = [v.strip() for v in enum_body.split(",") if v.strip()]
    for v in variants:
        if not re.fullmatch(r"[A-Z][A-Za-z0-9]*", v):
            raise LockError(f"PlcErrorCode variant `{v}` is not a unit variant")
    if len(set(variants)) != len(variants):
        raise LockError("duplicate PlcErrorCode variants")

    m = re.search(r"\bconst\s+ALL\s*:\s*\[\s*(?:Self|PlcErrorCode)\s*;\s*(\d+)\s*\]\s*=\s*\[", src)
    if not m:
        raise LockError("could not find `const ALL: [PlcErrorCode; N]`")
    declared_len = int(m.group(1))
    all_body = src[m.end() : balanced(src, m.end() - 1) - 1]
    all_items = [re.sub(r"^(?:Self|PlcErrorCode)::", "", x.strip()) for x in all_body.split(",") if x.strip()]
    if len(all_items) != declared_len:
        raise LockError(f"PlcErrorCode::ALL declares {declared_len} items but lists {len(all_items)}")
    if sorted(all_items) != sorted(variants) or len(set(all_items)) != len(all_items):
        missing = sorted(set(variants) - set(all_items))
        extra = sorted(set(all_items) - set(variants))
        raise LockError(f"PlcErrorCode::ALL does not list every variant exactly once (missing={missing}, extra={extra})")

    as_str = block_after(src, r"\bfn\s+as_str\s*\(\s*self\s*\)[^{]*\{", "`fn as_str`")
    wires: Dict[str, str] = {}
    for vm in re.finditer(r"(?:Self|PlcErrorCode)::(\w+)\s*=>\s*\"([^\"]+)\"", as_str):
        wires[vm.group(1)] = vm.group(2)

    exit_body = block_after(src, r"\bfn\s+cli_exit_code\s*\(\s*self\s*\)[^{]*\{", "`fn cli_exit_code`")
    exits: Dict[str, int] = {}
    default_exit: Optional[int] = None
    for am in re.finditer(r"([A-Za-z_:|\s]+?)=>\s*(-?\d+)", exit_body):
        lhs = am.group(1).replace("match self", "").replace("{", "").strip()
        code = int(am.group(2))
        if lhs == "_":
            default_exit = code
            continue
        for alt in lhs.split("|"):
            alt = re.sub(r"^(?:Self|PlcErrorCode)::", "", alt.strip())
            if alt:
                exits[alt] = code

    codes: List[ErrorCode] = []
    for v in all_items:
        if v not in wires:
            raise LockError(f"PlcErrorCode::{v} has no wire name in as_str()")
        code = exits.get(v, default_exit)
        if code is None:
            raise LockError(f"PlcErrorCode::{v} has no cli_exit_code() mapping")
        codes.append(ErrorCode(v, wires[v], code))
    if len({c.wire for c in codes}) != len(codes):
        raise LockError("duplicate PlcErrorCode wire names")
    return codes


def parse_mcp_tools(mcp_src: str) -> List[str]:
    src = strip_comments(mcp_src)
    tools: List[str] = []
    for m in re.finditer(r"#\[\s*tool\s*(\(|\])", src):
        end = m.end()
        args = ""
        if m.group(1) == "(":
            close = balanced(src, m.end() - 1)
            args = src[m.end() : close - 1]
            end = close
        nm = re.search(r"\bname\s*=\s*\"([^\"]+)\"", args)
        if nm:
            tools.append(nm.group(1))
            continue
        fn = re.search(r"\bfn\s+(\w+)", src[end:])
        if not fn:
            raise LockError("#[tool] attribute without a following fn")
        tools.append(fn.group(1))  # rmcp defaults the tool name to the fn name
    if len(set(tools)) != len(tools):
        raise LockError(f"duplicate MCP tool names: {tools}")
    return tools


def snapshot_from_sources(root: Path) -> Snapshot:
    try:
        errors_src = (root / ERRORS_RS).read_text(encoding="utf-8")
        mcp_src = (root / MCP_RS).read_text(encoding="utf-8")
    except OSError as e:
        raise LockError(f"cannot read source: {e}") from e
    return Snapshot(parse_error_codes(errors_src), parse_mcp_tools(mcp_src))


def snapshot_from_json(data: Dict[str, object]) -> Snapshot:
    if data.get("schema_version") != SCHEMA_VERSION:
        raise LockError(f"unsupported baseline schema_version {data.get('schema_version')!r}")
    try:
        codes = [ErrorCode(str(c["variant"]), str(c["wire"]), int(c["cli_exit_code"])) for c in data["error_codes"]]  # type: ignore[index,union-attr]
        tools = [str(t) for t in data["mcp_tools"]]  # type: ignore[union-attr]
    except (KeyError, TypeError, ValueError) as e:
        raise LockError(f"malformed baseline: {e}") from e
    return Snapshot(codes, tools)


def read_baseline(path: Path) -> Snapshot:
    """Load the baseline: a directory of per-module shards, or one combined JSON file."""
    if not path.is_dir():
        try:
            return snapshot_from_json(json.loads(path.read_text(encoding="utf-8")))
        except (OSError, json.JSONDecodeError) as e:
            raise LockError(f"cannot load baseline {path}: {e}") from e
    expected = {f"{key}.json" for key, _ in BASELINE_MODULES}
    extra = sorted(p.name for p in path.glob("*.json") if p.name not in expected)
    if extra:
        raise LockError(f"unexpected baseline shard(s) in {path}: {extra} (known: {sorted(expected)})")
    merged: Dict[str, object] = {"schema_version": SCHEMA_VERSION}
    for key, source in BASELINE_MODULES:
        shard = path / f"{key}.json"
        try:
            data = json.loads(shard.read_text(encoding="utf-8"))
        except (OSError, json.JSONDecodeError) as e:
            raise LockError(f"cannot load baseline shard {shard}: {e}") from e
        if not isinstance(data, dict) or data.get("schema_version") != SCHEMA_VERSION:
            raise LockError(f"{shard}: unsupported baseline schema_version {data.get('schema_version') if isinstance(data, dict) else data!r}")
        if data.get("source") != source.as_posix():
            raise LockError(f"{shard}: `source` must be {source.as_posix()!r}, got {data.get('source')!r}")
        unknown = sorted(set(data) - {"schema_version", "source", "_doc", key})
        if unknown or key not in data:
            raise LockError(f"{shard}: must carry exactly `{key}` (unknown={unknown})")
        merged[key] = data[key]
    return snapshot_from_json(merged)


def write_baseline(path: Path, snapshot: Snapshot) -> None:
    """Write the baseline back in the layout it was read from."""
    if not path.is_dir():
        path.write_text(dump(snapshot), encoding="utf-8")
        return
    full = snapshot.to_json()
    for key, source in BASELINE_MODULES:
        shard = {"schema_version": SCHEMA_VERSION, "source": source.as_posix(), key: full[key]}
        (path / f"{key}.json").write_text(json.dumps(shard, indent=2, ensure_ascii=False) + "\n", encoding="utf-8")


README_TOOLS_RE = re.compile(r"(?m)^##\s*MCP\s*工具\s*[（(]\s*(\d+)\s*个\s*[）)]\s*$")


def check_readme_tools(readme_src: str, tools: Sequence[str]) -> List[str]:
    """README.md `## MCP 工具（N 个）`: N and the tools listed in the first paragraph of the
    section must match the tools parsed from mcp.rs exactly (set + count, no duplicates)."""
    m = README_TOOLS_RE.search(readme_src)
    if not m:
        return ["README.md has no `## MCP 工具（N 个）` section listing the MCP tools"]
    rest = readme_src[m.end():]
    nxt = re.search(r"(?m)^#{1,2}\s", rest)
    section = rest[: nxt.start()] if nxt else rest
    para = next((p for p in re.split(r"\n\s*\n", section) if p.strip()), "")
    listed = re.findall(r"`([A-Za-z_][A-Za-z0-9_]*)`", para)
    problems: List[str] = []
    stated = int(m.group(1))
    if stated != len(tools):
        problems.append(f"README.md says {stated} MCP tools but {MCP_RS.as_posix()} exposes {len(tools)}")
    dups = sorted({t for t in listed if listed.count(t) > 1})
    if dups:
        problems.append(f"README.md lists MCP tool(s) more than once: {dups}")
    missing = [t for t in tools if t not in listed]
    if missing:
        problems.append(f"README.md does not list MCP tool(s) {missing}")
    extra = [t for t in dict.fromkeys(listed) if t not in tools]
    if extra:
        problems.append(f"README.md lists unknown MCP tool(s) {extra}")
    return problems


# --------------------------------------------------------------------------- comparison


def compare(baseline: Snapshot, current: Snapshot) -> Tuple[List[str], List[str]]:
    """Return (violations, additions)."""
    violations: List[str] = []
    additions: List[str] = []
    cur_by_wire = {c.wire: c for c in current.error_codes}
    cur_by_variant = {c.variant: c for c in current.error_codes}
    base_wires = {c.wire for c in baseline.error_codes}
    for b in baseline.error_codes:
        c = cur_by_wire.get(b.wire)
        if c is None:
            renamed = cur_by_variant.get(b.variant)
            if renamed is not None:
                violations.append(f"error code {b.variant}: wire name renamed `{b.wire}` -> `{renamed.wire}`")
            else:
                violations.append(f"error code `{b.wire}` ({b.variant}) was removed")
            continue
        if c.variant != b.variant:
            violations.append(f"error code `{b.wire}`: Rust variant renamed {b.variant} -> {c.variant}")
        if c.cli_exit_code != b.cli_exit_code:
            violations.append(f"error code `{b.wire}`: cli_exit_code changed {b.cli_exit_code} -> {c.cli_exit_code}")
    for c in current.error_codes:
        if c.wire not in base_wires and not any(v.endswith(f"-> `{c.wire}`") for v in violations):
            additions.append(f"new error code `{c.wire}` ({c.variant}, exit {c.cli_exit_code})")
    cur_tools = set(current.mcp_tools)
    base_tools = set(baseline.mcp_tools)
    for t in baseline.mcp_tools:
        if t not in cur_tools:
            violations.append(f"MCP tool `{t}` was removed or renamed")
    for t in current.mcp_tools:
        if t not in base_tools:
            additions.append(f"new MCP tool `{t}`")
    return violations, additions


def merged_baseline(baseline: Snapshot, current: Snapshot) -> Snapshot:
    """Baseline plus the current additions (append-only; existing order preserved)."""
    known = {c.wire for c in baseline.error_codes}
    codes = list(baseline.error_codes) + [c for c in current.error_codes if c.wire not in known]
    tools = list(baseline.mcp_tools) + [t for t in current.mcp_tools if t not in set(baseline.mcp_tools)]
    return Snapshot(codes, tools)


def dump(snapshot: Snapshot) -> str:
    return json.dumps(snapshot.to_json(), indent=2, ensure_ascii=False) + "\n"


def run_check(
    root: Path,
    baseline_path: Path,
    strict_additions: bool,
    update: bool,
    out=sys.stdout,
    readme_path: Optional[Path] = None,
) -> int:
    try:
        current = snapshot_from_sources(root)
        baseline = read_baseline(baseline_path)
        readme_src = readme_path.read_text(encoding="utf-8") if readme_path is not None else None
    except (LockError, OSError, json.JSONDecodeError) as e:
        print(f"stability locks: ERROR: {e}", file=out)
        return 2
    violations, additions = compare(baseline, current)
    if readme_src is not None:
        violations += check_readme_tools(readme_src, current.mcp_tools)
    gha = os.environ.get("GITHUB_ACTIONS") == "true"
    for v in violations:
        print(f"::error::stability lock violated: {v}" if gha else f"VIOLATION: {v}", file=out)
    if update and not violations:
        if additions:
            write_baseline(baseline_path, merged_baseline(baseline, current))
            print(f"baseline updated (+{len(additions)} append-only entries): {baseline_path}", file=out)
        additions = []
    for a in additions:
        msg = f"{a} is not in the stability baseline yet; run `python3 scripts/ci/verify_stability_locks.py --update-baseline` in the same PR"
        if gha:
            print(f"::{'error' if strict_additions else 'warning'}::{msg}", file=out)
        else:
            print(f"{'UNRECORDED' if strict_additions else 'NOTE'}: {msg}", file=out)
    failed = bool(violations) or (strict_additions and bool(additions))
    print(
        f"stability locks: {len(current.error_codes)} error codes, {len(current.mcp_tools)} MCP tools; "
        f"{len(violations)} violation(s), {len(additions)} unrecorded addition(s) -> {'FAILED' if failed else 'OK'}",
        file=out,
    )
    return 1 if failed else 0


# --------------------------------------------------------------------------- self-test

_ERRORS_TEMPLATE = """
/// doc comment mentioning Self::Ghost => "GHOST"
#[derive(Debug)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum PlcErrorCode {{
{variants}
}}

impl PlcErrorCode {{
    pub const ALL: [PlcErrorCode; {n}] = [
{all}
    ];

    pub fn as_str(self) -> &'static str {{
        match self {{
{wires}
        }}
    }}

    pub fn cli_exit_code(self) -> i32 {{
        match self {{
            {ones} => 1,
            _ => 2,
        }}
    }}
}}
"""

_MCP_TEMPLATE = """
#[tool_router(server_handler)]
impl Server {{
{tools}
    // #[tool(name = "commented_out")]
}}
"""


def _fixture_errors(codes: Sequence[Tuple[str, str, int]]) -> str:
    ones = [f"Self::{v}" for v, _, e in codes if e == 1] or ["Self::__Never"]
    return _ERRORS_TEMPLATE.format(
        variants="\n".join(f"    {v}," for v, _, _ in codes),
        n=len(codes),
        all="\n".join(f"        Self::{v}," for v, _, _ in codes),
        wires="\n".join(f'            Self::{v} => "{w}",' for v, w, _ in codes),
        ones=" | ".join(ones),
    )


def _fixture_mcp(tools: Sequence[str]) -> str:
    body = []
    for t in tools:
        body.append(f'    #[tool(\n        name = "{t}",\n        description = "returns {{a, b}} (see [docs]) )]"\n    )]\n    async fn f_{t}(&self) {{}}')
    return _MCP_TEMPLATE.format(tools="\n".join(body))


def self_test() -> int:
    base_codes = [("InvalidArgs", "INVALID_ARGS", 2), ("VerifyFailed", "VERIFY_FAILED", 1), ("IoError", "IO_ERROR", 2)]
    base_tools = ["plc_inspect", "plc_lint"]
    cases = [
        # (name, codes, tools, expected_exit, must_contain)
        ("unchanged", base_codes, base_tools, 0, "OK"),
        ("remove code", base_codes[:2], base_tools, 1, "`IO_ERROR` (IoError) was removed"),
        ("rename wire", [base_codes[0], base_codes[1], ("IoError", "IO_FAILURE", 2)], base_tools, 1, "wire name renamed"),
        ("change exit code", [base_codes[0], ("VerifyFailed", "VERIFY_FAILED", 2), base_codes[2]], base_tools, 1, "cli_exit_code changed 1 -> 2"),
        ("remove tool", base_codes, ["plc_inspect"], 1, "MCP tool `plc_lint` was removed"),
        ("rename tool", base_codes, ["plc_inspect", "plc_lint2"], 1, "MCP tool `plc_lint` was removed"),
        ("add compatible code + tool", base_codes + [("BudgetExceeded", "BUDGET_EXCEEDED", 2)], base_tools + ["plc_eval"], 0, "2 unrecorded addition(s) -> OK"),
    ]
    failures: List[str] = []
    saved_gha = os.environ.pop("GITHUB_ACTIONS", None)
    try:
        with tempfile.TemporaryDirectory(prefix="stability-locks-") as tmp:
            root = Path(tmp)
            (root / ERRORS_RS).parent.mkdir(parents=True)
            (root / MCP_RS).parent.mkdir(parents=True)
            baseline_path = root / "baseline.json"
            baseline_path.write_text(
                dump(Snapshot([ErrorCode(*c) for c in base_codes], list(base_tools))), encoding="utf-8"
            )
            for name, codes, tools, want, needle in cases:
                (root / ERRORS_RS).write_text(_fixture_errors(codes), encoding="utf-8")
                (root / MCP_RS).write_text(_fixture_mcp(tools), encoding="utf-8")
                buf = _Buf()
                got = run_check(root, baseline_path, strict_additions=False, update=False, out=buf)
                if got != want or needle not in buf.text:
                    failures.append(f"{name}: exit {got} (want {want}); output:\n{buf.text}")
            # strict additions turn an addition into a failure
            (root / ERRORS_RS).write_text(_fixture_errors(base_codes + [("Extra", "EXTRA", 2)]), encoding="utf-8")
            (root / MCP_RS).write_text(_fixture_mcp(base_tools), encoding="utf-8")
            buf = _Buf()
            if run_check(root, baseline_path, strict_additions=True, update=False, out=buf) != 1:
                failures.append(f"strict additions: expected failure\n{buf.text}")
            # update appends only, and then passes strictly
            buf = _Buf()
            if run_check(root, baseline_path, strict_additions=False, update=True, out=buf) != 0:
                failures.append(f"update: expected success\n{buf.text}")
            data = json.loads(baseline_path.read_text(encoding="utf-8"))
            if [c["wire"] for c in data["error_codes"]] != ["INVALID_ARGS", "VERIFY_FAILED", "IO_ERROR", "EXTRA"]:
                failures.append(f"update: baseline not appended in order: {data}")
            if run_check(root, baseline_path, strict_additions=True, update=False, out=_Buf()) != 0:
                failures.append("update: strict check should pass after update")
            # README drift is a violation; an in-sync README passes
            (root / ERRORS_RS).write_text(_fixture_errors(base_codes), encoding="utf-8")
            (root / MCP_RS).write_text(_fixture_mcp(base_tools), encoding="utf-8")
            readme = root / README_MD
            sharded = root / "sharded"
            sharded.mkdir()
            write_baseline(sharded, Snapshot([ErrorCode(*c) for c in base_codes], list(base_tools)))
            readme.write_text("## MCP 工具（2 个）\n\n`plc_inspect`、`plc_lint`\n", encoding="utf-8")
            if run_check(root, sharded, False, False, out=_Buf(), readme_path=readme) != 0:
                failures.append("readme in sync + sharded baseline: expected success")
            readme.write_text("## MCP 工具（1 个）\n\n`plc_inspect`\n", encoding="utf-8")
            buf = _Buf()
            if run_check(root, sharded, False, False, out=buf, readme_path=readme) != 1 or "README.md says 1" not in buf.text:
                failures.append(f"readme drift: expected violation\n{buf.text}")
            (sharded / "mcp_tools.json").unlink()
            if run_check(root, sharded, False, False, out=_Buf()) != 2:
                failures.append("missing baseline shard: expected exit 2")
            # inconsistent ALL is a parse error (exit 2)
            bad = _fixture_errors(base_codes).replace("        Self::IoError,\n", "", 1)
            (root / ERRORS_RS).write_text(bad, encoding="utf-8")
            if run_check(root, baseline_path, strict_additions=False, update=False, out=_Buf()) != 2:
                failures.append("inconsistent ALL: expected exit 2")
    finally:
        if saved_gha is not None:
            os.environ["GITHUB_ACTIONS"] = saved_gha
    # The real repository must parse to the documented contract sizes.
    try:
        real = snapshot_from_sources(ROOT)
        if len(real.error_codes) < 11 or len(real.mcp_tools) < 10:
            failures.append(f"real sources parsed to {len(real.error_codes)} codes / {len(real.mcp_tools)} tools")
        failures.extend(check_readme_tools((ROOT / README_MD).read_text(encoding="utf-8"), real.mcp_tools))
    except OSError as e:
        failures.append(f"real README: {e}")
    except LockError as e:
        failures.append(f"real sources: {e}")
    for f in failures:
        print(f"FAIL {f}")
    print(f"self-test: {'FAILED' if failures else 'OK'} ({len(cases) + 8} cases)")
    return 1 if failures else 0


class _Buf:
    def __init__(self) -> None:
        self.text = ""

    def write(self, s: str) -> int:
        self.text += s
        return len(s)

    def flush(self) -> None:
        pass


def main(argv: Optional[Sequence[str]] = None) -> int:
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--self-test", action="store_true")
    ap.add_argument("--print-current", action="store_true", help="print the snapshot parsed from the sources")
    ap.add_argument("--update-baseline", action="store_true", help="append new codes/tools (never removes)")
    ap.add_argument("--strict-additions", action="store_true", help="unrecorded additions fail too")
    ap.add_argument("--no-readme", action="store_true", help=f"skip the {README_MD} MCP tool-count check")
    ap.add_argument("--root", type=Path, default=ROOT)
    ap.add_argument(
        "--baseline", type=Path, default=DEFAULT_BASELINE,
        help="baseline directory (one shard per module) or a single combined JSON file",
    )
    args = ap.parse_args(argv)
    if args.self_test:
        return self_test()
    if args.print_current:
        try:
            sys.stdout.write(dump(snapshot_from_sources(args.root)))
        except LockError as e:
            print(f"stability locks: ERROR: {e}", file=sys.stderr)
            return 2
        return 0
    readme = None if args.no_readme else args.root / README_MD
    return run_check(args.root, args.baseline, args.strict_additions, args.update_baseline, readme_path=readme)


if __name__ == "__main__":
    sys.exit(main())
