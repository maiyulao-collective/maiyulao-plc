#!/usr/bin/env python3
"""M13b 五级自动化门禁驱动（黄金手册 ``docs/ARCHITECTURE_SPEC_V1.md`` §8.2）。

纯标准库脚本：驱动已构建的 ``maiyulao-plc`` CLI 二进制（以及探测到的
``ironplcc`` / ``ironplcvm``）跑 ``tests/fixtures`` 与 ``corpus/data``（由
``fetch_corpus.py --download`` 生成，按 ``LOCK.json`` 索引）里的真实语料，输出
**确定性** JSON 报告（``sort_keys``、无时间戳、无耗时、无绝对路径）。

五级门禁与诚实口径：

- **L1 导入不崩**（硬门禁）：``maiyulao-plc inspect <file>``。退出码 0 = ``imported``；
  退出码 2 且无 panic = ``rejected``（结构化错误，照样算过）；panic（exit 101 /
  ``panicked at``）、超时、OOM（``memory allocation of`` / RLIMIT_AS 触发的信号）、
  其他信号或退出码一律 ``fail``。
- **L2 账本守恒**：CLI 输出里出现 ``LossyLedger`` 字段
  （``exact_preserved`` / ``unknown_bagged`` / ``degraded_or_dropped`` /
  ``source_items_total``）时校验
  ``exact_preserved + unknown_bagged + len(degraded_or_dropped) == source_items_total``；
  当前 CLI 不输出账本时如实 ``unsupported_by_cli``，绝不伪造 ``pass``。
- **L3 XML 往返**：仅对 ``.xml`` 源：``convert --to plcopen`` 得到 XML′，再 ``inspect`` 两边，
  比对 POU 投影（名称/种类/语言/变量数/``canonical_text``）与全局变量数。CLI 尚未暴露
  ``semantic_fingerprint()``，报告里 ``method`` 如实写 ``inspect_projection``。
- **L4 IronPLC 真编译执行**：ST 源直接编译，其他已导入工程先 ``export-st``；
  ``ironplcc compile <st> --output <iplc>``，再（若存在）``ironplcvm run <iplc> --scans N``。
  探测不到 ``ironplcc`` 时 ``available: false`` + ``status: unavailable``；只有编译器没有 VM 时
  ``status: compiled_vm_unavailable``，不冒充跑过。
- **L5 反编译回放**（M12b）：对 L1 已导入的工程跑 ``maiyulao-plc decompile <file> -o code.js``，
  记下 ``meta.semantic_fingerprint`` 与 ``loss_report``。先用 ``maiyulao-plc eval`` 探测一次 CLI 是否带
  ``js-vm``：不带时（``eval`` 退出 2 且报 ``TOOL_UNAVAILABLE``）只如实报
  ``status: decompiled_no_js_vm``（``replayed: false``），绝不 PASS；带 ``js-vm`` 时跑完整往返
  ``decompile → eval code.js → 比对 projects[0].semantic_fingerprint``，一致 ``pass``，
  不一致 / 反编译或回放出错为 ``fail``。

退出码：

- ``0``：硬门禁（L1）全部通过；``--strict`` 时 L2/L3/L4/L5 亦无 ``fail``。
- ``1``：存在硬门禁失败（或 ``--strict`` 下存在 L2/L3/L4/L5 失败）。
- ``2``：参数 / 环境错误（CLI 二进制不存在或不可执行、输出路径不可写等）。

用法::

    cargo build --release --bin maiyulao-plc
    python3 corpus/run_gates.py --cli target/release/maiyulao-plc --out corpus-gates-report.json
    python3 corpus/run_gates.py --corpus-dir corpus/data --no-fixtures --strict
"""

from __future__ import annotations

import argparse
import json
import os
import re
import shutil
import signal
import subprocess
import sys
import tempfile
from dataclasses import dataclass, field
from pathlib import Path
from typing import Any, Callable, Dict, Iterable, List, Optional, Sequence, Tuple

CORPUS_DIR = Path(__file__).resolve().parent
REPO_ROOT = CORPUS_DIR.parent
DEFAULT_CLI = REPO_ROOT / "target" / "release" / "maiyulao-plc"
DEFAULT_FIXTURES = REPO_ROOT / "tests" / "fixtures"
DEFAULT_CORPUS = CORPUS_DIR / "data"

REPORT_SCHEMA_VERSION = 1
REPORT_KIND = "maiyulao-plc-corpus-gates"
SPEC_REF = "docs/ARCHITECTURE_SPEC_V1.md §8.2 / §8.3 M13b"
GATES = ("L1", "L2", "L3", "L4", "L5")

EXIT_OK = 0
EXIT_GATE_FAILED = 1
EXIT_USAGE = 2

DEFAULT_TIMEOUT_S = 60.0
DEFAULT_MAX_MEMORY_MB = 2048
DEFAULT_SCANS = 1
DETAIL_MAX_CHARS = 600
MAX_DIFF_ITEMS = 20

