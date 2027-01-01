#!/usr/bin/env python3
"""Path-filter coverage guard and classifier for .github/workflows/ci.yml.

docs/OBSERVABILITY_AND_CI_SPEC_V1.md §3.1 / §3.2 and AGENTS.md rule #8.

``ci.yml``'s ``changes`` job declares its path filters once, as the literal block of the
``PATH_FILTERS`` env var::

    PATH_FILTERS: |
      rust:
        - "crates/**"
        - "Cargo.toml"
      docs:
        - "docs/**"

Patterns are anchored at the repository root: ``**`` matches any number of path segments
(including none), ``*`` / ``?`` never cross a ``/``, so ``*.md`` only matches top-level
Markdown files.

Check mode (default) fails when

* a tracked file, a top-level directory or a ``crates/*`` directory is matched by no filter
  (a probe file inside each directory must match too, so future files are covered);
* anything under ``crates/`` (every existing crate *and* a hypothetical new crate),
  ``Cargo.toml`` or ``Cargo.lock`` does not trigger the ``rust`` filter;
* a filter is not exported by the ``changes`` job outputs, or ``rust`` is not consumed
  through ``needs.changes.outputs.rust``.

Classify mode (used by the ``changes`` job) reads the changed-file list and writes
``<filter>=true|false`` lines to ``$GITHUB_OUTPUT``. It is the single implementation of the
filters, so the checked config is exactly the config CI runs with.

Pure standard library, no third-party imports.

Usage:
  python3 scripts/ci/verify_ci_path_filters.py
  python3 scripts/ci/verify_ci_path_filters.py --self-test
  python3 scripts/ci/verify_ci_path_filters.py --classify --changed-files changed.txt --github-output "$GITHUB_OUTPUT"
  python3 scripts/ci/verify_ci_path_filters.py --classify --all --github-output "$GITHUB_OUTPUT"
"""

from __future__ import annotations

import argparse
import os
import re
import subprocess
import sys
import tempfile
from functools import lru_cache
from pathlib import Path
from typing import Dict, Iterable, List, Optional, Sequence

ROOT = Path(__file__).resolve().parents[2]
DEFAULT_WORKFLOW = Path(".github/workflows/ci.yml")
RUST_FILTER = "rust"
RUST_REQUIRED = ("Cargo.toml", "Cargo.lock", "crates/__ci_new_crate_probe__/src/lib.rs")
PROBE = "__ci_path_filter_probe__/probe.rs"
IGNORED_TOP = {".git", "target"}


class FilterError(Exception):
    pass


# --------------------------------------------------------------------------- filters


def parse_filters(workflow_text: str) -> Dict[str, List[str]]:
    lines = workflow_text.splitlines()
    start = None
    for i, line in enumerate(lines):
        if re.match(r"^\s*PATH_FILTERS:\s*\|[-+]?\s*$", line):
            start = i
            break
    if start is None:
        raise FilterError("no `PATH_FILTERS: |` block found in the workflow")
    base_indent = len(lines[start]) - len(lines[start].lstrip())
    block: List[str] = []
    for line in lines[start + 1 :]:
        if line.strip() and (len(line) - len(line.lstrip())) <= base_indent:
            break
        block.append(line)
    content = [ln for ln in block if ln.strip() and not ln.strip().startswith("#")]
    if not content:
        raise FilterError("PATH_FILTERS block is empty")
    indent = min(len(ln) - len(ln.lstrip()) for ln in content)
    filters: Dict[str, List[str]] = {}
    current: Optional[str] = None
    for ln in content:
        text = ln[indent:].rstrip()
        text = re.sub(r"\s+#.*$", "", text) if not text.lstrip().startswith(("-", '"', "'")) else text
        m = re.fullmatch(r"([A-Za-z0-9_-]+):", text)
        if m:
            current = m.group(1)
            if current in filters:
                raise FilterError(f"duplicate filter `{current}`")
            filters[current] = []
            continue
        m = re.fullmatch(r"\s+-\s+(?:\"([^\"]+)\"|'([^']+)'|([^\s#'\"]+))(?:\s+#.*)?", text)
        if m and current is not None:
            filters[current].append(next(g for g in m.groups() if g))
            continue
        raise FilterError(f"cannot parse PATH_FILTERS line: {ln.strip()!r}")
    for name, pats in filters.items():
        if not pats:
            raise FilterError(f"filter `{name}` has no patterns")
    return filters


