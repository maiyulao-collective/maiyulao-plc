# 日志、JSONL 飞行记录仪与 `doctor --replay` 使用手册

> 对应规范：[`OBSERVABILITY_AND_CI_SPEC_V1.md`](./OBSERVABILITY_AND_CI_SPEC_V1.md) Track OBS-1（Wave A）。
> 实现全部位于 `crates/plc-cli/src/{logging,trace,replay}.rs`，底层 6 个库 crate 未改动，未新增任何第三方依赖。

## 1. 运行日志（stderr / 可选滚动文件）

| 开关 | 说明 |
|---|---|
| `--log-level <error\|warn\|info\|debug>` | 优先级：CLI 参数 > `PLC_LOG` > `RUST_LOG`（取最后一条简单级别，如 `plc_cli=debug` → `debug`）> 默认 `warn` |
| `--log-format <json\|pretty>` | `mcp` 与非 TTY 默认 `json`；交互终端默认 `pretty`（`LEVEL component: message {其余字段}`） |
| `--log-file <PATH>` | 额外追加 JSON 行；超过 64 MiB 轮转为 `.1`..`.5`（最多保留 5 个）；打开/写入失败只在 stderr 提示一次，不影响命令 |

- **日志永远不写 stdout**。`maiyulao-plc mcp` 下 stdout 只有 JSON-RPC；不使用已废弃的 MCP `notifications/message`（SEP-2577）。
- 每条 JSON 记录按键序输出：`ts_unix_ms`、`level`、`trace_id`（无请求上下文为空串）、`component`（`cli`/`mcp`/`logging`/`trace`）、`message`，以及按需出现的 `tool`、`snapshot_id`、`dialect`、`stage`、`cache_hit`、`fuel_used`、`error_code`（`PlcErrorCode::as_str()`）、`duration_ms`、`exit_code`。
- 默认 `warn` 下成功命令不产生日志；失败命令输出一条 `error` 记录（`message` 以 `error:` 开头，并带 `error_code`）。`info` 每请求一条 `request finished` 摘要，`debug` 额外每阶段一条 `stage finished`。
- `export-st` / `export-smt` 不带 `-o` 时 stdout 是导出正文，机读报告照旧写 stderr——这是结果通道，不是日志，不受日志级别影响。

**脱敏与截断**：键名含 `token`/`secret`/`password`/`passwd`/`api_key`/`apikey`/`authorization`/`cookie`/`credential`/`private_key` 或为 `env`/`env_*` 的值一律替换为 `[REDACTED]`；自由文本中的 `token=…`、`api_key: "…"`、`Bearer …` 同样打码。字符串按 UTF-8 字符边界截断（超过 200 字符 → 前 140 + `…` + 后 32），数组最多 64 项（追加 `…(+N more)`），单行上限 64 KiB（超限只保留信封字段并标 `line_truncated: true`）。日志不输出源码全文与环境变量值。

## 2. 录制：`MAIYULAO_PLC_TRACE_JSONL`

```bash
export MAIYULAO_PLC_TRACE_JSONL=/tmp/plc-trace.jsonl   # 未设置 = 关闭（仅一次 AtomicBool Relaxed 读取）
export MAIYULAO_PLC_TRACE_NODE_LIMIT=256               # 每请求每阶段 trace.node 上限；full = 不限
maiyulao-plc lint motor.L5X
maiyulao-plc mcp                                       # 每次 tools/call 记为一个请求
```

- `NODE_LIMIT` 为 `0`、负数或非法值时回退 `256` 并在 stderr 警告一次。
- 硬限额：`JOURNAL_VERSION = 1`；单条记录 `< 64 KiB`（超限只保留信封字段与 `stage` 并标 `record_truncated: true`，`seq` 不断号，绝不写半行）；整个文件 `1 GiB`（到顶停止追加并告警一次）。打开/写入失败只报一次 `trace_failure`，命令照常执行。
- 每条记录含 `v`、`trace_id`、`seq`（同请求从 0 严格递增）、`ts_unix_ms`、`kind`：

| kind | 关键字段 |
|---|---|
| `trace.begin` | `command`（子命令或 MCP 工具名）、`transport`（`cli`/`mcp_stdio`）、`traceparent`（仅合法时）、`node_limit`（`null` = full） |
| `trace.step` | `stage`（`load`/`cache`/`render`/`lint`/`sim`/`decompile`/`eval`/`export`/`ironplc`）、`duration_us`、`cache_hit`、`fuel_steps_used`、`fuel_bytes_used`、`fuel_limit`、`outcome`、`error_code`、`detail` |
| `trace.node` | `stage`、`pou`、`rung`、`node_id`、`tag`、`disposition`（`preserved`/`bagged`/`coerced`/`dropped`/`flagged`）、`code`、`before_hash`/`after_hash`、`reason` |
| `trace.end` | `outcome`、`error_code`、`exit_code`、`duration_us`、`semantic_fingerprint`、`ledger_summary`、`snapshot_id`、`dialect`、`fuel_steps_used`、`node_events_suppressed`、`node_events_suppressed_by_stage` |

