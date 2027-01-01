# maiyulao-plc 完整架构规范（v1.2 · 黄金手册）

> **地位**：本文件是 `maiyulao-plc` 的**唯一黄金架构准则**，所有人类开发者与 AI Agent（包括 Hark）新增/修改代码均须严格遵守本规范；如有架构级变更，须先更新本文件并经维护者确认后再动代码。
> **状态**：**v1.2 已冻结（D1–D5 全部锁定）**。

```mermaid
flowchart LR
    JS["JS/TS 脚本 (qa-agent-vm · plc_eval)"] <-->|"编译 / 反编译"| L0
    TC6["PLCopen TC6 / L5X"] --> L0
    TIA["TwinCAT / SimaticML / ST"] --> L0
    L0["L0 工程文档层 (ProjIR · 唯一可读写)"] -->|"freeze(): Normalize + Verify + LossyLedger"| L1["L1 语义规范层 (SemIR · 只读快照 / 按 POU 分片)"]
    L1 -->|"lower_to_exec() 唯一源"| L2["L2 控制流与转移层 (ExecIR · 只读流)"]
    L1 --> L3["L3 视图布局层 (ViewIR · 只读图)"]
    L2 --> IRON["IronPLC (.iplc / ironplcvm)"]
    L2 --> SIM["plc-sim (第0拍 prescan + MemoryArena + TON/CTU 闭环)"]
    L2 --> SMT["SMT-LIB2 (Z3 / ESBMC-PLC+)"]
    L3 --> SVG["SVG / PNG / layout.json bbox"]
    L3 --> VIEW["AI 看图与语义 Diff"]
```

---

## 一、定位、非目标与五条硬不变量

### 1.1 产品定位
- **一句话**：AI 原生的无头 PLC 核心引擎（Safe Rust），提供 **JS/TS 编程编译（`plc_eval`）⇄ 多格式工程文件 ⇄ 语义审图/形式化/闭环仿真/渲染看图 ⇄ 可回放反编译**。
- **许可**：**`AGPL-3.0-only`**（D1 已锁定；作者保留商业双许可授权权利，外部 PR 需签 CLA；第三方依赖严守 `MIT / Apache-2.0 / MPL-2.0 / BSD / Unicode-3.0`，零第三方 GPL/AGPL 混入）。

### 1.2 明确非目标（Non-Goals，严禁偷塞）
1. 不做硬实时 PLC 硬件驱动 / EtherCAT / Modbus 现场总线栈。
2. 不声称替代西门子 TIA Portal / Rockwell Studio 5000 / Beckhoff TwinCAT 真机编译与安全认证（IEC 61508）。
3. 不在默认 Cargo workspace 引入 LLVM / C++ 上游 MLIR / TableGen / Electron / 无头浏览器 / Inkscape。
4. 不从零手写 XML、L5X、ST 解析器、JS 引擎或图布局算法（全部复用成熟开源库）。

### 1.3 五条全仓硬不变量
1. **唯一可写入口**：只有 `L0 ProjIR` 可读写；所有下游（审图/Diff/渲染/仿真/导出）只读消费冻结快照 `L1 SemIR`。
2. **禁止假无损**：所有转换必须产出 `LossyLedger`，满足互斥三桶守恒 `exact_preserved + unknown_bagged + degraded_or_dropped.len() == source_items_total`。
3. **禁止线性拍脑袋预算**：所有展开/遍历/递归/仿真必须携带 `&mut FuelBudget`，耗尽返回 `BUDGET_EXCEEDED`。
4. **禁止抹平方言语义**：所有工程必须携带显式 `DialectProfile`，跨厂歧义必须发告警，不得静默改写。
5. **禁止伪就绪**：外部工具（`ironplcc`、`ironplcvm`、`z3`、`rusty`）一律真实探测并返回版本或 `available: false`。

---

## 二、Workspace 与 Crate 拓扑（7 Crate，零循环依赖）

### 2.1 Crate 与核心模块清单

