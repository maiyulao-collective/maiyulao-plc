# AGENTS.md — maiyulao-plc

AI 驱动的无头 PLC 核心引擎（Rust，`AGPL-3.0-only`），面向 AI 提供 **JS/TS 编译/反编译 · 画图 / 看图 / 审图 / 格式转换 / 仿真桥接**。

> **黄金手册（唯一架构准则）**：动代码前必须先读 [`docs/ARCHITECTURE_SPEC_V1.md`](docs/ARCHITECTURE_SPEC_V1.md)（v1.2，已冻结）、[`docs/OBSERVABILITY_AND_CI_SPEC_V1.md`](docs/OBSERVABILITY_AND_CI_SPEC_V1.md)（日志/追踪回放/CI 安全落地规范 v1.0）、[`docs/ASSURANCE_CHARTER_V1.md`](docs/ASSURANCE_CHARTER_V1.md)（外部纠偏裁判层宪章：黑盒差分 + 域合法蜕变 + 双角色隔离）与 [`docs/TESTING_METHODOLOGY_V1.md`](docs/TESTING_METHODOLOGY_V1.md)（1,800+ 真文件五级压测与双报告方法论，含 `corpus/stress_benchmark.py` SOP）。任何新增/修改不得违反其中的依赖矩阵、五条硬不变量、八条机械红线、功能准入四问与可观测性/CI 同步铁律。

## 架构铁律（与 `docs/ARCHITECTURE_SPEC_V1.md` 同步）

1. **用库不造轮子**：复用成熟三方库（`plcopen`、`l5x`、`iec61131`、`quick-xml`、`roxmltree`、`petgraph`、`rust-sugiyama`、`svg`、`resvg`、`rmcp`、`schemars`、`clap`、后续 pinned `qa-agent-vm`）；不要从零手写解析器、JS 引擎、图布局或 SVG 光栅化。
2. **唯一解析入口与物理隔离**：**只有 `plc-io` 允许解析 `.xml`/`.L5X`/`.TcPOU`/`.st` 原始文本**；`plc-io`、`plc-render`、`plc-lint`、`plc-sim` 四个业务 crate **绝不互引**。
3. **四级分层 IR 与五条不变量**：
   - 只有 `L0 ProjIR` 可读写（`FieldValue<T>` 三态防默认值污染 + `UnknownAttrBag` + POU `revision`）；下游只读消费 `L1 SemIR`（私有构造 `freeze()`、按 POU 分片、**严禁在 `SemIR` 删死梯级/悬空引脚**）。
   - `L1 → L2` 唯一由 `plc_ir::lower_to_exec()` 产出（`OnceLock` 只缓存成功 `(Arc<ExecIR>, u64)`，绝不缓存 `Err(BudgetExceeded)`，命中仍扣轻量预算）。
   - **互斥三桶 `LossyLedger`**：`exact_preserved + unknown_bagged + degraded_or_dropped.len() == source_items_total`（禁止假无损）。
   - **燃料计步 `&mut FuelBudget`**、**显式 `DialectProfile`**（含第 0 拍 `prescan` 与 `MemoryArena` 物理字节重叠区、S7 `%MW0` 大端 vs slice `.%X0` 小端、Logix 异步 I/O）。
   - **确定性输出**：账本 / `SMT-LIB2` / `decompile()` 严禁直接遍历无序 `HashMap`。
4. **WASM 纯净与 VM 隔离**：`plc-ir` 禁 `std::fs` / `std::process` / `std::time::{Instant, SystemTime}`；`qa-agent-vm` 仅限 `plc-vm/src/engine.rs`（`#[cfg(feature = "js-vm")]`，零原生类型外泄）。
5. **三通道输出与反伪协议**：渲染保持稳定 `node_id` 产出 `SVG` / `layout.json` / `.txt`（+ 可选 `PNG`），LD 走确定性电气轨线网格；外部 `ironplcc`/`ironplcvm`/`z3` 必须真实探测，严禁硬编码就绪。
6. **安全与语料红线**：`unsafe_code = "deny"`；生产代码（非 `#[cfg(test)]`）禁裸 `.unwrap()`/`.expect()`；`OSCAT`（`EPL-2.0`）等外部语料仅测试期磁盘读取，严禁 `include_bytes!`。
7. **2c/2g 开发机与 Sandscale 自检纪律**：云服务器仅做编辑、轻量校验和任务编排；**严禁 `find /` 全盘找编译器或 `tar | base64` 打包整个仓库回传**。在 Hark 中改完 Rust 代码准备交差前，优先调用 **`sandscale_rust_exec("maiyulao-plc", "cargo check --workspace --all-targets && cargo test -p <被改 crate>")`** 在一次性 Sandscale `builtin:rust` 微虚拟机里完成真实编译和定向测试（用完自动销毁）；大规模 1,800 文件压测也可直接用 **`python3 corpus/run_in_sandscale.py --out-dir <dir>`** 放到 Sandscale 沙箱跑（自动拉取钉死语料 + `ironplcc` + `--features js-vm` 并将报告回传、结束后销毁微虚拟机）；全量回归仍由 GitHub Actions 把关。
8. **新功能必带三件套（日志 + 追踪 + CI，严禁落下）**：以后每加一个功能/子命令/MCP 工具/错误码/Crate，**同一个 PR 里必须同步补齐**，缺一项不得合入：
   - **日志**：统一走 `plc-cli` 的结构化 `stderr`（或可选滚动文件）日志，**严禁往 `stdout` 写日志**（`stdio` MCP 下 `stdout` 只许走 JSON-RPC，禁用已废弃的 `notifications/message`）；带齐 `trace_id`/`tool`/`snapshot_id`/`dialect`/`error_code`/`duration_ms` 并脱敏截断（不打密钥/全文源码）。
   - **追踪与回放**：同步补 `trace.step`（含 `cache_hit` 与 `FuelBudget` 实耗）与必要的 `trace.node` 节点血缘记录（保留/打包/改写/丢弃/告警），确保 `MAIYULAO_PLC_TRACE_JSONL` + `doctor --replay` 能追出全链路和 `node_events_suppressed_by_stage` 漏记计数；严守 G6，禁止往 `plc-ir` 引 `std::fs` / `std::time::Instant`。
   - **CI 与门禁**：同步补单测与端到端测试（含 `js-vm` 相关功能的 `--features js-vm` 用例）；新增目录/Crate 必须同步更新 `ci.yml` 路径过滤；新增 `PlcErrorCode` 或 MCP 工具必须同步更新稳定性锁基线（只增不减）；新增第三方依赖或 Action 必须通过 `cargo deny` / `cargo audit` 且 Action 钉 40 位 commit SHA。
   - **PR 自查清单**：交 PR 时必须明确逐条交代 ① 日志字段是否补齐 ② `trace.step`/`trace.node` 是否覆盖 ③ 对应测试/CI/稳定性锁/路径过滤是否同步更新。