@lru_cache(maxsize=None)
def glob_regex(pattern: str) -> "re.Pattern[str]":
    if pattern.startswith("/") or pattern.startswith("!"):
        raise FilterError(f"unsupported pattern `{pattern}` (no leading `/` or negation)")
    out = ""
    i = 0
    while i < len(pattern):
        if pattern.startswith("**/", i):
            out += r"(?:[^/]+/)*"
            i += 3
        elif pattern.startswith("**", i):
            out += r".*"
            i += 2
        elif pattern[i] == "*":
            out += r"[^/]*"
            i += 1
        elif pattern[i] == "?":
            out += r"[^/]"
            i += 1
        else:
            out += re.escape(pattern[i])
            i += 1
    return re.compile(out + r"\Z")


def matches(path: str, pattern: str) -> bool:
    return glob_regex(pattern).match(path) is not None


def matching_filters(path: str, filters: Dict[str, List[str]]) -> List[str]:
    return [name for name, pats in filters.items() if any(matches(path, p) for p in pats)]


def classify(changed: Iterable[str], filters: Dict[str, List[str]]) -> Dict[str, bool]:
    result = {name: False for name in filters}
    for path in changed:
        path = path.strip()
        if not path:
            continue
        for name in matching_filters(path, filters):
            result[name] = True
    return result


# --------------------------------------------------------------------------- coverage


def tracked_files(root: Path) -> List[str]:
    try:
        res = subprocess.run(
            ["git", "-C", str(root), "ls-files", "-z"], capture_output=True, check=True, timeout=60
        )
        files = [f for f in res.stdout.decode("utf-8", "replace").split("\0") if f]
        if files:
            return files
    except (OSError, subprocess.SubprocessError):
        pass
    out: List[str] = []
    for dirpath, dirnames, filenames in os.walk(root):
        rel = Path(dirpath).relative_to(root)
        if rel.parts and rel.parts[0] in IGNORED_TOP:
            dirnames[:] = []
            continue
        dirnames[:] = [d for d in dirnames if not (not rel.parts and d in IGNORED_TOP)]
        out.extend((rel / f).as_posix() for f in filenames)
    return sorted(out)


def check(root: Path, workflow: Path, files: Optional[List[str]] = None) -> List[str]:
    wf_path = workflow if workflow.is_absolute() else root / workflow
    try:
        text = wf_path.read_text(encoding="utf-8")
    except OSError as e:
        return [f"cannot read {workflow}: {e}"]
    try:
        filters = parse_filters(text)
    except FilterError as e:
        return [str(e)]
    problems: List[str] = []
    if RUST_FILTER not in filters:
        return [f"required filter `{RUST_FILTER}` is missing"]
    files = tracked_files(root) if files is None else files

    uncovered: Dict[str, List[str]] = {}
    for f in files:
        if not matching_filters(f, filters):
            uncovered.setdefault(f.split("/", 1)[0], []).append(f)
    for top, fs in sorted(uncovered.items()):
        sample = ", ".join(fs[:5]) + (f" (+{len(fs) - 5} more)" if len(fs) > 5 else "")
        problems.append(f"{len(fs)} tracked file(s) under `{top}` match no path filter: {sample}")

    dirs = sorted({f.split("/", 1)[0] for f in files if "/" in f} - IGNORED_TOP)
    crate_dirs = sorted({"/".join(f.split("/")[:2]) for f in files if f.startswith("crates/") and f.count("/") >= 2})
    for d in dirs:
        if not matching_filters(f"{d}/{PROBE}", filters):
            problems.append(f"top-level directory `{d}/` is not covered by any path filter (new files there would skip CI)")
    for d in crate_dirs:
        if RUST_FILTER not in matching_filters(f"{d}/{PROBE}", filters):
            problems.append(f"crate directory `{d}/` does not trigger the `{RUST_FILTER}` filter")
    for p in RUST_REQUIRED:
        if RUST_FILTER not in matching_filters(p, filters):
            problems.append(f"`{p}` does not trigger the `{RUST_FILTER}` filter")

    for name in filters:
        if not re.search(rf"^\s+{re.escape(name)}:\s*\$\{{\{{\s*steps\.[\w-]+\.outputs\.{re.escape(name)}\s*\}}\}}", text, re.M):
            problems.append(f"filter `{name}` is not exported by the `changes` job outputs")
    if f"needs.changes.outputs.{RUST_FILTER}" not in text:
        problems.append(f"no job consumes `needs.changes.outputs.{RUST_FILTER}`")
    return problems


