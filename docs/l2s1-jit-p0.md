# Loom L2S1 JIT 开发方案 · P0

状态为提案，基线为 `9558eea`。只维护 `substrait-l2core/1` 和一条 LLVM JIT 执行路径。先让兼容报告可信，再用真实格式推动类型与布局扩展，同时恢复受预算约束的大文件输入。

## 交付标准

| 能力 | 当前基线 | P0 退出条件 |
|---|---|---|
| 上游 Kaitai 语料 | 19 份原始 KSY 中 4 份可编译，原样全列查询 0 份由 JIT 执行成功。另有 13 份裁剪布局可编译 | 报告分别统计原始和裁剪布局。原始布局至少 4/19 在 JIT 上执行并逐列匹配 |
| 独立样本 | 上述 4 种格式各有 1 份独立样本，1 份来自真实数据集，3 份由工具生成。当前均为 No JIT | 4/4 原始 KSY 读取完整文件，列名、顺序、类型、值一致。19 个结构截断用例在支持的路径上被数据检查拒绝 |
| 复杂传感器 | `packets.substrait` 能加载，执行返回 `backend_unavailable` | 同一计划返回 `[[3,25.0,31]]`，非法字段即使被过滤也要拒绝 |
| 大文件 | Rust 增量聚合可处理 63,000,000 B，84,000,000 B 被拒绝。CLI 的标准输入会读到结尾再执行 | 显式授权后，Rust、CLI 文件和管道都能增量处理 84,000,000 B。默认预算及整块读取仍拒绝 |

四份独立样本和四份合成样本覆盖的是同四种格式，不能相加。所有数字只描述指定计划和输入。[当前语料](../conformance/kaitai/results.md)和[独立样本](../conformance/kaitai/real-results.md)是验收起点。

## 实施顺序

| 合并单元 | 依赖 | 负责范围 | 合并前必须证明 |
|---|---|---|---|
| A · 纠正统计与预检 | 无 | CLI、覆盖脚本、CI | 旧基线准确显示 0 次原始全列 JIT 匹配，缺少 JIT 的环境不会冒充通过 |
| B1 · 类型与空值 | A | 类型检查、LLVM 值表示、结果转换 | NULL、整数极值、有限浮点、UTF-8 能正确往返 |
| B2 · 字段与表达式 | B1 | 物理读取、过滤、投影、聚合输入 | 同一批值的 SQL 语义与独立参考结果一致 |
| C1 · 文件头与变长字段 | B2 | RecordInput 编译、UDP、STL | 两种原始格式均在合成和独立样本上通过 |
| C2 · 混合字节序与条件字段 | C1 | SHX、utmp、packets | 四种格式、复杂传感器和负例全部通过 |
| D · 增量输入预算与 CLI | A 后可与 B、C 并行 | 流式会话、输入上限、CLI、基准 | 大文件通过，少一个字节或步骤即拒绝，失败不发布结果 |

A 先冻结报告字段和错误分类。B、C 负责布局及取值，D 负责会话与预算。两条线共用同一套字段读取消耗规则，最后联合回归。D 先使用现有固定和变长传感器内核，无需等待新格式。

## A　让“执行成功”可核实

入口为 [check.cjs](../conformance/kaitai/check.cjs)、[real-check.cjs](../conformance/kaitai/real-check.cjs)、[support.rs](../crates/substrait-l2core/src/support.rs) 和 [loom-runtime](../crates/loom-runtime/src/lib.rs)。

1. 每个用例按原始或裁剪布局、样本来源、整块或流式分行记录。字段至少包括计划哈希、编译状态、预检状态、实际执行后端、执行结果、比对结果、错误阶段与错误码。未运行填 `not_run`。
2. 使用现有 `SupportResult` 的状态和组件。对匿名输入，CLI 用空绑定做能力预检，确认支持后再打开文件或读取 stdin。真实绑定、授权和限额每次重查。缺目录授权的命名表单独报告，不能虚构授权。预检通过不能算执行成功。
3. 从每次运行的结果生成 JSON 和 Markdown。只有实际 JIT 执行成功且输出匹配才计入分子。禁止根据 `test.full`、`test.project` 或固定打印文字计算成功数。宿主执行、预期不支持、输入非法、结果错误分别统计。
4. 对照基线允许已知的不支持。每新增一个成功用例就将其设为 CI 必过项。用伪造的不匹配行、禁用 JIT 的构建和正确计划加截断输入验证分类。截断测试必须先证明完整样本可运行。未执行流式测试时只允许显示未运行。

