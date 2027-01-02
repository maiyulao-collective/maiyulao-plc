# Crate 契约卡（Crate Contracts）

> 每个 crate 一张卡：**单一职责 · 公开入口 · 不变量 · 禁止依赖 · 已知坑**。依据：`docs/ARCHITECTURE_SPEC_V1.md`（依赖矩阵 / 五条不变量 / 八条红线 G1–G8）+ HEAD `0d4383e` 实际源码。
> 机械校验：`python3 scripts/ci/verify_bloat_gates.py`（G11）要求 `crates/` 下**每个** crate 在本文有 `## <crate>` 卡且五个字段齐全；新增 crate 必须同一个 PR 补卡。卡里写的是「现在真实如此」，不是愿景——改了入口/不变量就同步改卡。
> 体积棘轮（G9/G12）：新生产文件 ≤ 1200 行（不含内联 `#[cfg(test)]`）、新内联测试 ≤ 400 行；已冻结文件只减不增。
> 基线分片（避免并行 PR 撞同一个热点文件）：`scripts/ci/bloat_baseline.json` 只放全仓值（`limits` / `jscpd` / `cargo-machete` 版本）；每个 crate 的 G9/G12 冻结文件与 `machete_known_unused` 放 `scripts/ci/bloat_baseline/<crate>.json`，条目路径必须在 `crates/<crate>/` 下（跨 crate 条目由 `verify_bloat_gates.py` 拒绝）。缩文件时只改本 crate 分片。稳定性锁基线按源模块拆为 `scripts/ci/stability_baseline/error_codes.json`（`crates/plc-ir/src/errors.rs`）与 `scripts/ci/stability_baseline/mcp_tools.json`（`crates/plc-cli/src/mcp.rs`）；`verify_stability_locks.py` 同时校验 `README.md` 的「MCP 工具（N 个）」数量与名单。
> 不可拆全局文件（`Cargo.lock`、根 `Cargo.toml` 的 `[workspace.dependencies]`、`deny.toml`、`.github/workflows/**`）走「依赖升级独占泳道」：单独开 PR、同一时间只有一个在飞；业务 PR 禁止顺手 bump 依赖或重生成 `Cargo.lock`，确需新依赖请先在 Issue 说明并由独占泳道 PR 落地。

依赖方向（只允许向下）：

```
plc-cli ──> plc-vm ──> { plc-io, plc-render, plc-lint, plc-sim } ──> plc-ir
        └─────────────> { plc-io, plc-render, plc-lint, plc-sim, plc-ir }
四个业务 crate（plc-io / plc-render / plc-lint / plc-sim）彼此绝不互引（G1）。
```

---

## plc-ir

- **单一职责**：中立 IR 与全仓共享的「语义货币」：`L0 ProjIR`（唯一可写）→ `L1 SemIR`（冻结只读）→ `L2 ExecIR`（执行），外加 `LossyLedger` / `FuelBudget` / `DialectProfile` / `PlcErrorCode` / `ident`。不做 I/O、不解析原始文本。
- **公开入口**：`freeze` / `freeze_incremental`（`ProjIR → SemIR` 唯一构造器）、`lower_to_exec` / `lower_pou_to_exec`（`SemIR → Arc<ExecIR>` 唯一产出）、`prescan`、`MemoryArena` / `PhysAddr` / `ScanState`、`LossyLedger`、`FuelBudget`、`SnapshotId`、`FieldValue<T>` / `UnknownAttrBag`、`DialectProfile` / `DialectMeta`、`PlcError` / `PlcErrorCode`（`errors.rs` 单一注册表）、`ident::{fold, validate, IdentKey}`；兼容层 legacy `Project` / `Pou` / `Tag` 及 `ProjIR::{from_project, to_project}`。
- **不变量**：`SemIR` 只能经 `freeze()` 构造，且**不删**死梯级/悬空引脚（只打 `StructuralMark`）；`lower_to_exec` 的 `OnceLock` 只缓存成功结果，绝不缓存 `Err(BudgetExceeded)`，命中仍扣 `EXEC_CACHE_HIT_COST`；账本守恒 `exact_preserved + unknown_bagged + degraded_or_dropped.len() == source_items_total`；确定性输出禁无序 `HashMap`/`HashSet`（G8）；`FieldValue` 不得长出 `unwrap`/`expect` 类访问器（G4）；`ProjPou` 每次编辑必须 bump `revision`（`freeze_incremental` 靠它复用分片）。
- **禁止依赖**：任何 workspace 内部 crate（G1，零豁免）；`std::fs` / `std::process` / `std::time::{Instant, SystemTime}`（G6，WASM 纯净，测试也不例外）；任何 XML/ST 解析库（G2）；`qa-agent-vm` / `swc`（G3）。
- **已知坑**：新旧两套模型并存（legacy `Project` 与 `ProjIR`），新代码只走 `ProjIR → freeze`，别再往 legacy 模型加字段；`sha256.rs` 是为零依赖/WASM 纯净保留的自带实现——别再造第二份摘要；`exec.rs` 已 1217 行（生产 960 行），逼近 1200 上限，新增执行语义请拆模块。

