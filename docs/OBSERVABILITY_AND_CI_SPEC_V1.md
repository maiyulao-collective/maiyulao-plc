# maiyulao-plc 日志、追踪回放与 CI 安全落地规范 v1.0

> 状态：**可执行派单规范（供 Hark 按 Wave A 并行落地）**
> 适用仓库：`maiyulao-collective/maiyulao-plc`（基准提交 `fb021e5`）
> 上位约束：[ARCHITECTURE_SPEC_V1.md](./ARCHITECTURE_SPEC_V1.md)（v1.2）与 `scripts/ci/verify_architecture_gates.py`（8 条机械红线，`0 finding, 0 frozen legacy`）

---

## 一、设计总原则（结合 `cadpeek` 实战与 2026 论文）

1. **默认零开销飞行记录仪，不往核心库塞重型遥测依赖**
   - 借鉴 `cadpeek` 的 `cad_trace.rs`：关闭时只做一次 `AtomicBool::load(Ordering::Relaxed)`，**零堆分配、零锁、零新增重型依赖**。
   - 呼应 *NovaFabric*（`arXiv:2609.12582v1`）与 *Acadlore*（2026）结论：对 AI Agent 引擎来说，最关键的是**因果链可回放的决策收据（flight recorder）+ 诚实的漏记计数**，而不是先搭一套 Grafana/Jaeger 集群。
   - 呼应 `arXiv:2603.17445`：只留最终文本输出无法归因，必须记录中间阶段与关键节点变更。
2. **严守黄金手册 v1.2 边界**
   - **G1 隔离不变**：`plc-io`、`plc-lint`、`plc-sim`、`plc-render` 之间零互引；Wave A 追踪/日志/回放**全部落在 `crates/plc-cli/**`**，不污染底层 6 个库 crate。
   - **G6 WASM 纯净不变**：**禁止**在 `plc-ir` 引入 `std::fs`、`std::process`、`std::time::{Instant, SystemTime}`。
   - **G7/G8 不变**：生产代码零裸 `.unwrap()` / `.expect()`；所有映射输出用 `BTreeMap` 或显式排序。
3. **遵循 2026 MCP 观测规范，明确弃用项**
   - **禁用** MCP 协议自带的 `notifications/message` 日志通道（`2026-07-28` 规范 `SEP-2577` 已正式废弃）。
   - `stdio` MCP 模式下 **`stdout` 只允许合法 JSON-RPC 消息**，任何运行日志一律走 `stderr` 或本地文件。
   - 支持从 MCP `_meta` 透传读取 W3C `traceparent` / `tracestate` / `baggage`（`SEP-414`）；如当前 `rmcp 3.17` 处理器无法直接取 `_meta`，必须如实注释并在本地生成 `trace_id`，禁止伪造或硬改依赖。
4. **先轻量闭环，重扩展延后**
   - 本规范 Wave A **不引入** `opentelemetry-otlp`、`jaeger`、`sentry` 或 `prometheus`；若将来确需远程收集器，另开 Wave B 以默认关闭的 `--features otel` 接入。

---

## 二、Track OBS-1：日志、JSONL 飞行记录仪与 `doctor --replay`

**独占文件作用域**：`crates/plc-cli/**`、`docs/OBSERVABILITY_REPLAY.md`
**禁止改动**：`crates/plc-ir/**`、`plc-io/**`、`plc-lint/**`、`plc-sim/**`、`plc-render/**`、`plc-vm/**`、根 `Cargo.toml`、`deny.toml`、`.github/**`、`scripts/ci/**`

### 2.1 模块拆分

