#!/usr/bin/env python3
"""maiyulao-plc 真实开源脏语料拉取脚本（黄金手册 §8.1 / M13a）。

纯 Python 标准库实现，三种互斥模式：

* ``--dry-run``（默认）：只读 ``MANIFEST.json`` 并打印下载计划，不联网、不写盘。
* ``--download``：按清单联网下载到 ``corpus/data/``；HTTPS + 主机白名单、超时、
  单文件/解包体积上限、防 zip-slip / tar-slip、已锁定哈希强校验、实测 SHA-256
  写入 ``corpus/data/LOCK.json``；幂等（已存在且哈希一致则跳过）。
* ``--verify-manifest``：离线校验清单 Schema 与许可合规，并扫描仓库 Rust 源码，
  确认零 ``include_bytes!``/``include_str!`` 引用 ``corpus/``。

外部语料的许可红线：``license_policy`` 必须为 ``disk_only_test_no_embed``——
只允许测试期磁盘读取，绝不提交进 git、绝不编进二进制、绝不再分发。

退出码：0 成功；1 校验/下载失败；2 命令行参数错误（argparse）。
"""

from __future__ import annotations

import argparse
import datetime as _dt
import hashlib
import json
import os
import re
import shutil
import stat
import subprocess
import sys
import tarfile
import tempfile
import urllib.parse
import urllib.request
import zipfile
from pathlib import Path, PurePosixPath
from typing import Any, BinaryIO, Callable, Dict, Iterable, List, Optional

CORPUS_DIR = Path(__file__).resolve().parent
REPO_ROOT = CORPUS_DIR.parent
DEFAULT_MANIFEST = CORPUS_DIR / "MANIFEST.json"
DEFAULT_DATA_DIR = CORPUS_DIR / "data"
LOCK_NAME = "LOCK.json"
CACHE_NAME = ".cache"

SCHEMA_VERSION = 1
LICENSE_POLICY = "disk_only_test_no_embed"
REQUIRED_SOURCE_IDS = (
    "oscat-basic",
    "openplc-examples",
    "agents4plc-v2",
    "plcworld",
    "plcopen-tc6",
)
# 清单里允许出现的许可标识：SPDX 标准 ID、LicenseRef-* 自定义引用或 NOASSERTION。
KNOWN_SPDX = frozenset(
    {
        "0BSD",
        "Apache-2.0",
        "BSD-2-Clause",
        "BSD-3-Clause",
        "CC-BY-4.0",
        "EPL-2.0",
        "GPL-2.0-only",
        "GPL-2.0-or-later",
        "GPL-3.0-only",
        "GPL-3.0-or-later",
        "LGPL-2.1-only",
        "LGPL-2.1-or-later",
        "LGPL-3.0-only",
        "LGPL-3.0-or-later",
        "MIT",
        "MPL-2.0",
        "NOASSERTION",
    }
)
LICENSE_STATUSES = frozenset({"verified", "unverified"})
PIN_STATUSES = frozenset({"pinned", "pending_pin"})
EXTRACT_KINDS = frozenset({"zip", "tar.gz"})
GATES = frozenset({"L1", "L2", "L3", "L4", "L5"})
ID_RE = re.compile(r"^[a-z0-9][a-z0-9-]{0,63}$")
SHA256_RE = re.compile(r"^[0-9a-f]{64}$")
GIT_SHA_RE = re.compile(r"^[0-9a-f]{40}$")
EMBED_RE = re.compile(r"\binclude_(?:bytes|str)!\s*\(")

DEFAULT_TIMEOUT_S = 60.0
HARD_MAX_BYTES = 1 << 30  # 单文件绝对上限 1 GiB，清单写多大都不放行
HARD_MAX_EXTRACTED = 4 << 30
HARD_MAX_MEMBERS = 500_000
CHUNK = 1 << 16

SOURCE_KEYS = {
    "id": str,
    "name": str,
    "repo_or_url": str,
    "license": str,
    "license_status": str,
    "license_note": str,
    "formats": list,
    "license_policy": str,
    "verified_url": str,
    "pin": dict,
    "gates": list,
    "artifacts": list,
}
ARTIFACT_KEYS = {
    "name": str,
    "url": str,
    "dest": str,
    "formats": list,
    "max_bytes": int,
    "pin_status": str,
}


class CorpusError(Exception):
    """清单、下载或解包阶段的可预期失败（脚本据此返回退出码 1）。"""