# --------------------------------------------------------------------------- self-test

_WF = """name: CI
jobs:
  changes:
    outputs:
{outputs}
    steps:
      - id: filter
        env:
          PATH_FILTERS: |
{filters}
        run: python3 scripts/ci/verify_ci_path_filters.py --classify
  rust-tests:
    if: needs.changes.outputs.rust == 'true'
"""


def _wf(filters: Dict[str, List[str]]) -> str:
    fl = []
    for name, pats in filters.items():
        fl.append(f"            {name}:")
        fl.extend(f'              - "{p}"' for p in pats)
    outs = "\n".join(f"      {n}: ${{{{ steps.filter.outputs.{n} }}}}" for n in filters)
    return _WF.format(outputs=outs, filters="\n".join(fl))


def self_test() -> int:
    files = [
        "Cargo.toml",
        "Cargo.lock",
        "README.md",
        "crates/plc-ir/src/lib.rs",
        "crates/plc-cli/src/main.rs",
        "docs/SPEC.md",
        "scripts/ci/x.py",
        ".github/workflows/ci.yml",
    ]
    good = {
        "rust": ["crates/**", "Cargo.toml", "Cargo.lock"],
        "docs": ["docs/**", "*.md"],
        "tooling": ["scripts/**", ".github/**"],
    }
    failures: List[str] = []

    def run(name: str, filters: Dict[str, List[str]], want_ok: bool, needle: str = "", text: Optional[str] = None, fs=None) -> None:
        with tempfile.TemporaryDirectory(prefix="path-filters-") as tmp:
            root = Path(tmp)
            wf = root / DEFAULT_WORKFLOW
            wf.parent.mkdir(parents=True)
            wf.write_text(text if text is not None else _wf(filters), encoding="utf-8")
            problems = check(root, DEFAULT_WORKFLOW, files=list(fs if fs is not None else files))
        ok = not problems
        if ok != want_ok or (needle and not any(needle in p for p in problems)):
            failures.append(f"{name}: ok={ok} (want {want_ok}) problems={problems}")

    run("complete filters pass", good, True)
    run("missing top-level dir fails", {**good, "tooling": [".github/**"]}, False, "`scripts`")
    run("new crate only listed per-crate fails", {**good, "rust": ["crates/plc-ir/**", "crates/plc-cli/**", "Cargo.toml", "Cargo.lock"]}, False, "crates/__ci_new_crate_probe__")
    run(
        "new crate dir not in rust filter fails",
        {"rust": ["crates/plc-ir/**", "Cargo.toml", "Cargo.lock"], "other": ["crates/**"], "docs": good["docs"], "tooling": good["tooling"]},
        False,
        "crates/plc-cli/",
    )
    run("Cargo.lock outside rust fails", {**good, "rust": ["crates/**", "Cargo.toml"], "lock": ["Cargo.lock"]}, False, "`Cargo.lock`")
    run("untracked top-level file fails", good, False, "LICENSE", fs=files + ["LICENSE"])
    run("single star leaves future nested files uncovered", {**good, "docs": ["docs/*", "*.md"]}, False, "top-level directory `docs/`")
    run("single star misses nested tracked file", {**good, "docs": ["docs/*", "*.md"]}, False, "docs/a/b.md", fs=files + ["docs/a/b.md"])
    no_out = _wf(good).replace("      docs: ${{ steps.filter.outputs.docs }}\n", "")
    run("unexported filter fails", good, False, "`docs` is not exported", text=no_out)
    run("missing PATH_FILTERS fails", good, False, "no `PATH_FILTERS", text="name: CI\n")

    got = classify(["docs/SPEC.md", "README.md"], good)
    if got != {"rust": False, "docs": True, "tooling": False}:
        failures.append(f"classify docs-only: {got}")
    got = classify(["crates/plc-new/src/lib.rs"], good)
    if not got["rust"]:
        failures.append(f"classify new crate: {got}")
    for path, pat, want in [
        ("a/b/c.rs", "a/**", True),
        ("a", "a/**", False),
        ("x.md", "**/*.md", True),
        ("d/e/x.md", "**/*.md", True),
        ("d/x.md", "*.md", False),
        (".github/workflows/ci.yml", ".github/workflows/ci.yml", True),
        ("Cargo.toml", "Cargo.tom?", True),
    ]:
        if matches(path, pat) != want:
            failures.append(f"glob {pat!r} vs {path!r}: want {want}")

    # The real ci.yml must pass.
    real = check(ROOT, DEFAULT_WORKFLOW)
    if real:
        failures.append(f"real ci.yml: {real}")
    for f in failures:
        print(f"FAIL {f}")
    print(f"self-test: {'FAILED' if failures else 'OK'}")
    return 1 if failures else 0