| Crate | 状态 | 职责与模块规划 |
|---|---|---|
| **`plc-ir`** | 已有 + M10 扩展 | `lib.rs`、`proj.rs` (`L0 ProjIR` + `UnknownAttrBag` + `FieldValue<T>` + POU `revision`)、`sem.rs` (`L1 SemIR` 私有构造 + 按 POU 分片 + `freeze()`)、`exec.rs` (`L2 ExecIR`：CFG/Petri/MemoryArena/prescan/扫描序 + 唯一 `lower_to_exec()`)、`ident.rs` (唯一命名/大小写规范)、`dialect.rs` (`DialectProfile`)、`ledger.rs` (`LossyLedger` + `FuelBudget`)、`errors.rs` (统一错误码枚举) |
| **`plc-io`** | 已有 + PR #5 | `lib.rs`（唯一入口 `load_project()` + `QueryOpts` + `SnapshotId` LRU）、`plcopen_graph.rs`、`plcopen_export.rs`（LD/ST/FBD/SFC）、`twincat_decl.rs`、`simaticml.rs`（`FlgNet/v5`）、后续 `simaticml_export.rs` |
| **`plc-render`** | 已有 | `lib.rs`（LD 轨线网格 + FBD/SFC/调用图 `rust-sugiyama` + `resvg` PNG + `layout.json` bbox + 规范文本，视作 `L3 ViewIR` 实现） |
| **`plc-lint`** | 已有 + PR #3 | `lib.rs`（`PLC001`–`PLC012` + metrics + diff）、`naming.rs`（`PLC018` `NamingProfile`）、`safety.rs`（`PLC013`–`PLC017`）、`smt.rs`（SMT-LIB2 契约导出） |
| **`plc-sim`** | 已有 + PR #4 | `lib.rs`（扫描主循环）、`fb.rs`（`TON`/`TOF`/`TP`/`CTU`/`CTD`/`RS`/`SR`/`R_TRIG`/`F_TRIG`）、`plant.rs`（`plant_rules` 闭环）、`ironplc_vm.rs`（真实 `ironplcc`/`ironplcvm` 适配器） |
| **`plc-vm`** | **新增（M11）** | `engine.rs`（唯一隔离 `qa-agent-vm` 的薄适配层，`#[cfg(feature = "js-vm")]`）、`host.rs`（`PlcVmHost` 原生桥）、`plc_stdlib.js`（zlib 预加载构建 DSL）、`plc_compiler.d.ts`（单源 TS 声明）、`help_catalog.rs`（`plc.help()`）、`decompiler.rs`（`L0/L1 → JS` + `loss_report`） |
| **`plc-cli`** | 已有 + M12 | `main.rs`（`clap` 子命令 + `rmcp` MCP Server + `plc_eval` 入口）、`tests/e2e.rs` |

### 2.2 严格依赖矩阵（禁止反向 / 平行依赖）

```text
plc-ir        ──▶ (无内部依赖；仅 serde / serde_json / schemars / thiserror)
plc-io        ──▶ plc-ir
plc-render    ──▶ plc-ir
plc-lint      ──▶ plc-ir
plc-sim       ──▶ plc-ir
plc-vm        ──▶ plc-ir, plc-io, plc-render, plc-lint, plc-sim   [js-vm feature 可选隔离]
plc-cli       ──▶ plc-ir, plc-io, plc-render, plc-lint, plc-sim, (optional) plc-vm
```

> 硬规则：`plc-io` / `plc-render` / `plc-lint` / `plc-sim` 之间**绝不互引**，彻底保证并行开发零冲突。

### 2.3 工具链与安全底线
- `unsafe_code = "deny"`，`clippy::all = "warn"`，`rust-version` 锁定（引入 `qa-agent-vm` 时最低 ≥ `1.88`）。
- 依赖版本以 `Cargo.lock` 为唯一真相源；通过 `cargo-deny`（`deny.toml` 将 workspace 自家 `AGPL-3.0-only` crate 设为白名单，**第三方依赖**仅允许 `MIT / Apache-2.0 / MPL-2.0 / BSD / Unicode-3.0`，严禁第三方 GPL/AGPL 混入）。
- **禁止**在 **`plc-io`** 之外直接解析 `.xml`/`.L5X`/`.TcPOU`/`.st` 原始文本（`plc-ir` 零解析器依赖）。
- **`L1 → L2` 唯一转换源（防小预算缓存毒化）**：`plc-ir/src/exec.rs` 提供全仓唯一的 `plc_ir::lower_to_exec(&SemIR, &mut FuelBudget) -> Result<Arc<ExecIR>, PlcError>`（以及按 POU 粒度的 `lower_pou_to_exec`）。**`OnceLock` 只允许缓存成功结果 `(Arc<ExecIR>, u64 /* 实际消耗步数 */)`**（`OnceLock::get` + 成功后 `set`），严禁将 `Err(BudgetExceeded)` 写入缓存；命中缓存时仍须从调用方 `&mut FuelBudget` 扣减固定轻量读取成本，防止大工程绕过请求预算。严禁 `plc-lint` 与 `plc-sim` 各自展开 CFG/FB。
- **`plc-ir` WASM 纯净红线**：禁止在 `plc-ir` 内使用 `std::fs` / `std::process` / `std::time::{Instant, SystemTime}`（`Instant::now()` 在 `wasm32-unknown-unknown` 编译期不报错、运行时直接 panic）。