# ---------------------------------------------------------------------------
# 清单加载与校验
# ---------------------------------------------------------------------------


def load_manifest(path: Path) -> Dict[str, Any]:
    try:
        raw = path.read_text(encoding="utf-8")
    except OSError as exc:
        raise CorpusError(f"无法读取清单 {path}: {exc}") from exc
    try:
        data = json.loads(raw)
    except json.JSONDecodeError as exc:
        raise CorpusError(f"清单不是合法 JSON: {exc}") from exc
    if not isinstance(data, dict):
        raise CorpusError("清单顶层必须是 JSON 对象")
    return data


def _is_https_url(url: Any) -> bool:
    if not isinstance(url, str) or not url:
        return False
    parts = urllib.parse.urlsplit(url)
    return parts.scheme == "https" and bool(parts.hostname) and not parts.username and not parts.password


def safe_relpath(rel: str) -> PurePosixPath:
    """校验清单/归档里的相对路径：禁绝对路径、盘符、反斜杠、``..``、空段与 NUL。"""
    if not isinstance(rel, str) or not rel:
        raise CorpusError("路径为空")
    if "\x00" in rel or "\\" in rel:
        raise CorpusError(f"路径含非法字符: {rel!r}")
    if rel.startswith("/") or re.match(r"^[A-Za-z]:", rel):
        raise CorpusError(f"禁止绝对路径: {rel!r}")
    parts = [x for x in rel.split("/") if x not in ("", ".")]
    if not parts or any(x == ".." for x in parts):
        raise CorpusError(f"禁止路径穿越: {rel!r}")
    return PurePosixPath(*parts)


def _check_keys(obj: Dict[str, Any], spec: Dict[str, type], where: str, errors: List[str]) -> None:
    for key, typ in spec.items():
        if key not in obj:
            errors.append(f"{where}: 缺少字段 `{key}`")
        elif typ is int:
            if not isinstance(obj[key], int) or isinstance(obj[key], bool):
                errors.append(f"{where}: `{key}` 必须是整数")
        elif not isinstance(obj[key], typ):
            errors.append(f"{where}: `{key}` 类型应为 {typ.__name__}")


def _license_ok(lic: Any) -> bool:
    return isinstance(lic, str) and (lic in KNOWN_SPDX or re.fullmatch(r"LicenseRef-[A-Za-z0-9.\-]+", lic) is not None)