| 文件 | 职责 |
|---|---|
| `crates/plc-cli/src/logging.rs` | 结构化 `stderr` / 可选滚动文件运行日志（纯 `serde_json` + `BTreeMap`，零新增重依赖），统一替换散落的 `eprintln!` |
| `crates/plc-cli/src/trace.rs` | 默认零开销 JSONL 飞行记录仪（`MAIYULAO_PLC_TRACE_JSONL`）、PLC 节点血缘记录、限流/截断/脱敏、以及只读回放解析器 |
| `crates/plc-cli/src/main.rs` | 接入 `--log-level` / `--log-format` / `--log-file` 全局参数；新增 `doctor [--replay ...]` 子命令；给各子命令挂请求级 `RequestTrace` |
| `crates/plc-cli/src/mcp.rs` | 给全部 10 个 MCP 工具调用挂请求级 `RequestTrace` 与 `SEP-414` `traceparent` 提取（受 `rmcp 3.17` 实际 API 约束）；确保 `stdout` 零污染 |
| `crates/plc-cli/src/engine.rs` | 在 `load` / `cache` / `freeze` / `lint` / `sim` / `render` / `decompile` / `eval` / `export` 步骤写入 `trace.step`（含 `cache_hit` 与 `FuelBudget` 实耗） |
| `crates/plc-cli/tests/observability.rs` | 端到端测试：开启日志/追踪时 MCP `stdout` 纯净度、JSONL 四件套完整性、截断与 `suppressed_by_stage` 对账、`doctor --replay` 正常/损坏/跳号/未结束校验 |
| `docs/OBSERVABILITY_REPLAY.md` | 简明操作手册（对齐 `cadpeek/docs/ENTITY_REPLAY.md` 风格：怎么录、怎么按 `--trace-id`/`--pou`/`--node` 查、限制与安全提示） |

> 约束：优先使用 `crates/plc-cli/Cargo.toml` 与根 `Cargo.toml` 已锁定依赖，**不新增 `tracing` / `opentelemetry` / `log` crate**，确保 `Cargo.lock` 零膨胀且不破坏 G1–G8。

### 2.2 日志系统契约（`logging.rs`）

- **输出通道**：
  - `stderr` 为默认通道；**严禁向 `stdout` 输出任何日志**（含 `mcp` 与 `--json` 模式）。
  - `--log-file <PATH>` 可选写入追加文件；单文件达到 `64 MiB` 时轮转保留最多 `5` 个历史文件（`.1`..`.5`），写入失败时在 `stderr` 降级提示一次，不打崩主命令。
- **控制开关**（CLI 显式参数 > 环境变量 > 默认值）：
  - `--log-level <error|warn|info|debug>` / `PLC_LOG`（若未设则回退 `RUST_LOG` 取简单级别，默认 `warn`）。
  - `--log-format <json|pretty>`（`mcp` 默认 `json`，普通 TTY CLI 默认 `pretty`；非 TTY 默认 `json`）。
- **每条 JSON 日志必带字段**（按 `BTreeMap` 键序输出）：
  - `ts`（UTC RFC3339 或 `ts_unix_ms`）、`level`、`trace_id`（无请求上下文可为空串）、`component`（如 `cli`/`mcp`/`engine`）、`tool`（可选）、`snapshot_id`（可选）、`dialect`（可选）、`cache_hit`（可选）、`fuel_used`（可选）、`error_code`（复用 `PlcErrorCode::as_str()`，可选）、`duration_ms`（可选）、`message`。
- **脱敏与截断红线**：
  - 绝不打印环境变量值、疑似凭据键（`token`/`secret`/`password`/`api_key`/`authorization`/`cookie`）或完整工程源码全文。
  - 字符串按 **UTF-8 字符边界**安全截断（超过 `200` 字符时保留 `前 140 + "…" + 后 32` 字符）；数组最多 `64` 项；单行最大 `64 KiB`。

### 2.3 JSONL 飞行记录仪契约（`trace.rs`）

- **环境变量**：
  - `MAIYULAO_PLC_TRACE_JSONL=<path>`：未设置时 `is_enabled()` 仅读一次 `AtomicBool(Relaxed)`，**零分配、零锁、零文件打开**。
  - `MAIYULAO_PLC_TRACE_NODE_LIMIT=<N|full>`：每请求每阶段最多记录的 `trace.node` 条数，默认 **`256`**；`full` 表示不限量（仍受单文件 `1 GiB` 硬上限约束）；`0`、负数或非法值回退 `256` 并向 `stderr` 发一条 warning。
- **文件与单行硬限额**（与 `cadpeek` 对齐）：
  - `JOURNAL_VERSION: u32 = 1`
  - `MAX_RECORD_BYTES: u64 = 64 * 1024`（含换行）
  - `MAX_JOURNAL_BYTES: u64 = 1024 * 1024 * 1024`（1 GiB；超限后停止追加并向 `stderr` 告警一次，绝不写半行或 panic）
  - 文件打开或写入失败只记录一次 `trace_failure`，主业务继续正常执行。