# 后缀 -> 报告里的 format 标签。None = 不参与（跳过并计数）。
IMPORT_SUFFIXES: Dict[str, str] = {
    ".xml": "xml",
    ".st": "st",
    ".iec": "st",
    ".txt": "st-text-export",  # OSCAT_BASIC_335.TXT：CODESYS 文本导出（ISO-8859-1）
    ".l5x": "l5x",
    ".tcpou": "twincat-xml",
    ".tcgvl": "twincat-xml",
    ".tcdut": "twincat-xml",
    ".json": "ir-json",
}
# 这些不是 PLC 工程：场景脚本、锁文件等。
EXCLUDED_NAME_SUFFIXES = (".scenario.json",)
EXCLUDED_NAMES = frozenset({"LOCK.json"})
ST_FORMATS = frozenset({"st", "st-text-export"})

# ironplcc: "Source does not contain a PROGRAM declaration"
NO_PROGRAM_CODE = "P4020"

LEDGER_KEYS = ("exact_preserved", "unknown_bagged", "degraded_or_dropped", "source_items_total")

L5_METHOD = "decompile_eval_fingerprint"
L5_PROBE_SCRIPT = "return 1;\n"
TOOL_UNAVAILABLE = "TOOL_UNAVAILABLE"


# ---------------------------------------------------------------------------
# 进程执行（超时 / 内存上限 / 进程组清理）
# ---------------------------------------------------------------------------


@dataclass
class ProcResult:
    started: bool
    returncode: Optional[int]
    stdout: str
    stderr: str
    timed_out: bool = False
    error: Optional[str] = None


Runner = Callable[[Sequence[str], float], ProcResult]


def _limit_memory(max_memory_mb: int) -> Optional[Callable[[], None]]:
    if max_memory_mb <= 0:
        return None
    try:
        import resource  # POSIX only
    except ImportError:  # pragma: no cover - Windows
        return None
    limit = int(max_memory_mb) * 1024 * 1024

    def _apply() -> None:
        try:
            resource.setrlimit(resource.RLIMIT_AS, (limit, limit))
        except (ValueError, OSError):
            pass

    return _apply


def make_runner(max_memory_mb: int, cwd: Optional[Path] = None) -> Runner:
    """返回一个带超时与地址空间上限的子进程执行器；超时整组 SIGKILL。"""
    preexec = _limit_memory(max_memory_mb)
    env = dict(os.environ)
    env["RUST_BACKTRACE"] = "0"  # 输出确定，不夹带回溯地址
    env["NO_COLOR"] = "1"  # ironplcc 诊断默认带 ANSI 颜色
    env["CLICOLOR"] = "0"
    env.setdefault("LC_ALL", "C.UTF-8")

    def _run(argv: Sequence[str], timeout: float) -> ProcResult:
        try:
            proc = subprocess.Popen(
                list(argv),
                stdout=subprocess.PIPE,
                stderr=subprocess.PIPE,
                stdin=subprocess.DEVNULL,
                cwd=str(cwd) if cwd else None,
                env=env,
                start_new_session=True,
                preexec_fn=preexec,
            )
        except OSError as exc:
            return ProcResult(False, None, "", "", error=f"{type(exc).__name__}: {exc.strerror or exc}")
        try:
            out, err = proc.communicate(timeout=timeout)
            timed_out = False
        except subprocess.TimeoutExpired:
            try:
                os.killpg(proc.pid, signal.SIGKILL)
            except (ProcessLookupError, PermissionError):
                proc.kill()
            out, err = proc.communicate()
            timed_out = True
        return ProcResult(
            True,
            proc.returncode,
            out.decode("utf-8", "replace"),
            err.decode("utf-8", "replace"),
            timed_out=timed_out,
        )

    return _run


# ---------------------------------------------------------------------------
# 工具探测
# ---------------------------------------------------------------------------


def _which(explicit: Optional[str], env_var: str, name: str) -> Optional[Path]:
    cand = explicit or os.environ.get(env_var)
    if cand:
        p = Path(cand)
        return p if p.is_file() and os.access(p, os.X_OK) else None
    found = shutil.which(name)
    return Path(found) if found else None


def _first_line(text: str) -> str:
    for line in text.splitlines():
        if line.strip():
            return line.strip()[:200]
    return ""


def probe_tool(path: Optional[Path], version_argv: Sequence[str], runner: Runner, timeout: float) -> Dict[str, Any]:
    if path is None:
        return {"available": False, "name": None, "version": None}
    res = runner([str(path), *version_argv], timeout)
    version = _first_line(res.stdout) or _first_line(res.stderr) if res.started and res.returncode == 0 else None
    return {"available": bool(res.started), "name": path.name, "version": version}


# ---------------------------------------------------------------------------
# 输入枚举
# ---------------------------------------------------------------------------


@dataclass(frozen=True)
class Input:
    id: str  # "<root-label>/<posix relpath>"，报告里唯一标识
    path: Path
    format: str