def validate_manifest(data: Dict[str, Any]) -> List[str]:
    """返回全部问题列表；空列表表示 Schema 与许可合规都通过。"""
    errors: List[str] = []
    if data.get("schema_version") != SCHEMA_VERSION:
        errors.append(f"schema_version 必须为 {SCHEMA_VERSION}")
    policy = data.get("policy")
    allowed_hosts: frozenset = frozenset()
    if not isinstance(policy, dict):
        errors.append("缺少 policy 对象")
    else:
        if policy.get("license_policy") != LICENSE_POLICY:
            errors.append(f"policy.license_policy 必须为 {LICENSE_POLICY}")
        if policy.get("data_dir") != "corpus/data":
            errors.append("policy.data_dir 必须为 corpus/data")
        embed = policy.get("embed_forbidden")
        if not isinstance(embed, list) or "include_bytes!" not in embed:
            errors.append("policy.embed_forbidden 必须包含 include_bytes!")
        hosts = policy.get("allowed_hosts")
        if not isinstance(hosts, list) or not hosts or not all(isinstance(h, str) and h for h in hosts):
            errors.append("policy.allowed_hosts 必须是非空字符串数组")
        else:
            allowed_hosts = frozenset(h.lower() for h in hosts)

    sources = data.get("sources")
    if not isinstance(sources, list) or not sources:
        errors.append("sources 必须是非空数组")
        return errors

    seen_ids: set = set()
    seen_dests: Dict[str, str] = {}
    for idx, src in enumerate(sources):
        where = f"sources[{idx}]"
        if not isinstance(src, dict):
            errors.append(f"{where}: 必须是对象")
            continue
        _check_keys(src, SOURCE_KEYS, where, errors)
        sid = src.get("id")
        if isinstance(sid, str):
            where = f"source `{sid}`"
            if not ID_RE.match(sid):
                errors.append(f"{where}: id 只允许小写字母/数字/连字符")
            if sid in seen_ids:
                errors.append(f"{where}: id 重复")
            seen_ids.add(sid)
        if src.get("license_policy") != LICENSE_POLICY:
            errors.append(f"{where}: license_policy 必须为 {LICENSE_POLICY}")
        lic = src.get("license")
        if not _license_ok(lic):
            errors.append(f"{where}: license `{lic}` 不是已知 SPDX ID / LicenseRef-* / NOASSERTION")
        status = src.get("license_status")
        if status not in LICENSE_STATUSES:
            errors.append(f"{where}: license_status 必须是 {sorted(LICENSE_STATUSES)}")
        evidence = src.get("license_evidence_url")
        if status == "verified":
            if lic == "NOASSERTION":
                errors.append(f"{where}: license_status=verified 时 license 不能是 NOASSERTION")
            if not _is_https_url(evidence):
                errors.append(f"{where}: license_status=verified 时必须给 https 的 license_evidence_url")
        elif status == "unverified" and lic != "NOASSERTION":
            errors.append(f"{where}: 许可未核实时 license 必须写 NOASSERTION，禁止猜测")
        if "project_license" in src and not _license_ok(src.get("project_license")):
            errors.append(f"{where}: project_license 非法")
        for key in ("repo_or_url", "verified_url"):
            if not _is_https_url(src.get(key)):
                errors.append(f"{where}: `{key}` 必须是 https URL")
        formats = src.get("formats")
        if isinstance(formats, list) and (not formats or not all(isinstance(f, str) and f for f in formats)):
            errors.append(f"{where}: formats 必须是非空字符串数组")
        gates = src.get("gates")
        if isinstance(gates, list) and (not gates or not set(gates) <= GATES):
            errors.append(f"{where}: gates 只能取 {sorted(GATES)}")
        pin = src.get("pin")
        if isinstance(pin, dict):
            kind = pin.get("kind")
            ref = pin.get("ref")
            if kind == "git_commit":
                if not isinstance(ref, str) or not GIT_SHA_RE.match(ref):
                    errors.append(f"{where}: git_commit pin 需 40 位小写 commit SHA")
            elif kind == "vendor_download":
                if not isinstance(ref, str) or not ref:
                    errors.append(f"{where}: vendor_download pin 需非空 ref")
            else:
                errors.append(f"{where}: pin.kind 必须为 git_commit 或 vendor_download")

        artifacts = src.get("artifacts")
        if not isinstance(artifacts, list):
            continue
        if not artifacts:
            errors.append(f"{where}: artifacts 不能为空")
        for aidx, art in enumerate(artifacts):
            awhere = f"{where}.artifacts[{aidx}]"
            if not isinstance(art, dict):
                errors.append(f"{awhere}: 必须是对象")
                continue
            _check_keys(art, ARTIFACT_KEYS, awhere, errors)
            url = art.get("url")
            if not _is_https_url(url):
                errors.append(f"{awhere}: url 必须是 https")
            else:
                host = (urllib.parse.urlsplit(url).hostname or "").lower()
                if allowed_hosts and host not in allowed_hosts:
                    errors.append(f"{awhere}: 主机 `{host}` 不在 policy.allowed_hosts")
                if isinstance(pin, dict) and pin.get("kind") == "git_commit":
                    ref = pin.get("ref")
                    if isinstance(ref, str) and ref not in url:
                        errors.append(f"{awhere}: git_commit 源的 url 必须钉在 commit {ref[:12]}，禁止浮动分支")
            dest = art.get("dest")
            try:
                rel = safe_relpath(dest)  # type: ignore[arg-type]
                if isinstance(sid, str) and rel.parts[0] != sid:
                    errors.append(f"{awhere}: dest 必须位于 `{sid}/` 子目录下")
                key = str(rel).lower()
                if key in seen_dests:
                    errors.append(f"{awhere}: dest 与 {seen_dests[key]} 冲突（大小写不敏感）")
                seen_dests[key] = awhere
            except CorpusError as exc:
                errors.append(f"{awhere}: dest 非法: {exc}")
            max_bytes = art.get("max_bytes")
            if isinstance(max_bytes, int) and not isinstance(max_bytes, bool):
                if not 0 < max_bytes <= HARD_MAX_BYTES:
                    errors.append(f"{awhere}: max_bytes 必须在 (0, {HARD_MAX_BYTES}]")
                size = art.get("size_bytes")
                if size is not None:
                    if not isinstance(size, int) or isinstance(size, bool) or size <= 0:
                        errors.append(f"{awhere}: size_bytes 必须是正整数或省略")
                    elif size > max_bytes:
                        errors.append(f"{awhere}: size_bytes 超过 max_bytes")
            sha = art.get("sha256", "__missing__")
            pstatus = art.get("pin_status")
            if sha == "__missing__":
                errors.append(f"{awhere}: 缺少字段 `sha256`（未知请显式写 null）")
            elif sha is None:
                if pstatus != "pending_pin":
                    errors.append(f"{awhere}: sha256 为 null 时 pin_status 必须为 pending_pin")
            elif not isinstance(sha, str) or not SHA256_RE.match(sha):
                errors.append(f"{awhere}: sha256 必须是 64 位小写十六进制或 null")
            elif pstatus != "pinned":
                errors.append(f"{awhere}: 已给出 sha256 时 pin_status 必须为 pinned")
            if pstatus not in PIN_STATUSES:
                errors.append(f"{awhere}: pin_status 必须是 {sorted(PIN_STATUSES)}")
            extract = art.get("extract")
            if extract is not None:
                if extract not in EXTRACT_KINDS:
                    errors.append(f"{awhere}: extract 只能是 null/zip/tar.gz")
                for key, hard in (("max_extracted_bytes", HARD_MAX_EXTRACTED), ("max_members", HARD_MAX_MEMBERS)):
                    val = art.get(key)
                    if not isinstance(val, int) or isinstance(val, bool) or not 0 < val <= hard:
                        errors.append(f"{awhere}: 解包产物必须给出 {key} ∈ (0, {hard}]")

    missing = [x for x in REQUIRED_SOURCE_IDS if x not in seen_ids]
    if missing:
        errors.append(f"缺少黄金手册 §8.1 要求的语料源: {missing}")
    for src in sources:
        if isinstance(src, dict) and src.get("id") == "oscat-basic":
            if "EPL-2.0" not in (src.get("license"), src.get("project_license")):
                errors.append("source `oscat-basic`: 必须标明 EPL-2.0（license 或 project_license）")
    return errors


