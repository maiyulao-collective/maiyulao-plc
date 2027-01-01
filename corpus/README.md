# `corpus/` — 真实开源脏语料回归库（黄金手册 §8.1 · M13a）

手造的 6 个 `tests/fixtures` 小样本只能证明“我们自己写的样本能过”。本目录登记并按需拉取**真实、公开、带许可的外部 PLC 工程/数据集**，作为 M10 封死 IR 前的“照妖镜”，并为 §8.2 的五级门禁提供输入。

```
corpus/
├── .gitignore          # 忽略 data/ 与下载缓存（红线：外部语料绝不进 git）
├── MANIFEST.json       # 语料来源清单（唯一真相源）
├── fetch_corpus.py     # 纯标准库拉取/校验脚本
├── run_gates.py        # §8.2 五级门禁驱动（M13b）
├── tests/              # fetch_corpus.py / run_gates.py 的离线单测（unittest）
└── data/               # ← 仅本地存在，由 --download 生成，永不提交
    ├── LOCK.json       #   实际下载的 URL / SHA-256 / 大小 / 时间
    ├── .cache/         #   下载半成品（失败即删）
    └── <source-id>/…   #   各语料源产物；归档解包到 <file>.d/
```

## 1. 语料来源（`MANIFEST.json`）

| `id` | 内容 | 格式 | 许可（`license`） | 锁定 |
|---|---|---|---|---|
| `oscat-basic` | OSCAT Basic rel335 ST 文本导出（`OSCAT_BASIC_335.TXT`，ISO-8859-1） | `st` | `LicenseRef-OSCAT-Basic-Legacy-2013`；项目 `project_license: EPL-2.0` | commit `e2f15cb7` + SHA-256 |
| `openplc-examples` | OpenPLC Editor 官方 `examples/`（Blink / Traffic_Light_FBD / Multi_Language / Random_Generator_Pragma） | `plcopen-tc6-xml-v2.01`、`st` | `GPL-2.0-only` | commit `d18889e6` + SHA-256 |
| `agents4plc-v2` | Agents4PLC Dataset v2.0（`medium.jsonl` 70 题、`hard.jsonl` 3 题、`high-fidelity.jsonl`） | `jsonl`（内嵌 ST 与 nuXmv 性质） | `Apache-2.0` | commit `774e640e` + SHA-256 |
| `plcworld` | PLCWorld（arXiv:2610.02982）输入清单 + 全量源码包 | `st`、`json`、`tar.gz` | `NOASSERTION`（仓库无 LICENSE，默认禁拉） | commit `85e35371`；tarball `pending_pin` |
| `plcopen-tc6` | PLCopen TC6 XML v2.01 官方 XSD（zip）+ 技术规范 PDF（§9 含官方示例） | `xsd`、`zip`、`pdf` | `LicenseRef-PLCopen-Copyright` | 厂商下载 + SHA-256 |

要点：

- 每条都带 `repo_or_url`、`license`、`license_evidence_url`、`formats`、`license_policy: "disk_only_test_no_embed"`、`verified_url` 与 `pin`。所有 URL 与 SHA-256 都是 M13a 作者在有外网的环境中**实际下载核对**的结果，不是推测值。
- `sha256` 只有两种合法状态：64 位小写十六进制（`pin_status: "pinned"`），或显式 `null`（`pin_status: "pending_pin"`）。`pending_pin` 用于字节不稳定的动态打包（如 GitHub codeload tarball），下载后实测哈希写入 `data/LOCK.json`。
- **OSCAT 许可说明**：Eclipse OSCAT 项目本身为 `EPL-2.0`（记为 `project_license`），但 `eclipse-oscat/oscat-libs-archive` 官方声明历史归档版本**不**受 EPL-2.0 约束，仍适用 2013 年原始 License Agreement（免费使用；再分发须免费并注明 www.oscat.de）。两种许可都按同一红线处理。
- **PLCWorld**：截至 2027-01-01 仓库无任何许可声明（论文的 CC-BY-4.0 不覆盖代码和任务数据），故登记为 `NOASSERTION` / `unverified`，下载必须显式加 `--allow-unverified-license`。