def classify(path: Path) -> Optional[str]:
    name = path.name
    if name in EXCLUDED_NAMES or any(name.endswith(s) for s in EXCLUDED_NAME_SUFFIXES):
        return None
    return IMPORT_SUFFIXES.get(path.suffix.lower())


def _walk_files(root: Path) -> Iterable[Path]:
    for dirpath, dirnames, filenames in os.walk(root, followlinks=False):
        dirnames[:] = sorted(d for d in dirnames if not d.startswith("."))
        for f in sorted(filenames):
            p = Path(dirpath) / f
            if p.is_file() and not p.is_symlink():
                yield p


def _lock_candidates(data_dir: Path, lock: Dict[str, Any]) -> List[Path]:
    """以 LOCK.json 为索引枚举：每个产物文件本身 + 其解包目录下全部文件。"""
    out: List[Path] = []
    base = data_dir.resolve()
    for key in sorted(lock.get("artifacts", {})):
        entry = lock["artifacts"][key] or {}
        targets = [base / key]
        extracted = entry.get("extracted") or {}
        if isinstance(extracted, dict) and extracted.get("dir"):
            targets.append(base / extracted["dir"])
        for t in targets:
            t = t.resolve()
            if os.path.commonpath([str(base), str(t)]) != str(base):
                continue  # 防越界
            if t.is_file():
                out.append(t)
            elif t.is_dir():
                out.extend(_walk_files(t))
    return out


def collect_inputs(
    roots: Sequence[Tuple[str, Path]], max_files: int = 0
) -> Tuple[List[Input], Dict[str, Any]]:
    """返回 (排序后的输入, 根目录元信息)。缺失目录如实 present:false，不报错。"""
    inputs: Dict[str, Input] = {}
    meta_roots: List[Dict[str, Any]] = []
    skipped: Dict[str, int] = {}
    for label, root in roots:
        info: Dict[str, Any] = {"label": label, "present": root.is_dir()}
        if not root.is_dir():
            info["reason"] = "目录不存在（未下载语料或未提供 fixtures），该根跳过"
            meta_roots.append(info)
            continue
        lock_path = root / "LOCK.json"
        files: List[Path]
        if lock_path.is_file():
            try:
                lock = json.loads(lock_path.read_text(encoding="utf-8"))
            except (OSError, ValueError):
                lock = {}
            info["indexed_by"] = "LOCK.json"
            files = _lock_candidates(root, lock)
        else:
            info["indexed_by"] = "walk"
            files = list(_walk_files(root))
        count = 0
        base = root.resolve()
        for p in files:
            rel = p.resolve().relative_to(base).as_posix()
            fmt = classify(p)
            if fmt is None:
                suffix = p.suffix.lower() or "<none>"
                skipped[suffix] = skipped.get(suffix, 0) + 1
                continue
            iid = f"{label}/{rel}"
            if iid not in inputs:
                inputs[iid] = Input(iid, p, fmt)
                count += 1
        info["files"] = count
        meta_roots.append(info)
    ordered = [inputs[k] for k in sorted(inputs)]
    truncated = False
    if max_files and len(ordered) > max_files:
        ordered = ordered[:max_files]
        truncated = True
    meta = {
        "roots": meta_roots,
        "files_selected": len(ordered),
        "truncated_by_max_files": truncated,
        "skipped_unsupported_by_suffix": dict(sorted(skipped.items())),
    }
    return ordered, meta


# ---------------------------------------------------------------------------
# 输出清洗（确定性）
# ---------------------------------------------------------------------------


ANSI_RE = re.compile(r"\x1b\[[0-9;?]*[ -/]*[@-~]")


class Scrubber:
    """把绝对路径替换成稳定占位符，保证报告跨机器/跨进程逐字节一致。"""

    def __init__(self) -> None:
        self._subs: List[Tuple[str, str]] = []

    def add(self, path: Path, placeholder: str) -> None:
        for s in {str(path), str(path.resolve())}:
            if s and s != "/":
                self._subs.append((s, placeholder))
        self._subs.sort(key=lambda kv: -len(kv[0]))

    def __call__(self, text: str, limit: int = DETAIL_MAX_CHARS) -> str:
        text = ANSI_RE.sub("", text)
        for old, new in self._subs:
            text = text.replace(old, new)
        text = text.strip()
        if len(text) > limit:
            text = text[:limit] + f"…(+{len(text) - limit} chars)"
        return text


# ---------------------------------------------------------------------------
# 各级门禁
# ---------------------------------------------------------------------------


def classify_crash(res: ProcResult) -> Optional[str]:
    """None = 进程正常结束（0 或结构化错误）；否则返回崩溃类别。"""
    if not res.started:
        return "spawn_error"
    if res.timed_out:
        return "timeout"
    err = res.stderr
    if "memory allocation of" in err or "out of memory" in err.lower():
        return "oom"
    if res.returncode == 101 or "panicked at" in err:
        return "panic"
    if res.returncode is not None and res.returncode < 0:
        return "signal"
    if res.returncode not in (0, 1, 2):
        return "unexpected_exit"
    return None


