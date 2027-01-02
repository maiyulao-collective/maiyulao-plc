# PARALLEL_LANES.md — 多 Agent 并发泳道与 Worktree 隔离

> 来源：Issue #34（跟踪单 #31 第 1 组「派单与 Worktree 隔离」）。本文只补充协作流程，不改变
> [`docs/ARCHITECTURE_SPEC_V1.md`](ARCHITECTURE_SPEC_V1.md) 的任何条款；两者冲突时以架构手册为准。

## 1. 1 crate = 1 并发泳道

架构手册 §2.2 的依赖矩阵规定 `plc-io` / `plc-render` / `plc-lint` / `plc-sim` 之间绝不互引，所以这四个业务 crate
天然可以同时开发。据此约定：**同一时刻每条泳道只有一个活跃任务（一个分支 + 一个 worktree + 一个 PR）**。

| 泳道 | 作用域 | 能否与其它泳道并行 |
|---|---|---|
| `plc-io` | `crates/plc-io/**` | 可以 |
| `plc-render` | `crates/plc-render/**` | 可以 |
| `plc-lint` | `crates/plc-lint/**` | 可以 |
| `plc-sim` | `crates/plc-sim/**` | 可以 |
| `plc-vm` / `plc-cli` | 各自 `crates/<crate>/**` | 可以；它们依赖四个业务 crate，上游接口变了要先等上游合入 |
| `plc-ir` | `crates/plc-ir/**`（`ProjIR` / `SemIR` / `ExecIR` 等） | **独立先行 PR**：合入后其它泳道 rebase |
| `tooling` | `scripts/**`、`.github/**` | 可以 |
| `docs` | `docs/**`、根目录 `*.md` | 可以；尽量新建文件，少改共享大文档 |
| `corpus` | `corpus/**`、`tests/fixtures/**` | 可以 |
| `deps` | `Cargo.lock`、根 `Cargo.toml` 的依赖段 | **独占**：业务 PR 不得顺手 bump 依赖 |

跨 crate 的 IR 变更（`ProjIR` / `SemIR` / `ExecIR` 在 `plc-ir`，`ViewIR` 在 `plc-render`）：

1. 先开一张只改 IR 定义与其直接调用点的 PR，保持旧接口向后兼容或同 PR 修齐所有调用点；
2. 该 PR 合入且 CI 绿之后，各业务泳道再 rebase 接入新字段；
3. 不要在业务泳道里「顺手」改 IR，否则会和其它泳道同时撞上 `plc-ir`。

## 2. 派单：任务边界

新开发单用 Issue 模板「开发任务（带任务边界）」（`.github/ISSUE_TEMPLATE/task-boundary.yml`），必填：

- **目标 crate / 泳道**：只选一个；
- **允许改动路径**：glob 列表，超出范围另开单；
- **禁止改动的共享文件**：默认列出 `Cargo.lock`、`crates/plc-ir/**`、`scripts/ci/*baseline*`、
  `docs/ARCHITECTURE_SPEC_V1.md`、`CHANGELOG.md`；
- **验收命令**：交付前必须跑绿的命令。

## 3. 建隔离工作区：`scripts/dev/new_worktree.sh`

```bash
# 在主仓或任一 worktree 里执行
scripts/dev/new_worktree.sh --issue 34 --crate plc-io fix-l5x-alias
cd ../maiyulao-plc-worktrees/fix-l5x-alias
source ../.state/fix-l5x-alias/env.sh

# 先看会做什么
scripts/dev/new_worktree.sh --dry-run --issue 34 --crate plc-io fix-l5x-alias
```

脚本会：

- 基于 `--base`（默认 `main`）新建分支 `agent/[<issue>-][<泳道>-]<name>`（可用 `--branch` 覆盖）和 worktree；
- 在 worktree **之外**建状态目录 `<root>/.state/<name>/`，`env.sh` 导出：
  - `CARGO_TARGET_DIR=<state>/target`：每个 worktree 独立编译目录，即使机器上全局设置了 `CARGO_TARGET_DIR`
    也不会多个 Agent 抢同一把 target 锁、互相覆盖产物；
  - `TMPDIR=<state>/tmp`：测试临时文件互不干扰；
  - `MAIYULAO_WT_OUT_DIR=<state>/out`：压测报告、渲染产物等临时输出的约定位置（例如
    `python3 corpus/stress_benchmark.py ... --out-dir "$MAIYULAO_WT_OUT_DIR/stress"`）；
  - `MAIYULAO_WT_NAME` / `MAIYULAO_WT_LANE` / `MAIYULAO_WT_PATH`：方便日志和脚本识别当前泳道；
- 同一泳道已有存活 worktree 时拒绝创建（`--allow-shared-lane` 显式放行）；worktree 删掉后泳道自动释放。

缓存策略：`CARGO_HOME`（registry / git 缓存）保持共享，靠 cargo 自带的文件锁保证并发安全，避免每个 worktree
重新下载依赖；只有 `target/` 按 worktree 隔离。离线环境（如 Sandscale）照常加 `--offline`。

参数都会先校验：name 须匹配 `^[a-z0-9][a-z0-9._-]{0,62}$`，Issue 号须为正整数，泳道须是基准提交里
`crates/` 下真实存在的 crate 或 `tooling` / `docs` / `corpus` / `deps`，分支和目标路径不得已存在。
校验失败退出码 2，git 操作失败退出码 1。脚本的单测在 `scripts/ci/tests/test_new_worktree.py`，由 CI 的
`python3 -m unittest discover -s scripts/ci/tests -v` 覆盖。

## 4. 收尾

```bash
git worktree remove ../maiyulao-plc-worktrees/fix-l5x-alias
rm -rf ../maiyulao-plc-worktrees/.state/fix-l5x-alias   # 连同独立 target/ 一起清掉
git branch -d agent/34-plc-io-fix-l5x-alias             # PR 合入后
```