## plc-io

- **单一职责**：**唯一**允许解析原始 `.xml` / `.L5X` / `.TcPOU` / `.st` 文本的 crate：格式探测、导入（lift 到 `L0 ProjIR`）、导出（PLCopen TC6 / 厂商 XML）与 `SnapshotId` LRU 缓存。
- **公开入口**：`load_project_ir` / `load::load_project` / `load_project_with_budget`（任意来源 + `LoadOpts` → `ProjIR` + 显式方言 + 三桶账本）、`SemIrCache`（字节预算 LRU，键 `SnapshotId`）、`check_xml_tag_limits`（输入边界守卫）、`detect_format`、`export_plcopen_xml_with_warnings`、`vendor_export::{export_simaticml, export_l5x, export_twincat, VendorFormat, VendorExport}`、`simaticml::import_simaticml_xml*`；legacy：`load_project(&Path)`、`parse_project`、`import_*_xml`、`import_structured_text`。
- **不变量**：所有 XML 在交给 `plcopen` / `l5x` 前先过 `check_xml_tag_limits`（每标签属性 ≤ 128、`xmlns` ≤ 32，O(n)）；导入必须给出显式 `DialectProfile`，不认识的内容进 `UnknownAttrBag` 而不是丢弃；账本守恒（禁止假无损）；厂商导出只从 `L0 ProjIR` 出发、按 `&mut FuelBudget` 计费、输出确定性（G8：exporter 禁无序容器）；XML 写出统一走私有 `xml_out::XmlOut`（转义 + `is_xml_char` 过滤）。
- **禁止依赖**：`plc-render` / `plc-lint` / `plc-sim` / `plc-vm` / `plc-cli`（G1）；`qa-agent-vm` / `swc`（G3）。
- **已知坑**：`plcopen` / `l5x` 内部锁定 `quick-xml 0.37.5`（`RUSTSEC-2026-0194/0195`），与 workspace 直接依赖的 `quick-xml 0.43` 并存，守卫只是缓解不是修复；厂商导出**从未经 TIA / Studio 5000 / TwinCAT IDE 验证**，不得对外宣称「可直接导入」；L5X 部分 routine 类型仍是 `not yet lowered` 告警；`simaticml.rs`(1499)、`plcopen_graph.rs`(1381)、`plcopen_export.rs`(1240) 已被 G9 冻结，`lib.rs` / `load.rs` / `simaticml.rs` 的内联测试被 G12 冻结——新功能请新建模块，测试放 `tests/`。

## plc-render

