# MERGE_AND_ORACLE_POLICY.md — 串行合入、失败回炉与 oracle 只读闭环规范（v1.0）

> 来源：[#31](https://github.com/maiyulao-collective/maiyulao-plc/issues/31) 第 3 组「顺序合入与只读裁判闭环」，由 #35 落地。
> 配合 [`ARCHITECTURE_SPEC_V1.md`](ARCHITECTURE_SPEC_V1.md)、[`OBSERVABILITY_AND_CI_SPEC_V1.md`](OBSERVABILITY_AND_CI_SPEC_V1.md)（§3.2 `ci.yml` / `merge_group:`）、[`ASSURANCE_CHARTER_V1.md`](ASSURANCE_CHARTER_V1.md)（双角色隔离）与 [`TESTING_METHODOLOGY_V1.md`](TESTING_METHODOLOGY_V1.md)（反作弊红线）使用；本文只把既有规则串成可执行流程，**不放宽**其中任何一条。冲突时以上述四份文档为准。
>
> 适用对象：所有向 `main` 合入的 PR（人或 AI 提交均同），以及维护 `ORACLE_SHA` / 各类基线文件的人。

---

## 1. 为什么必须串行

多 Agent 并行开发时，每个 PR 的绿灯只证明「它在**自己的基准提交**上是绿的」。两个各自绿的 PR 先后合入，组合后仍可能红 `main`（典型：A 改 `plc-io` 导出口径，B 按旧口径改了 `corpus/stress_matrix_baseline.json` 或测试断言）。`ci.yml` 已保留 `merge_group:` 触发器（`OBSERVABILITY_AND_CI_SPEC_V1.md` §3.2），就是为这个场景准备的。

硬规则：**任一时刻只允许一个 PR 处于「正在合入」状态；合入判据永远是「在最新 `main` 之上」跑出来的 CI，而不是 PR 打开时的旧结果。**

## 2. 串行合入流程

### 2.1 首选：GitHub Merge Queue（仓库管理员开启后生效）

1. 在 `main` 的分支保护 / ruleset 中开启 **Require merge queue**，合并方式与现行一致，`Build concurrency` 设为 `1`（严格串行；队列稳定后可视情况调到 2–3，但 `Only merge non-failing pull requests` 必须保持开启）。
2. 必过检查只登记 **`ci-summary`** 一个名字（`ci.yml` 的聚合 job，它已按 `changes` 输出区分「未跑」与「失败」）。不要另外登记 `rust-tests` / `release-build`：纯文档 PR 它们会被合法跳过。
3. PR 作者点 **Merge when ready** 即入队；队列在「最新 `main` + 队首 PR」的临时 `gh-readonly-queue/main/*` 分支上以 `merge_group` 事件重跑 `ci.yml`，绿了才真正写入 `main`，红了自动踢出队列并通知作者。
4. 被踢出的 PR 按 §3「失败回炉」处理，**禁止**用管理员权限绕过队列直推。

> 现状核对：`ci.yml` 的 `on:` 已包含 `merge_group:`，`concurrency` 只在 `pull_request` 事件上 `cancel-in-progress`，`merge_group` 与 `main` 的 push 不会被互相取消——开启 Merge Queue 不需要改本仓 workflow。

### 2.2 未开启 Merge Queue 时：人工串行约定

1. **合一个**：从待合 PR 中选 1 个（优先级：依赖升级独占泳道 > 跨 crate IR 变更 > 单 crate 业务 > 文档），确认其 `ci-summary` 是**基于当前 `main` HEAD** 的绿灯后合入。
2. **等 CI 绿**：等 `main` 上这次 push 触发的 `CI` 跑完且 `ci-summary` 为绿，期间不合第二个 PR。若改动命中 `corpus/**`，还要等 `Corpus gates` 结束。
3. **其余 rebase**：其余待合 PR 一律 rebase 到新 `main`（或点 GitHub 的 *Update branch*），重新跑出绿灯后回到第 1 步。基准已过期的绿灯不算数。
4. `main` 一旦变红：立即冻结合入，由最后合入的 PR 作者优先修复或 revert，`main` 恢复绿之前不再合任何 PR（修复 / revert PR 本身除外）。

### 2.3 合入前还要额外点一次外部裁判的情况

`corpus-gates.yml`（含 `maiyulao-plc-oracle` 黑盒裁判）与 `corpus-stress.yml` 只在 `corpus/**` / 自身 workflow 变更、每周定时或手动触发时运行，**普通 `crates/**` PR 不会自动触发**。因此：

- 改动 `plc-io`（导入 / `export-st` / 厂商导出）、`plc-sim`、`plc-vm`、`plc-cli` 中任何影响黑盒 CLI 输出的 PR，合入前由作者或 reviewer 在该 PR 分支上手动触发一次 `Corpus gates`（`workflow_dispatch`，建议勾 `strict`），把 run 链接贴进 PR。
- 改动 `corpus/stress_benchmark.py` 或压测口径的 PR，同样手动触发 `Corpus stress benchmark` 并贴链接。
- 触发结果为红时，走 §3，不得以「这个 workflow 不是必过检查」为由直接合入。

## 3. 失败回炉规则（oracle / corpus / 门禁红灯）

### 3.1 红线（任何角色、任何理由都不得触碰）

以下行为一律视为「凑绿灯」，reviewer 见到即拒收，已合入的立即 revert：

| 禁止行为 | 对应文件 / 位置 |
|---|---|
| 降低 pass 基线（等价于放宽门禁） | `corpus/baseline.json` 的 `pass.L1–L5` |
| 把逐文件棘轮矩阵里的阶段往浅处改、把 `pass→fail` 写回基线 | `corpus/stress_matrix_baseline.json` |
| 上调体积基线、为超限文件加豁免 | `scripts/ci/bloat_baseline.json`（只许下调） |
| 删除 / 改名已锁定的错误码或 MCP 工具，或回退稳定性锁 | `scripts/ci/stability_baseline.json`（只增不减） |
| `#[ignore]`、`skip`、`continue-on-error`、`|| true`、删用例、放宽断言或阈值来消音 | 测试代码、`.github/workflows/**`、`corpus/run_gates.py` 等 |
| 把 `imported` 改成 `rejected`、按语料文件名特判、自动包假 `PROGRAM` | `TESTING_METHODOLOGY_V1.md` §1.5 |
| 把 `unavailable` 记成 `pass`，或无回执把 `vendor_ide_tested` 置 `true` | `ASSURANCE_CHARTER_V1.md` §二 |
| 业务 PR 修改 `ORACLE_SHA`、`ORACLE_REPO`、`docs/ASSURANCE_CHARTER_V1.md`、`scripts/oracle/` | `ASSURANCE_CHARTER_V1.md` §四 角色 B |
| 以「上游 bug」为由新增 `known_divergence` | 只能由 oracle 仓按 §4 流程加 |

允许的基线变更只有一个方向：**通过数升高 / 体积缩小时，在同一 PR 内按真实报告收紧基线**（`corpus-gates.yml` 的 `::notice::... raise the baseline in a PR`），并在 PR 描述贴出对应 run 链接。

### 3.2 回炉步骤

1. **复现**：从失败 run 的 artifact（`corpus-gates-report` / `stress-report.json` / Job Summary）取出失败用例 ID、文件与首个阻断错误码，本地或 Sandscale 复现（`python3 corpus/run_in_sandscale.py --limit <N> ...`）。复现不了先贴证据说明，不要盲改。
2. **定位根因**：检查全部入口（CLI / MCP / 库 API）与 `DialectProfile` 方言契约，修根因，不在出错那一行打补丁。
3. **补回归**：修复同 PR 补正反例回归测试（`crates/**/tests` 或 `*_tests.rs`），红灯用例必须在本仓测试里能独立复现。
4. **重跑**：在 PR 分支上重新跑出 `ci-summary` 绿，并按 §2.3 重跑对应外部裁判，贴链接。
5. **回到队列**：rebase 到最新 `main` 后重新入队（或回到 §2.2 第 1 步）。

### 3.3 升级给人类仲裁

出现以下任一情况，开发者（含 AI）**停手**，在 PR 里贴出规范章节原文、失败 run 链接与复现记录，`@` 维护者仲裁，期间不改任何基线或用例：

- 认为 oracle 用例本身与 IEC 61131-3 / 厂商规范冲突；
- 连续 2 轮修复仍不绿（与 `ASSURANCE_CHARTER_V1.md` §四 角色 B 一致）；
- 失败来自外部工具的 `upstream_limit`（如 `IronPLC v0.267.0` 未实现的 OOP、`qa-agent-vm` 100 KB 上限），需要新增分桶口径。

仲裁结论若是「裁判用例需要改」，由 oracle 仓按 §4 修改后再更新本仓 `ORACLE_SHA`；若是「实现需要改」，回到 §3.2。

## 4. oracle 只读闭环

### 4.1 权限与角色

- `maiyulao-collective/maiyulao-plc-oracle` 是独立仓，主分支受 ruleset `protect-oracle-main` 保护；本仓 CI 只按 `corpus-gates.yml` 中钉死的 40 位 `ORACLE_SHA`，检出到 `$RUNNER_TEMP`（工作区之外）并校验 `rev-parse HEAD`，**只读使用**。
- 本仓的开发者 / 开发 AI（Execution Plane）**对 oracle 仓无写权限，也不得尝试获取**：不推分支、不开 PR 改用例、不 force push、不改其 workflow。需要对 oracle 仓提改动时，只在本仓 PR / Issue 里附「建议 diff + 校验说明」，由 oracle 仓维护者（Assurance Plane）自行评估落地。
- oracle 用例只挂公开黑盒边界（CLI / XML / ST / 仿真 I/O / 渲染几何量），不得为迁就当前实现放宽预期（`ASSURANCE_CHARTER_V1.md` §一、§四 角色 A）。

### 4.2 `ORACLE_SHA` 更新流程

1. oracle 仓维护者在 oracle 仓合入新用例，oracle 自身 CI 绿。
2. 由维护者（非当次业务 PR 作者）在本仓开**独立 PR**，只改 `.github/workflows/corpus-gates.yml` 的 `ORACLE_SHA`（必要时同步 `ASSURANCE_CHARTER_V1.md` 里的 SHA 引用），PR 描述写明新旧 SHA 区间与新增 / 变更的用例 ID。
3. 该 PR 手动触发 `Corpus gates`（`strict`），结果原样贴出：新用例若真实 `fail`，**不得**回滚 SHA 或跳过用例来换绿，而是登记为待修红灯，由业务 PR 按 §3 修复；合入顺序按 §2 串行。
4. 禁止把 `ORACLE_SHA` 改成分支名、tag 或短 SHA。

## 5. 给 `maiyulao-plc-oracle` 的建议 patch（仅建议，不在本仓落地）

现状（`maiyulao-plc-oracle@93f4f05b5ccc43ef2e98c3b430fc2430b3f80de4` 的 `.github/workflows/ci.yml`）没有 `concurrency:`，同一 PR 连续 push 会堆积多个 `verify` run。建议与本仓 `ci.yml` 保持同一策略：PR 上新 push 取消旧 run，`main` 的 push 各自跑完、互不取消，权限维持 `contents: read` 不变。

```diff
--- a/.github/workflows/ci.yml
+++ b/.github/workflows/ci.yml
@@ -6,8 +6,12 @@ on:
   pull_request:
 
 permissions:
   contents: read
 
+concurrency:
+  group: oracle-ci-${{ github.event.pull_request.number || github.sha || github.run_id }}
+  cancel-in-progress: ${{ github.event_name == 'pull_request' }}
+
 jobs:
   verify:
     runs-on: ubuntu-latest
```

校验说明（供 oracle 仓维护者落地时核对）：

1. 只新增顶层 `concurrency:` 块，不改 `on:`、`permissions:`、job 步骤与已钉死的 Action SHA；`permissions` 保持 `contents: read`，不引入任何写权限或 secret。
2. 用 `actionlint .github/workflows/ci.yml`（或 `python3 -c "import yaml,sys; yaml.safe_load(open(sys.argv[1]))" .github/workflows/ci.yml`）确认语法。
3. 在一个测试 PR 上连续 push 两次：第一次的 `verify` 应显示 *Cancelled*，第二次正常跑完；合入 `main` 后连续两次 push 应各自完整跑完、不被取消。
4. 落地后 oracle 仓新 SHA 仍需按 §4.2 走独立 PR 才会被本仓使用；在那之前本仓行为不变。
5. 若提交者没有 oracle 仓写权限，到此为止：**不得尝试强推或绕过 `protect-oracle-main`**。

## 6. reviewer 合入前核对清单

- [ ] `ci-summary` 为绿，且是基于当前 `main` HEAD（Merge Queue 下即 `merge_group` run）的结果。
- [ ] 命中 §2.3 的改动已贴出 `Corpus gates` / `Corpus stress benchmark` 的 run 链接且为绿。
- [ ] diff 中没有 §3.1 表内任何一项；基线文件若有变动，方向是收紧且附 run 链接。
- [ ] 未修改 `ORACLE_SHA` / `ORACLE_REPO` / `docs/ASSURANCE_CHARTER_V1.md` / `scripts/oracle/`（§4.2 的独立 SHA 更新 PR 除外）。
- [ ] 同一时刻没有其他 PR 处于合入中；`main` 当前为绿。