# ---------------------------------------------------------------------------
# 合规扫描：零 include_bytes!/include_str! 引用 corpus/，data/ 不进 git
# ---------------------------------------------------------------------------


def _macro_span(text: str, start: int) -> str:
    depth = 0
    for i in range(start, min(len(text), start + 4096)):
        ch = text[i]
        if ch == "(":
            depth += 1
        elif ch == ")":
            depth -= 1
            if depth == 0:
                return text[start : i + 1]
    return text[start : start + 4096]


def find_corpus_embeds(repo_root: Path) -> List[str]:
    """扫描所有 ``*.rs``：``include_bytes!``/``include_str!`` 参数里出现 ``corpus`` 即违规。"""
    hits: List[str] = []
    skip = {"target", "node_modules"}
    data_dir = (repo_root / "corpus" / "data").resolve()
    for dirpath, dirnames, filenames in os.walk(repo_root):
        dirnames[:] = sorted(
            d
            for d in dirnames
            if d not in skip and not d.startswith(".") and (Path(dirpath) / d).resolve() != data_dir
        )
        for fname in sorted(filenames):
            if not fname.endswith(".rs"):
                continue
            path = Path(dirpath) / fname
            try:
                text = path.read_text(encoding="utf-8", errors="replace")
            except OSError:
                continue
            for m in EMBED_RE.finditer(text):
                span = _macro_span(text, text.index("(", m.start()))
                if "corpus" in span:
                    line = text.count("\n", 0, m.start()) + 1
                    hits.append(f"{path.relative_to(repo_root)}:{line}")
    return hits


def gitignore_guards_data(corpus_dir: Path) -> bool:
    gi = corpus_dir / ".gitignore"
    try:
        lines = {ln.strip() for ln in gi.read_text(encoding="utf-8").splitlines()}
    except OSError:
        return False
    return bool(lines & {"data/", "/data/"})


def tracked_data_files(repo_root: Path) -> Optional[List[str]]:
    """返回 git 已跟踪的 corpus/data/** 文件；git 不可用时返回 None（不算失败）。"""
    try:
        out = subprocess.run(
            ["git", "ls-files", "--", "corpus/data"],
            cwd=repo_root,
            capture_output=True,
            text=True,
            timeout=30,
            check=False,
        )
    except (OSError, subprocess.SubprocessError):
        return None
    if out.returncode != 0:
        return None
    return [ln for ln in out.stdout.splitlines() if ln.strip()]


