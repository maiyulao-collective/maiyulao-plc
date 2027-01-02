<!--
提交前请先读 CONTRIBUTING.md。标题用 Conventional Commits 风格，并带上作用域 crate，
例如 `fix(plc-io): ...`。一个 PR 只改一个 crate（跨 crate IR 变更独立先行）。
-->

## 关联 Issue

Closes #

## 改动说明

<!-- 改了什么、为什么（根因），以及刻意没改什么。 -->

- 目标 crate / 泳道：
- 改动路径：

## AGENTS.md 第 8 条三件套自查（缺一项不得合入）

不涉及的项请勾选并注明「不涉及 + 理由」，不要删掉。

### ① 日志

- [ ] 新增日志统一走 `plc-cli` 结构化 `stderr`（或可选滚动文件），**没有往 `stdout` 写日志**（`stdio` MCP 下 `stdout` 只走 JSON-RPC）
- [ ] 带齐 `trace_id` / `tool` / `snapshot_id` / `dialect` / `error_code` / `duration_ms`
- [ ] 已脱敏截断（不打密钥 / 全文源码）

### ② 追踪与回放

- [ ] 补了 `trace.step`（含 `cache_hit` 与 `FuelBudget` 实耗）
- [ ] 补了必要的 `trace.node` 节点血缘（保留 / 打包 / 改写 / 丢弃 / 告警）
- [ ] `MAIYULAO_PLC_TRACE_JSONL` + `doctor --replay` 能追出全链路
- [ ] 未往 `plc-ir` 引入 `std::fs` / `std::time::Instant`（G6）

### ③ 测试 / CI / 稳定性锁 / 路径过滤

- [ ] 补了单测与端到端测试（`js-vm` 相关功能含 `--features js-vm` 用例）
- [ ] 新增目录 / crate 已同步更新 `.github/workflows/ci.yml` 的 `PATH_FILTERS`
- [ ] 新增 `PlcErrorCode` 或 MCP 工具已同步更新稳定性锁基线（只增不减）
- [ ] 新增第三方依赖或 Action 已过 `cargo deny` / `cargo audit`，Action 钉 40 位 commit SHA

## 红线确认

- [ ] 未放宽任何基线（`bloat_baseline.json` / `stability_baseline.json` / `corpus/baseline.json` 等只减不增），未 skip / 删除用例凑绿灯
- [ ] 业务 PR 未顺手 bump 依赖或改 `Cargo.lock`（依赖升级走独占泳道）
- [ ] 未违反 `docs/ARCHITECTURE_SPEC_V1.md` 的依赖矩阵、五条硬不变量与八条机械红线

## 本地验证

<!-- 贴实际跑过的命令与结果；没跑的说明原因。 -->

```bash
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test -p <被改 crate>
python3 scripts/ci/verify_architecture_gates.py --strict-ratchet
python3 scripts/ci/verify_bloat_gates.py --strict-ratchet   # 动了 crates/** 时必跑
python3 scripts/ci/verify_ci_path_filters.py
python3 -m unittest discover -s scripts/ci/tests -v
```
