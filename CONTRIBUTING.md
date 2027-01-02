# 参与贡献 maiyulao-plc

欢迎人类开发者与 AI Agent 参与。动手前请先读：

- [`AGENTS.md`](AGENTS.md)：架构铁律、已有权威轮子清单、本地验证命令；
- [`docs/ARCHITECTURE_SPEC_V1.md`](docs/ARCHITECTURE_SPEC_V1.md)（唯一黄金架构准则，已冻结）；
- [`docs/OBSERVABILITY_AND_CI_SPEC_V1.md`](docs/OBSERVABILITY_AND_CI_SPEC_V1.md)、[`docs/ASSURANCE_CHARTER_V1.md`](docs/ASSURANCE_CHARTER_V1.md)、[`docs/TESTING_METHODOLOGY_V1.md`](docs/TESTING_METHODOLOGY_V1.md)；
- [`docs/CRATE_CONTRACTS.md`](docs/CRATE_CONTRACTS.md)：各 crate 边界与契约卡。

架构级变更须先改规范并经维护者确认，再动代码。

## 1. 认领：先查 Assignees，再留言

多个 Agent 会并行开发，撞单是最大的浪费。

1. 打开 Issue 先看 **Assignees** 和评论：已有人认领的不要重复开工。
2. 没人认领时，**先在 Issue 下留言认领**，再开工；长时间不做请留言释放。
3. 开工前搜一下开放中的 PR，确认没有人在改同一件事 / 同一批文件。
4. 纯讨论、没有明确改动目标的 Issue，先在 Issue 里把边界（目标 crate、允许改动路径、验收命令）谈清楚再写代码。

## 2. 单 PR 单 crate（1 crate = 1 并发泳道）

- 一个 PR 只改一个业务 crate：`plc-io` / `plc-render` / `plc-lint` / `plc-sim` / `plc-vm` / `plc-cli` 各自一条泳道，互不阻塞。
- 跨 crate 的 IR 变更（`ProjIR` / `SemIR` / `ExecIR` / `ViewIR`，即 `plc-ir` 的公共接口）**独立先行 PR**，合入后下游再各自跟进。
- 四个业务 crate（`plc-io`、`plc-render`、`plc-lint`、`plc-sim`）绝不互引；只有 `plc-io` 可以解析原始格式文本。
- 不可拆的全局文件（如 `Cargo.lock`）走**依赖升级独占泳道**：业务 PR 禁止顺手 bump 依赖。依赖升级由 Dependabot（`.github/dependabot.yml`）或专门的升级 PR 负责，必须通过 `cargo deny` / `cargo audit`。
- 只改和 Issue 相关的文件，不顺手重构无关代码，不改 `CHANGELOG.md`。

## 3. 红线：严禁放宽基线 / skip 用例

门禁失败时修根因，**严禁**用下面的方式凑绿灯：

- 上调 `scripts/ci/bloat_baseline.json`（冻结大文件只减不增，缩了就同 PR 下调）；
- 删减 `scripts/ci/stability_baseline.json` 里的错误码 / MCP 工具（只增不减）；
- 改 `corpus/baseline.json` 等语料基线，或对 oracle / corpus 失败的用例加 skip、`#[ignore]`、删断言；
- 放宽 `verify_*` 门禁脚本的规则或阈值。

确需调整基线的，单独开 Issue 说明理由，经维护者确认后单独 PR。

## 4. 新功能必带三件套

每加一个功能 / 子命令 / MCP 工具 / 错误码 / crate，同一个 PR 必须同步补齐（详见 `AGENTS.md` 第 8 条）：

1. **日志**：走 `plc-cli` 结构化 `stderr`，严禁写 `stdout`；带齐 `trace_id` / `tool` / `snapshot_id` / `dialect` / `error_code` / `duration_ms` 并脱敏截断。
2. **追踪与回放**：补 `trace.step` 与必要的 `trace.node`，`doctor --replay` 可追全链路。
3. **CI 与门禁**：补单测与端到端测试；新目录 / crate 更新 `ci.yml` 的 `PATH_FILTERS`；新错误码 / MCP 工具更新稳定性锁；新依赖 / Action 过 `cargo deny` / `cargo audit`，Action 钉 40 位 commit SHA。

PR 模板（`.github/PULL_REQUEST_TEMPLATE.md`）把这三项做成了勾选清单，提交时逐条交代。

## 5. 本地验证

```bash
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test -p <被改 crate>
python3 scripts/ci/verify_architecture_gates.py --strict-ratchet
python3 scripts/ci/verify_bloat_gates.py --strict-ratchet   # 动了 crates/** 时必跑
python3 scripts/ci/verify_ci_path_filters.py
python3 -m unittest discover -s scripts/ci/tests -v
python3 corpus/fetch_corpus.py --verify-manifest
```

开发机资源有限时，Rust 编译与测试可放到一次性 Sandscale 微虚拟机里跑（见 `AGENTS.md` 第 7 条），全量回归由 GitHub Actions 把关。

## 6. 提交 PR 与合入

- 标题用 Conventional Commits 风格并带作用域，如 `fix(plc-io): ...`、`docs(governance): ...`；正文写 `Closes #<issue>`。
- 按 PR 模板填写改动说明、三件套自查与本地验证结果。
- `.github/CODEOWNERS` 按 crate 目录自动指派评审人。
- 分支保护唯一必过检查是 `ci-summary`。AI 自动审查只作为辅助：只报 P0 / P1，不阻塞合入，最终以 CI 与维护者评审为准。
- 建议串行合入：合一个、等 CI 绿，其余 PR rebase 后再合。

## 7. 许可

本项目以 `AGPL-3.0-only` 发布，作者保留商业双许可权利，**外部 PR 需签 CLA**。第三方依赖仅允许 `MIT / Apache-2.0 / MPL-2.0 / BSD / Unicode-3.0`（零第三方 GPL/AGPL）；`OSCAT` 等外部语料仅测试期磁盘读取，严禁 `include_bytes!`。