- **四类核心记录**（每条均含 `v: 1`、`trace_id`、`seq`（同请求从 `0` 严格递增）、`ts_unix_ms`、`kind`）：
  1. `trace.begin`：
     - `command`（CLI 子命令或 MCP 工具名）
     - `transport`（`cli` | `mcp_stdio`）
     - `traceparent`（可选，校验符合 W3C `00-<32hex>-<16hex>-<2hex>`）
     - `input_sha256`（可选，源文件字节 SHA-256 十六进制）
     - `snapshot_id`（可选）
     - `dialect`（可选）
     - `node_limit`（`u64` 或 `null` 表示 `full`）
  2. `trace.step`（呼应 `matklad` 2026：必须暴露缓存命中与预算实耗）：
     - `stage`：`load | cache | freeze | lower_to_exec | lint | sim | render | decompile | eval | export | ironplc`
     - `duration_us`
     - `cache_hit`（`bool | null`）
     - `fuel_steps_used`、`fuel_bytes_used`、`fuel_limit`（可得时填写）
     - `outcome`：`ok | error`
     - `error_code`（错误时必填 `PlcErrorCode::as_str()`）
     - `detail`（压缩后的 `BTreeMap` 摘要，禁放全文源码）
  3. `trace.node`（**PLC 版血缘追踪**，对齐 `cadpeek` `trace.entity`）：
     - `stage`
     - `pou`（可选）
     - `rung`（可选，`u32`）
     - `node_id`（可选，稳定节点 ID）
     - `tag`（可选）
     - `disposition`：`preserved | bagged | coerced | dropped | flagged`
     - `code`（可选，如 `PLC019`、`PLC020`、`UNSUPPORTED_CONSTRUCT`、`DIALECT_SEMANTICS_DIVERGENCE`）
     - `before_hash` / `after_hash`（可选，摘要哈希前 16 位）
     - `reason`（截断后简短原因）
  4. `trace.end`：
     - `outcome`：`ok | error`
     - `error_code`（可选）
     - `exit_code`（`0 | 1 | 2`）
     - `duration_us`
     - `semantic_fingerprint`（可选，16 或 64 位小写 hex）
     - `ledger_summary`（可得时：`{ exact_preserved, unknown_bagged, degraded_or_dropped, source_items_total }`）
     - `node_events_suppressed`（`u64`，总漏记条数；无漏记为 `0`）
     - `node_events_suppressed_by_stage`（`BTreeMap<String, u64>`，无漏记为空对象 `{}`）
     - > 对账铁律（与 `cadpeek` / OTel span dropped counts 一致）：`complete=true` 只说明请求有始有终；**只要 `node_events_suppressed > 0`，这份日志就不能用于逐节点无损对账**。
- **采集来源（波次约束）**：
  - Wave A 不改底层 crate，因此 `trace.node` 从 **`plc-cli` 已经拿到的结果**里提取（例如 `InspectSummary` / `LedgerSummary` / `DegradedEntry`、`LintReport.findings`、`ViewIR` 的死梯级/悬空引脚 marks、`decompile().loss_report`、`VendorExport` ledger）。底层算子内部的逐指令/逐节点事件留给 Wave B，如实写在 `docs/OBSERVABILITY_REPLAY.md`。

### 2.4 `doctor` 与 `doctor --replay` 契约

- **`maiyulao-plc doctor [--json]`**（不带 `--replay`）：
  - 输出真实本机运行时诊断：`version`、`js_vm_available`、`ironplcc` / `ironplcvm` 实测可用性、`trace_enabled`、`trace_path_set`（布尔值，**避免**在无必要时泄露敏感路径）、`log_level`、`vendor_ide_tested: false`。
  - 退出码 `0`。