---

## 三、四级分层 IR 与数据契约（轻量视图，不复制 4 套大结构体）

### 3.1 `L0 ProjIR`（唯一可读写工程模型）
- **允许**：POU（**每个 POU 携带 `revision: u64` 供增量冻结**）/ Tag / UDT 符号表、原始图形/文本体、源码跨度 `SourceSpan`、厂商扩展槽 `UnknownAttrBag: BTreeMap<String, RawNode>`、三态可选属性 `FieldValue<T> { Inherit, Explicit(T) }`、**`LossyLedger`**。
- **严禁**：展开后的扫描执行序、渲染像素/字体度量、运行态定时器缓存。
- **防默认值污染**：任何缺失属性一律记为 `FieldValue::Inherit`，**严禁 `.unwrap_or(0)` / `.unwrap_or("")` 静默写回**。

### 3.2 `L1 SemIR`（私有构造 + 按 POU 分片只读快照 + `SnapshotId`）
- **构造方式**：`pub struct SemIR(SemInner)`（字段私有），**全仓只有 `plc_ir::freeze(proj, opts, &mut budget) -> Result<SemIR, PlcError>` 能创建**。
- **按 POU 分片槽位（为增量冻结预留 O(1) 复用）**：`SemInner` 定义为 `pous: BTreeMap<PouId, Arc<SemPou>>`（每个 `SemPou` 记录来源 `revision` 并各自挂独立的 `OnceLock<(Arc<ExecPou>, u64)>` 成功缓存）；未来 `plc_eval` 局部改写 1 个梯级时，只要全局 Tag/UDT 表未变，即可 O(1) 复用其余未改动的 `Arc<SemPou>`，无需拆结构体。
- **`SnapshotId` 与有界 LRU 缓存**：`SnapshotId = blake3(raw_bytes + DialectProfile + LoadOpts)`（定义于 `plc-ir`；内存新建工程可基于规范化内容哈希生成）；`plc-io` 内置按字节预算上限淘汰的 LRU（缓存 `Arc<SemIR>`），确保常驻 MCP 连续调 `inspect → lint → sim → render → diff` 只解析一次源工程；同时在 `SemIR` 上提供忽略 `SourceSpan` 的 `semantic_fingerprint() -> [u8; 32]` 供 L3/L5 往返门禁一行比对。
- **内部 2 步 Pass（严禁在 `SemIR` 删除死代码/死边！）**：
  1. `NormalizePass`：走唯一模块 `plc_ir::ident` 完成大小写折叠、字符集校验、符号表绑定，并携带 `DialectProfile`；
  2. `VerifyPass`：校验类型一致性、跨引用完整性、`LossyLedger` 守恒，**100% 忠实保留死梯级、悬空 FBD 引脚、重复输出线圈与并联冗余支路**（仅打结构标记，否则 `plc-lint` 抓不到缺陷、`decompile()` 会静默吞半成品！）。
- **等价归并与死边裁剪归属**：`petgraph::unionfind` 归并 / DCE 只放到 **`plc_diff` 拓扑比较器** 或 **`L2 ExecIR` 可选优化视图**里做。
- **严禁**：保存原始 XML 偏移、设备像素、未归一化字符串。