def gate_l1(cli: Path, inp: Input, runner: Runner, timeout: float, scrub: Scrubber) -> Tuple[Dict[str, Any], Optional[Any]]:
    res = runner([str(cli), "inspect", str(inp.path)], timeout)
    crash = classify_crash(res)
    out: Dict[str, Any] = {"exit_code": res.returncode}
    if crash:
        out.update(status="fail", outcome=crash, detail=scrub(res.stderr or (res.error or "")))
        if res.timed_out:
            out["timeout_s"] = timeout
        return out, None
    if res.returncode == 0:
        try:
            summary = json.loads(res.stdout)
        except ValueError:
            out.update(status="fail", outcome="invalid_json", detail=scrub(res.stdout))
            return out, None
        out.update(status="pass", outcome="imported")
        if isinstance(summary, dict):
            out["pou_count"] = summary.get("pou_count")
            out["warning_count"] = summary.get("warning_count")
        return out, summary
    # 退出码 1/2：结构化拒收（解析失败 / LossyRefused / BudgetExceeded），不是崩溃。
    out.update(status="pass", outcome="rejected", detail=scrub(res.stderr))
    return out, None


def find_ledgers(obj: Any, path: str = "$") -> List[Tuple[str, Dict[str, Any]]]:
    found: List[Tuple[str, Dict[str, Any]]] = []
    if isinstance(obj, dict):
        if all(k in obj for k in LEDGER_KEYS):
            found.append((path, obj))
        for k in sorted(obj):
            found.extend(find_ledgers(obj[k], f"{path}.{k}"))
    elif isinstance(obj, list):
        for i, v in enumerate(obj):
            found.extend(find_ledgers(v, f"{path}[{i}]"))
    return found


def check_ledger(ledger: Dict[str, Any]) -> Tuple[bool, Dict[str, Any]]:
    dd = ledger.get("degraded_or_dropped")
    dropped = len(dd) if isinstance(dd, list) else dd
    vals = {
        "exact_preserved": ledger.get("exact_preserved"),
        "unknown_bagged": ledger.get("unknown_bagged"),
        "degraded_or_dropped": dropped,
        "source_items_total": ledger.get("source_items_total"),
    }
    if not all(isinstance(v, int) and not isinstance(v, bool) and v >= 0 for v in vals.values()):
        return False, {**vals, "error": "账本字段非非负整数"}
    ok = vals["exact_preserved"] + vals["unknown_bagged"] + vals["degraded_or_dropped"] == vals["source_items_total"]
    return ok, vals


def gate_l2(summary: Optional[Any], l1: Dict[str, Any]) -> Dict[str, Any]:
    if l1.get("outcome") != "imported":
        return {"status": "skipped", "reason": "L1 未成功导入"}
    ledgers = find_ledgers(summary)
    if not ledgers:
        return {
            "status": "unsupported_by_cli",
            "reason": "maiyulao-plc inspect 输出不含 LossyLedger 字段；账本守恒暂由 plc-ir proptest 覆盖",
        }
    checks = []
    ok_all = True
    for p, led in ledgers:
        ok, vals = check_ledger(led)
        ok_all &= ok
        checks.append({"path": p, "conserved": ok, **vals})
    return {"status": "pass" if ok_all else "fail", "ledgers": checks}


def pou_projection(summary: Any) -> Dict[str, Any]:
    if not isinstance(summary, dict):
        return {"global_tag_count": None, "pous": []}
    pous = []
    for p in summary.get("pous") or []:
        if isinstance(p, dict):
            pous.append(
                {
                    "name": p.get("name"),
                    "kind": p.get("kind"),
                    "language": p.get("language"),
                    "var_count": p.get("var_count"),
                    "canonical_text": p.get("canonical_text"),
                }
            )
    pous.sort(key=lambda d: json.dumps(d, sort_keys=True, ensure_ascii=False))
    return {"global_tag_count": summary.get("global_tag_count"), "pous": pous}


def diff_projection(a: Dict[str, Any], b: Dict[str, Any]) -> List[str]:
    diffs: List[str] = []
    if a["global_tag_count"] != b["global_tag_count"]:
        diffs.append(f"global_tag_count {a['global_tag_count']} -> {b['global_tag_count']}")
    by_a = {p["name"]: p for p in a["pous"]}
    by_b = {p["name"]: p for p in b["pous"]}
    for name in sorted(set(by_a) | set(by_b), key=lambda n: str(n)):
        pa, pb = by_a.get(name), by_b.get(name)
        if pa is None:
            diffs.append(f"pou {name}: added")
        elif pb is None:
            diffs.append(f"pou {name}: dropped")
        else:
            for k in ("kind", "language", "var_count", "canonical_text"):
                if pa[k] != pb[k]:
                    diffs.append(f"pou {name}: {k} differs")
    return diffs


