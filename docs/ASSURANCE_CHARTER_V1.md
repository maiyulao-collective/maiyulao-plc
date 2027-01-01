# ASSURANCE_CHARTER_V1.md — 外部纠偏裁判层宪章（Assurance Plane v1.0）

> 定位：如果说 [`ARCHITECTURE_SPEC_V1.md`](./ARCHITECTURE_SPEC_V1.md)（G1–G8）、`verify_bloat_gates.py`（G9–G12）与 [`OBSERVABILITY_AND_CI_SPEC_V1.md`](./OBSERVABILITY_AND_CI_SPEC_V1.md) 管的是**“写得整洁、跑得可查”**，本宪章管的是**“方向对不对、符不符合行业标准与物理/数学规律、真实商业软件认不认”**。
>
> 原则：只靠开发 AI 自写自测，会把错误前提一起护成绿灯。必须把**造代码的（Execution Plane）**与**判对错的（Assurance Plane）**物理隔开。

---

## 一、学术证据与四个防翻车硬约束

设计依据（核验自公开论文，拒绝拍脑袋）：

- **测试隔离差 26.8%**：*From Division of Labour to Dependable Collaboration*（`arXiv:2612.43872`）实测同 Agent 兼写代码与测试时，测试准确率从 **87.8% 跌至 61.0%**；更关键的是，测试 Agent 若偷看开发 Agent 的总结摘要而非原始规范，仍会继承同样漏项。
- **审检查器而非逐行审 AI 代码**：*Software Engineering After Human Comprehension? Review the Checks Instead of Code*（`arXiv:2612.01434v1`）指出，当 AI 代码产量远超人工精读速度时，人类最高杠杆动作是**亲自审查独立的验证契约、Oracle 用例与不变式**。
- **异构双引擎对拍**：*ESBMC-PLC*（`arXiv:2606.15461`）用完全不共享前端与求解器的 `PLCverif + NuSMV` 对拍，208 个变体中 207 个一致，并反手抓出公开基准集里的错误标签。
- **学术真值基准**：参考 *A Benchmark Suite and Ground-Truth Methodology for Formal Verification of IEC 61131-3 LD*（`arXiv:2609.18994`），优先借成熟公开题库，减少闭门造小题。

针对 2026 论文揪出的 4 个真实盲点，本宪章硬性立规：

| 盲点（来源） | 风险 | 本仓硬约束 |
|---|---|---|
| **规范空白**（*The Specification Gap*, `arXiv:2603.24284v1`） | 隔离 Agent 在未明写的内部细节上各自脑补，产生大量假红灯 | Oracle **严禁测试私有函数或内部结构体**，只挂在公开黑盒边界（CLI / XML / ST / 仿真 I/O / 渲染几何量）；方言差异与容差必须白纸黑字写明 |
| **非法随机变异假阳性**（`arXiv:2506.17638`, `arXiv:2607.29247v1`） | 盲目 fuzz/通用变异生成大量非法工程，噪音淹没真 bug | **只允许域合法语义突变**（如逻辑交换律、等价改名、中性元保护、定时分步与 `PT±1`），绝不拿非法工程冒充退化 |
| **盲信裁判 AI**（*(Over)Reliance on Test Agents*, `arXiv:2607.17927v1`） | 把盲信开发 AI 换成盲信测试 AI，漏测高危边界仍全盘假绿 | 报告必须输出 `charter_coverage`（哪些标准条款真测过、哪些 `unavailable`）与 `Metamorphic Coverage`（`arXiv:2508.16307`），**人工每周抽审 Oracle 用例本身** |
| **闭门造题**（`arXiv:2609.18994`） | 只测自己编的小例子，抓不到工业真实脏输入 | 真实语料（`OSCAT` / `OpenPLC`）+ `IronPLC` 异构差分 + 发版前真实商业 IDE 回执三路交叉 |

---

## 二、五层物理隔离与两阶段落地

