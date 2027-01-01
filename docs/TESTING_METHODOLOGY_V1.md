# maiyulao-plc 大规模压测与评测方法论（V1，Hark / 人工通用）

> 适用范围：所有修改 `plc-io` / `plc-ir` / `plc-sim` / `plc-vm` / `plc-render` / `plc-lint` / `plc-cli` 或压测脚本的改动。配合 [`docs/ARCHITECTURE_SPEC_V1.md`](ARCHITECTURE_SPEC_V1.md)（架构红线）、[`docs/ASSURANCE_CHARTER_V1.md`](ASSURANCE_CHARTER_V1.md)（外部裁判）与 [`docs/OBSERVABILITY_AND_CI_SPEC_V1.md`](OBSERVABILITY_AND_CI_SPEC_V1.md)（日志/追踪/CI）使用。

## 1. 核心原则（反自嗨、反伪通过）

1. **语料物理隔离 + 钉死 SHA**：外部真实语料来自独立公开仓 `maiyulao-collective/maiyulao-plc-corpus`（当前钉死 `d92436c27634ca236ed6b82dfdfc7d06949d1b3c`，31 个已核验开源源 / 1,805 个真实 PLC 文件 / 13 类格式）。**只在仓库工作区之外（`$RUNNER_TEMP` 或本地并列目录）读取，严禁提交进主仓，严禁 `include_bytes!`/`include_str!`。**
2. **真工具实跑，绝不伪造 PASS**：
   - `L4` 必须用钉死 SHA-256 的真 `ironplcc` + `ironplcvm`（当前 v0.267.0，`--profile codesys`）。探测不到时只许报 `unavailable`，不许冒充通过。
   - `L5` 必须使用 `--features js-vm` 编译出的 CLI 真跑 `decompile -> eval -> semantic_fingerprint` 比对。不带 `js-vm` 时只许报 `decompiled_no_js_vm`。
   - `vendor_ide_tested` 未接真商业 IDE 前永远保持 `false`。
3. **只按根因修，不按测试凑**：修复导出/解析问题前必须先看完整报错分布与真实源码；**禁止靠吞异常、跳过文件、加 `VAR_EXTERNAL` 破坏 `iec61131` 往返、或放宽基线刷高数字**。
4. **每次修复必出前后对比**：同一批语料、同一台机器/CI、同一个 `workers` 和 `timeout` 下跑改前 vs 改后，同时报质量变化和性能变化。

## 2. 五级门禁口径（L1–L5）

| 门禁 | 测什么 | 判定口径 | 级别 |
|---|---|---|---|
| **L1** | `inspect` 导入鲁棒性 | `exit 0`（`imported`）或结构化拒收 `exit 1/2`（`rejected`）算 `pass`；panic / 超时 / OOM / 信号 / 非法 JSON 一律 `fail` | **硬红线（必须 0 fail）** |
| **L2** | `LossyLedger` 三桶守恒 | `exact_preserved + unknown_bagged + len(degraded_or_dropped) == source_items_total` | 导入文件 100% 守恒 |
| **L3** | XML 往返等价性 | 仅 `.xml`：`convert --to plcopen` → `inspect` 两边投影一致（POU 名称/种类/语言/变量数/`canonical_text` + 全局变量数） | 棘轮基线（`corpus/baseline.json`） |
| **L4** | ST 导出 + 外部真编译执行 | ST/SCL 源直编，其余已导入工程先 `export-st`，再 `ironplcc compile` + `ironplcvm run --scans 1`；无 `PROGRAM`（`P4020`）退回 `ironplcc check` 报 `checked_no_program` | 质量跟踪（按错误码分类） |
| **L5** | 反编译 + JS VM 语义指纹往返 | `decompile -o code.js` → `eval code.js` → 比对 `semantic_fingerprint` | 质量跟踪（注明上游 `qa-agent-vm` 100 KB 限制） |

## 3. 质量报告与性能报告必填项