def verify_all(manifest_path: Path, repo_root: Path) -> List[str]:
    data = load_manifest(manifest_path)
    errors = validate_manifest(data)
    corpus_dir = manifest_path.resolve().parent
    if not gitignore_guards_data(corpus_dir):
        errors.append("corpus/.gitignore 必须忽略 data/")
    for hit in find_corpus_embeds(repo_root):
        errors.append(f"许可红线：Rust 源码禁止 include_bytes!/include_str! 引用语料: {hit}")
    tracked = tracked_data_files(repo_root)
    if tracked:
        errors.append(f"许可红线：corpus/data/ 下有文件被 git 跟踪: {tracked[:5]}")
    return errors


# ---------------------------------------------------------------------------
# 计划与下载
# ---------------------------------------------------------------------------


def select_sources(data: Dict[str, Any], only: Iterable[str]) -> List[Dict[str, Any]]:
    sources = [s for s in data.get("sources", []) if isinstance(s, dict)]
    wanted = list(only)
    if not wanted:
        return sources
    known = {s.get("id") for s in sources}
    unknown = [w for w in wanted if w not in known]
    if unknown:
        raise CorpusError(f"--only 指定了未知语料源: {unknown}")
    return [s for s in sources if s.get("id") in wanted]


def _fmt_size(n: Optional[int]) -> str:
    if not isinstance(n, int):
        return "?"
    for unit in ("B", "KiB", "MiB", "GiB"):
        if n < 1024 or unit == "GiB":
            return f"{n:.0f} {unit}" if unit == "B" else f"{n:.1f} {unit}"
        n = n / 1024  # type: ignore[assignment]
    return str(n)


def print_plan(sources: List[Dict[str, Any]], data_dir: Path, out=sys.stdout) -> None:
    total = 0
    print(f"[dry-run] 目标目录: {data_dir}（不联网、不写盘；加 --download 才真正拉取）", file=out)
    for src in sources:
        lic = src.get("license")
        extra = f" / project {src['project_license']}" if src.get("project_license") else ""
        print(f"\n== {src.get('id')}  license={lic}{extra}  status={src.get('license_status')}", file=out)
        print(f"   来源: {src.get('repo_or_url')}  pin={src.get('pin', {}).get('ref')}", file=out)
        if src.get("license_status") != "verified":
            print("   ! 许可未核实：下载需显式 --allow-unverified-license", file=out)
        for art in src.get("artifacts", []):
            size = art.get("size_bytes")
            total += size if isinstance(size, int) else 0
            sha = art.get("sha256") or "null (pending_pin)"
            ext = f" → 解包 {art['extract']}" if art.get("extract") else ""
            print(f"   - {art.get('dest')}  {_fmt_size(size)}  sha256={sha}{ext}", file=out)
            print(f"     {art.get('url')}", file=out)
    print(f"\n[dry-run] 共 {len(sources)} 个源，预计下载 {_fmt_size(total)}", file=out)


class _SafeRedirect(urllib.request.HTTPRedirectHandler):
    def __init__(self, allowed_hosts: frozenset):
        super().__init__()
        self.allowed_hosts = allowed_hosts

    def redirect_request(self, req, fp, code, msg, headers, newurl):  # noqa: D401
        parts = urllib.parse.urlsplit(newurl)
        if parts.scheme != "https":
            raise CorpusError(f"拒绝降级重定向到非 https: {newurl}")
        host = (parts.hostname or "").lower()
        # GitHub raw/codeload 会跳转到 objects.githubusercontent.com 等同属 CDN。
        if host not in self.allowed_hosts and not host.endswith(".githubusercontent.com"):
            raise CorpusError(f"拒绝重定向到白名单外主机: {host}")
        return super().redirect_request(req, fp, code, msg, headers, newurl)


Opener = Callable[[str, float], BinaryIO]


def make_opener(allowed_hosts: frozenset) -> Opener:
    opener = urllib.request.build_opener(_SafeRedirect(allowed_hosts))

    def _open(url: str, timeout: float) -> BinaryIO:
        req = urllib.request.Request(url, headers={"User-Agent": "maiyulao-plc-corpus-fetch/1"})
        return opener.open(req, timeout=timeout)  # type: ignore[return-value]

    return _open