- **`maiyulao-plc doctor --replay <JSONL> [--trace-id ID] [--pou NAME] [--node ID] [--offset N] [--limit N] [--json]`**：
  - **纯只读**：不执行任何脚本、不修改任何工程文件。
  - 限额：单文件上限 `1 GiB`、单行上限 `64 KiB`、最多扫描 `100_000` 个请求、`--limit` 默认 `1000` 且硬上限 `1000` / 单页最大 `8 MiB`。
  - 校验项：
    - 拦截截断/非法 JSON 行 → 返回 `PARSE_ERROR`（退出码 `2`）；
    - 拦截不支持的 `v` 版本号 → 返回 `PARSE_ERROR`（退出码 `2`）；
    - 拦截同请求内 `seq` 跳号或重复 → 返回 `VERIFY_FAILED` 或 `PARSE_ERROR`（统一明确写进输出，退出码 `2`）。
  - 过滤逻辑：
    - `--trace-id` 精确匹配请求；
    - `--pou` 匹配 `trace.node.pou`（大小写不敏感折叠或精确匹配，须在输出与文档说明一致）；
    - `--node` 匹配 `trace.node.node_id` 或 `trace.node.tag`（精确匹配，同时带回同请求关联的 `trace.begin`/`trace.end`）。
  - 输出 JSON 必含：`schema_version`、`complete`（所选请求均已见到 `trace.end`）、`truncated`、`next_offset`、`requests_matched`、`events`、`entity_events_suppressed`、`entity_events_suppressed_by_stage`、`requests_with_errors`、`cache_hits`、`cache_misses`、`total_fuel_steps_used`。
  - 退出码：日志合法且可读 → `0`（即使被回放的某条历史请求自身 `outcome == "error"`）；参数非法 / 文件缺失 / 日志损坏 / 跳号 / 版本不认 → `2`。

---

## 三、Track CI-1：CI 加固、供应链安全与 SLSA 发布流水线

**独占文件作用域**：`.github/workflows/**`、`scripts/ci/verify_stability_locks.py`、`scripts/ci/verify_ci_path_filters.py`、`scripts/ci/tests/**`、`corpus/baseline.json`（可选：更新 `corpus/README.md` 与 `docs/ARCHITECTURE_SPEC_V1.md` 中的 MSRV 备注前请先核实精确 `Cargo.lock` 要求，**Wave A 不要改根 `Cargo.toml`**）
**禁止改动**：`crates/**`、`scripts/ci/verify_architecture_gates.py`、`deny.toml`、`Cargo.toml`、`Cargo.lock`

### 3.1 稳定性锁与路径分流校验（抄 `cadpeek/scripts/ci/`）

1. **`scripts/ci/verify_stability_locks.py`**（纯 Python stdlib，支持 `--self-test`）：
   - 冻结以下两份只增不减（append-only）的公开契约快照（存放在脚本内基线常量或 `scripts/ci/stability_baseline.json`）：
     - **`PlcErrorCode::ALL`**（解析 `crates/plc-ir/src/errors.rs` 中 11 个枚举变体与 `as_str()` wire 名及 `cli_exit_code()` 映射）：禁止删除、重命名或修改已有错误码的退出码；只允许新增。
     - **MCP 工具名清单**（解析 `crates/plc-cli/src/mcp.rs` 中 `#[tool(...)]` 暴露的 10 个工具名）：禁止静默删名或改名。
   - 要求自带 `--self-test` 验证“删码 / 改退出码 / 删工具 / 新增兼容码”4 类正反例。
2. **`scripts/ci/verify_ci_path_filters.py`**（纯 Python stdlib，支持 `--self-test`）：
   - 校验 `.github/workflows/ci.yml` 中 `changes` 路径过滤覆盖仓库内所有顶级目录与 `crates/*`，防止新 crate 或新脚本漏配过滤导致 CI 静默跳过。
   - 自带 `--self-test` 模拟漏配目录必须报失败。

### 3.2 `.github/workflows/ci.yml` 升级

保留现有全部检查项，新增：
1. **`concurrency`（吸取 `cadpeek` 2027-01-01 真实踩坑）**：
   - **禁止**让 `main` 的多个 push 共用同一个 `group: ci-refs/heads/main`（GitHub 同组只保留“1 个在跑 + 1 个排队”，即便 `cancel-in-progress: false`，连续合入 PR 时中间的 `main` 仍会被挤掉变成 `cancelled`！）。
   - 正确写法：PR 按 PR 号分组并允许新 push 取消旧跑；`main` push 按 `github.sha` / `github.run_id` 独立分组，永不相互挤压：
   ```yaml
   concurrency:
     group: ci-${{ github.event.pull_request.number || github.sha || github.run_id }}
     cancel-in-progress: ${{ github.event_name == 'pull_request' }}
   ```
   - 同时保留 `merge_group:` 触发器（为后续开启 GitHub Merge Queue 避免“老基线 PR 绿灯合入后红 main”做好准备），并在 `rust-tests` 上跳过草稿 PR（`github.event_name != 'pull_request' || github.event.pull_request.draft == false`），防止半成品 push 占满并发。
   - 所有架构/稳定性/路径过滤/基线棘轮一律做**硬失败（red gate）**，禁止只打 `warning` 放行过期白名单或高危变更（如 `cadpeek` 曾出现的 Stacked PR base / 过期 allowlist 回退口子）。