def gate_l3(
    cli: Path, inp: Input, summary: Optional[Any], l1: Dict[str, Any], runner: Runner, timeout: float, work: Path, scrub: Scrubber
) -> Dict[str, Any]:
    base = {"method": "inspect_projection", "fingerprint_available": False}
    if inp.path.suffix.lower() != ".xml":
        return {**base, "status": "skipped", "reason": "非 XML 源"}
    if l1.get("outcome") != "imported":
        return {**base, "status": "skipped", "reason": "L1 未成功导入"}
    rt = work / "roundtrip.xml"
    conv = runner([str(cli), "convert", str(inp.path), "-o", str(rt), "--to", "plcopen"], timeout)
    crash = classify_crash(conv)
    if crash or conv.returncode != 0 or not rt.is_file():
        return {
            **base,
            "status": "fail",
            "stage": "export_xml",
            "outcome": crash or "export_error",
            "exit_code": conv.returncode,
            "detail": scrub(conv.stderr or conv.error or ""),
        }
    back = runner([str(cli), "inspect", str(rt)], timeout)
    crash = classify_crash(back)
    if crash or back.returncode != 0:
        return {
            **base,
            "status": "fail",
            "stage": "reimport_xml",
            "outcome": crash or "reimport_error",
            "exit_code": back.returncode,
            "detail": scrub(back.stderr or back.error or ""),
        }
    try:
        summary2 = json.loads(back.stdout)
    except ValueError:
        return {**base, "status": "fail", "stage": "reimport_xml", "outcome": "invalid_json"}
    diffs = diff_projection(pou_projection(summary), pou_projection(summary2))
    out = {**base, "status": "pass" if not diffs else "fail", "pou_count": len(pou_projection(summary2)["pous"])}
    if diffs:
        out["outcome"] = "mismatch"
        out["diffs"] = diffs[:MAX_DIFF_ITEMS]
        out["diff_count"] = len(diffs)
    return out


@dataclass
class IronPlc:
    ironplcc: Optional[Path]
    ironplcvm: Optional[Path]
    profile: Optional[str] = None
    scans: int = DEFAULT_SCANS
    extra_args: List[str] = field(default_factory=list)


def stage_st_source(path: Path, work: Path) -> Tuple[Path, Optional[str]]:
    """ironplcc 按后缀识别文件（`.TXT` 报 P6007）且只收 UTF-8：必要时暂存为 `.st` 副本。

    返回 (供编译的路径, 暂存说明)。原文件永不修改；转码如实写进报告。
    """
    raw = path.read_bytes()
    try:
        raw.decode("utf-8")
        is_utf8 = True
    except UnicodeDecodeError:
        is_utf8 = False
    if path.suffix.lower() == ".st" and is_utf8:
        return path, None
    staged = work / "source.st"
    if is_utf8:
        staged.write_bytes(raw)
        return staged, "copied_to_st_suffix"
    # 非 UTF-8 的脏语料（OSCAT rel335 为 ISO-8859-1）：latin-1 必然可解，逐字节无损映射。
    staged.write_text(raw.decode("latin-1"), encoding="utf-8")
    return staged, "transcoded_iso-8859-1_to_utf-8"


def gate_l4(
    cli: Path, inp: Input, l1: Dict[str, Any], iron: IronPlc, runner: Runner, timeout: float, work: Path, scrub: Scrubber
) -> Dict[str, Any]:
    if iron.ironplcc is None:
        return {
            "available": False,
            "status": "unavailable",
            "reason": "未探测到 ironplcc（PATH / IRONPLCC_BIN / --ironplcc），未编译任何东西",
        }
    out: Dict[str, Any] = {"available": True, "vm_available": iron.ironplcvm is not None}
    if inp.format in ST_FORMATS:
        st, note = stage_st_source(inp.path, work)
        out["st_source"] = "original"
        if note:
            out["st_staging"] = note
    elif l1.get("outcome") == "imported":
        st = work / "export.st"
        exp = runner([str(cli), "export-st", str(inp.path), "-o", str(st)], timeout)
        crash = classify_crash(exp)
        if crash or exp.returncode != 0 or not st.is_file():
            out.update(
                status="fail",
                stage="export_st",
                outcome=crash or "export_error",
                exit_code=exp.returncode,
                detail=scrub(exp.stderr or exp.error or ""),
            )
            return out
        out["st_source"] = "maiyulao-plc export-st"
    else:
        out.update(status="skipped", reason="非 ST 源且 L1 未成功导入")
        return out

    iplc = work / "out.iplc"
    argv = [str(iron.ironplcc), "compile", str(st), "--output", str(iplc)]
    if iron.profile:
        argv += ["--profile", iron.profile]
    argv += iron.extra_args
    cc = runner(argv, timeout)
    out["compile_exit_code"] = cc.returncode
    if cc.timed_out:
        out.update(status="fail", stage="compile", outcome="timeout", timeout_s=timeout)
        return out
    if not cc.started or cc.returncode != 0 or not iplc.is_file():
        diag = cc.stderr or cc.stdout or cc.error or ""
        if cc.started and NO_PROGRAM_CODE in diag:
            # 纯库源（OSCAT、GVL/DUT）没有 PROGRAM，无法产出可执行容器：
            # 退回真实 `ironplcc check` 做语法/语义检查，如实标注没有执行。
            chk_argv = [str(iron.ironplcc), "check", str(st)]
            if iron.profile:
                chk_argv += ["--profile", iron.profile]
            chk = runner(chk_argv + iron.extra_args, timeout)
            out.update(stage="check", compiled=False, ran=None, check_exit_code=chk.returncode)
            if chk.timed_out:
                out.update(status="fail", outcome="timeout", timeout_s=timeout)
            elif chk.started and chk.returncode == 0:
                out.update(status="checked_no_program", reason=f"源不含 PROGRAM（{NO_PROGRAM_CODE}），只做了 ironplcc check，未执行")
            else:
                out.update(status="fail", outcome="check_error", detail=scrub(chk.stderr or chk.stdout or chk.error or ""))
            return out
        out.update(status="fail", stage="compile", outcome="compile_error", detail=scrub(diag))
        return out
    out["compiled"] = True
    if iron.ironplcvm is None:
        out.update(status="compiled_vm_unavailable", ran=None, reason="未探测到 ironplcvm，只编译未执行")
        return out
    vm = runner([str(iron.ironplcvm), "run", str(iplc), "--scans", str(max(1, iron.scans))], timeout)
    out["run_exit_code"] = vm.returncode
    if vm.timed_out:
        out.update(status="fail", stage="run", outcome="timeout", ran=False, timeout_s=timeout)
    elif vm.started and vm.returncode == 0:
        out.update(status="pass", ran=True, scans=max(1, iron.scans))
    else:
        out.update(status="fail", stage="run", outcome="runtime_error", ran=False, detail=scrub(vm.stderr or vm.stdout or vm.error or ""))
    return out