```text
行业标准章节 / 真实用户痛点 / 商业软件报错
                  │
                  ▼（只读隔离：裁判 AI 不读 main 源码与开发总结）
   ┌──────────────────────────────────────────────┐
   │  Assurance Plane（已物理拆仓，Wave 2 就绪）   │
   │    maiyulao-collective/maiyulao-plc-oracle   │
   │    • 受保护主分支（ruleset `protect-oracle-main`）│
   │    • plc_assurance_oracle.py（纯黑盒 CLI）    │
   │    • fixtures/  独立参考样例                  │
   │    • differential/  plc-sim vs ironplcvm     │
   │    • metamorphic/   MR1–MR5 域合法不变量      │
   │    • vendor_truth/  商业 IDE 实测回执模板     │
   │    （业务 CI 按钉死 40 位 ORACLE_SHA 只读拉取）│
   └──────────────────────────────────────────────┘
                  │
                  ▼（公开黑盒边界：CLI / XML / ST / 仿真 I/O）
   ┌──────────────────────────────────────────────┐
   │  Execution Plane（maiyulao-plc 主仓）         │
   │  • 架构红线 G1–G8 + 防膨胀 G9–G12 + 安全锁    │
   │  • 开发 AI（无权修改 oracle 仓或基线指针）     │
   └──────────────────────────────────────────────┘
```

### 诚实分级口径（严禁假绿）

- **`pass`**：真实调用了外部工具或真实黑盒 CLI 并满足断言。
- **`fail`**：真实跑完且出现语义偏差或崩溃；不得靠删用例、改松阈值或放宽 `vendor_ide_tested` 消音。
- **`unavailable`**：缺少外部工具或特性（如本地无 `ironplcc`/`ironplcvm`、CLI 未编 `--features js-vm`），**绝不计入 `pass`**。
- **`vendor_ide_tested`**：只有附带 `vendor_truth/` 实机回执（IDE 版本、导入工程 SHA-256、截图/日志摘录、日期）后才能置为 `true`；目前全仓保持 **`false`**。

---

## 三、功能准入四问（反“无痛点叠代码”）

向 `maiyulao-plc` 新增超过局部修复的非 trivial 功能前，PR 必须逐项答清：

1. **标准章节**：对应 IEC 61131-3 / PLCopen TC6 / 西门子 S7 / Rockwell Logix / TwinCAT 哪一节？（无标准依据标明为工程扩展）
2. **可证伪不变式**：哪条黑盒断言或蜕变关系能证伪它实现错了？
3. **对标真值**：哪家开源独立引擎（`ironplcc`/`ironplcvm`）或商业 IDE（TIA / Studio 5000 / TwinCAT）可交叉验证？
4. **真实痛点**：解决哪个真实工单 / 语料报错 / 用户场景？

**四问皆空的“AI 脑补冷门边角”，直接拒收。**

---

## 四、双角色隔离提示词模板

### 角色 A：裁判 AI（Referee / Oracle Author）

```text
你是独立裁判（Assurance Plane）。严禁读取 maiyulao-plc 的 src/ 源码或开发 PR 的总结文字。
你只能读取：IEC 61131-3 / 厂商官方规范原文、商业软件报错回执、真实用户工单，以及公开 CLI 契约文档。
任务：只往 Oracle 用例集新增黑盒验收用例（输入工程 + 公开命令行调用 + 预期输出/不变量 + 标准章节号）。
禁止：调用私有内部 API、为迁就当前实现放宽预期、把 unavailable 写成 pass、修改业务源码。
```

### 角色 B：开发 AI（Builder）

```text
你是实现者（Execution Plane）。你只能修改被指派的单个 crate/目录作用域。
严禁修改 oracle 仓、Oracle SHA 指针、docs/ASSURANCE_CHARTER_V1.md、scripts/oracle/ 或降低 corpus/baseline.json。
当外部裁判报 fail 时：先复现并定位根因（检查全入口与方言契约），修复后补正反例回归测试；
若认为裁判用例本身与规范冲突，或连续 2 轮修不绿，停手并贴出规范章节证据上报人类仲裁。
```