2. **`static-gates` job（秒级先跑，先失败先反馈）**：
   - 现有 `verify_architecture_gates.py --self-test`、`--strict-ratchet`、`fetch_corpus.py --verify-manifest`、`corpus/tests`
   - **新增**：`verify_stability_locks.py --self-test` + `verify_stability_locks.py`、`verify_ci_path_filters.py --self-test` + `verify_ci_path_filters.py`、`python3 -m unittest discover -s scripts/ci/tests -v`
3. **`changes` job（路径分流）**：
   - 区分 `rust`（`crates/**`、`Cargo.toml`、`Cargo.lock`、`deny.toml`、`.github/workflows/ci.yml`）与 `corpus`/`docs`；纯改文档或语料时不白编 Rust（`static-gates` 始终跑）。
4. **`rust-tests` job**：
   - 引入 **`cargo-nextest`** 并行跑单测/集成测（保留 `cargo test --doc`），给测试加超时防挂死；
   - 继续保留默认 + `--features js-vm` 两组 `clippy -D warnings` 与测试。
5. **发布包体积门禁（Size Gate）**：
   - 实测默认 release CLI 与 `--features js-vm` release CLI 的真实字节数（打印进 GitHub Job Summary），**先按实测值 + 合理余量定阈值**（例如默认包 `<= 32 MiB`，`js-vm` 包按实测取整 + 25% 余量，严禁拍脑袋填一个过紧导致必红的数！）。
6. **`ci-summary` 聚合 job**：
   - `if: always()`，汇总 `static-gates`、`rust-tests`、`release-build` 结果（允许被分流合理 `skipped`，但凡 `failure`/`cancelled` 一律失败），作为分支保护唯一必过状态检查名。
7. **Action SHA 锁定（SLSA L3）**：
   - 全部第三方 Action 必须 pin 到 **40 位完整 commit SHA**，行尾附 `# vX.Y.Z` 注释（实现时用 `gh api` / `git ls-remote` 查真实 SHA，**严禁编造假 SHA**）。
   - 顶层 `permissions: contents: read` 保持最小权限。

### 3.3 新增 `.github/workflows/security.yml`（供应链安全门禁）

- 触发：`push`（`main`）、`pull_request`（改动 `Cargo.toml`、`Cargo.lock`、`deny.toml`、`security.yml`）、每周定时（`cron`）+ `workflow_dispatch`。
- `permissions: contents: read`。
- Job 1 — **`cargo-deny`**：运行 **`cargo deny check licenses bans sources advisories`**（直接启用仓库里**早已存在但未接入 CI** 的 `deny.toml`！如在当前 `Cargo.lock` 下遇历史 advisory/ban 告警，**必须逐条核验并如实汇报**，严禁靠无脑 `ignore` 糊弄通过）。
- Job 2 — **`cargo-audit`**：检查 RustSec 漏洞数据库（与 `cargo-deny` 互补双锁）。
- 全部 Action 同样 pin 到 40 位完整 SHA。

### 3.4 升级 `.github/workflows/corpus-gates.yml`（防退化基线）

- 保留 `ironplc v0.267.0` 双重 SHA-256 校验与 `$RUNNER_TEMP/corpus-data` 隔离拉取。
- **新增基线对比**（`corpus/baseline.json` + 在 `corpus/run_gates.py` 若需小改需另排，**Wave A 可仅用 `jq`/inline python 对比步骤避免碰 `corpus/run_gates.py`**，记录当前 L1–L5 通过率基线）：
  - L1/L3/L4/L5 的 `pass` 数**只准持平或升高，出现回退即在 `--strict` / `workflow_dispatch` 失败并输出对比摘要到 Job Summary**。
- 顺带核实 `Cargo.lock` 实际 MSRV（在 Job Summary 输出一条 info 提示当前 `Cargo.toml` 声明的 `rust-version` 与依赖实际要求是否一致，Wave A 不擅改 `Cargo.toml`）。