- **单一职责**：画图 + 看图：从冻结 `SemIR` 生成 `L3 ViewIR`，三通道同步输出 SVG（`data-id`）/ `layout.json` 包围盒 / 规范文本，可选 `resvg` PNG。
- **公开入口**：`render_semir_pou` / `render_semir_project`（`&SemIR` + `RenderOpts` + `&mut FuelBudget`）、`ViewIR` / `ViewPou` / `ViewMark`、`rasterize_svg_to_png`、`RenderLayout` / `LayoutBox`；legacy：`render_pou`、`render_layered_graph(_labeled)`。
- **不变量**：同一个稳定 `node_id` 同时出现在 SVG `data-id`、`layout.json` 框和规范文本里；LD 走确定性电气轨线网格，FBD/SFC 走 `rust-sugiyama`；结构标记（死梯级、悬空引脚）**可见地画出来**而不是丢掉；所有用户字符串先过 `xml_safe` 再进 SVG 树；渲染器属确定性输出（G8 禁无序容器）。
- **禁止依赖**：`plc-io` / `plc-lint` / `plc-sim`（G1）；XML 解析库（G2）；公开 API 不得出现 `ProjIR`（G7）。
- **已知坑**：legacy `render_pou` 用内部无界预算、永不失败，新调用方一律走 `render_semir_*`；`lib.rs` 生产代码 2187 行，全仓最大，已被 G9 冻结只减不增（拆分候选：LD 网格 / Sugiyama 适配 / 光栅化）；`view.rs` 内联测试 555 行被 G12 冻结；PNG 依赖系统字体，跨平台像素不保证逐字节一致。

## plc-lint

- **单一职责**：审图：规则检查 `PLC001`–`PLC019`、`petgraph` 调用图拓扑/环检测、Rung/变量级 Diff、LD → SMT-LIB2 导出。只读消费 `SemIR`。
- **公开入口**：`lint_semir`（主入口）、`export_ld_smtlib_from_semir(_with)`、`diff_projects`、`NamingProfile`、`LintReport` / `LintFinding` / `DiffReport`；legacy：`lint_project(_with_profile)`、`export_ld_smtlib_skeleton(_with)`。
- **不变量**：IEC 61131-3 标识符大小写不敏感比较（统一走 `plc_ir::ident::fold`）；SMT-LIB2 / 报告顺序确定（G8：`smt.rs` 禁无序容器）；`PLC019` 原样报告 `SemIR` 结构标记，不替上游“修”数据。
- **禁止依赖**：`plc-io` / `plc-render` / `plc-sim`（G1）；XML 解析库（G2）；公开 API 不得出现 `ProjIR`（G7）。
- **已知坑**：`diff_projects` 仍吃 legacy `Project`（CLI 经 `ProjIR::to_project` 桥接）；`lib.rs` 生产 1286 行（G9 冻结）且内联测试 1266 行（G12 冻结，全仓最大），规则请拆到独立模块、测试放 `*_tests.rs`；`Cargo.toml` 声明了 `thiserror` 但源码零引用——`cargo machete` 会报，已记入 `scripts/ci/bloat_baseline/plc-lint.json` 的 `machete_known_unused`，删依赖时同步删该条。

## plc-sim

- **单一职责**：虚拟时钟闭环仿真：LD 求值、多扫描场景运行、有状态标准 FB（`TON`/`TOF`/`TP`/`CTU`/`CTD`/`RS`/`SR`/`R_TRIG`/`F_TRIG`）、`plant_rules` 闭环、ST 导出与可选外部 IronPLC 适配。
- **公开入口**：`run_semir_scenario(&SemIR, &Scenario, &mut FuelBudget)`（内部经 `lower_to_exec` + `plc_ir::MemoryArena`，单次上限 `SEMIR_ARENA_MAX_BYTES`）、`run_ld_scenario_budgeted`、`LdSimulator`、`Scenario` / `ScenarioReport` / `ScanTrace`、`export_project_st(_with_warnings)`、`probe_ironplc` / `verify_st_with_ironplc` / `run_st_with_ironplc`、`PlantRule`、`FbKind` / `FbInstance`。
- **不变量**：时间只来自虚拟时钟（`dt_ms`），结果可复现；所有仿真入口带 `&mut FuelBudget`（G5）；外部工具必须真实探测（`--version` 实跑），不可用就如实返回 `available: false`，严禁硬编码就绪；`verified_by` 只写真实跑过的工具。
- **禁止依赖**：`plc-io` / `plc-render` / `plc-lint`（G1）；XML 解析库（G2）；公开 API 不得出现 `ProjIR`（G7）。
- **已知坑**：IronPLC 适配器会写临时 `.st` 文件并起子进程（`TempStFile` + `std::process`），只在显式调用时发生，不可搬进 `plc-ir`；`lib.rs` 生产 1782 行（G9 冻结）、内联测试 544 行（G12 冻结）；ST 导出对 FBD/SFC/IL 只生成 TODO 注释 + 告警，不是完整转换。