def stream_to_file(resp: BinaryIO, dst: Path, max_bytes: int) -> str:
    """流式写入并计算 SHA-256；超过 ``max_bytes`` 立即中止并删除半成品。"""
    length = None
    headers = getattr(resp, "headers", None)
    if headers is not None:
        try:
            length = int(headers.get("Content-Length")) if headers.get("Content-Length") else None
        except (TypeError, ValueError):
            length = None
    if length is not None and length > max_bytes:
        raise CorpusError(f"Content-Length {length} 超过上限 {max_bytes}")
    h = hashlib.sha256()
    written = 0
    try:
        with open(dst, "wb") as fh:
            while True:
                chunk = resp.read(CHUNK)
                if not chunk:
                    break
                written += len(chunk)
                if written > max_bytes:
                    raise CorpusError(f"下载体积超过上限 {max_bytes} 字节，已中止")
                h.update(chunk)
                fh.write(chunk)
    except BaseException:
        dst.unlink(missing_ok=True)
        raise
    return h.hexdigest()


def sha256_file(path: Path) -> str:
    h = hashlib.sha256()
    with open(path, "rb") as fh:
        for chunk in iter(lambda: fh.read(CHUNK), b""):
            h.update(chunk)
    return h.hexdigest()


def _member_target(base: Path, name: str) -> Path:
    rel = safe_relpath(name)
    target = (base / Path(*rel.parts)).resolve()
    if os.path.commonpath([str(base.resolve()), str(target)]) != str(base.resolve()):
        raise CorpusError(f"归档成员路径穿越: {name!r}")
    return target


def safe_extract_zip(archive: Path, dest: Path, max_total: int, max_members: int) -> int:
    with zipfile.ZipFile(archive) as zf:
        infos = zf.infolist()
        if len(infos) > max_members:
            raise CorpusError(f"zip 成员数 {len(infos)} 超过上限 {max_members}")
        total = 0
        plan = []
        for info in infos:
            mode = (info.external_attr >> 16) & 0o170000
            if mode and stat.S_ISLNK(mode):
                raise CorpusError(f"zip 禁止符号链接成员: {info.filename!r}")
            target = _member_target(dest, info.filename)
            if info.is_dir():
                plan.append((info, target, True))
                continue
            total += info.file_size
            if total > max_total:
                raise CorpusError(f"zip 解包总量超过上限 {max_total}")
            plan.append((info, target, False))
        dest.mkdir(parents=True, exist_ok=True)
        real_total = 0
        for info, target, is_dir in plan:
            if is_dir:
                target.mkdir(parents=True, exist_ok=True)
                continue
            target.parent.mkdir(parents=True, exist_ok=True)
            with zf.open(info) as src, open(target, "wb") as out:
                while True:
                    chunk = src.read(CHUNK)
                    if not chunk:
                        break
                    real_total += len(chunk)
                    if real_total > max_total:  # 防伪造 file_size 的 zip bomb
                        raise CorpusError(f"zip 实际解包量超过上限 {max_total}")
                    out.write(chunk)
        return len(plan)


def safe_extract_tar(archive: Path, dest: Path, max_total: int, max_members: int) -> int:
    with tarfile.open(archive, mode="r:gz") as tf:
        total = 0
        count = 0
        dest.mkdir(parents=True, exist_ok=True)
        for member in tf:
            count += 1
            if count > max_members:
                raise CorpusError(f"tar 成员数超过上限 {max_members}")
            if member.name in ("pax_global_header",) or member.type in (tarfile.XGLTYPE, tarfile.XHDTYPE):
                continue
            if member.issym() or member.islnk():
                raise CorpusError(f"tar 禁止链接成员: {member.name!r}")
            if not (member.isfile() or member.isdir()):
                raise CorpusError(f"tar 禁止特殊文件成员: {member.name!r}")
            target = _member_target(dest, member.name)
            if member.isdir():
                target.mkdir(parents=True, exist_ok=True)
                continue
            total += member.size
            if total > max_total:
                raise CorpusError(f"tar 解包总量超过上限 {max_total}")
            src = tf.extractfile(member)
            if src is None:
                raise CorpusError(f"tar 成员无法读取: {member.name!r}")
            target.parent.mkdir(parents=True, exist_ok=True)
            with src, open(target, "wb") as out:
                shutil.copyfileobj(src, out, CHUNK)
            os.chmod(target, 0o644)
        return count


def _read_lock(path: Path) -> Dict[str, Any]:
    try:
        data = json.loads(path.read_text(encoding="utf-8"))
        return data if isinstance(data, dict) else {}
    except (OSError, json.JSONDecodeError):
        return {}