### 3.3 `L2 ExecIR`（只读扁平执行流，唯一由 `plc_ir::lower_to_exec()` 产出）
- **内容**：单 POU 的扁平 CFG 基本块（ST/表达式）、安全 Petri 网/转移表（SFC/GRAFCET）、显式 FB 状态槽（`TON`/`TOF`/`TP`/`CTU`/`CTD`/`RS`/`SR`/`R_TRIG`/`F_TRIG`）。
- **物理地址重叠内存区（`MemoryArena`）**：凡带 `%I / %Q / %M / %DB` 绝对物理偏移或 TIA slice（`.%X0`）的变量，统一映射到 `MemoryArena` 底层字节数组视图读写（精确遵循方言端序：如 S7 `%MW0` 大端占 `%MB0`(高)+`%MB1`(低)、`%M1.0` 为 bit 0，而 slice `.%X0` 按小端 bit 0）；普通符号名变量才走槽位表。
- **真实扫描周期（第 0 拍 `prescan` + 4 阶段运行序，内联更新 FB 状态）**：
  - **第 0 拍 `prescan(dialect)`**：周期 1 开始前独立跑一次——`RockwellLogix` 清零非保持 `OTE`/`TON` 并预置边沿位防假触发（`OTL`/`OTU` 保持），`SiemensS7` 走 `OB100` 与 DB `Retain` 语义，`IecStrict` 按初始声明建立基准；
  - **周期 `N` 运行序**：`latch_inputs（输入映像锁存；Logix 异步模式支持中扫注入） → advance_clock(dt_ms) → eval_pous（调用点当场内联更新 TON/CTU 等 FB 的 ET/Q/CV，确保后续梯级立刻读到本拍新值且同周期二次调用真实变异两次） → commit_outputs（输出映像刷新）`。
- **严禁**：UI 布局坐标、注释装饰、未展开宏。

### 3.4 `L3 ViewIR`（只读视图，复用现有 `plc-render` 输出模型）
- **内容**：稳定 `node_id`、LD 电源轨网格 bbox、FBD/SFC/调用图 Sugiyama 路由、字体度量、颜色映射。
- **严禁**：反向修改控制语义、读写厂商地址。

### 3.5 `LossyLedger`（互斥三桶守恒）与 `FuelBudget` 契约
```rust
pub enum LossyKind {
    CoercedWithWarning, // 已转换但存在方言语义偏差（如 Logix TON.TT -> IN AND NOT Q；注意 PRE<=0 与复位瞬间边界）
    Dropped,            // 未转换直接丢弃
}
pub struct LossyLedger {
    pub source_items_total: usize,      // 以源格式显式声明的 AST/XML 属性节点为最小单位
    pub exact_preserved: usize,
    pub unknown_bagged: usize,          // 原样进入 UnknownAttrBag 的厂商私有节点
    pub degraded_or_dropped: Vec<DegradedEntry>, // { kind, code, path, reason, severity: Info|Warn|Error }
}
// 互斥三桶不变量：exact_preserved + unknown_bagged + degraded_or_dropped.len() == source_items_total
// 若 mode == Strict 且 degraded_or_dropped 含 Warn|Error 级条目 -> 返回 PlcError::LossyRefused
```
```rust
pub struct FuelBudget {
    pub remaining_steps: u64,
    pub max_depth: usize,
    pub max_bytes: usize,
}
// 展开/递归/仿真每步扣减；耗尽返回 PlcError::BudgetExceeded
```

---

## 四、格式导入导出与厂商方言（`plc-io`）

### 4.1 统一入口与参数防旁路
- 唯一加载函数：`plc_io::load_project(path_or_bytes, opts: &LoadOpts) -> Result<ProjIR, PlcError>`（按内容头 + 扩展名检测，绝不靠单一后缀）。
- 所有查询/转换/导出参数结构统一标注 `#[serde(deny_unknown_fields)]`，拼错字段名直接报 `INVALID_ARGS`。

### 4.2 输入 / 输出矩阵

| 格式 | 导入 | 导出 | 私有信息保留方式 |
|---|---|---|---|
| Canonical IR JSON | 完整 | 完整 | 原生 |
| PLCopen TC6 XML v2.01 | LD / FBD / SFC / ST / IL | LD / ST / FBD / SFC（PR #5） | `UnknownAttrBag` |
| Rockwell L5X | RLL / ST（其余告警） | 规划（M14） | `UnknownAttrBag` |
| Beckhoff TwinCAT | `.TcPOU` / `.TcGVL` / `.TcDUT` | 规划（M14） | Pragma / 属性槽 |
| Siemens SimaticML | `FlgNet/v5`（PR #5 深化） | 规划（M14） | DB/位片/属性槽 |
| IEC 61131-3 ST / IL | 完整（`iec61131`） | ST（含 TODO 告警） | 注释保留 |

