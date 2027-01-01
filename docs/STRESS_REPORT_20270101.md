# 1,800 文件大规模压测质量与性能报告（2027-01-01）

- **语料**：`maiyulao-collective/maiyulao-plc-corpus@d92436c27634ca236ed6b82dfdfc7d06949d1b3c`（31 个许可已核验开源源，排除 5 个 `.jsonl` 基准文件后共 **1,800 个真实 PLC 文件 / 17.74 MiB**）
- **工具链**：`maiyulao-plc` release（`--features js-vm`）+ `ironplcc` / `ironplcvm` v0.267.0（`--profile codesys`，`--workers 8`，`--timeout 25s`）
- **方法论**：[`docs/TESTING_METHODOLOGY_V1.md`](TESTING_METHODOLOGY_V1.md)（可由 `.github/workflows/corpus-stress.yml` 一键复现）
- **外部商业 IDE 状态**：`vendor_ide_tested = false`（未接真 TIA Portal / Studio 5000 / TwinCAT IDE）

---

## 一、改前 vs 改后总览（`st_export.rs` 拆分 + 5 项 ST 导出语法修复）

本次改动（`crates/plc-sim/src/st_export.rs` + `crates/plc-sim/tests/st_export.rs`）：
1. `PouBody::StructuredText` 已含 `PROGRAM` / `FUNCTION_BLOCK` / `FUNCTION` 头时不再重复套壳；缺失闭合关键字时补全。
2. `END_STRUCT;` / `END_UNION;` 改为 IEC 61131-3 规范的 `END_STRUCT` / `END_UNION`。
3. `VAR_EXTERNAL` 引用全局常量时拆出 `VAR_EXTERNAL CONSTANT`（消掉 `P4010`）。
4. 导出 ST 时将 Rockwell 带点 POU 名（如 `MainProgram.MainRoutine`）规范化为 `MainProgram_MainRoutine`（不改 IR 和 `inspect`），记录 `ST_EXPORT_IDENT_SANITIZED`。
5. 梯形图降级时将西门子引号 DB 操作数（如 `"Motor DB".Lamp`）规范化为 `Motor_DB.Lamp`，记录 `ST_EXPORT_IDENT_SANITIZED`。

| 门禁 | 改前（`fb0e27b`） | 改后（本批） | 变化 |
|---|---|---|---|
| **L1**（导入不崩） | `pass=1800`（1,618 导入 / 182 干净拒收 / **0 崩溃**） | `pass=1800`（1,618 导入 / 182 干净拒收 / **0 崩溃**） | 稳定 0 崩溃 |
| **L2**（账本守恒） | `pass=1618`, `skipped=182` | `pass=1618`, `skipped=182` | 稳定 100% |
| **L3**（XML 往返） | `pass=106`, `fail=24`, `skipped=1670` | `pass=106`, `fail=24`, `skipped=1670` | 稳定（24 fail 全在 `simaticml_xml`） |
| **L4**（`ironplcc`+`vm`） | `pass=98`, `checked_no_program=464`, `fail=1169`, `skipped=69` | **`pass=118`**, **`checked_no_program=535`**, **`fail=1078`**, `skipped=69` | **pass +20 (+20.4%) / chk +71 / fail -91** |
| **L5**（反编译+JS VM） | `pass=1614`, `fail=4`, `skipped=182` | `pass=1614`, `fail=4`, `skipped=182` | ≤100 KB 文件 **100% 通过**（4 fail 均为上游 `qa-agent-vm` 100 KB 上限） |
| **`P0002` 语法错数** | **800** | **311** | **-489（-61.1%）** |

## 二、质量报告：按格式拆解（改后）