# ---------------------------------------------------------------------------
# 汇总 / 报告
# ---------------------------------------------------------------------------


def probe_js_vm(cli: Path, runner: Runner, timeout: float, work: Path, scrub: Scrubber) -> Dict[str, Any]:
    """CLI 是否带 ``js-vm``：跑一次 ``eval``，按退出码与 ``TOOL_UNAVAILABLE`` 如实判定。"""
    script = work / "l5-probe.js"
    script.write_text(L5_PROBE_SCRIPT, encoding="utf-8")
    res = runner([str(cli), "eval", str(script)], timeout)
    crash = classify_crash(res)
    if crash:
        return {"js_vm": False, "probe": crash, "detail": scrub(res.stderr or res.error or "")}
    if res.returncode == 0:
        return {"js_vm": True, "probe": "eval_ok"}
    if TOOL_UNAVAILABLE in res.stderr:
        return {"js_vm": False, "probe": "tool_unavailable"}
    return {"js_vm": False, "probe": "eval_error", "exit_code": res.returncode, "detail": scrub(res.stderr)}


def gate_l5(
    cli: Path, inp: Input, l1: Dict[str, Any], js_vm: bool, runner: Runner, timeout: float, work: Path, scrub: Scrubber
) -> Dict[str, Any]:
    base: Dict[str, Any] = {"method": L5_METHOD, "js_vm": js_vm}
    if l1.get("outcome") != "imported":
        return {**base, "status": "skipped", "reason": "L1 未成功导入"}
    code_path = work / "decompiled.js"
    dec = runner([str(cli), "decompile", str(inp.path), "-o", str(code_path)], timeout)
    crash = classify_crash(dec)
    if crash or dec.returncode != 0:
        out = {**base, "status": "fail", "stage": "decompile", "outcome": crash or "decompile_error",
               "exit_code": dec.returncode, "detail": scrub(dec.stderr or dec.error or "")}
        if dec.timed_out:
            out["timeout_s"] = timeout
        return out
    try:
        report = json.loads(dec.stdout)
        expected = report["meta"]["semantic_fingerprint"]
        loss = report["loss_report"]
        exact = bool(loss["fingerprint_exact"])
        unsupported = len(loss.get("unsupported") or [])
    except (ValueError, KeyError, TypeError):
        return {**base, "status": "fail", "stage": "decompile", "outcome": "invalid_json", "detail": scrub(dec.stdout)}
    if not code_path.is_file():
        return {**base, "status": "fail", "stage": "decompile", "outcome": "code_not_written"}
    base.update(
        fingerprint=expected,
        fingerprint_exact_claimed=exact,
        unsupported_count=unsupported,
        code_bytes=code_path.stat().st_size,
    )
    if not js_vm:
        return {**base, "status": "decompiled_no_js_vm", "replayed": False,
                "reason": "CLI 未带 js-vm feature：只验证了 decompile，未回放 code，不计 PASS"}
    ev = runner([str(cli), "eval", str(code_path)], timeout)
    crash = classify_crash(ev)
    if crash or ev.returncode != 0:
        out = {**base, "status": "fail", "stage": "eval", "replayed": False, "outcome": crash or "eval_error",
               "exit_code": ev.returncode, "detail": scrub(ev.stderr or ev.error or "")}
        if ev.timed_out:
            out["timeout_s"] = timeout
        return out
    try:
        projects = json.loads(ev.stdout)["projects"]
        got = projects[0].get("semantic_fingerprint") if projects else None
        freeze_error = projects[0].get("freeze_error") if projects else "eval built no project"
    except (ValueError, KeyError, TypeError, AttributeError, IndexError):
        return {**base, "status": "fail", "stage": "eval", "replayed": True, "outcome": "invalid_json", "detail": scrub(ev.stdout)}
    out = {**base, "replayed": True, "replayed_fingerprint": got}
    if got == expected:
        out["status"] = "pass"
        return out
    out.update(status="fail", stage="compare", outcome="fingerprint_mismatch")
    if freeze_error:
        out["detail"] = scrub(str(freeze_error))
    return out