def main(argv: Optional[Sequence[str]] = None) -> int:
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--self-test", action="store_true")
    ap.add_argument("--root", type=Path, default=ROOT)
    ap.add_argument("--workflow", type=Path, default=DEFAULT_WORKFLOW)
    ap.add_argument("--classify", action="store_true", help="classify changed files instead of checking coverage")
    ap.add_argument("--changed-files", default="-", help="file with one changed path per line (`-` = stdin)")
    ap.add_argument("--all", action="store_true", help="classify: mark every filter as changed")
    ap.add_argument("--github-output", default=None, help="classify: append name=value lines to this file")
    args = ap.parse_args(argv)
    if args.self_test:
        return self_test()
    if args.classify:
        wf = args.workflow if args.workflow.is_absolute() else args.root / args.workflow
        try:
            filters = parse_filters(wf.read_text(encoding="utf-8"))
        except (OSError, FilterError) as e:
            print(f"path filters: ERROR: {e}", file=sys.stderr)
            return 2
        if args.all:
            result = {name: True for name in filters}
        else:
            src = sys.stdin.read() if args.changed_files == "-" else Path(args.changed_files).read_text(encoding="utf-8")
            result = classify(src.splitlines(), filters)
        lines = [f"{k}={'true' if v else 'false'}" for k, v in result.items()]
        for ln in lines:
            print(ln)
        if args.github_output:
            with open(args.github_output, "a", encoding="utf-8") as fh:
                fh.write("\n".join(lines) + "\n")
        return 0
    problems = check(args.root, args.workflow)
    gha = os.environ.get("GITHUB_ACTIONS") == "true"
    for p in problems:
        print(f"::error::{p}" if gha else f"PROBLEM: {p}")
    print(f"path filters: {len(problems)} problem(s) -> {'FAILED' if problems else 'OK'}")
    return 1 if problems else 0


if __name__ == "__main__":
    sys.exit(main())