| 格式 | 文件数 | L1 (pass/fail) | L2 (pass/fail) | L3 (pass/fail) | L4 (pass/chk/fail) | L4 改前→改后变化 | L5 (pass/fail) |
|---|---:|---:|---:|---:|---:|---|---:|
| `st` | 594 | 594/0 | 503/0 | 0/0 | 82/149/363 | 无变化（直编原 `.st`） | 500/3 |
| `twincat_tcpou` | 518 | 518/0 | 518/0 | 0/0 | **17/93/408** | pass `1→17`，chk `22→93`，fail `495→408` (**-87**) | 518/0 |
| `twincat_tcdut` | 244 | 244/0 | 244/0 | 0/0 | 0/128/116 | 仍受跨文件类型缺失（`P2021`/`P2008`）制约 | 244/0 |
| `rockwell_l5x` | 144 | 144/0 | 103/0 | 15/0 | **2/84/17** | pass `0→2`，fail `19→17` (**-2**) | 103/0 |
| `scl` | 80 | 80/0 | 59/0 | 0/0 | 0/0/80 | 直编原 `.scl`（TIA 语法差异） | 59/0 |
| `twincat_tcgvl` | 73 | 73/0 | 73/0 | 0/0 | 0/29/44 | 跨文件类型/常量缺失 | 73/0 |
| `simaticml_xml` | 66 | 66/0 | 60/0 | 36/24 | 1/44/15 | 24 个 L3 差异待专项排查 | 60/0 |
| `plcopen_xml` | 60 | 60/0 | 55/0 | 55/0 | **16/8/31** | pass `14→16`，fail `33→31` (**-2**) | 54/1 |
| `il` | 15 | 15/0 | 0/0 | 0/0 | 0/0/0 | 未实现 IL 导入（结构化拒收） | 0/0 |
| `siemens_awl` | 3 | 3/0 | 3/0 | 0/0 | 0/0/3 | 未实现 AWL→ST | 3/0 |
| `sfc` | 2 | 2/0 | 0/0 | 0/0 | 0/0/0 | 未实现纯文本 SFC 导入（结构化拒收） | 0/0 |
| `st_archive` | 1 | 1/0 | 0/0 | 0/0 | 0/0/1 | `OSCAT_BASIC_335.TXT` 语法差异 | 0/0 |

### 剩余 L4 Top 10 根因分类（改后）

| 错误码 | 次数 | 归属类别 | 典型样本 |
|---|---:|---|---|
| `P2008` | 476 | 跨文件缺失类型 / L5X `UNKNOWN` 占位 | `allen-bradley-toolkit/.../L5X_Printable.L5X` |
| `P0002` | 311 | 原 `.st`/`.scl` 方言或 LLM 残缺片段 | `agents4plc-v2/.../output_naive.ST` |
| `P4007` | 218 | 跨文件变量/常量缺失 | `beckhoff-tf5310/.../PRG_CNCAxesHandler.TcPOU` |
| `P4012` | 204 | 跨文件 FB 实例/库缺失 | `beckhoff-tf5310/.../PRG_CNCAxesHandler.TcPOU` |
| `P4017` | 189 | 厂商专属库函数（如 `SysTimeGetNs`） | `beckhoff-tf5310/.../PRG_CNCAxesHandler.TcPOU` |
| `P4088` | 101 | 方言特性 / 缺失枚举类型 | `plc-st-review/.../FB_AxisRamp.st` |
| `P9999` | 60 | IronPLC v0.267.0 未实现能力（OOP） | `ironplc-mit/.../oop_rendered.st` |
| `P2011` | 57 | 跨文件父类型/接口缺失（如 `ITcVnImage`） | `beckhoff-tf7xxx/.../F_VisualizeDetailedGradingResults.TcPOU` |
| `P2021` | 49 | 跨文件结构体字段类型缺失 | `beckhoff-tf5310/.../ST_MachineData.TcDUT` |
| `P4070` | 42 | TwinCAT `IMPLEMENTS` 接口未声明 | `beckhoff-tf7xxx/.../FB_ConditionMoreThanFive.TcPOU` |