def _write_json_atomic(path: Path, obj: Any) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    fd, tmp = tempfile.mkstemp(prefix=".lock-", dir=str(path.parent))
    try:
        with os.fdopen(fd, "w", encoding="utf-8") as fh:
            json.dump(obj, fh, ensure_ascii=False, indent=2, sort_keys=True)
            fh.write("\n")
        os.replace(tmp, path)
    except BaseException:
        Path(tmp).unlink(missing_ok=True)
        raise


def download_artifact(
    src: Dict[str, Any],
    art: Dict[str, Any],
    data_dir: Path,
    lock: Dict[str, Any],
    opener: Opener,
    timeout: float,
    allow_unpinned: bool,
    log=print,
) -> str:
    """下载单个产物，返回 ``skipped`` / ``skipped_unpinned`` / ``downloaded``。失败抛 CorpusError。"""
    rel = safe_relpath(art["dest"])
    final = (data_dir / Path(*rel.parts)).resolve()
    if os.path.commonpath([str(data_dir.resolve()), str(final)]) != str(data_dir.resolve()):
        raise CorpusError(f"dest 越出 data 目录: {art['dest']}")
    expected = art.get("sha256")
    if expected is None and not allow_unpinned:
        log(f"  - 跳过 pending_pin 产物 {art['dest']}（需 --allow-unpinned，实测哈希会写入 {LOCK_NAME}）")
        return "skipped_unpinned"
    entries = lock.setdefault("artifacts", {})
    key = str(rel)

    extract_dir = final.parent / (final.name + ".d")
    extract_ok = not art.get("extract") or extract_dir.is_dir()
    if final.is_file() and extract_ok:
        actual = sha256_file(final)
        recorded = entries.get(key, {}).get("sha256")
        if (expected and actual == expected) or (expected is None and recorded == actual):
            log(f"  = 已存在且哈希一致，跳过 {key}")
            return "skipped"
        if expected and actual != expected:
            log(f"  ! 本地文件哈希不符，重新下载 {key}")

    max_bytes = min(int(art["max_bytes"]), HARD_MAX_BYTES)
    cache = data_dir / CACHE_NAME
    cache.mkdir(parents=True, exist_ok=True)
    fd, tmp_name = tempfile.mkstemp(prefix="dl-", dir=str(cache))
    os.close(fd)
    tmp = Path(tmp_name)
    try:
        log(f"  ↓ {art['url']}")
        try:
            resp = opener(art["url"], timeout)
        except CorpusError:
            raise
        except Exception as exc:  # urllib.error.URLError / socket.timeout / ssl 等
            raise CorpusError(f"{key}: 网络错误 {exc}") from exc
        with resp:
            actual = stream_to_file(resp, tmp, max_bytes)
        if expected and actual != expected:
            raise CorpusError(f"{key}: SHA-256 不符（期望 {expected}，实际 {actual}），已丢弃")
        final.parent.mkdir(parents=True, exist_ok=True)
        os.replace(tmp, final)
    finally:
        tmp.unlink(missing_ok=True)

    extracted = None
    if art.get("extract"):
        out_dir = extract_dir
        if out_dir.exists():
            shutil.rmtree(out_dir)
        staging = Path(tempfile.mkdtemp(prefix="x-", dir=str(cache)))
        try:
            lim_total = min(int(art["max_extracted_bytes"]), HARD_MAX_EXTRACTED)
            lim_members = min(int(art["max_members"]), HARD_MAX_MEMBERS)
            if art["extract"] == "zip":
                n = safe_extract_zip(final, staging, lim_total, lim_members)
            else:
                n = safe_extract_tar(final, staging, lim_total, lim_members)
            os.replace(staging, out_dir)
            extracted = {"dir": str(out_dir.relative_to(data_dir)), "members": n}
        except BaseException:
            shutil.rmtree(staging, ignore_errors=True)
            raise

    entries[key] = {
        "source_id": src.get("id"),
        "url": art["url"],
        "sha256": actual,
        "size_bytes": final.stat().st_size,
        "pin_status": art.get("pin_status"),
        "license": src.get("license"),
        "license_policy": LICENSE_POLICY,
        "fetched_at": _dt.datetime.now(_dt.timezone.utc).replace(microsecond=0).isoformat(),
        "extracted": extracted,
    }
    log(f"  ✓ {key} sha256={actual}")
    return "downloaded"