阶段说明：`load` 是读取原始字节（`diff`/`convert`/`export-st`/`verify-ironplc` 为 `plc_io` L0 导入）；`cache` 是 `SemIrCache::load_and_freeze`，`cache_hit=false` 时包含解析 + 冻结（`detail.includes = "parse+freeze"`）；`diff` 记为 `lint` 阶段（`detail.op = "diff"`，`diff_projects` 属于 `plc-lint`）。`semantic_fingerprint` 为 64 位小写 hex（`decompile`/`eval` 取其回放指纹）。

**`trace.node` 的来源（Wave A 只取 CLI 已有结果）**：`SemIR` 账本的 `degraded_or_dropped`（`load`，`coerced`/`dropped`）、L0 导入警告（`load`，`flagged`）、`LintReport.findings`（`lint`，`flagged`，`code` = 规则号）、`ViewIR` 结构标记（`render`，`flagged`）、ST 导出警告（`export`，`dropped`）、仿真失配（`sim`，`flagged`）、`decompile().loss_report`（`unsupported` → `dropped`，`not_preserved` → `flagged`）、`eval` 产出的工程（`preserved`，`after_hash` = 指纹前 16 位）。底层算子的逐指令 / 逐节点事件属于 Wave B，当前**不会**出现；`bagged` 目前只体现在 `ledger_summary.unknown_bagged` 计数里；`input_sha256` 暂未记录（`plc-cli` 无 SHA-256 依赖，内容寻址请用 `snapshot_id`）。

**对账铁律**：`complete: true` 只说明请求有始有终；只要 `node_events_suppressed > 0`，这份日志就**不能**用于逐节点无损对账——设 `MAIYULAO_PLC_TRACE_NODE_LIMIT=full` 后重录。

## 3. MCP 与 SEP-414 `traceparent`

`rmcp 3.17` 通过 `RequestMetaObject` 提取器暴露请求 `_meta`，因此每个工具调用都会读取 `_meta.traceparent`：格式合法（`00-<32 小写 hex>-<16 小写 hex>-<2 hex>`、id 非全零）时直接沿用其 trace id，并原样记入 `trace.begin.traceparent`；缺失或非法时本地生成 32 位 hex `trace_id`（非法值另记一条 `warn` 日志）。`tracestate` / `baggage` 暂不记录。

```json
{"jsonrpc":"2.0","id":7,"method":"tools/call","params":{"name":"plc_lint","arguments":{"path":"motor.L5X"},
 "_meta":{"traceparent":"00-0af7651916cd43dd8448eb211c80319c-00f067aa0ba902b7-01"}}}
```

## 4. 诊断与回放

```bash
maiyulao-plc doctor [--json]      # version / js_vm_available / ironplcc(vm)_available / trace_enabled / trace_path_set / log_level / vendor_ide_tested=false
maiyulao-plc doctor --replay /tmp/plc-trace.jsonl --json
maiyulao-plc doctor --replay t.jsonl --trace-id 0af7651916cd43dd8448eb211c80319c
maiyulao-plc doctor --replay t.jsonl --pou mainprogram.mainroutine   # ASCII 大小写不敏感
maiyulao-plc doctor --replay t.jsonl --node pous/Main --offset 1000 --limit 1000
```

- **纯只读**：不执行脚本、不改文件；回放的正是当前录制文件时，本次 `doctor` 请求不写入该文件。`doctor` 只报告 `trace_path_set` 布尔值，不泄露路径。
- 过滤：`--trace-id` 精确匹配；`--pou` 按 `trace.node.pou` ASCII 大小写不敏感匹配；`--node` 精确匹配 `node_id` 或 `tag`。带 `--pou`/`--node` 时只返回匹配节点及其请求的 `trace.begin`/`trace.end`。
- 限额：文件 ≤ 1 GiB、单行 ≤ 64 KiB、最多扫描 100 000 个请求（超出置 `truncated: true`）、`--limit` 默认且最大 1000（超出为参数错误，退出码 2）、单页 ≤ 8 MiB；翻页看 `next_offset`。
- 输出（`--json`）：`schema_version`、`ok`、`complete`、`truncated`、`next_offset`、`requests_scanned`、`requests_matched`、`requests_with_errors`、`events`、`entity_events_suppressed`、`entity_events_suppressed_by_stage`、`cache_hits`、`cache_misses`、`total_fuel_steps_used`。不带 `--json` 时打印汇总行 + 每事件一行紧凑 JSON。
- 退出码：日志合法 → `0`（即使回放到的历史请求 `outcome = "error"`；尚无 `trace.end` 的请求体现为 `complete: false`）；文件缺失（`IO_ERROR`）、截断/半行/非法 JSON/超长行/不支持的 `v`（`PARSE_ERROR`）、同请求 `seq` 跳号或重复、`trace.begin` 不在 `seq 0`、`trace.end` 之后仍有记录（`VERIFY_FAILED`）→ `2`，`--json` 时 stdout 给出 `{ok:false,error_code,message}`。

## 5. 安全提示

- 录制文件含文件路径、POU/标签名、诊断原因（已截断、已脱敏），但不含源码全文；分享前仍请自行检查。
- 录制文件以追加方式打开、不会自动轮转；请自行清理或为每次会话设置新路径。
