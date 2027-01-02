# maiyulao-plc

AI 驱动的无头 PLC 核心引擎（Rust，`AGPL-3.0-only`）——面向 AI Agent 提供 **画图、看图、审图、格式转换导出导入、ST 导出、多扫描仿真** 与 **MCP 工具服务**。

## 核心能力（v0.1）

- **中立 IR（`plc-ir`）**：统一承接 IEC 61131-3 / PLCopen TC6 语义模型（Project / POU / Tag / 数据类型 / LD / FBD / SFC / ST / IL）、Canonical JSON、规范化梯级文本与有损转换告警（`ConversionWarning`）。
- **格式导入（`plc-io`）**：按扩展名 + 内容头自动识别：
  - Canonical IR JSON（`*.plc.json` / `*.json`）
  - PLCopen TC6 XML：`LD`（沿 `localId`/`refLocalId` 连线经并查集归约为串/并联梯级树）、`FBD`（块/变量/连线图）、`SFC`（步/转移/动作）、`ST`、`IL`
  - Rockwell L5X：`RLL` 梯级（`l5x::rll`）与 `ST` 例程（`<STContent><Line>`）；其他例程类型记 `L5X_ROUTINE_PARTIAL` 告警
  - Structured Text（`.st` / `.iec`，`iec61131`）
  - Beckhoff TwinCAT XML：`.TcPOU`、`.TcGVL`（全局变量 / 常量）、`.TcDUT`（`STRUCT` / 枚举 / 别名类型）
- **格式导出（`plc-io` / `plc-sim`）**：Canonical IR JSON；PLCopen TC6 XML（LD 与 ST 主体）；IEC 61131-3 Structured Text（LD 确定性降级为赋值，无法降级的 LD 功能块 / FBD / SFC / IL 输出 `(* TODO: unsupported ... *)` 注释并逐条计入告警）。
- **画图 + 看图（`plc-render`）**：LD 确定性电气轨线网格 SVG（功能块含实例名与引脚、自适应单元宽度）+ FBD / SFC / 调用图 `rust-sugiyama` 分层布局 SVG（多边形箭头、条件标签）+ `resvg` 无头 PNG + 精确 `layout.json` bbox 清单 + 规范文本视图；SVG 元素带 `data-id` / `data-tag` / `data-rung` / `data-kind`。
- **审图（`plc-lint`）**：12 条规则 + 每 POU 指标（`metrics`：梯级数、变量数、调用出入度、圈复杂度）+ Rung / 变量级语义 Diff：

  | 规则 | 级别 | 含义 |
  | --- | --- | --- |
  | `PLC001` | error | 同一 Tag 跨梯级重复普通线圈（双线圈） |
  | `PLC002` | info | 局部 / 全局 Tag 声明后未被引用 |
  | `PLC003` | error | 图形体引用未定义 Tag（ST / IL 自由文本不做标识符抓取，避免误报） |
  | `PLC004` | warning | 空 POU / 空梯级 / 空 FBD / 空文本体 |
  | `PLC005` | error | POU 调用图存在环 |
  | `PLC006` | info | 非 Program POU 从未被调用（死 POU） |
  | `PLC007` | error / warning | SFC 缺初始步（error）/ 步不可达（warning） |
  | `PLC008` | error | ST / FBD 中除数或 `MOD` 为字面量 0 |
  | `PLC009` | warning | LD 中同一 FB 实例被多个块调用 / ST 中同一 `R_TRIG` / `F_TRIG` 实例被重复调用（边沿记忆被破坏） |
  | `PLC010` | warning | SFC 死端步 / 恒 `FALSE` 陷阱步 / 转移指向不存在的步 |
  | `PLC011` | warning | ST 圈复杂度 > 15 或 LD 梯级数 > 50 |
  | `PLC012` | info | 变量 / 全局 Tag / 梯级缺少注释 |

- **仿真（`plc-sim`）**：纯 Rust 布尔 LD 求值器；多扫描激励场景（`{pou, initial, scans: [{inputs, expect}]}`，真实上升/下降沿记忆，逐扫描 trace，首个失败扫描与不匹配明细）；可选外部 `IronPLC v0.266.0+`：`probe_ironplc()` 真实探测 `ironplcc` / `ironplcvm` 并跑 `--version`，`export-st --verify-ironplc` 调用本机 `ironplcc check` 校验导出 ST（未安装时如实报告 `available: false`）。
- **无头 CLI + MCP（`plc-cli`）**：单二进制 `maiyulao-plc`。

## CLI 命令

| 命令 | 作用 | 退出码 |
| --- | --- | --- |
| `inspect <file>` | 解析任意支持格式，输出摘要 + 规范文本 + 转换告警 JSON | 0 / 2（错误） |
| `convert <in> -o <out> [--to json\|plcopen]` | 转为 Canonical IR JSON 或 PLCopen TC6 XML | 0 / 2 |
| `render <in> --out-dir <dir> [--pou <name>] [--png]` | 每个 POU 输出 `.svg` / `.layout.json` / `.txt`（可选 `.png`） | 0 / 2 |
| `lint <in> [--fail-on error\|warning\|info\|never]` | 运行 `PLC001`–`PLC012` 并输出 `findings` + `metrics` | 超阈值 1 |
| `diff <before> <after>` | Rung / 变量级语义 Diff | 有变化 1 |
| `export-st <in> [-o <out.st>] [--verify-ironplc]` | 导出 IEC 61131-3 ST；无 `-o` 时 ST 写 stdout、报告写 stderr | IronPLC 校验失败 1 |
| `sim-run <in> --scenario <scenario.json>` | 多扫描 LD 激励场景 | 断言失败 1，场景无法执行 2 |
| `sim-probe` | 真实探测外部 IronPLC CLI | 0 |
| `mcp` | 启动官方 `rmcp` stdio MCP Server | 0 |

## MCP 工具（10 个）

`plc_inspect`、`plc_lint`、`plc_diff`、`plc_render`、`plc_convert`、`plc_sim_probe`、`plc_export_st`、`plc_sim_run`、`plc_decompile`、`plc_eval`——与 CLI 共享同一套 Rust 核心类型。

`plc_eval` 需要以 `js-vm` feature 构建，否则如实返回 `TOOL_UNAVAILABLE`。工具数与名单由 `scripts/ci/verify_stability_locks.py` 对照 `crates/plc-cli/src/mcp.rs` 静态校验，漂移即失败。

## 快速开始

```bash
cargo test --workspace
cargo run --bin maiyulao-plc -- inspect tests/fixtures/motor_seal_in.plc.json
cargo run --bin maiyulao-plc -- convert tests/fixtures/motor.L5X -o /tmp/motor.plc.json --to json
cargo run --bin maiyulao-plc -- render tests/fixtures/plcopen_ld_fbd_sfc.xml --out-dir /tmp/plc-out --png
cargo run --bin maiyulao-plc -- lint tests/fixtures/motor_seal_in.plc.json --fail-on error
cargo run --bin maiyulao-plc -- export-st tests/fixtures/motor_seal_in.plc.json -o /tmp/motor.st
cargo run --bin maiyulao-plc -- sim-run tests/fixtures/motor_seal_in.plc.json --scenario tests/fixtures/motor_seal_in.scenario.json
cargo run --bin maiyulao-plc -- mcp
```

`crates/plc-cli/tests/e2e.rs` 以真实子进程拉起 `maiyulao-plc`，端到端覆盖上述全部命令与 MCP `initialize` → `tools/list` 握手。

详见 [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md) 与 [AGENTS.md](AGENTS.md)。

## 许可

`AGPL-3.0-only`。