def run_download(
    data: Dict[str, Any],
    sources: List[Dict[str, Any]],
    data_dir: Path,
    timeout: float,
    allow_unverified_license: bool,
    allow_unpinned: bool,
    opener: Optional[Opener] = None,
    log=print,
) -> int:
    errors = validate_manifest(data)
    if errors:
        for e in errors:
            log(f"ERROR: {e}")
        raise CorpusError("清单校验失败，拒绝下载")
    hosts = frozenset(h.lower() for h in data["policy"]["allowed_hosts"])
    opener = opener or make_opener(hosts)
    data_dir.mkdir(parents=True, exist_ok=True)
    lock_path = data_dir / LOCK_NAME
    lock = _read_lock(lock_path)
    lock["manifest_id"] = data.get("manifest_id")
    lock["license_policy"] = LICENSE_POLICY
    failures = 0
    for src in sources:
        log(f"== {src['id']} ({src['license']})")
        if src.get("license_status") != "verified" and not allow_unverified_license:
            log("  - 许可未核实，整源跳过（需 --allow-unverified-license）")
            continue
        for art in src["artifacts"]:
            try:
                download_artifact(src, art, data_dir, lock, opener, timeout, allow_unpinned, log)
            except CorpusError as exc:
                log(f"  ✗ {exc}")
                failures += 1
            finally:
                _write_json_atomic(lock_path, lock)
    return failures


# ---------------------------------------------------------------------------
# CLI
# ---------------------------------------------------------------------------


def build_parser() -> argparse.ArgumentParser:
    p = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    mode = p.add_mutually_exclusive_group()
    mode.add_argument("--dry-run", action="store_true", help="（默认）只打印计划，不联网")
    mode.add_argument("--download", action="store_true", help="联网下载到 corpus/data/")
    mode.add_argument("--verify-manifest", action="store_true", help="离线校验清单 Schema 与许可合规")
    p.add_argument("--manifest", type=Path, default=DEFAULT_MANIFEST)
    p.add_argument("--data-dir", type=Path, default=DEFAULT_DATA_DIR)
    p.add_argument("--repo-root", type=Path, default=REPO_ROOT, help="合规扫描的仓库根目录")
    p.add_argument("--only", action="append", default=[], metavar="ID", help="只处理指定语料源，可重复")
    p.add_argument("--timeout", type=float, default=DEFAULT_TIMEOUT_S, help="单请求超时秒数")
    p.add_argument("--allow-unverified-license", action="store_true", help="允许下载许可未核实的源（仍禁止再分发）")
    p.add_argument("--allow-unpinned", action="store_true", help="允许下载 pending_pin（无锁定哈希）的产物")
    return p


def main(argv: Optional[List[str]] = None) -> int:
    args = build_parser().parse_args(argv)
    if not 0 < args.timeout <= 600:
        print("ERROR: --timeout 必须在 (0, 600] 秒", file=sys.stderr)
        return 2
    try:
        if args.verify_manifest:
            errors = verify_all(args.manifest, args.repo_root)
            if errors:
                for e in errors:
                    print(f"ERROR: {e}", file=sys.stderr)
                print(f"verify-manifest: FAILED ({len(errors)} 个问题)", file=sys.stderr)
                return 1
            data = load_manifest(args.manifest)
            n_art = sum(len(s["artifacts"]) for s in data["sources"])
            pending = sum(1 for s in data["sources"] for a in s["artifacts"] if a["sha256"] is None)
            print(
                f"verify-manifest: OK ({len(data['sources'])} 个源, {n_art} 个产物, "
                f"{pending} 个 pending_pin, 零 include_bytes!/include_str! 引用 corpus/)"
            )
            return 0
        data = load_manifest(args.manifest)
        sources = select_sources(data, args.only)
        if args.download:
            failures = run_download(
                data,
                sources,
                args.data_dir,
                args.timeout,
                args.allow_unverified_license,
                args.allow_unpinned,
            )
            if failures:
                print(f"download: 有 {failures} 项失败", file=sys.stderr)
                return 1
            print("download: OK")
            return 0
        errors = validate_manifest(data)
        if errors:
            for e in errors:
                print(f"ERROR: {e}", file=sys.stderr)
            return 1
        print_plan(sources, args.data_dir)
        return 0
    except CorpusError as exc:
        print(f"ERROR: {exc}", file=sys.stderr)
        return 1


if __name__ == "__main__":
    sys.exit(main())
