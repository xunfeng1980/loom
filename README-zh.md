[English](README.md) | **中文**

<p align="center">
  <img src="assets/loom-logo-minimal.svg" width="180" alt="Loom logo">
</p>

# Loom — 自解码数据集的 Decode IR

Loom 是 [AnyBlox](https://gienieczko.com/anyblox-paper) 论文（VLDB 2025 最佳论文）预言的 **Decode IR** 实现。它是一门故意受限、非图灵完备的总函数语言，唯一可能的输出是符合规范的 Apache Arrow。

Loom 实现了**自解码数据集**愿景：将经过验证的微型解码器与数据绑定，任何引擎无需学习源格式即可读取。Decode IR 足够小、可形式化验证，足够总函数以保证终止，输出 Arrow 形状使宿主引擎无需格式特定逻辑即可消费。

## 用独立 CLI 执行 L2Core

在仓库根目录编译 CLI。调用者用 `--ir` 指定解码程序，用 `--op` 选择输入操作，用 `--allow-bytes N` 授权程序访问输入的前 N 字节。结果按行输出为 JSON，无需 DuckDB、curl 或 sidecar。

```sh
cargo build --release --locked -p loom-cli
target/release/loom run --ir assets/http-status.ron --op text 'HTTP/1.1 404 Not Found' --allow-bytes 12
# {"status_code":"404"}
target/release/loom run --ir assets/http-status.ron --op http-status https://www.baidu.com/ --allow-bytes 12
target/release/loom run --ir assets/int32-pair.ron --op hex 2a000000f9ffffff --allow-bytes 8
# {"value":42}
# {"value":-7}
```

| 操作 | IR 可读取的输入 |
|---|---|
| `stdin`（默认）或 `file PATH` | 标准输入或文件的原始字节 |
| `text STRING` 或 `hex HEX` | UTF-8 文本或十六进制解码后的字节 |
| `http-status URL` | HEAD 响应的版本和状态码，规范化为 12 字节，如 `HTTP/1.1 404` |
| `http-get URL` | GET 返回的 2xx 响应正文，其他状态报错 |

CLI 接受 `.ron` 或 `.l2ir` 文件，保留位置参数和 `--input PATH` 写法。Agent 可以通过 `--ir -` 从标准输入提交 RON，此时数据需来自其他操作。加上 `--dry-run` 可先检查程序、授权和已知输入长度，打印 IR 哈希与所需字节数。预检不会打开数据文件或发起请求，无法确认实际数据是否可用。

```sh
target/release/loom run --ir - --op http-status https://www.baidu.com/ --allow-bytes 12 --dry-run < assets/http-status.ron
```

宿主应自行选择文件、URL 和授权范围。HTTP 操作限 HTTP(S)，超时 10 秒，不跟随重定向。字节授权约束 IR 可见的范围，网络传输量可能更大。状态码样例读取偏移 9 的三个字节。改为 10 会越界，扩大切片至 13 字节会超出授权。偏移 0 合法却会读出 `HTT`，业务语义仍由调用者校验。

## 通过 MCP 查询订单

[独立的 Rust MCP Server](crates/loom-mcp/README.md) 通过标准输入输出提供
`loom.capabilities`、`loom.verify` 和 `loom.execute`，无需 Docker。
[HTTP 示例](scripts/mcp-http.py) 只查询一笔订单的状态，可独立编译运行，无需 DuckDB。
[动态注册示例](scripts/mcp-registry.py) 通过独立的本地 HTTP 接口注册订单和库存操作，在同一个 MCP 会话中验证发现、执行和注销。参见[注册清单和使用说明](crates/loom-mcp/README.md#register-operations-at-runtime)。
使用可选的 DuckDB 后端时，宿主指定 Parquet 或 Lance 文件，服务验证订单 IR，调用
`loom_scan`，仅返回通过检查的总金额或地区汇总。
[26 个用例](scripts/mcp-orders.py) 使用独立的 MCP 客户端验证两种格式。

## 实验：验证传感器读取、计算和上报

Agent 提交[执行计划](assets/sensor-report/task.json)和[检测 IR](assets/sensor-report/detect.ron)，宿主独立提供[策略](assets/sensor-report/policy.json)。实验在本机启动临时 HTTP 服务，生成两个有符号读数和 24 字节模拟敏感数据。只允许读取前 8 字节。任一读数为负就上报 `ALERT`，否则上报 `OK`。

```sh
cargo build --release --locked -p loom-cli
target/release/loom verify --plan assets/sensor-report/task.json --policy assets/sensor-report/policy.json
python3 scripts/sensor-report.py --json target/sensor-audit.json
```

`verify` 只读取控制文件。`execute` 会重新验证整个计划，使用同一份输入独立复算结果，再由宿主构造只含 `status` 的 JSON。脚本对照 CLI 审计和本地服务实际收到的请求，包含 25 个用例。

目前只支持这条三步流程，每次执行最多向指定的本机服务发送一次 POST。宿主需控制策略和执行入口，单独限制 Agent 的文件、网络和命令行权限。[实验说明与限制](assets/sensor-report/README.md)

## 集成模型：Sidecar Overlay

Sidecar 是携带在宿主数据旁的可剥离元数据：

- **外部 sidecar**（生产）：`data.parquet.loomsidecar` — 不触碰原始文件
- **内嵌 sidecar**（开发）：Parquet 的 `loom.sidecar.v1` KeyValue 元数据
- **Iceberg/Puffin**（计划中）：指向外部 sidecar blob 的元数据引用

理解 Loom 的引擎走可验证的原生快速路径；不理解的引擎继续用自己的原生 reader 读取。

## 用 DuckDB 直接读取 Parquet 和 Lance 数据文件

在仓库根目录运行下面的脚本。需要 Rust、CMake、C++17 编译器和 DuckDB CLI v1.5.3。
脚本会在临时目录生成一万行数据，构建并加载扩展，用 DuckDB 原生读取器逐行核对
值和顺序，检查过滤聚合结果。sidecar 缺失、过期或损坏时，即使只查询
`COUNT(*)`，`loom_scan` 也会抛出 SQL 错误。需要原生读取时，请显式调用
`read_parquet`。

```bash
DUCKDB_CLI=/path/to/duckdb bash scripts/duckdb-physical.sh
```

Linux（x86-64 和 ARM64）首次构建时，CMake 会从 GitHub 下载 DuckDB v1.5.3 的静态库并校验
SHA-256。扩展会把所需代码链接到自身，运行时无需另装 `libduckdb.so`。
离线构建时，请先解压对应架构的 `static-libs-linux-amd64.zip` 或 `static-libs-linux-arm64.zip`，
然后配置 `contrib/duckdb-ext/build`，传入
`-DFETCHCONTENT_SOURCE_DIR_DUCKDB_STATIC_LIBS=/解压目录的绝对路径`。

也可以用刚才编译好的工具读取自己的文件。生成命令会写入或替换旁边的
`values.parquet.loomsidecar`，原文件保持不变。

```bash
target/release/loom sidecar generate values.parquet
duckdb -unsigned -c "
LOAD '$(pwd)/contrib/duckdb-ext/build/loom.duckdb_extension';
SELECT * FROM loom_scan('values.parquet') LIMIT 5;"
```

将上述命令的文件名换成 `values.lance` 即可加载 Lance 数据文件。两种格式共用同一个
`loom_scan` 扩展。[跨版本加载测试](docs/duckdb-file-versions.md) 用九个文件逐行核对原生读取器的输出，
并复现了旧版 PyLance 无法加载所测 Lance 2.1 和 2.2 文件的情况。

- Parquet 支持多行组和无压缩、无字典的 V1/V2 PLAIN 数据页。Lance 支持 2.0、2.1、2.2 的部分布局。
- 两种格式均支持可空的 32/64 位有符号整数、单精度和双精度浮点数、UTF-8、二进制和定长数值向量。新版扩展也能解码 Lance 的 FSST 文本和二进制页，已在 2.1 和 2.2 上验证。
- 需要应用删除记录并按片段顺序读取时，传入 Lance 数据集目录。生成时用 `--version 1`、查询时用 `version=1` 可以固定快照。
  [使用说明](docs/duckdb-ai.md)列出了离线生成所需的 PyLance 环境和两类 sidecar 的兼容范围。

生成器离线读取原文件，写出相邻的 sidecar。绑定查询时，扩展验证 IR，并分块读取完整文件核对 BLAKE3。
执行时只读取所需列，按行区间并行写入 DuckDB 向量。扫描期间请保持本地文件不变。

## 用同一个 DuckDB 扩展读取 SafeTensors

用 CLI 选择一个张量，生成 Substrait 扩展表计划。加载新版 Loom DuckDB 扩展后，在 SQL 中指定计划文件。

```sh
target/release/loom sidecar generate model.safetensors --tensor embeddings.word_embeddings.weight --format substrait
```

```sql
SELECT * FROM loom_scan('model.safetensors', substrait := 'model.safetensors.substrait') LIMIT 1;
```

在 MiniLM 的 104 个张量中，这个矩阵对应 30,522 行 `FLOAT[384]`。
同时省略 CLI 的 `--format substrait` 和 SQL 的 `substrait` 参数即可沿用 LIX1。
[完整示例](docs/duckdb-safetensors.md)包含模型下载、SQL 近邻查询、SDK 逐字节校验和两条路径的性能对照。

## 在 DuckDB 启动后加载新的解码算法

启用 LLVM 的新版扩展能把 Substrait 扩展表中的整数解码程序编译成机器码。
[FooZip 实验](docs/duckdb-foozip.md)先加载扩展再生成文件和三份计划。同一个 DuckDB 进程读取相同的 7 字节，只换计划就能改变解码结果。

```sql
SELECT * FROM loom_scan('assets/foozip/sample.bin', substrait := 'assets/foozip/foozip.substrait');
```

## 用 IR 对 DuckDB 的列做计算

加载扩展后，可以在任意 `BIGINT` 列上调用 `loom_apply('assets/udf/double.l2ir', amount)`。
DuckDB 在绑定时验证程序，执行时直接处理向量。更换 IR 文件即可更换计算逻辑。
可选的 `loom_apply_jit` 通过 LLVM ORC 把同一份 IR 编译为一次循环，保留每一步的溢出检查。
两个入口都能直接读取 Substrait 0.110.0 的 `ExtendedExpression` 标量子集。
例如 `loom_apply_jit('assets/udf/clip.substrait', amount)` 将 `3 * amount + 7` 限制在 0 到 100 之间。
[标量 UDF 示例与性能对照](docs/duckdb-udf.md)列出了支持的运算和原生 C++ UDF 的复测命令。

## 在 DuckDB 里启动本地 HTTP 服务

保持 DuckDB 连接打开，依次运行 `CALL loom_register('score', 'assets/udf/clip.l2ir');`
和 `CALL loom_serve('127.0.0.1', 8080);`。用返回的令牌调用已注册的函数。
[完整示例](docs/duckdb-serve.md)包含批量请求、调用计数和停止服务的方法。

## 手写 IR 演示

下面的独立示例运行常量程序，演示 IR 到 Arrow 的转换。`assets/data.parquet`
包含压缩和字典编码，超出上面物理解码的支持范围。

### 1. 编译

```bash
cargo build --release -p loom-cli
```

### 2. 查看示例 Decode IR

```bash
cat assets/quickstart.ron
```

这是一个 5 行的程序：每行向输出追加 `Int32(42)`。
可编辑 `assets/quickstart.ron` 或自行编写。

### 3. 转换并验证

```bash
cargo run --release -p loom-cli -- convert assets/quickstart.ron assets/quickstart.l2ir
cargo run --release -p loom-cli -- verify-l2core assets/quickstart.l2ir
```

IR 格式错误或未通过验证时，`verify-l2core` 返回非零退出码，并把原因写到标准错误。
验证器按循环执行次数计算步数和输出事件预算。游标从零开始，每次按
`cursor + stride` 中的正整数步长推进。

### 4. 嵌入为外部 sidecar

```bash
cargo run --release -p loom-cli -- sidecar embed-external assets/data.parquet assets/quickstart.l2ir
```

生成 `assets/data.parquet.loomsidecar`。原始 `assets/data.parquet` 不变。

### 5. 运行 DuckDB 扩展

编译扩展：

```bash
cd contrib/duckdb-ext && mkdir -p build && cd build && cmake .. && make -j$(sysctl -n hw.logicalcpu) && cd ../../..
```

使用 DuckDB CLI v1.5.3 加载扩展。

```bash
duckdb -unsigned \
  -c "LOAD '$(pwd)/contrib/duckdb-ext/build/loom.duckdb_extension'; SELECT * FROM loom_scan('$(pwd)/assets/data.parquet');"
```

解码后的数据是真实 Arrow 列——任意 SQL 都可执行。尝试复杂查询：

```bash
duckdb -unsigned -c "
LOAD '$(pwd)/contrib/duckdb-ext/build/loom.duckdb_extension';

SELECT out_name, COUNT(*), MIN(out_id), MAX(out_count), AVG(out_score)
FROM loom_scan('$(pwd)/assets/data.parquet')
GROUP BY out_name
ORDER BY out_name;
"
```

```bash
duckdb -unsigned -c "
LOAD '$(pwd)/contrib/duckdb-ext/build/loom.duckdb_extension';

SELECT * FROM loom_scan('$(pwd)/assets/data.parquet')
WHERE out_ratio > 2.0 AND out_flag = true;
"
```

### 6. 运行测试

```bash
cargo test --workspace
bash scripts/e2e-full.sh
```

## FFI 接口

sidecar 的 C ABI 支持 Arrow 输出和直接写入向量。

```
loom_extract       → 读取 sidecar（先外部文件，再内嵌元数据）
loom_verify        → 语义验证 + BLAKE3 内容哈希
loom_verify_json   → 结构化 facts/diagnostics JSON
loom_route         → 4 关路由决策
loom_decode        → 验证后输出 Arrow IPC
loom_decode_carray → 验证后输出 Arrow C Data Interface 数组
loom_scan_open     → 验证物理扫描计划，返回 Arrow 模式
loom_scan_read     → 将指定列的行区间写入定宽向量
loom_scan_close    → 释放扫描计划和文件描述符
loom_index_open    → 验证索引计划并绑定本地输入文件
loom_index_read    → 返回所选列指定行范围内的 Arrow 数组
loom_index_close   → 释放索引计划和文件描述符
loom_udf_compile   → 验证标量程序并生成条数受限的向量指令
loom_free_cstr     → 释放返回的字符串
loom_free_bytes    → 释放返回的字节缓冲
```

## 正确性模型

离线检查共用 [17 个 L2Core 程序](crates/loom-ffi/tests/semantic_parity.rs)。两个 CI 任务使用同一份 Rust 语法树、预期切片偏移和接受或拒绝的结果。

| 检查 | 覆盖范围 |
| --- | --- |
| Lean | 模型内的读边界、循环执行次数、写入事件类型和资源预算。另有索引区间和 FSST 输出上限证明。 |
| K Framework | 14 个独立用例和共享程序。共享用例对照终止状态，并对通过的程序逐项核对读取偏移、宽度和写入事件。 |
| Rust | 验证器判定和解释器实际读取的字节。另用 10 组索引窗口对照 Rust 与 Lean 的校验结果和 FSST 解码输出。 |
| DuckDB | SQL 结果与原生读取器逐行比对，覆盖 Lance 快照和 Parquet 文件。 |

查询时 Rust 负责验证计划和输入文件。定宽 L2Core 复制循环走 `loom_scan_open`，索引计划走 `loom_index_open`，通用 L2Core 示例由解释器执行。
Lean 和 K 在离线运行。证明范围限于模型，Rust 实现、原生代码、Arrow ABI 和文件解析器仍需依靠独立测试。

详见[语义范围和复现命令](contrib/kloom/docs/SEMANTICS.md)。

## 4 关路由

每次 sidecar 读取经过四个 fail-closed 关：

1. 引擎已集成？→ 否 → 回退
2. sidecar 存在？→ 否 → 回退
3. 内容哈希匹配？→ 否 → 回退
4. 编码受支持？→ 否 → 回退
5. 全部通过 → Loom 原生解码

内容哈希使用 **BLAKE3-256**（`blake3:<hex>`），支持防篡改绑定。

## 端到端流程

```
 ┌──────────────────────────────────────────────────────────────────────┐
 │                        数据生产者                                     │
 │                                                                      │
 │  Parquet / Lance / Vortex                        L2Core Decode IR    │
 │  ┌──────────────────┐                           ┌──────────────┐    │
 │  │  id  name  score │     loom sidecar          │ for i in 0..N │    │
 │  │   1  alice  0.5  │──── embed-external ──────→│   copy input  │    │
 │  │   2  bob    1.2  │                           │   → output    │    │
 │  └──────────────────┘                           └──────────────┘    │
 │         │                                              │             │
 │         │         data.parquet.loomsidecar             │             │
 │         └──────────────┬───────────────────────────────┘             │
 └────────────────────────┼────────────────────────────────────────────┘
                          │
              分发 / Iceberg 快照
                          │
 ┌────────────────────────┼────────────────────────────────────────────┐
 │                        │         数据消费者                           │
 │                        ▼                                             │
 │  ┌─────────────────────────────────────────────────────────────┐    │
 │  │                    loom-ffi (C ABI)                          │    │
 │  │                                                              │    │
 │  │  extract ──→ verify ──→ 4-gate route ──→ decode             │    │
 │  │     │           │         ┌───┴───┐           │              │    │
 │  │     │    verify_l2core    │ Loom  │ Host     │              │    │
 │  │     │    + kloom diff     │ 原生  │ 原生     │              │    │
 │  │     │                     │ 解码  │ 回退     │              │    │
 │  │     │                     └───┬───┴─────┬────┘              │    │
 │  │     │                         │         │                   │    │
 │  │     │                    interp/JIT  host reader            │    │
 │  └─────┼─────────────────────────┼─────────┼──────────────────┘    │
 │        │                         │         │                        │
 │        ▼                         ▼         ▼                        │
 │  ┌─────────────────────────────────────────────────────────────┐    │
 │  │              DuckDB / Spark / DataFusion / Arrow             │    │
 │  │                                                              │    │
 │  │  SELECT * FROM loom_scan('data.parquet')                     │    │
 │  │  ┌──────────────────────────────┐                            │    │
 │  │  │  id  name   score            │                            │    │
 │  │  │   1  alice   0.5             │                            │    │
 │  │  │   2  bob     1.2             │                            │    │
 │  │  └──────────────────────────────┘                            │    │
 │  └─────────────────────────────────────────────────────────────┘    │
 └──────────────────────────────────────────────────────────────────────┘
```

Decode IR 是契约：写入时验证一次，读取时重放。sidecar 可剥离——不理解
它的引擎无缝回退到自己的原生 reader。

## 仓库结构

| 路径 | 用途 |
|------|------|
| `crates/loom-ir-core` | 零依赖解码 IR — L2Core 程序模型、sidecar overlay、BLAKE3 内容哈希、4 关路由、验证器 |
| `crates/loom-ffi` | 生产核心 + C ABI — `interp/` Rust 解码器（kloom 验证）、`jit/` melior/LLVM 加速、7 函数 FFI |
| `crates/loom-parquet-ingress` | Parquet 适配器 — sidecar 提取/嵌入、解码 IR 自动生成、chunk binding 计算 |
| `crates/loom-vortex-ingress` | Vortex 适配器 — 真实 Vortex 文件入口 |
| `crates/loom-lance-ingress` | Lance 适配器、离线文件布局分析和快照解析 |
| `crates/loom-source-ingress` | 共享的源无关合约类型 |
| `crates/loom-cli` | 命令行 — `run`、`verify-l2core`、`convert`、`sidecar` |
| `contrib/duckdb-ext` | C++ DuckDB 扩展（链接 `libloom_ffi.a`） |
| `contrib/kloom` | K 框架 spec-oracle，用于差分验证 |

## 架构

```
Parquet / Lance / Vortex
        │
  .loomsidecar (外部)  或  内嵌元数据
        │
        ▼
  loom-ffi (C ABI)
  提取 → 验证 → 4 关路由 → 解码
        │
   ┌────┴────┐
   ▼         ▼
Loom 原生    宿主原生
   解码        回退
(L2Core 解释器)  │
    │             │
    │             │
    └─────┬───────┘
          ▼
  DuckDB / Arrow 消费者
```

## 编码

Raw、bitpack、frame-of-reference、dictionary、RLE、FSST、dict-over-FSST、
ALP Float32/Float64。L2Core IR 支持 Boolean、Int32、Int64、Float32、
Float64、Utf8。

## 解码运行时与 JIT

生产解码运行时是 **L2Core 解释器**：`loom_decode` 提取 sidecar、验证 IR、
评估 4 门路由，并在 Loom 原生路径上解释执行程序得到真实 Arrow `RecordBatch`，
以裸 IPC 流和 Arrow C Data Interface 返回；DuckDB `loom_scan` 表函数把这些列物化
为 typed SQL 行。自动生成的 IR（`generate_decode_ir_from_parquet`）覆盖非空
i32/i64/f32/f64/bool、可空定宽、以及非空 Utf8 列。

melior/LLVM **JIT** 已编译在二进制中，并在 CI 中与解释器离线对比验证
（`production_arrow_semantic_*`），但**尚未接入生产 sidecar FFI**——把解码路由到
JIT 是后续工作。DuckDB 扩展链接的 `libloom_ffi.a` 以 `--no-default-features` 构建，
默认无需 LLVM。启用 `LOOM_UDF_JIT` 时，扩展会为标量 UDF 单独链接 LLVM，`loom_scan` 的解码路径保持不变。

## 为什么需要 Loom

数据引擎共享了查询计划和列式内存，但没有共享解码器。AnyBlox 预言 Decode IR
是桥梁。Loom 将它实现：一个足够小、可验证、总函数保证终止、Arrow 形状输出
的解码器，让任何宿主引擎无需学习每种源格式就能消费结果。