每次跑 `corpus/stress_benchmark.py` 会自动产出 3 个文件：
- `stress-report.json`：完整机读数据（按门禁、格式、源、错误码与样本文件聚合）。
- `quality-report.md`：
  - 总览（L1–L5 分布、`l1_crash_count`、`imported` / `rejected`）
  - **按格式拆解表**（避免大类掩盖小类退化）
  - **L1 崩溃明细**（正常应为空）
  - **L4 Top 15 错误码分类 + 样本路径 + 诊断片段**
  - **L5 失败阶段分类 + 样本路径**（需区分“引擎语义 bug”与“上游 100 KB 限制”）
- `performance-report.md`：
  - 总耗时（s）、端到端吞吐（`files/s` & `MiB/s`）、子进程峰值 RSS（MiB）
  - **分阶段延迟分位数**（`L1_inspect` / `L3_roundtrip` / `L4_ironplc` / `L5_decompile_eval` 的 `mean / p50 / p95 / p99 / max ms`）
  - **最慢 20 个文件清单**（定位病理输入与 O(N²) 退化）

## 4. Hark 标准操作流程（SOP）

1. **改前**：若改动涉及解析 / 导出 / 仿真 / 反编译，先跑基线或读取最新 CI `corpus-stress-reports` 报告（或本地快速抽样 `--limit 200`）。
2. **改中**：
   - 先用 `sandscale_rust_exec("maiyulao-plc", "cargo check --workspace --all-targets && cargo test -p <crate>")` 自检编译与定向单测；
   - 任何新功能 / 新规则必须带齐测试、日志、追踪与 `bloat_baseline` 约束（严禁把冻结大文件改胖）。
3. **改后复测命令**（本地有语料仓与 `ironplcc` 时）：
   ```bash
   cargo build --release --features js-vm --bin maiyulao-plc
   python3 corpus/stress_benchmark.py \
     --cli target/release/maiyulao-plc \
     --corpus-dir ../maiyulao-plc-corpus \
     --corpus-ref d92436c27634ca236ed6b82dfdfc7d06949d1b3c \
     --ironplcc /tmp/ironplc/ironplcc \
     --ironplcvm /tmp/ironplc/ironplcvm \
     --ironplc-profile codesys \
     --workers 8 \
     --timeout 25 \
     --out-dir /tmp/plc-stress-after \
     --fail-on-l1-crash
   ```
4. **PR 汇报必须给出**：
   - 改前 vs 改后 L1–L5 数字对比表（精确到按格式变化）
   - 若 L4/L5 仍有失败，按“本引擎真实缺陷 / 单文件缺跨文件依赖 / 上游方言或工具上限”三类诚实拆分，绝不混淆
   - 性能变化（`files/s`、`p50/p95 ms`、`peak_child_rss_mb`）
   - CI 对应流水线：
     - 小样本硬门禁 + 外部裁判：`.github/workflows/corpus-gates.yml`（已开启 `--features js-vm`）
     - 全量 1,800 文件压测 + 双报告：`.github/workflows/corpus-stress.yml`（每周自动 + 手动触发）

## 5. 失败分类标尺（禁止“看起来能过”）

修复方案排序优先级固定为：
1. **P0（安全/正确性）**：L1 任意崩溃/panic/超时/OOM；L2 账本不守恒；L5 真实语义指纹不一致（非 100 KB 限制）。
2. **P1（高频结构性缺陷）**：单个根因能修好 ≥10 个真实文件的 L3/L4 故障（如重复 POU 头、`END_STRUCT;`、常量外部声明、非法标识符）。
3. **P2（跨文件/架构演进）**：单文件导出缺少其他 `.TcDUT`/`.TcGVL` 依赖的 `P2008`/`P2021`/`P4030`（应靠多文件项目级导入/导出解决，不应在单文件导出里造假声明）。
4. **P3（方言/上游工具上限）**：`AGENTS4PLC` 残缺 LLM 碎片、CODESYS 专属库函数（`SysTimeGetNs`）、TwinCAT `AT %I*` 结构体成员地址（`P4138`）、`qa-agent-vm` 上游 100 KB 源码限制。