---

## 五、Wave 1 已核实的外部真实红灯清单（待逐批清零）

来源：`corpus-gates.yml` 真实 `IronPLC v0.267.0` 报告（run `53095408877` @ `0d4383e065ec`，`files_selected = 15`）：

- **L1 导入不崩**：`15/15 pass`
- **L2 账本守恒**：`14 pass / 1 skipped`
- **L3 XML 往返**：`2 pass / 6 fail / 7 skipped`（`Blink`、`CounterFBD`、`CounterLD`、`plc_prg`、`Random`、`MotorLD`、`Main`、`Main_LAD` 均报 `canonical_text differs`）
- **L4 IronPLC 编译执行**：`6 pass / 8 fail / 1 checked_no_program`——外部编译器真抓出的代表性缺陷：
  1. `export-st` 输出非法带点程序名：`PROGRAM MainProgram.MainRoutine`（`error[P0002]`）
  2. `export-st` 使用未声明变量：`Motor_Run`、`Data`（`error[P4007]`）
  3. `export-st` 泄漏西门子引号 DB 语法：`"Motor DB".Lamp`（`error[P0002]`）
  4. 结构体引用未声明类型：`eState : E_MotorState`（`error[P2021]`）
- **L5 反编译回放**：`14 decompiled_no_js_vm / 1 skipped`（因 `corpus-gates.yml` 构建未开 `--features js-vm`，需后续补全 CI 真回放）

---

## 六、商业软件人工发版前验收回执模板（`vendor_truth/`）

在具备 Windows + 商业软件许可时，发版前跑一次并把 JSON 回执固化进 `vendor_truth/<vendor>_<release>.json`：

```json
{
  "schema_version": 1,
  "vendor": "siemens_tia_portal | rockwell_studio_5000 | beckhoff_twincat_3",
  "ide_version": "e.g. TIA Portal V19 Update 3",
  "tested_at_utc": "YYYY-MM-DDTHH:MM:SSZ",
  "engine_commit": "<git sha>",
  "artifact_sha256": "<sha256 of exported XML/L5X/TcPOU>",
  "import_ok": false,
  "compile_ok": false,
  "errors": [],
  "warnings": [],
  "reviewer": "<human handle>",
  "notes": "No vendor IDE execution may be claimed without this receipt."
}
```

---

## 七、已知外部裁判差异（`known_divergence`，不假报 `pass`）

| Oracle ID | 规范条款 | 我们的实现（`plc-sim`） | 外部引擎（`ironplcvm` v0.267.0） | 实测证据与裁决 |
|---|---|---|---|---|
| `DIFF4_ton_zero_pt` | IEC 61131-3 §2.5.2.3.3 / §6.6.2.5 (`TON`, `PT = T#0ms`) | 扫描 1（`IN=TRUE`）`ET=0 >= PT=0` → **`Q=TRUE`**；扫描 2 `Q=TRUE`；扫描 3（`IN=FALSE`）`Q=FALSE`（`crates/plc-sim/src/fb.rs:344-345`） | 实测扫描 1：`Q_Out=FALSE, ET_Out=T#0ms`；扫描 2：`Q_Out=TRUE, ET_Out=T#0ms`；扫描 3：`Q_Out=FALSE, ET_Out=T#0ms`（上升沿首扫先置起点，下一拍才判 `ET >= PT`） | **不改 `plc-sim`，不假报 `pass`**。Beckhoff TwinCAT 与 IronPLC 官方文档均表述 `IN=TRUE` 且 `ET >= PT` 时 `Q=TRUE`；`maiyulao-plc-oracle`（`93f4f05`）对该固定版本与观测签名（`ironplcvm 0.267.0` + 扫描 1/3 为 `FALSE`）标记为 `known_divergence`（不假报 `pass`，版本变更或其它差异仍报 `fail`），待上游明确语义或后续在 `DialectProfile` 显式建模。 |

