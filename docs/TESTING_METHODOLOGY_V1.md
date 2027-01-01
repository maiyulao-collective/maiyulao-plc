# maiyulao-plc 大规模压测与评测方法论（V2，AGY + Hark 合并版）

> 适用范围：所有修改 `plc-io` / `plc-ir` / `plc-sim` / `plc-vm` / `plc-render` / `plc-lint` / `plc-cli` 或压测脚本的改动。配合 [`docs/ARCHITECTURE_SPEC_V1.md`](ARCHITECTURE_SPEC_V1.md)、[`docs/ASSURANCE_CHARTER_V1.md`](ASSURANCE_CHARTER_V1.md) 与 [`docs/OBSERVABILITY_AND_CI_SPEC_V1.md`](OBSERVABILITY_AND_CI_SPEC_V1.md) 使用。
> V2 吸纳了 Hark（`mcp-ro-25`, `sw_1baf1c16a292`）的独立评审意见：拆分 `L4_raw` 与 `L4_export`、改用“每文件最深到达阶段 + 首个阻断错误码”、显式隔离 `upstream_limit` 桶、加 `export_never_worse_than_raw` 不变量与逐文件棘轮矩阵。

## 1. 核心原则（反自嗨、反混口径、反作弊）

1. **语料物理隔离 + 钉死 SHA**：外部语料来自 `maiyulao-collective/maiyulao-plc-corpus@d92436c27634ca236ed6b82dfdfc7d06949d1b3c`（31 源 / 1,800 个 PLC 文件 / 13 类格式）。**只在仓库工作区之外（`$RUNNER_TEMP` 或 Sandscale `/tmp/plc-corpus`）读取，严禁提交进主仓，严禁 `include_bytes!`。**
2. **三条口径彻底分离**：
   - **`L4_raw`**：原始 `.st` / `.scl` / `.st_archive` 直送 `ironplcc`（**仅作参考基线，不进产品失败率**）。
   - **`L4_export`（产品指标）**：**全部已导入文件**（包括 `.st` 与 `.scl`！）走 `import -> export-st -> ironplcc (+ ironplcvm)`。
   - **`L4_export_project`（并列报表，不进逐文件漏斗）**：TwinCAT 文件按工程树（最近的 `.plcproj`，否则含 `DUTs`/`GVLs`/`POUs`/`Data types` 的目录）聚合，把各文件的 `export-st` 结果按 `DUT -> GVL -> POU` 作为一个 `ironplcc` 编译单元；首个阻断诊断指向的文件连同导出行号被隔离后重编（`--l4-project-max-isolations`，默认 8），导入/导出失败的文件编译前隔离；`--no-l4-project` 关闭。
   - **硬约束**：`export_never_worse_than_raw` —— 凡是 `L4_raw` 能过语法到达 `checked_no_program` 或更深的文件，`L4_export` 绝不能退回更浅阶段。
3. **单文件漏斗 + 首因错误码**（禁止按总诊断条数虚标）：
   每个文件只记一个**最深阶段**（`crash < rejected < imported < exported < parse_fail < semantic_fail < checked_no_program_unexpected < checked_no_program_expected < compiled_vm_unavailable < executed`）和一个**首个阻断错误码**。
   “错误码从 `P0002` 挪到 `P2008`”只算阶段推进，不算修复完成。
4. **诚实标注 `upstream_limit` 与自洽性边界**：
   - `IronPLC v0.267.0` 未实现的 OOP（`P9999`/`P4070`）及 `qa-agent-vm` 100 KB 脚本上限单列进 **`upstream_limit`**（既不算 `pass` 也不算产品 `fail`，**严禁拆分源码规避 100 KB 限制**）。
   - `L5`（`decompile -> js-vm eval` 指纹）是**自洽性验证**而非真值正确性证明；真值正确性靠外部裁判仓 `maiyulao-plc-oracle`（`DIFF1–DIFF4`）。
   - `checked_no_program` 拆成 `expected`（DUT/GVL/纯库无 `Program`）与 `unexpected`（源含 `Program` 却报 `P4020`）。
5. **反作弊红线**：分母冻结；禁把 `imported` 改为 `rejected` 刷率；禁自动包假 `PROGRAM`；库桩必须标 `pass_with_stubs` 且只含官方签名；消毒改写必须记警告且可审计；禁按语料文件名特判；保留 `matrix.json` 逐文件棘轮。

## 2. 门禁与性能阈值

| 层级 | 内容 | 阻断条件 |
|---|---|---|
| **G0 硬红线** | L1 崩溃/panic/OOM = 0；超时 = 0；L2 `LossyLedger` 100% 守恒；`export_regressed_vs_raw` 监测 | 任一崩溃或超时立即失败 |
| **G1 逐文件棘轮** | `matrix.json`（`funnel_stage`, `L3`, `L5`） | 任一文件阶段后退、`L3 pass→fail`、`L5 pass→fail` |
| **G2 XML 红线** | `L3` 对 PLCopen / Rockwell / SimaticML 逐文件比对 | 任何新增不一致 |
| **G3 性能** | wall（8 workers 基线 ~66s）、p95（L1 32ms / L3 85ms / L4 102ms / L5 292ms）、峰值 RSS（62.5 MiB） | wall `>+25%` / p95 `>+30%` / RSS `>256 MiB` / 超时 `>0` |

## 3. 在 Sandscale 沙箱里跑（Hark 标准命令）

优先使用一次性 Sandscale `builtin:rust` 微虚拟机（不占用 2c/2g 开发机资源，结束后自动销毁）：

```bash
# 全量 1,800 文件压测（自动拉取钉死语料仓 + ironplcc v0.267.0 + 编译 --features js-vm + 回传报告）
python3 corpus/run_in_sandscale.py --out-dir /tmp/plc-sandscale-stress --workers 4

# 快速冒烟（例如 100 个文件）
python3 corpus/run_in_sandscale.py --limit 100 --skip-workspace-tests --out-dir /tmp/plc-sandscale-smoke
```

## 4. 本地 / CI 复现命令

```bash
python3 corpus/stress_benchmark.py \
  --cli target/release/maiyulao-plc \
  --corpus-dir ../maiyulao-plc-corpus \
  --corpus-ref d92436c27634ca236ed6b82dfdfc7d06949d1b3c \
  --ironplcc /tmp/ironplc/ironplcc \
  --ironplcvm /tmp/ironplc/ironplcvm \
  --ironplc-profile codesys \
  --workers 8 \
  --timeout 25 \
  --out-dir /tmp/plc-stress-out \
  --save-matrix /tmp/plc-stress-out/matrix.json \
  --fail-on-l1-crash
```

> `L5` 的 `eval` 默认走常驻模式（`--l5-eval-mode batch`）：每个压测线程保持一个 `maiyulao-plc eval --batch -` 进程，逐行送脚本路径、逐行读 JSON 记录，省掉每文件一次的进程与 JS VM 冷启动；CLI 对每条脚本都新建 `PlcVmHost`、`FuelBudget` 与 trace，报告内容与单进程 `eval` 完全一致。需要对照旧口径时加 `--l5-eval-mode process`。性能对比仍按本节要求 3 次取中位数汇报 `L5 p50/p95`、总耗时与 `peak_child_rss_mb`。

对应流水线：
- 小样本硬门禁 + 外部裁判（含 `--features js-vm`）：`.github/workflows/corpus-gates.yml`
- 全量 1,800 文件压测 + 双报告：`.github/workflows/corpus-stress.yml`