def summarize(files: List[Dict[str, Any]]) -> Dict[str, Dict[str, int]]:
    summary: Dict[str, Dict[str, int]] = {}
    for g in GATES:
        counts: Dict[str, int] = {}
        for f in files:
            st = f[g]["status"]
            counts[st] = counts.get(st, 0) + 1
        summary[g] = dict(sorted(counts.items()))
    return summary


def decide_exit(files: List[Dict[str, Any]], strict: bool) -> Tuple[int, List[Dict[str, str]]]:
    hard: List[Dict[str, str]] = []
    gates = ("L1", "L2", "L3", "L4", "L5") if strict else ("L1",)
    for f in files:
        for g in gates:
            if f[g]["status"] == "fail":
                hard.append({"file": f["id"], "gate": g, "outcome": str(f[g].get("outcome", "fail"))})
    return (EXIT_GATE_FAILED if hard else EXIT_OK), hard


def dumps_report(report: Dict[str, Any]) -> str:
    return json.dumps(report, sort_keys=True, ensure_ascii=False, indent=2) + "\n"


def run_gates(
    cli: Path,
    inputs: List[Input],
    inputs_meta: Dict[str, Any],
    iron: IronPlc,
    runner: Runner,
    timeout: float,
    strict: bool = False,
    max_memory_mb: int = DEFAULT_MAX_MEMORY_MB,
    scrub: Optional[Scrubber] = None,
    tools: Optional[Dict[str, Any]] = None,
) -> Dict[str, Any]:
    scrub = scrub or Scrubber()
    files: List[Dict[str, Any]] = []
    with tempfile.TemporaryDirectory(prefix="plc-gates-") as tmp:
        tmp_path = Path(tmp)
        scrub.add(tmp_path, "<tmp>")
        l5_probe = probe_js_vm(cli, runner, timeout, tmp_path, scrub)
        js_vm = bool(l5_probe["js_vm"])
        for idx, inp in enumerate(inputs):
            work = tmp_path / f"{idx:06d}"
            work.mkdir()
            scrub.add(inp.path, f"<input:{inp.id}>")
            l1, summary = gate_l1(cli, inp, runner, timeout, scrub)
            rec = {
                "id": inp.id,
                "format": inp.format,
                "L1": l1,
                "L2": gate_l2(summary, l1),
                "L3": gate_l3(cli, inp, summary, l1, runner, timeout, work, scrub),
                "L4": gate_l4(cli, inp, l1, iron, runner, timeout, work, scrub),
                "L5": gate_l5(cli, inp, l1, js_vm, runner, timeout, work, scrub),
            }
            files.append(rec)
            shutil.rmtree(work, ignore_errors=True)
    exit_code, hard = decide_exit(files, strict)
    return {
        "schema_version": REPORT_SCHEMA_VERSION,
        "report_kind": REPORT_KIND,
        "spec_ref": SPEC_REF,
        "config": {
            "timeout_s": timeout,
            "max_memory_mb": max_memory_mb,
            "strict": strict,
            "ironplc_profile": iron.profile,
            "ironplc_scans": max(1, iron.scans),
            "hard_gates": ["L1", "L2", "L3", "L4", "L5"] if strict else ["L1"],
        },
        "tools": tools or {},
        "gates": {
            "L1": {"available": True, "check": "inspect 不 panic / 不超时 / 不 OOM"},
            "L2": {"available": True, "check": "LossyLedger 三桶守恒（CLI 输出含账本时）"},
            "L3": {"available": True, "check": "XML -> IR -> XML -> IR，inspect 投影比对", "fingerprint_available": False},
            "L4": {
                "available": iron.ironplcc is not None,
                "vm_available": iron.ironplcvm is not None,
                "check": "ironplcc compile + ironplcvm run",
            },
            "L5": {
                "available": True,
                "js_vm": js_vm,
                "probe": l5_probe,
                "method": L5_METHOD,
                "check": "decompile -> eval code -> semantic_fingerprint 比对（无 js-vm 时只报 decompiled_no_js_vm）",
                "fingerprint_available": True,
            },
        },
        "inputs": inputs_meta,
        "files": files,
        "summary": summarize(files),
        "failures": hard,
        "exit_code": exit_code,
    }


