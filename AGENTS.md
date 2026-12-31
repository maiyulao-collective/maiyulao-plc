# AGENTS.md — maiyulao-plc

AI 驱动的无头 PLC 核心引擎（Rust，`AGPL-3.0-only`），面向 AI 提供 **画图 / 看图 / 审图 / 格式转换 / 仿真桥接**。

## 架构铁律

1. **用库不造轮子**：复用成熟三方库（`plcopen`、`l5x`、`iec61131`、`quick-xml`、`roxmltree`、`petgraph`、`rust-sugiyama`、`svg`、`resvg`、`rmcp`、`schemars`、`clap`）；不要从零手写 XML/IEC 解析器、通用图布局或 SVG 光栅化。
2. **统一中立 IR（`plc-ir`）做唯一真相**：禁止做 N×M 格式直转。任何有损导入/导出**必须**写入 `ConversionWarning`，严禁静默丢元素。
3. **三通道输出**：渲染器必须保持同一套稳定 `node_id` 产出：① `SVG`（带 `data-id`/`data-tag`/`data-rung`）② `layout.json`（精确 `bbox`）③ 规范文本视图 + 可选 `PNG`（`resvg`，缓存系统字体）。LD 梯形图走确定性电气轨线网格，**禁止**丢给 Sugiyama/力导向布局。
4. **反伪协议**：`plc-sim::probe_ironplc()` 必须真实探测 `ironplcc`/`ironplcvm` 并跑 `--version`，严禁硬编码就绪。
5. **`unsafe_code = "deny"`**：全 workspace 禁止 `unsafe`。
6. **2c/2g 开发机纪律**：云服务器仅做编辑、轻量校验和任务编排；Rust 全量编译与 `cargo clippy` / `cargo test` 放 GitHub Actions（或高配本地机）。

## 目录分层

- `crates/plc-ir`：中立 IR（Project/POU/Tag/LD/FBD/SFC/ST/IL + Canonical JSON + 规范梯级文本）
- `crates/plc-io`：格式自动识别 + 导入导出（IR JSON / PLCopen TC6 XML / Rockwell L5X / ST / TwinCAT XML）
- `crates/plc-render`：画图 + 看图（LD 轨线 SVG + FBD/SFC Sugiyama SVG + `resvg` PNG + bbox JSON）
- `crates/plc-lint`：审图（`PLC001`–`PLC007` 静态检查 + `petgraph` 拓扑/环检测 + Rung 级语义 Diff）
- `crates/plc-sim`：单扫布尔 LD 求值器 + 可选外部 `IronPLC v0.266.0+` CLI 适配器
- `crates/plc-cli`：`maiyulao-plc` 无头 CLI + `rmcp` stdio MCP Server

## 本地验证命令

```bash
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

> 若本地使用指定 rustup 工具链，前置 `RUSTUP_TOOLCHAIN=1.98.0`。
> 本项目许可为 `AGPL-3.0-only`；引入新依赖前须确认许可兼容（MIT / Apache-2.0 / MPL-2.0 / LGPL-3.0）。
