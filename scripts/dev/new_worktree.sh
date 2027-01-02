#!/usr/bin/env bash
# new_worktree.sh — 为多 Agent 并行开发创建隔离的 git worktree（Issue #34，refs #31 第 1 组）。
#
# 每个 worktree 对应一条「并发泳道」（docs/PARALLEL_LANES.md：1 crate = 1 并发泳道）：
#   * 新分支 + 独立 worktree（基于 --base，默认 main）；
#   * 独立的 CARGO_TARGET_DIR / TMPDIR / 临时输出目录，放在 worktree 之外的状态目录里，
#     不污染 git 工作区，也不会因为全局 CARGO_TARGET_DIR 让多个 Agent 抢同一个 target 锁；
#   * CARGO_HOME（registry / git 缓存）保持共享，由 cargo 自带文件锁保护；
#   * 同一泳道已有存活 worktree 时默认拒绝（--allow-shared-lane 可显式放行）。
#
# 目录布局（<root> 默认是主仓同级的 <repo>-worktrees/）：
#   <root>/<name>/                 worktree 检出
#   <root>/.state/<name>/target/   CARGO_TARGET_DIR
#   <root>/.state/<name>/tmp/      TMPDIR
#   <root>/.state/<name>/out/      MAIYULAO_WT_OUT_DIR（压测报告、渲染产物等临时输出）
#   <root>/.state/<name>/env.sh    `source` 后进入隔离环境
#   <root>/.state/<name>/lane      泳道登记
#
# 退出码：0 成功；1 git 操作失败；2 参数 / 校验错误。
set -euo pipefail

PROG="$(basename "$0")"
SPECIAL_LANES="tooling docs corpus deps"

usage() {
    cat <<EOF
用法: $PROG [选项] <name>

  <name>                 worktree 名称：小写字母/数字开头，只含 [a-z0-9._-]，最长 63 字符

选项:
  -i, --issue <N>        关联 Issue 编号（正整数），写进默认分支名
  -c, --crate <lane>     目标泳道：crates/ 下的 crate 名（如 plc-io），或 $SPECIAL_LANES
  -b, --base <ref>       基准提交（默认 main）
  -B, --branch <branch>  分支名（默认 agent/[<issue>-][<lane>-]<name>）
  -r, --root <dir>       worktree 根目录（默认 <主仓>-worktrees，位于主仓同级）
      --allow-shared-lane  同一泳道已有存活 worktree 时仍然创建
  -n, --dry-run          只打印将要执行的操作，不做任何修改
  -h, --help             显示本帮助

示例:
  $PROG --issue 34 --crate plc-io fix-l5x-alias
  source ../maiyulao-plc-worktrees/.state/fix-l5x-alias/env.sh
EOF
}

die() {
    echo "$PROG: 错误: $1" >&2
    exit "${2:-2}"
}

need_value() {
    [[ $# -ge 2 && -n "$2" ]] || die "选项 $1 需要一个值"
}

name="" issue="" lane="" base="main" branch="" root="" dry_run=0 allow_shared=0

while [[ $# -gt 0 ]]; do
    case "$1" in
        -h | --help) usage; exit 0 ;;
        -i | --issue) need_value "$@"; issue="$2"; shift 2 ;;
        -c | --crate) need_value "$@"; lane="$2"; shift 2 ;;
        -b | --base) need_value "$@"; base="$2"; shift 2 ;;
        -B | --branch) need_value "$@"; branch="$2"; shift 2 ;;
        -r | --root) need_value "$@"; root="$2"; shift 2 ;;
        --allow-shared-lane) allow_shared=1; shift ;;
        -n | --dry-run) dry_run=1; shift ;;
        --) shift; break ;;
        -*) die "未知选项: $1（见 --help）" ;;
        *)
            [[ -z "$name" ]] || die "只接受一个 <name>，多余参数: $1"
            name="$1"; shift ;;
    esac