## 2. 使用方法

```bash
# 离线校验：清单 Schema + 许可合规 + 全仓零 include_bytes!/include_str! 引用 corpus/
python3 corpus/fetch_corpus.py --verify-manifest

# 默认 = --dry-run：只打印下载计划，不联网、不写盘
python3 corpus/fetch_corpus.py
python3 corpus/fetch_corpus.py --dry-run --only oscat-basic

# 真正下载到 corpus/data/（需要外网；幂等，哈希一致即跳过）
python3 corpus/fetch_corpus.py --download
python3 corpus/fetch_corpus.py --download --only openplc-examples --only agents4plc-v2

# PLCWorld：许可未核实 + tarball 未锁哈希（约 371 MiB），两项都要显式放行
python3 corpus/fetch_corpus.py --download --only plcworld \
    --allow-unverified-license --allow-unpinned

# 脚本自身单测（离线）
python3 -m unittest discover -s corpus/tests -v
```

退出码：`0` 成功；`1` 清单/合规/下载失败；`2` 参数错误。

`--download` 的安全措施：只允许 `https` 且主机在 `policy.allowed_hosts` 内（重定向同样校验，禁止降级到 http）；单请求超时（`--timeout`，默认 60 s）；按产物 `max_bytes` 流式限流（硬上限 1 GiB），超限立刻中止并删除半成品；`pinned` 产物 SHA-256 不符直接丢弃；zip/tar 解包前先整体校验，拒绝绝对路径、`..` 穿越、符号/硬链接、设备文件，并限制成员数与解包总量（防 zip bomb）；先解到 `.cache/` 暂存目录，成功后原子替换。

## 3. 五级门禁如何使用该语料库（§8.2）

语料只在**测试期**以磁盘路径读取。门禁测试（M10/M13b 落地）应以 `corpus/data/LOCK.json` 为索引枚举文件；`data/` 不存在时**跳过并打印原因**（本地/无外网 CI 不报红），在安装了语料的 CI job 中则必须全量执行。

| 门禁 | 做什么 | 主要输入 |
|---|---|---|
| **L1 导入不崩** | 对每个文件调用 `plc_io::load_project()`，要求不 panic、不 OOM，`FuelBudget` 生效；错误必须是结构化 `PlcError`。编码脏数据（OSCAT 的 ISO-8859-1）、厂商 pragma（OpenPLC `Random_Generator_Pragma`）、混合语言工程都在这里照妖 | 全部源 |
| **L2 账本守恒** | 对成功导入的工程检查 `exact_preserved + unknown_bagged + degraded_or_dropped.len() == source_items_total`，禁止假无损 | `openplc-examples`、`oscat-basic` |
| **L3 往返指纹** | `XML → ProjIR → SemIR → XML → ProjIR → SemIR`，比对 `semantic_fingerprint()`；导出的 XML 可另用本地下载的 `tc6_xml_v201.xsd` 做离线 Schema 校验 | `openplc-examples`、`plcopen-tc6` |
| **L4 IronPLC 真编译执行** | 在真实探测到 `ironplcc`/`ironplcvm` 的 CI job 中编译 ST 并跑字节码；探测不到必须如实 `available: false`，禁止伪就绪 | `oscat-basic`、`agents4plc-v2` 参考 ST、`plcworld` |
| **L5 反编译回放** | `工程 → decompile().code → plc_eval → 保存 → 再反编译`，比对 `semantic_fingerprint()` | `agents4plc-v2`、`openplc-examples` |

每个源在清单 `gates` 字段里声明它参与哪几级。

### 3.1 门禁驱动 `run_gates.py`（M13b）