### 4.3 `DialectProfile` 语义分歧表（显式声明，禁静默抹平）

| 维度 | `IecStrict` | `SiemensS7` | `RockwellLogix` | `TwinCat3` |
|---|---|---|---|---|
| 标识符大小写 | 不敏感 | 不敏感 | 不敏感 | 不敏感 |
| 字符串首字符下标 | 1-based | 1-based | 0-based（提示） | 1-based |
| 整数溢出 | 未定义（告警） | 回绕 | 取决于指令 | 回绕 |
| `TON` 输入掉落 `ET` | 清零 | 清零 | 对应 `RES` 规则 | 清零 |
| 扫描执行语义 | 从左到右 / 网络序 | Network 序 | Rung 序 | POU 声明序 |
| 上电首扫 / Prescan | 依实现 | `OB100` + DB `Retain` 位 | `Prescan` 清非保持 `OTE`/`TON`（`OTL`/`OTU` 保持） | 初始声明/RETAIN |
| I/O 刷新同步性 | 周期头同步映像 | 默认过程映像同步 | **异步中扫刷新**（需输入缓冲 / `CPS` 防同周期漂移） | 周期同步映射 |
| 字地址字节序 / Slice | 依实现 | **大端**：`%MW0`=`%MB0`(高8位)+`%MB1`(低8位)，`%M0.0` 为 bit 8、`%M1.0` 为 bit 0；注：**TIA slice `.%X0` 仍按小端 bit 0** | 小端 | 小端 |
| `TIME` 位宽与范围 | `TIME`（实现相关）/ `LTIME`（64位） | 有符号 32 位 ms（上限 `24d20h31m23s647ms`），与 64 位 `LTIME` 不同 | `DINT` ms（`PRE`） | 32 位 ms / `LTIME` 64 位 |

> 遇跨方言转换且存在语义分歧时，必须写入 `LossyLedger`（`DIALECT_SEMANTICS_DIVERGENCE`）。

---

## 五、JS/TS 编译器 VM 与双向反编译器（`plc-vm`）

### 5.1 引擎选型与单文件隔离
- 上游：**`quickagent-lab/quickagent` 的 `crates/qa-agent-vm`（`v0.2.1`，`Apache-2.0`，纯 Rust + `swc`）**。
- **硬锁定**：必须 pin 死精确 commit SHA（**禁止追 `master`**），并包在 `#[cfg(feature = "js-vm")]` 后。
- **单文件隔离**：业务代码不直接 `use qa_agent_vm::*`，统一经 `plc-vm/src/engine.rs` 封装，`engine.rs` 对外签名**严禁暴露任何 `qa_agent_vm` / `swc` 原生类型**（未来可无痛替换为 `rquickjs` 或 `boa_engine`）。

### 5.2 沙盒安全边界
- 无网络、无任意 subprocess、无环境变量读取；
- 文件读写仅限显式挂载的工作目录，经过唯一写盘门禁 `check_save_path()`（拦截路径穿越、符号链接逃逸）；
- 强制注入指令/步骤 `FuelBudget` + 墙钟超时 + 单次返回体字节上限。

### 5.3 AI 友好 SDK 与单源声明
- **`plc_stdlib.js`**（zlib 压缩预加载到 VM Heap）：暴露 `globalThis.plc`。
- **`plc_compiler.d.ts`**：唯一 TS API 声明真相源（`plc.dts()` / CLI `--dts` 直接输出）。
- **`plc.help()`**：≤2 KiB 紧凑分层目录（`project / build / io / lint / sim / view`）。

### 5.4 `PlcVmHost` 原生桥最小稳定面（v1）
- 构建：`new plc.Project({ name, dialect })`、`p.globalTag(...)`、`p.pou(...)`、`pou.rung(...)`、`pou.fbd(...)`、`pou.sfc(...)`、`pou.st(...)`、`fb.ton/tof/tp/ctu/ctd/rs/sr(...)`
- 读写：`plc.open(path, opts)`、`p.save(path, opts)`（支持 `.plc.json`/`.xml`/`.st`）
- 校验/分析：`p.lint(opts)`、`plc.diff(a, b)`、`p.exportSmt(pou)`、`p.verifyIronPlc()`
- 执行/看图：`p.sim(scenario)`、`p.render(opts)`、`p.decompile(opts)`

