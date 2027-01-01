# 1,800 文件大规模压测质量与性能报告（2027-01-01，V2 合并口径）

- **语料**：`maiyulao-collective/maiyulao-plc-corpus@d92436c27634ca236ed6b82dfdfc7d06949d1b3c`（31 个许可已核验开源源 / **1,800 个真实 PLC 文件 / 17.74 MiB**）
- **工具链**：`maiyulao-plc` release（`--features js-vm`）+ `ironplcc` / `ironplcvm` v0.267.0（`--profile codesys`，`workers=8`，`timeout=25s`）
- **方法论**：[`docs/TESTING_METHODOLOGY_V1.md`](TESTING_METHODOLOGY_V1.md)（AGY + Hark 合并版 v2）
- **商业 IDE 状态**：`vendor_ide_tested = false`

---

## 一、本轮 P0 迭代实测演进

| 阶段 | `L1` 崩溃/超时 | `L3` XML 往返 | `L4_export` `executed` | `L4_export` `chk_expected` / `chk_unexpected` | `export_regressed_vs_raw` | `L5` 自洽回放 |
|---|---:|---|---:|---|---:|---|
| 初始基线（`fb0e27b`，v1 混口径） | 0 / 0 | `106 pass / 24 fail` | —（旧混口径 `98`） | — | — | `1614 pass / 4 fail` |
| + `st_export.rs` 5 项修复（`bd98cbe`，v2 尺子） | 0 / 0 | `106 pass / 24 fail` | `83` | `398` / `26` | `36` | `1614 pass / 4 upstream_limit` |
| + SimaticML L3 修复 + `END_PROGRAM` 误补修复（本批） | **0 / 0** | **`113 pass / 17 fail`** | **`95 (+12)`** | `398` / `28` | **`24 (-12)`** | **`1614 pass / 0 fail / 4 upstream_limit`** |

说明：
- **SimaticML L3**：全部 7 个 SCL 开头空白差异已清零；剩 17 个 `language` 已从 `Sfc/Fbd/Il -> Unknown` 对齐为 **`Sfc -> Sfc`**，仅剩空体渲染文案差异（`"(empty POU)"` vs `"sfc(0 nodes, 0 edges)"`）。
- **`export_regressed_vs_raw`**：Hark 提出的不变量直接抓出 `st_export.rs` 给 `PROGRAM ... END_PROGRAM CONFIGURATION ... END_CONFIGURATION` 文件末尾多补了 `END_PROGRAM`；改用 `contains_pou_closer` 后 `executed` 立刻再涨 **+12**、回退从 **36 → 24**。
- **`checked_no_program_unexpected`**：抓出如 `FB_Motor.st` 这类 `FUNCTION_BLOCK` 在 `iec61131` 报错回退时被标成了 `PouKind::Program`。
- **L5 上游限制**：4 例均为 `qa-agent-vm` 硬上限 `TS_PROGRAM source exceeds 100000 bytes`（已单列 `upstream_limit`，不拆分源码规避）。
- **外部裁判（`corpus-gates.yml` run `53115245276`，已开 `--features js-vm`）**：`9 pass / 1 fail / 0 unavailable`（`MR5b` 已转绿，`L5` 24/24 全过；唯一 fail 仍是 `DIFF4_ton_zero_pt`）。

## 二、Sandscale 沙箱实测规格核验（2027-01-01）

- 真实 API 策略（`GET /policy` + 实测 `POST /instances`）：
  - **免费档上限**：**`cpu_count: 2`, `mem_mb: 4096`（2 核 4 GiB，2 GiB/vCPU）**；`cpu_count: 4` 返回 `402 payment_method_required`；`mem_mb: 8192`（2c/8G）返回 `402`（Pro 档才给 4 GiB/核）。
  - **网络**：免费档断网隔离（`egress: false`，无法解析 `github.com`）。
  - **单步时长**：`max_exec_time_sec: 300`（超限返回 `400 timeout_exceeds_policy`）。
  - **系统环境**：Debian 13、`GLIBC 2.41`、`Python 3.13`、`rustc/cargo 1.100.0`。
- 本机 Ubuntu 26.04 编出的二进制依赖 `GLIBC_2.43`（`atan2f`/`acosf`），在 Debian 13 沙箱无法直接运行；因此已在 `corpus-stress.yml` 增加上传 **Ubuntu 24.04（`GLIBC 2.39`）版 `maiyulao-plc`**，供 `corpus/run_in_sandscale.py`（默认 `cpu_count=2, mem_mb=4096` + 入口 `--help` 快速失败校验）直接复用。
- Hark 侧 `hark-cloud-mcp` 的 `sandscale_runner.py`（`27e1d6a`）也已同步改成默认 `cpu_count=2, mem_mb=4096`。