## 目录分层

- `crates/plc-ir`：中立 IR（`L0 ProjIR` / `L1 SemIR` / `L2 ExecIR`、`LossyLedger`、`FuelBudget`、`DialectProfile`、`PlcErrorCode`、`ident`）
- `crates/plc-io`：唯一格式解析入口 + 导入导出 + `SnapshotId` LRU（IR JSON / PLCopen TC6 / L5X / TwinCAT / SimaticML / ST）
- `crates/plc-render`：画图 + 看图（`L3 ViewIR`：LD 轨线 SVG + FBD/SFC Sugiyama SVG + `resvg` PNG + bbox JSON）
- `crates/plc-lint`：审图（`PLC001`–`PLC018` + `petgraph` 拓扑/环检测 + Rung/变量级 Diff + SMT-LIB2）
- `crates/plc-sim`：虚拟时钟闭环仿真 + 有状态 FB + 可选外部 `IronPLC` 适配器
- `crates/plc-vm`：`#[cfg(feature = "js-vm")]` 隔离 `qa-agent-vm` + `plc_eval` + 纯 Rust 反编译器 `decompile()`
- `crates/plc-cli`：`maiyulao-plc` 无头 CLI + `rmcp` stdio MCP Server

## 本地验证命令

```bash
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
python3 scripts/ci/verify_architecture_gates.py --strict-ratchet
python3 corpus/fetch_corpus.py --verify-manifest
python3 -m unittest discover -s corpus/tests -v
```

> 若本地使用指定 rustup 工具链，前置 `RUSTUP_TOOLCHAIN=1.98.0`。
> 本项目许可为 `AGPL-3.0-only`（作者保留商业双许可权利，外部 PR 需签 CLA）；第三方依赖仅允许 `MIT / Apache-2.0 / MPL-2.0 / BSD / Unicode-3.0`（零第三方 GPL/AGPL）。

## 已有权威轮子清单（新增同类函数前必查）

> 写新 helper 前先 `grep` 下表；同类能力只许扩展唯一权威实现，禁止再造第二份。各 crate 边界见 [`docs/CRATE_CONTRACTS.md`](docs/CRATE_CONTRACTS.md)。

| 需求 | 唯一权威实现 |
|---|---|
| 写 XML（转义 / 非法字符过滤） | `plc-io` 私有 `xml_out::XmlOut`（+ `is_xml_char`） |
| 解析前 XML 属性 / `xmlns` 上限守卫 | `plc_io::check_xml_tag_limits` |
| `ProjIR → SemIR` / `SemIR → ExecIR` | `plc_ir::freeze` / `freeze_incremental` / `plc_ir::lower_to_exec` |
| PLC 物理地址字节区 / 第 0 拍 | `plc_ir::MemoryArena` / `plc_ir::prescan` |
| 快照缓存（LRU，键 `SnapshotId`） | `plc_io::SemIrCache` |
| 有损账本 / 燃料计步 | `plc_ir::LossyLedger` / `plc_ir::FuelBudget` |
| 沙箱文件路径校验 | `plc_vm::check_save_path` |
| 厂商 XML 导出（SimaticML / L5X / TwinCAT） | `plc_io::vendor_export::*` |
| `SemIR → plc.*` 构建代码 | `plc_vm::decompile` |
| 依赖矩阵 / 八条红线 G1–G8 | `scripts/ci/verify_architecture_gates.py` |
| 错误码 / MCP 工具只增不减锁 | `scripts/ci/verify_stability_locks.py` |
| 反膨胀 G9–G12（行数 / 重复 / 契约卡 / 内联测试） | `scripts/ci/verify_bloat_gates.py` |
| 外部黑盒裁判（`plc-sim` vs `ironplcvm` + MR1–MR5） | 独立受保护只读仓 `maiyulao-collective/maiyulao-plc-oracle`（CI 按 `ORACLE_SHA` 只读拉取） |

规则：动 `crates/**` 或新增 crate 的 PR 必须本地跑 `python3 scripts/ci/verify_bloat_gates.py --strict-ratchet` 并通过（`.github/workflows/gc-audit.yml` 会复核，含 jscpd / cargo-machete）。新生产文件 ≤ 1200 行、新内联 `#[cfg(test)]` ≤ 400 行；冻结大文件只减不增，缩了就同 PR 下调 `scripts/ci/bloat_baseline.json`，**严禁上调基线**，超限请拆文件 / 把测试挪到 `tests/` 或 `*_tests.rs`；新增 crate 同 PR 补契约卡。