### 5.5 反编译器 `decompile()` 契约
- 输出结构：`{ snapshot_version, dialect, meta, pous, tags, code, loss_report }`。
- **明确承诺**：`code` 在 `plc_eval` 重放后生成的 **`SemIR::semantic_fingerprint()` 与原工程行为/语义等价**（节点、连接、类型、FB 实例、初值、属性继承一致）；
- **明确不承诺**：字节级、排版级、原始注释缩进或厂商私有图形坐标 100% 还原（私有扩展由 `UnknownAttrBag` 旁路保留）。

---

## 六、静态审图、形式化验证与闭环仿真（`plc-lint` + `plc-sim`）

### 6.1 规则矩阵
- 默认启用：`PLC001`–`PLC012`（已有）+ **`PLC013`–`PLC017`**（PR #3：N5 局部遮蔽全局、N3 保留字/无意义名、魔法数字、弃用 `IL`、`TON/CTU` 等状态撕裂）。
- 可选 Profile：`PLC018`（`NamingProfile::{None, PlcOpen, TwinCat}`，默认 `None` 不制造噪音）。

### 6.2 形式化接口（`smt.rs`）
- 输出括号平衡、语义透明的 **SMT-LIB2** 转移系统骨架，对接外部 `Z3` / `ESBMC-PLC+`。
- 不支持的特性（复杂 FB/浮点/厂商指令）在注释与返回告警中明示，**不得静默略过**。

### 6.3 内置仿真与外部运行时分级
- `plc-sim`：纯 Rust 确定性虚拟时钟 `dt_ms`（默认 100ms）+ 标准有状态 FB（`TON`/`TOF`/`TP`/`CTU`/`CTD`/`RS`/`SR`/`R_TRIG`/`F_TRIG`）+ `plant_rules` 闭环耦合。
- 外部 **`IronPLC`（MIT，Safe Rust）**：调用真实 `ironplcc compile` → `.iplc` → `ironplcvm`；未安装时如实返回 `available: false`。
- **诚实分级字段**（所有验证报告必带）：`verified_by: ["plc_sim" | "ironplcc" | "ironplcvm" | "z3"]` + `vendor_ide_tested: false`。
- **可选外挂 `RuSTy`（GPL-3.0，LLVM 21）**：仅作为外部子进程插件，严禁写入默认 `Cargo.toml`。

---

## 七、无头渲染、CLI 与 MCP 契约（`plc-render` + `plc-cli`）

### 7.1 `plc-render` 三通道对齐
- SVG（带 `data-id`/`data-tag`/`data-rung`/`data-kind`）、`layout.json` bbox、规范文本 `.txt` 共享稳定 `node_id`；`resvg` 无头出 PNG。

### 7.2 CLI 退出码契约（确定性，不许乱改）
- `0`：成功 / 检查通过 / 无变更
- `1`：门禁超阈值（`lint --fail-on`）/ 断言失败（`sim-run`）/ 存在语义差异（`diff`）/ `IronPLC` 校验失败
- `2`：参数错误 / 解析失败 / `LossyRefused` / `BudgetExceeded` / 场景非法

### 7.3 MCP 工具矩阵
- 传输：默认 `rmcp` `stdio`（关闭 default features 规避 `RUSTSEC-2026-0543`）；Streamable HTTP 放 M14 可选 feature。
- 工具：保留 8 个原子工具（`plc_inspect`、`plc_lint`、`plc_diff`、`plc_render`、`plc_convert`、`plc_sim_probe`、`plc_export_st`、`plc_sim_run`）+ 新增 **`plc_eval`**（`js-vm` feature）与 **`plc_decompile`**（薄封装）。

### 7.4 统一错误码注册表（`plc_ir::errors::PlcErrorCode`，全仓单源）
`INVALID_ARGS` · `IO_ERROR` · `PARSE_ERROR` · `UNSUPPORTED_CONSTRUCT` · `DIALECT_SEMANTICS_DIVERGENCE` · `LOSSY_REFUSED` · `BUDGET_EXCEEDED` · `VERIFY_FAILED` · `SIM_ASSERT_FAILED` · `SANDBOX_VIOLATION` · `TOOL_UNAVAILABLE`