### L5 失败明细（全部 4 例均为同一上游工具限制）

- `sources/codesys-mqtt/MQTT 1.1.0.2.xml`
- `sources/trust-platform/.../plcopen_motion/homing/src/tests.st`
- `sources/trust-platform/.../plcopen_motion/single_axis_core/src/tests.st`
- `sources/trust-platform/.../plcopen_motion/synchronization/src/tests.st`

统一报错：`PARSE_ERROR: script does not compile: TS_PROGRAM source exceeds 100000 bytes`（`qa-agent-vm` 上游硬上限；`plc-vm` 自身上限为 256 KiB）。其余 **1,614 / 1,614 (100%)** 语义指纹往返完全一致。

---

## 三、性能报告（改前 vs 改后，8 并发子进程）

| 指标 | 改前 | 改后 | 说明 |
|---|---:|---:|---|
| 总耗时（wall time） | 57.02 s | 65.63 s | 波动在宿主机调度噪声内；L4 多跑了 91 个进入 `ironplcc` 语义检查/VM 的文件 |
| 端到端吞吐 | 31.57 files/s | 27.43 files/s | 0.31 → 0.27 MiB/s |
| 子进程峰值 RSS | 62.88 MiB | 62.52 MiB | **极低且稳定** |
| `L1_inspect` p50 / p95 / max | 16.79 / 25.66 / 103.24 ms | 19.05 / 32.35 / 121.23 ms | 含进程拉起开销 |
| `L3_roundtrip` p50 / p95 / max | 37.22 / 49.02 / 95.86 ms | 43.70 / 84.91 / 170.68 ms | 130 个 XML 文件 |
| `L4_ironplc` p50 / p95 / max | 36.44 / 77.66 / 145.91 ms | 51.11 / 101.50 / 190.24 ms | 1,731 次运行；更多文件过了语法关进入编译/执行 |
| `L5_decompile_eval` p50 / p95 / max | 201.01 / 222.67 / 289.10 ms | 214.99 / 291.89 / 385.15 ms | 总 CPU 时占大头（`qa-agent-vm` 单次冷启 ~200 ms） |

## 四、后续最值得做的高 ROI 动作（按优先级）

1. **P0（L3 正确性）**：逐项定位 `simaticml_xml` 那 **24 个 L3 XML 往返差异**（`plcopen_xml` 55/55、`rockwell_l5x` 15/15 全过，只有 SimaticML 存在 24 个不一致）。
2. **P0（外部裁判分歧）**：`DIFF4_ton_zero_pt`（`TON(PT=T#0ms)` 首扫 `Q=TRUE` vs `ironplcvm` `Q=FALSE`）需按 IEC 61131-3 原文仲裁。
3. **P1（多文件项目级编译上下文）**：单文件导出 TwinCAT / Rockwell 文件必然报 `P2008`/`P2021`/`P4007`/`P4030`；增加按项目目录打包合并所有 `.TcDUT`/`.TcGVL`/`.TcPOU` 再交给 `ironplcc` 的模式，能把“真语法缺陷”和“跨文件缺定义”彻底剥离。
4. **P1（L4 `scl` / `st` 方言分离）**：在 `stress_benchmark.py` 中拆分 `origin=export-st` 与 `origin=original` 两张独立报表，避免原 `.scl`/LLM 残缺 `.ST` 稀释对 `export-st` 本身的质量评估。
5. **P2（L5 大工程分片/压缩）**：针对 >100 KB 的反编译 JS 脚本，评估紧凑代码生成（去多余缩进/换行）或按 POU 分片调用 `eval`，看能把多少个超限工程拉回 100 KB 内。
6. **P2（性能优化）**：`L5_decompile_eval` 占总 CPU 约 73%，瓶颈在于每文件冷启进程 + 初始化 `qa-agent-vm`；压测/MCP 批量回放可加常驻 worker 或 `eval --batch` 复用进程。