done
if [[ $# -gt 0 ]]; then
    [[ -z "$name" && $# -eq 1 ]] || die "多余参数: $*"
    name="$1"
fi

# ---------------------------------------------------------------- 参数校验（不碰 git）
[[ -n "$name" ]] || { usage >&2; die "缺少 <name>"; }
[[ "$name" =~ ^[a-z0-9][a-z0-9._-]{0,62}$ ]] || die "非法 name '$name'：须小写字母/数字开头，只含 [a-z0-9._-]，最长 63 字符"
[[ "$name" != *..* && "$name" != *.lock && "$name" != *. ]] || die "非法 name '$name'：不能含 '..'、不能以 '.' 或 '.lock' 结尾"
if [[ -n "$issue" ]]; then
    [[ "$issue" =~ ^[1-9][0-9]{0,8}$ ]] || die "非法 Issue 编号 '$issue'：须为正整数"
fi
if [[ -n "$lane" ]]; then
    [[ "$lane" =~ ^[a-z0-9][a-z0-9_-]{0,62}$ ]] || die "非法泳道 '$lane'"
fi

# ---------------------------------------------------------------- git 上下文
git rev-parse --is-inside-work-tree >/dev/null 2>&1 || die "当前目录不在 git 仓库内"
common_dir="$(git rev-parse --path-format=absolute --git-common-dir)" || die "无法定位 git 公共目录" 1
main_repo="$(dirname "$common_dir")"
[[ -n "$root" ]] || root="$(dirname "$main_repo")/$(basename "$main_repo")-worktrees"
case "$root" in
    /*) ;;
    *) root="$PWD/$root" ;;
esac
# 规范成物理路径，保证与 `git worktree list` 的输出可比（如 macOS 的 /tmp -> /private/tmp）。
[[ ! -d "$root" ]] || root="$(cd "$root" && pwd -P)"

git rev-parse --verify --quiet "${base}^{commit}" >/dev/null || die "基准 '$base' 不是有效提交"
base_sha="$(git rev-parse --short "${base}^{commit}")"

if [[ -n "$lane" ]]; then
    case " $SPECIAL_LANES " in
        *" $lane "*) ;;
        *)
            crates="$(git ls-tree -d --name-only "${base}^{commit}" crates/ 2>/dev/null | sed 's#^crates/##' | tr '\n' ' ')"
            case " $crates " in
                *" $lane "*) ;;
                *) die "未知泳道 '$lane'：$base 的 crates/ 下只有 [${crates% }]，特殊泳道为 [$SPECIAL_LANES]" ;;
            esac
            ;;
    esac
fi

if [[ -z "$branch" ]]; then
    branch="agent/"
    [[ -z "$issue" ]] || branch+="${issue}-"
    [[ -z "$lane" ]] || branch+="${lane}-"
    branch+="$name"
fi
git check-ref-format --branch "$branch" >/dev/null 2>&1 || die "非法分支名 '$branch'"
if git show-ref --verify --quiet "refs/heads/$branch"; then
    die "分支 '$branch' 已存在（换个 name 或用 --branch 指定）"
fi

wt_path="$root/$name"
state="$root/.state/$name"
[[ ! -e "$wt_path" ]] || die "目标路径已存在: $wt_path"

# 泳道冲突：只算仍被 git 登记、且检出目录还在的 worktree，删掉的 worktree 自动释放泳道。
if [[ -n "$lane" ]]; then
    live="$(git worktree list --porcelain | sed -n 's/^worktree //p')"
    conflicts=()
    if [[ -d "$root/.state" ]]; then
        for lane_file in "$root"/.state/*/lane; do
            [[ -f "$lane_file" ]] || continue
            other="$(basename "$(dirname "$lane_file")")"
            [[ "$(head -n1 "$lane_file")" == "$lane" ]] || continue
            [[ -d "$root/$other" ]] || continue
            grep -Fxq -- "$root/$other" <<<"$live" || continue
            conflicts+=("$other")
        done
    fi
    if [[ ${#conflicts[@]} -gt 0 && $allow_shared -eq 0 ]]; then
        die "泳道 '$lane' 已被 worktree [${conflicts[*]}] 占用（1 crate = 1 并发泳道）；确需共用请加 --allow-shared-lane"
    fi
fi

q() { printf '%q' "$1"; }

env_body() {
    cat <<EOF
# 由 scripts/dev/new_worktree.sh 生成；用法: source $(q "$state/env.sh")
export MAIYULAO_WT_NAME=$(q "$name")
export MAIYULAO_WT_LANE=$(q "${lane:-none}")
export MAIYULAO_WT_PATH=$(q "$wt_path")
export CARGO_TARGET_DIR=$(q "$state/target")
export TMPDIR=$(q "$state/tmp")
export MAIYULAO_WT_OUT_DIR=$(q "$state/out")
EOF
}

echo "worktree : $wt_path"
echo "branch   : $branch (base $base @ $base_sha)"
echo "lane     : ${lane:-none}"
echo "state    : $state"

if [[ $dry_run -eq 1 ]]; then
    echo "[dry-run] git worktree add -b $(q "$branch") $(q "$wt_path") $(q "$base")"
    echo "[dry-run] mkdir -p $(q "$state/target") $(q "$state/tmp") $(q "$state/out")"
    echo "[dry-run] 写入 $state/env.sh:"
    env_body | sed 's/^/[dry-run]   /'
    exit 0
fi

mkdir -p "$root"
git worktree add -b "$branch" "$wt_path" "$base" >&2 || die "git worktree add 失败" 1
mkdir -p "$state/target" "$state/tmp" "$state/out"
printf '%s\n' "${lane:-none}" >"$state/lane"
env_body >"$state/env.sh"

echo "已创建。进入隔离环境:"
echo "  cd $(q "$wt_path") && source $(q "$state/env.sh")"