---

## 八、测试矩阵、真实语料库与分阶段里程碑

### 8.1 开源脏语料回归库（`corpus/`，解决“手造 6 个小样本”盲区）
分两层：轻量基础子集进 git（CI 必跑），大体积外部语料通过下载脚本/缓存拉取（**仅作测试期磁盘读取，严禁 `include_bytes!` 编进二进制**）：
- `OSCAT Basic`（`EPL-2.0` 许可，经典 IEC 61131-3 ST 工业库）
- `OpenPLC` 官方示例工程
- `Agents4PLC` Dataset v2.0（70 medium + 3 hard 题集）
- `PLCWorld` 闭环仿真样例
- `PLCopen` 官方 TC6 示例 XML

### 8.2 五级自动化门禁 + 机械架构红线脚本
1. **L1 导入门禁**：真实语料全量解析不 panic、不 OOM（`FuelBudget` 生效）。
2. **L2 账本守恒**：`proptest` 全字段填充往返，确认互斥三桶守恒 `exact_preserved + unknown_bagged + degraded_or_dropped.len() == source_items_total`。
3. **L3 语义往返**：`XML → ProjIR → SemIR → XML → ProjIR → SemIR` 比对 `semantic_fingerprint()`。
4. **L4 真实编译执行**：安装 `ironplcc`/`ironplcvm` 的 CI job 跑 ST 编译与字节码测试。
5. **L5 反编译回放**：`工程 → decompile().code → plc_eval → 保存 → 再反编译` 比对 `semantic_fingerprint()`。
- **机械架构门禁 `scripts/ci/verify_architecture_gates.py`（M10 同步落地，8 条物理红线防写飘）**：
  1. 依赖矩阵锁：`plc-io`/`plc-render`/`plc-lint`/`plc-sim` 之间零互引；
  2. 解析归属锁：`plc-io` 之外零 XML/L5X/ST 解析库调用；
  3. VM 隔离锁：`plc-vm/src/engine.rs` 之外零 `qa_agent_vm`/`swc` 引用；
  4. 默认值污染锁：非测试代码禁对 `FieldValue` 调 `.unwrap()`/`.expect()` 或静默兜底；
  5. 预算穿透锁：递归/展开/仿真公开入口签名必含 `&mut FuelBudget`；
  6. `plc-ir` WASM 纯净锁：禁 `std::fs` / `std::process` / `std::time::{Instant, SystemTime}`；
  7. 下游禁收 `&ProjIR` + 非测试全局禁 `.unwrap()`/`.expect()`：`plc-lint`/`plc-sim`/`plc-render` 公开签名严禁出现 `ProjIR`，且全工作区生产代码禁止裸 `unwrap`/`expect`（防脏语料 panic）；
  8. 确定性输出锁：`LossyLedger`、`SMT-LIB2` 与 `decompile()` 代码生成严禁直接遍历无序 `HashMap` 产出文本（统一 `BTreeMap` 或显式排序，保证 `semantic_fingerprint()` 跨进程零抖动）。

### 8.3 分阶段里程碑（严格控域、可并行不撞车）