`corpus/run_gates.py`（纯标准库）驱动已构建的 `maiyulao-plc` CLI，对 `tests/fixtures/` 与 `corpus/data/`（按 `LOCK.json` 索引）逐文件跑五级门禁，输出确定性 JSON 报告（`sort_keys`、无时间戳/耗时、绝对路径清洗为 `<repo>` / `<tmp>` / `<input:…>`）。CI 由 `.github/workflows/corpus-gates.yml` 每周 + 手动 + `corpus/**` 变更触发，安装钉死哈希的 IronPLC v0.267.0，语料下载到 `$RUNNER_TEMP`（仓库之外），报告作为 artifact `corpus-gates-report` 落盘为基线。

```bash
cargo build --release --bin maiyulao-plc
python3 corpus/run_gates.py --cli target/release/maiyulao-plc --ironplc-profile codesys --out report.json
```

| 门禁 | 当前口径（诚实状态） |
|---|---|
| L1 | `inspect` 结束即过：`imported`（退出 0）或 `rejected`（结构化错误）；`panic` / `timeout` / `oom` / `signal` / `unexpected_exit` 为硬失败 |
| L2 | CLI 输出含 `LossyLedger` 字段才校验三桶守恒；当前 CLI 不输出 → `unsupported_by_cli` |
| L3 | 仅 `.xml`：`convert --to plcopen` 再 `inspect`，比对 POU 投影；CLI 未暴露 `semantic_fingerprint()`，`method: inspect_projection` |
| L4 | `ironplcc compile` + `ironplcvm run --scans N`；缺编译器 `unavailable`（`available: false`），缺 VM `compiled_vm_unavailable`，无 `PROGRAM` 的库源退回 `ironplcc check` → `checked_no_program`；`.TXT`/非 UTF-8 源暂存为 UTF-8 `.st` 副本（报告 `st_staging` 写明） |
| L5 | 恒为 `pending_m12_decompiler`（M12 `decompile()` 未合入），绝不 PASS |

退出码：`0` 硬门禁（L1）全过；`1` 硬门禁失败（`--strict` 时 L2/L3/L4 的 `fail` 也算）；`2` 参数/环境错误（如 CLI 二进制不存在）。

## 4. 许可隔离红线（不可协商）

1. **绝不提交**：`corpus/data/` 由 `corpus/.gitignore` 忽略；`--verify-manifest` 还会用 `git ls-files` 检查 `corpus/data/` 下没有任何被跟踪文件。
2. **绝不嵌入**：Rust 代码（含测试）严禁 `include_bytes!` / `include_str!` 引用 `corpus/` 下任何路径（`--verify-manifest` 会扫描全仓 `*.rs`，含 `concat!` 多行写法）。只允许运行时 `std::fs` 从磁盘读取，且仅限测试代码（`plc-ir` 本身禁 `std::fs`）。
3. **绝不分发**：外部语料不得进入 crate 包、release 产物、Docker 镜像或文档附件。本仓库 `AGPL-3.0-only`，而语料许可五花八门（GPL-2.0、Apache-2.0、OSCAT 原始协议、PLCopen 版权所有、无许可）。只做本地测试读取，不构成再分发。
4. **许可不猜**：未核实的许可必须写 `NOASSERTION` + `license_status: "unverified"`，并默认拒绝下载；新增来源必须给出 `license_evidence_url`。
5. **哈希不造**：不知道就写 `null` + `pending_pin`，不要编 SHA-256。

## 5. 新增语料源

1. 在 `MANIFEST.json` 的 `sources` 里追加一条，`id` 用小写连字符，`dest` 必须以 `<id>/` 开头；Git 来源的 URL 必须钉在 40 位 commit 上（禁止 `main` 等浮动分支）。
2. 主机若不在 `policy.allowed_hosts`，需同时增补并在 PR 中说明理由。
3. 实际下载一次，把真实 SHA-256 与 `size_bytes` 写回清单；不稳定的产物保留 `null` + `pending_pin`。
4. 跑 `python3 corpus/fetch_corpus.py --verify-manifest` 和 `python3 -m unittest discover -s corpus/tests`，两者都必须退出码 0。