### 3.5 新增 `.github/workflows/release.yml`（多平台自动化发版 + SLSA 溯源）

- 触发：`push: tags: ['v*']` + `workflow_dispatch`（默认 `dry_run: true`）。
- 最小权限隔离：
  - `build` job 仅 `permissions: contents: read`；交叉构建 **默认带 `--features js-vm`** 的 `maiyulao-plc` 发布包：
    - `x86_64-unknown-linux-gnu`（或 musl，若依赖支持则实测）
    - `aarch64-apple-darwin`
    - `x86_64-pc-windows-msvc`
  - 生成 `SHA256SUMS.txt`；
  - 独立 `attest` / `publish` 步骤使用 `id-token: write`、`attestations: write` 调 **`actions/attest-build-provenance`**（SHA pinned！）为构建产物生成签名 SLSA 构建溯源证明；仅在真实 `v*` tag 下带 `contents: write` 发布 GitHub Release。

---

## 四、Hark 并行执行波次（零文件冲突）

| 波次 | 任务代号 | 独占范围 | 可并行 | 预计非测试代码量 |
|---|---|---|---|---|
| **Wave A** | **`OBS-1`** | `crates/plc-cli/**`、`docs/OBSERVABILITY_REPLAY.md` | ✅ 与 `CI-1` 并行 | ~900–1,400 行（严格 `<1,800`） |
| **Wave A** | **`CI-1`** | `.github/workflows/**`、`scripts/ci/verify_stability_locks.py`、`scripts/ci/verify_ci_path_filters.py`、`scripts/ci/tests/**`、`corpus/baseline.json` | ✅ 与 `OBS-1` 并行 | ~600–900 行 |
| **Wave B**（可选后续） | `OBS-2` | 若确需算子级事件：在 `plc-ir` 加零 I/O/零时间纯数据 trait 并在 `io/lint/sim/render/vm` 发出事件；或加默认关闭的 `--features otel` | 待 Wave A 验收后再评估 | — |

> 注：Wave A 派单时注意不要绑死已耗尽日额度的 `mcp-rw-207`，且如把仓库改为私有需先给全局工人补 `maiyulao-plc*` scope。

---

## 五、Wave A 验收门禁与必跑命令

### `OBS-1` 必过项
1. `cargo fmt --all -- --check`
2. `cargo clippy -p plc-cli --all-targets -- -D warnings`
3. `cargo clippy -p plc-cli --all-targets --features js-vm -- -D warnings`
4. `cargo test -p plc-cli` 与 `cargo test -p plc-cli --features js-vm`
5. `python3 scripts/ci/verify_architecture_gates.py --strict-ratchet`（必须仍是 `0 finding(s), 0 frozen legacy`）
6. **硬性端到端断言**：
   - 在同时开启 `PLC_LOG=debug` 与 `MAIYULAO_PLC_TRACE_JSONL=<tmp>` 的情况下拉起 `maiyulao-plc mcp`，验证 `stdout` 上**每一个非空行都是合法 JSON-RPC**（零日志泄漏到 stdout）。
   - `doctor --replay` 对正常会话返回 `complete: true`、`exit 0`；对截断 JSONL、非法版本、`seq` 跳号均返回 `exit 2`；超过 `node_limit` 时 `node_events_suppressed > 0` 且按 stage 汇总精确匹配。
   - 脱敏测试：环境变量或模拟字段里的 `api_key` / `token` / 长文本绝不原样落盘。

### `CI-1` 必过项
1. `python3 scripts/ci/verify_architecture_gates.py --self-test` & `--strict-ratchet`（`0/0`）
2. `python3 scripts/ci/verify_stability_locks.py --self-test` & `verify_stability_locks.py`
3. `python3 scripts/ci/verify_ci_path_filters.py --self-test` & `verify_ci_path_filters.py`
4. `python3 -m unittest discover -s scripts/ci/tests -v`
5. `python3 -m unittest discover -s corpus/tests -v`
6. 所有 `.github/workflows/*.yml` 通过 YAML 语法校验，且**无**未钉 SHA 的第三方 Action（`uses: owner/repo@<40-hex>`）。
7. GitHub PR 上新 `ci.yml`（含 `static-gates` + `rust-tests` + `ci-summary`）与 `security.yml`（`cargo deny` + `cargo audit`）**真实跑绿**。