验收时，已知不支持的匿名计划配不存在的输入路径，应先返回能力错误。成功的 `loom run` 保留现有 JSON 输出契约，诊断信息使用独立报告或显式选项。

## B　补齐四种格式实际需要的类型

入口为 [emit.rs](../contrib/sql-ext/src/jit/emit.rs)、[value.rs](../contrib/sql-ext/src/value.rs)、[JIT 主循环](../contrib/sql-ext/src/jit/mod.rs) 和 [L2S1 校验](../crates/substrait-l2core/src/analysis.rs)。

| 类型 | P0 语义 | 核心负例 |
|---|---|---|
| 可空整数、布尔及新增值 | 需要时以独立有效位表示 NULL，覆盖投影、比较、IS NULL、布尔三值逻辑、过滤、COUNT(*) 与 COUNT(x) | 最小 i64 不能被当作 NULL。全 NULL、空结果、未选 CASE 分支 |
| f4、f8 | 按声明字节序读取，保持 KSY 到 DOUBLE 的映射，支持投影与比较。沿用有限值和零规范化约束 | NaN、正负无穷、负零、非对齐读取、截断 |
| UTF-8、原始字节 | 字符串支持定长和字段定长读取、投影、等值比较。原始字节按既有规则输出小写十六进制 | 非法 UTF-8、嵌入 NUL、空串与 NULL、长度溢出、十六进制扩张超预算 |

B1 先接通输出类型、有效位和序列化。B2 再接入物理字段和运算。已有整数快速路径可保留。对当前不支持的运算在预检阶段拒绝，完整字符串函数、区域化排序和通用浮点聚合不在本期内。

LLVM 负责循环、分支、边界检查和表达式。复杂 UTF-8 校验及复制可调用固定签名的 Rust 辅助函数。先验证偏移、长度、剩余字节及输出预算，再形成地址。结果拥有自己的内存，跨块不得保留失效指针。禁止辅助函数接收完整计划再逐条解释。若修改调用约定，更新缓存身份并验证旧内核不会被错误复用。

用 DuckDB 对照重叠的 SQL 语义，用冻结结果和官方解析器对照字节读取。已有整数 AVG 的有序舍入测试必须继续通过。

## C　用格式样本驱动 RecordInput 编译

入口为 [RecordInput](../crates/loom-substrait-scan/src/record.rs)、[定长读取](../contrib/sql-ext/src/jit/record.rs)、[变长读取](../contrib/sql-ext/src/jit/variable.rs) 和[独立参考读取器](../conformance/kaitai/real-cases.cjs)。从已验证的字段信息直接生成 LLVM，复用布局检查。不得在生产代码里按文件名或格式名选择专用解析器。

| 顺序 | 原始布局 | 通用能力 | 独立样本期望行 × 列 |
|---|---|---|---|
| C1.1 | UDP | 单记录、大端 u2、已检查的 `length - 8`、原始载荷输出 | 1 × 5 |
| C1.2 | 二进制 STL | 80 字节文件头、u4 计数重复、嵌套向量、常量重复 3 次、f4 | 4 × 15 |
| C2.1 | SHX | 固定魔数、混合字节序、枚举、f8、文件头后重复到 EOF | 177 × 19 |
| C2.2 | glibc utmp | 每条 384 字节的有界子流、嵌套整数、定长 UTF-8、原始字节 | 3 × 12 |
| C2.3 | [传感器 packets](../assets/program-distribution/kaitai/sensor.ksy) | b1/b7、字段条件、文件头计数、UTF-8、计算字段 | [聚合查询](../assets/program-distribution/kaitai/analyze.sql)返回 1 × 3 |

每种布局先运行原始 KSY 的全列读取，再测只选部分列或过滤全部行。文件头只执行和计费一次。计数、步数、字段跨度和剩余输入都要校验，禁止按未检查的计数预分配内存。解码器仍需检查未输出字段、隐藏字段及被 SQL 丢弃的记录。条件为假时不消费该字段的字节。

两处已知差异单列跟踪。SHX 上游 KSY 的边界浮点声明与地理数据实际字节序不同，分别对照 KSY 语义与原始地理边界，禁止为通过测试更改字节序。空 utmp 在参考解析器中有效，Loom 当前要求 EOF 布局至少一条记录。保留该差异并单独报告，不计入 19 个结构截断。

本期四种格式按整块全列输出验收。逐字节流式验收使用受支持的全局聚合计划，原样全列输出单独记录能力。

## D　拆分整块上限和流式会话预算