## plc-vm

- **单一职责**：JS/TS 构建 SDK 沙箱（`PlcVmHost::eval`，预载 `plc_stdlib.js`）+ 纯 Rust 反编译器 `decompile()`（`SemIR` → 可重放 `plc.*` 构建代码）。
- **公开入口**：`PlcVmHost` / `VmConfig` / `EvalOutput` / `HOST_METHODS`、`decompile` / `DecompileOpts` / `DecompileOutput`、`check_save_path` / `PathAccess`、`js_vm_available`、`DTS`（`plc_compiler.d.ts` 唯一 TS 声明源）、`STDLIB`、`HELP`（≤ 2 KiB）。
- **不变量**：`qa-agent-vm` 只允许出现在 `src/engine.rs` 且只在 `#[cfg(feature = "js-vm")]` 下（G3），零原生类型外泄；无 `js-vm` 时 `eval` 如实返回 `TOOL_UNAVAILABLE`；宿主面只有 `plc.*`：无网络、默认无子进程、无环境变量，文件 I/O 一律经 `check_save_path`（拒绝 `..`、NUL、越界绝对路径与逃逸符号链接）；每次 eval 受 `FuelBudget` + 墙钟超时 + 返回体字节上限约束；`decompile` 输出确定性（G8）且重放后 `semantic_fingerprint()` 一致。
- **禁止依赖**：`plc-cli`（反向依赖）；XML 解析库（G2）；在 `engine.rs` 以外引用 `qa_agent_vm` / `swc`（G3）。
- **已知坑**：它是编排层，依赖全部四个业务 crate——业务逻辑不要写在这里，只做桥接；`js-vm` 相关改动必须补 `--features js-vm` 测试（默认 CI 不编引擎，容易漏）；`host.rs` 801 行且无内联测试，继续长请拆。

## plc-cli

- **单一职责**：`maiyulao-plc` 无头 CLI + `rmcp` stdio MCP Server：参数解析、装配管线、退出码与结构化输出；不承载业务算法。
- **公开入口**：二进制 `maiyulao-plc`（子命令 `inspect` / `convert` / `render` / `lint` / `diff` / `sim-probe` / `export-st` / `export-smt` / `verify-ironplc` / `sim-run` / `decompile` / `eval` / `sdk-dts` / `sdk-help` / `mcp`）、`PlcMcpServer`（MCP 工具集受 `scripts/ci/stability_baseline/mcp_tools.json` 只增不减锁定，`README.md` 工具数同步校验）、`engine::{Engine, load_project_view, summarize, render_to_dir, …}`、`vm::{decompile_file, eval_source}`。
- **不变量**：每个请求一个显式 `FuelBudget`；管线固定为 `load_project_ir` / `SemIrCache` → 冻结 `SemIR` → `lint_semir` / `render_semir_*` / `run_semir_scenario` / `export_ld_smtlib_from_semir`；退出码 `0` ok / `1` 门禁或断言失败 / `2` 参数·解析·`LOSSY_REFUSED`·`BUDGET_EXCEEDED`·工具不可用；stdio MCP 下 `stdout` 只许 JSON-RPC，日志一律走 `stderr`；新增 `PlcErrorCode` / MCP 工具必须同步稳定性锁基线。
- **禁止依赖**：被任何其他 crate 依赖（它是最顶层）；XML 解析库（G2）；`qa_agent_vm` / `swc`（G3）。
- **已知坑**：结构化日志 / `trace.step` / `doctor --replay` 由进行中的 OBS-1 落地（`crates/plc-cli/**`），本卡不预写其接口，落地后补；`main.rs` 内联测试 602 行已被 G12 冻结，新测试放 `tests/e2e.rs`；`diff` 仍经 legacy `Project` 桥接到 `plc_lint::diff_projects`。