def build_parser() -> argparse.ArgumentParser:
    p = argparse.ArgumentParser(description="maiyulao-plc 五级语料门禁（§8.2 / M13b）")
    p.add_argument("--cli", type=Path, default=Path(os.environ.get("MAIYULAO_PLC_BIN", DEFAULT_CLI)), help="maiyulao-plc 可执行文件")
    p.add_argument("--fixtures-dir", type=Path, default=DEFAULT_FIXTURES, help="仓库内小样本目录")
    p.add_argument("--no-fixtures", action="store_true", help="不跑 tests/fixtures")
    p.add_argument("--corpus-dir", type=Path, default=DEFAULT_CORPUS, help="fetch_corpus.py --download 的 data 目录")
    p.add_argument("--ironplcc", default=None, help="ironplcc 路径（默认 IRONPLCC_BIN / PATH）")
    p.add_argument("--ironplcvm", default=None, help="ironplcvm 路径（默认 IRONPLCVM_BIN / PATH）")
    p.add_argument("--no-ironplc", action="store_true", help="强制不用 IronPLC（L4 报 unavailable）")
    p.add_argument("--ironplc-profile", default=None, help="传给 ironplcc compile --profile（如 codesys）")
    p.add_argument("--scans", type=int, default=DEFAULT_SCANS, help="ironplcvm run --scans（≥1）")
    p.add_argument("--timeout", type=float, default=DEFAULT_TIMEOUT_S, help="单个子进程超时秒数")
    p.add_argument("--max-memory-mb", type=int, default=DEFAULT_MAX_MEMORY_MB, help="子进程 RLIMIT_AS 上限，0=不限")
    p.add_argument("--max-files", type=int, default=0, help="最多处理多少个输入，0=不限")
    p.add_argument("--strict", action="store_true", help="L2/L3/L4 的 fail 也计入退出码")
    p.add_argument("--out", type=Path, default=None, help="报告输出路径（默认 stdout）")
    return p


def main(argv: Optional[List[str]] = None, runner: Optional[Runner] = None) -> int:
    try:
        args = build_parser().parse_args(argv)
    except SystemExit as exc:
        return EXIT_USAGE if exc.code else EXIT_OK
    if args.timeout <= 0 or args.scans < 1 or args.max_files < 0 or args.max_memory_mb < 0:
        print("error: --timeout 须 > 0，--scans 须 ≥ 1，--max-files / --max-memory-mb 须 ≥ 0", file=sys.stderr)
        return EXIT_USAGE
    cli: Path = args.cli
    if not (cli.is_file() and os.access(cli, os.X_OK)):
        print(f"error: maiyulao-plc CLI 不存在或不可执行: {cli}（先 cargo build --release --bin maiyulao-plc）", file=sys.stderr)
        return EXIT_USAGE
    runner = runner or make_runner(args.max_memory_mb)

    if args.no_ironplc:
        cc = vm = None
    else:
        cc = _which(args.ironplcc, "IRONPLCC_BIN", "ironplcc")
        vm = _which(args.ironplcvm, "IRONPLCVM_BIN", "ironplcvm")
    iron = IronPlc(cc, vm, profile=args.ironplc_profile, scans=args.scans)
    tools = {
        "maiyulao_plc": probe_tool(cli, ["--version"], runner, args.timeout),
        # IronPLC v0.267.0 不认 `--version`，版本用子命令 `version`。
        "ironplcc": probe_tool(cc, ["version"], runner, args.timeout),
        "ironplcvm": probe_tool(vm, ["version"], runner, args.timeout),
    }

    roots: List[Tuple[str, Path]] = []
    if not args.no_fixtures:
        roots.append(("fixtures", args.fixtures_dir))
    roots.append(("corpus", args.corpus_dir))
    inputs, meta = collect_inputs(roots, args.max_files)
    for r in meta["roots"]:
        if not r["present"]:
            print(f"note: 跳过 {r['label']}：{r['reason']}", file=sys.stderr)

    scrub = Scrubber()
    scrub.add(REPO_ROOT, "<repo>")
    report = run_gates(cli, inputs, meta, iron, runner, args.timeout, args.strict, args.max_memory_mb, scrub, tools)
    text = dumps_report(report)
    if args.out:
        try:
            args.out.parent.mkdir(parents=True, exist_ok=True)
            args.out.write_text(text, encoding="utf-8")
        except OSError as exc:
            print(f"error: 无法写报告 {args.out}: {exc}", file=sys.stderr)
            return EXIT_USAGE
        s = report["summary"]
        print(
            "corpus gates: "
            + "; ".join(f"{g} " + ",".join(f"{k}={v}" for k, v in s[g].items()) for g in GATES)
            + f" -> exit {report['exit_code']}",
            file=sys.stderr,
        )
    else:
        sys.stdout.write(text)
    return int(report["exit_code"])


if __name__ == "__main__":
    sys.exit(main())
