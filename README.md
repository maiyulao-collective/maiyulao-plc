# maiyulao-plc

AI 驱动的无头 PLC 核心引擎（Rust，`AGPL-3.0-only`）——面向 AI Agent 提供 **画图、看图、审图、格式转换导出导入** 与 **MCP 工具服务**。

## 核心能力（v0.1）

- **中立 IR（`plc-ir`）**：统一承接 IEC 61131-3 / PLCopen TC6 语义模型、规范化梯级文本与有损转换告警（`ConversionWarning`）。
- **格式互转（`plc-io`）**：自动识别并导入/导出 Canonical JSON、PLCopen TC6 XML（`plcopen` / `quick-xml`）、Rockwell L5X（`l5x`）、Structured Text（`iec61131`）与 TwinCAT XML（`roxmltree`）。
- **画图 + 看图（`plc-render`）**：LD 确定性轨线 SVG + FBD/SFC/调用图 `rust-sugiyama` 布局 SVG + `resvg` 无头 PNG + 精确 `layout.json` 坐标清单。
- **审图（`plc-lint`）**：`PLC001` 双线圈、`PLC002` 未用 Tag、`PLC003` 未定义 Tag、`PLC004` 空 POU/梯级、`PLC005` 调用环、`PLC006` 死 POU、`PLC007` SFC 不可达/缺初始步，以及 Rung 级语义 Diff。
- **仿真适配器（`plc-sim`）**：纯 Rust 布尔 LD 单扫求值器 + 可选外部 `IronPLC v0.266.0+` CLI 真实探针。
- **无头 CLI + MCP（`plc-cli`）**：单二进制 `maiyulao-plc`（`inspect` / `convert` / `render` / `lint` / `diff` / `sim-probe` / `mcp`）。

## 快速开始

```bash
cargo test --workspace
cargo run --bin maiyulao-plc -- inspect tests/fixtures/motor_seal_in.plc.json
cargo run --bin maiyulao-plc -- render tests/fixtures/motor_seal_in.plc.json --out-dir /tmp/plc-out --png
cargo run --bin maiyulao-plc -- lint tests/fixtures/motor_seal_in.plc.json --fail-on error
cargo run --bin maiyulao-plc -- mcp
```

详见 [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md) 与 [AGENTS.md](AGENTS.md)。

## 许可

`AGPL-3.0-only`。