入口为 [Program 绑定与流式预检](../crates/substrait-l2core/src/program.rs)、[JIT 流式内核](../contrib/sql-ext/src/jit/stream.rs)、[CLI](../crates/loom-runtime/src/lib.rs) 和[大文件脚本](../scripts/stream-input.py)。

当前 `BoundProgram::stream` 将 `StreamOptions`、`RunLimits` 和 `self.bounds.max_input_bytes` 三者取最小值。最后一项继承整块读取的 64 MiB 上限。因此单独提高调用者预算仍无法恢复大文件能力。

1. 将整块缓冲区限制与流式总量分开。整块路径保留 64 MiB。流式仅对已证明可顺序处理的 RecordInput 聚合启用，取宿主和会话上限的较小值，继续执行真实的布局限制。默认 64 MiB。依赖总长度、任意回看、分组或窗口的计划继续明确拒绝。
2. 在预检报告中分别展示整块与流式支持、所需绑定和约束。保留当前默认 CLI 行为，新增显式 `--stream`、`--chunk-bytes`、`--max-record-bytes`。把 `--max-input-bytes` 传给两层会话预算。文件和 stdin 共用 `read_from`，禁止流式路径调用 `read_to_end`。
3. 使用有溢出检查的累计字节计数，保留单记录、分块、行数、步数、文本、结果和临时内存限制。保持 SUM 安全行数上限与 AVG 累加顺序。跨块仅保留未完成记录及聚合状态。任何错误终止会话，只有干净 EOF 才能发布唯一结果。
4. 将大文件脚本的无限额测试参数换成明确预算。小样本遍历全部切分点，并测试 1、3、65,533、65,536 字节分块。大样本用两个大分块值，分别测试磁盘文件和管道。输入扩大时记录峰值 RSS、耗时和最大保留片段，内存断言针对已计量的状态，不将进程 RSS 当作硬额度。

### 可复现的大文件验收

将 [variable.bin](../assets/program-distribution/kaitai/variable.bin) 重复 2,400,000 次，共 84,000,000 字节、12,000,000 条记录。用脚本中的四项聚合 SQL 生成计划。以下为待实现接口，不能直接用于当前版本。

```sql
SELECT count(*), sum(temperature), avg(temperature), max(humidity)
FROM sensor
WHERE temperature >= 20;
```

```sh
loom compile aggregate.sql --schema assets/program-distribution/kaitai/variable.ksy -o aggregate.substrait
loom run aggregate.substrait --input large.bin --stream \
  --chunk-bytes 65533 --max-input-bytes 84000000 --max-steps 192000000
```

| 场景 | 预期 |
|---|---|
| 显式授权，文件、管道及 Rust API | 仅返回一次 `[[7200000,482400000,67.0,100]]` |
| 默认流式预算，或显式提高预算的整块模式 | 拒绝，零结果 |
| 输入额度 83,999,999 字节，或步数 191,999,999 | 分别命中字节或步数限制，零结果 |
| 在尾部添加一字节，并额外授权该字节和一个记录的步数 | 命中截断错误，零结果，后续调用失败 |
| 合法小样本，整块与流式都支持 | 各种切分方式的列名、行值、NULL 和错误分类一致 |

## 联合回归与交付

- 每个合并单元附正例、反例和对应的能力报告。A 固定分母，C 更新逐项成功基线，D 更新超限预期。现有 [CI](../.github/workflows/ci.yml) 分开执行 DuckDB 专项与 TPC-H，保留后端分布。执行阶段失败不得重试到宿主。
- 先在无 JIT 构建验证编译、检查和明确拒绝。再在 LLVM 构建运行以下测试，首轮 Kaitai 需安装锁定的 npm 依赖并准备上游归档。独立样本的期望结果由[清单](../conformance/kaitai/real/manifest.json)固定，禁止用新内核输出反向生成。
- 现有固定和变长传感器结果、权限拒绝、跨块累计预算、缓存复用、截断无输出均须保持。FFI 或 Arrow 输出路径如暂不支持新增类型，须在输出预检报告明确原因，不得悄悄转换类型。修改共享 ABI 时追加 C、Spark JNI、Pandas 回归。

```sh
cargo test --release --locked -p substrait-l2core -p loom-cli -p loom-sql --features loom-cli/jit,loom-sql/jit
cargo build --release --locked -p loom-cli --features jit
npm ci --ignore-scripts --prefix conformance/kaitai
node conformance/kaitai/check.cjs --jit
node conformance/kaitai/real-check.cjs --offline --suite core
python3 scripts/stream-input.py
```

本期不引入解释器、新的序列化协议、Hash Join、AOT 或持续窗口。达到上述四项交付标准后，再按真实未支持计划的分布确定下一阶段。