| 阶段 | 目录作用域 | 交付物 | 退出条件 |
|---|---|---|---|
| **M7–M9**（已完成 PR #3/#4/#5） | `plc-sim` / `plc-io` / `plc-lint` | 虚拟时钟+FB+`ironplcvm`；FBD/SFC 导出+`FlgNet/v5`；`PLC013–018`+SMT | 本地合入跑绿 `fmt`+`clippy`+`test` |
| **M10**（架构地基，与 M13a 并行） | `plc-ir/**`、`scripts/ci/`、`deny.toml` | `FieldValue<T>`、POU `revision`、`UnknownAttrBag`、`DialectProfile`、`LossyLedger` 三桶守恒、`FuelBudget`、`SnapshotId`、`SemIR` 按 POU 分片、`semantic_fingerprint()`、`lower_to_exec()`（只缓存成功 `(Arc<ExecIR>, u64)`）、`MemoryArena` + 第 0 拍 `prescan` 契约、`PlcErrorCode`、`ident.rs` + `verify_architecture_gates.py`（8 条红线）+ `deny.toml` | 单测 + `proptest` + 8 条架构门禁全绿，旧接口向后兼容 |
| **M13a**（脏语料拉取，与 M10 并行） | `corpus/**` | `OSCAT`/`OpenPLC`/`Agents4PLC`/`PLCopen` 下载脚本与清单（不进二进制） | 语料就位，供 M10 封死 IR 前做照妖镜 |
| **M11**（JS VM 引擎） | `crates/plc-vm/**` | `feature = "js-vm"` 隔离、`engine.rs`（pin `qa-agent-vm` commit，零外泄类型）、`plc_stdlib.js`、`plc_compiler.d.ts`、`plc.help()`、`PlcVmHost` | 沙盒逃逸/超时/燃料测试 + JS→`.xml`/`.st` 实测全绿 |
| **M12**（反编译 + CLI/MCP） | `plc-vm/src/decompiler.rs`、`plc-cli/**`、`plc-io` LRU | `decompile()` + `plc_eval`/`plc_decompile` MCP + `SnapshotId` LRU + 接通 M7–M9 新参数 | `decompile → eval → save → reopen` `semantic_fingerprint()` 全绿 |
| **M13b**（CI 真编译器五级门禁） | `.github/workflows/` | CI 安装 `ironplcc`/`ironplcvm` 跑真实 L4/L5 门禁 | 真实脏语料 5 级评分基线落盘 |
| **M14**（方言导出补全） | `plc-io/**` | 按语料痛点补齐 `SimaticML` / `L5X` / `TwinCAT` 导出 + 可选 Streamable HTTP MCP | 双向导出往返测试全绿 |

---

## 九、v1.2 全部决策锁定（D1–D5 已冻结）

- **D1（许可协议）**：**`AGPL-3.0-only`**（作者保留商业双许可授权权利；外部 PR 需签 CLA；`deny.toml` 白名单自家 crate，第三方依赖严守 `MIT / Apache-2.0 / MPL-2.0 / BSD / Unicode-3.0`，零第三方 GPL/AGPL 混入；`OSCAT` 等外部语料仅测试期磁盘读取，禁 `include_bytes!`）。
- **D2（JS VM 锁定）**：pin `qa-agent-vm` 精确 commit + `#[cfg(feature = "js-vm")]` + `engine.rs` 零类型外泄 + `plc-ir` 禁 `std::fs` / `std::process` / `std::time::{Instant, SystemTime}`。
- **D3（反编译契约）**：保证 `SemIR::semantic_fingerprint()` 等价 + `UnknownAttrBag` 保留扩展，不承诺排版/注释还原。
- **D4（MCP 传输）**：默认 `stdio`，Streamable HTTP 放 M14 可选 feature。
- **D5（推进顺序）**：M7–M9 合入 → **M10 + M13a 并行** → M11 → M12 → M13b → M14。

---

## 十、参考依据（经一手来源核验）
- MLIR: Lattner et al. (2020), *MLIR: A Compiler Infrastructure for the End of Moore's Law*, `arXiv:2002.11054`; MLIR Passes (`trivial-dce`); ClangIR Static Analysis (2026)
- Pure-Rust MLIR alternative: `pliron` / NVIDIA `cuda-oxide` (2026)
- Compiler IR & PLC Verification: `Charon` (`arXiv:2410.18042v2`), `RuSTy` (`PLC-lang/rusty`), `PLCEQ` (SCITEPRESS 2026), `ESBMC-PLC+` (`arXiv:2606.23870`, 2026), `PLCWorld` (`arXiv:2610.02982`, 2026), `Agents4PLC` (`arXiv:2410.14209`), `AutoPLC` (`arXiv:2412.02410`, 2025)
- Official Standards & Vendor Manuals: IEC 61131-3 Ed.3 §6.6.3.5.5, `PLCopen Coding Guidelines v1.0`, `PLCopen TC6 XML v2.01`, Rockwell `1756-RM094` / `1756-PM010` / `1756-RM018`, Siemens S7-1200 Manual & FAQ `22127697`
- Embedded JS VM & Bytecode Runtime: `quickagent-lab/quickagent` (`crates/qa-agent-vm`, `Apache-2.0`), `IronPLC` (`ironplcc` / `ironplcvm`, `MIT`), `OSCAT Basic` (`EPL-2.0`)
