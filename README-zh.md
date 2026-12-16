[English](README.md) | **中文**

<p align="center">
  <img src="assets/loom-logo-minimal.svg" width="180" alt="Loom logo">
</p>

# Loom — 验证并执行 Substrait 表达式和物理读取计划

Loom 借鉴 [AnyBlox](https://gienieczko.com/anyblox-paper) 的思路，让数据提供方随文件分发一份受限的解码程序。DuckDB 扩展可以读取部分 Parquet、Lance 和 SafeTensors 布局，也能对列执行标量表达式。解码程序还可以在独立 CLI 中运行。对外统一使用 **Substrait 0.110.0 Protobuf**。

| 用途 | Protobuf 消息 | 示例 |
| --- | --- | --- |
| 在给定字节范围内解码 | `Plan` 加 `loom.physical.v1.Kernel` | CLI、定宽文件扫描 |
| 按索引读取字节区间 | `Plan` 加 `loom.physical.v1.IndexedScan` | [Lance 快照和 FSST](docs/duckdb-ai.md) |
| 读取连续定宽列 | `Plan` 加 `loom.scan.v1.FixedWidthScan` | [SafeTensors](docs/duckdb-safetensors.md) |
| 用 LLVM 编译受限整数解码程序 | `Plan` 加 `loom.scan.v1.DecodeScan` | [FooZip](docs/duckdb-foozip.md) |
| 对可空整数列计算 | `ExtendedExpression` | [DuckDB UDF](docs/duckdb-udf.md) 和 [HTTP 注册](docs/duckdb-serve.md) |

[协议和生成器指南](docs/substrait.md)介绍了如何组装 Plan、声明输出列并绑定数据文件。

**本次升级不兼容旧文件。** 请同时更新生成器和读取端，从源程序或原始数据重新生成旧 L2IR、LIX1 产物。只把 `.loomsidecar` 改名为 `.substrait` 无法完成转换。标量函数可用 `uv run scripts/substrait-udf.py` 重新生成示例，或提供符合支持范围的 `ExtendedExpression`。具体读取哪种消息由 SQL 入口决定。

## 用独立 CLI 执行解码程序

在仓库根目录编译 CLI。调用者用 `--ir` 指定解码程序，用 `--op` 选择输入操作，用 `--allow-bytes N` 授权程序访问输入的前 N 字节。结果按行输出为 JSON，无需 DuckDB、curl 或 sidecar。

```sh
cargo build --release --locked -p loom-cli
target/release/loom convert assets/http-status.ron target/http-status.substrait
target/release/loom run --ir target/http-status.substrait --op text 'HTTP/1.1 404 Not Found' --allow-bytes 12
# {"status_code":"404"}
target/release/loom run --ir target/http-status.substrait --op http-status https://www.baidu.com/ --allow-bytes 12
target/release/loom convert assets/int32-pair.ron target/int32-pair.substrait
target/release/loom run --ir target/int32-pair.substrait --op hex 2a000000f9ffffff --allow-bytes 8
# {"value":42}
# {"value":-7}
```

| 操作 | IR 可读取的输入 |
|---|---|
| `stdin`（默认）或 `file PATH` | 标准输入或文件的原始字节 |
| `text STRING` 或 `hex HEX` | UTF-8 文本或十六进制解码后的字节 |
| `http-status URL` | HEAD 响应的版本和状态码，规范化为 12 字节，如 `HTTP/1.1 404` |
| `http-get URL` | GET 返回的 2xx 响应正文，其他状态报错 |

CLI 读取未绑定文件的 `.substrait` Kernel 计划，也接受用于本地编写的 `.ron`，保留位置参数和 `--input PATH` 写法。Agent 可以通过 `--ir -` 从标准输入提交计划，此时数据需来自其他操作。加上 `--dry-run` 可先检查程序、授权和已知输入长度，打印 IR 哈希与所需字节数。预检不会打开数据文件或发起请求，无法确认实际数据是否可用。

```sh
target/release/loom run --ir - --op http-status https://www.baidu.com/ --allow-bytes 12 --dry-run < target/http-status.substrait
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

Agent 提交[执行计划](assets/sensor-report/task.json)和由[检测程序](assets/sensor-report/detect.ron)生成的 Kernel 计划，宿主独立提供[策略](assets/sensor-report/policy.json)。实验在本机启动临时 HTTP 服务，生成两个有符号读数和 24 字节模拟敏感数据。只允许读取前 8 字节。任一读数为负就上报 `ALERT`，否则上报 `OK`。

```sh
cargo build --release --locked -p loom-cli
target/release/loom convert assets/sensor-report/detect.ron assets/sensor-report/detect.substrait
target/release/loom verify --plan assets/sensor-report/task.json --policy assets/sensor-report/policy.json
python3 scripts/sensor-report.py --json target/sensor-audit.json
```

`verify` 只读取控制文件。`execute` 会重新验证整个计划，使用同一份输入独立复算结果，再由宿主构造只含 `status` 的 JSON。脚本对照 CLI 审计和本地服务实际收到的请求，包含 25 个用例。

目前只支持这条三步流程，每次执行最多向指定的本机服务发送一次 POST。宿主需控制策略和执行入口，单独限制 Agent 的文件、网络和命令行权限。[实验说明与限制](assets/sensor-report/README.md)

## 文件计划的结构与发现规则

文件计划只有一个根读取操作 `ReadRel`，输出模式在 `base_schema` 中。`extension_table.detail` 通过 Protobuf `Any` 携带[物理解码](crates/loom-ir-core/physical.proto)或[扫描扩展](crates/loom-substrait-scan/scan.proto)消息。消费方需要实现相应扩展。Loom 只接受受支持的读取结构，并独立验证程序和输入。

- 绑定文件后的 `Kernel` 和 `IndexedScan` 在 `Plan.advanced_extensions.enhancement` 中携带 `loom.physical.v1.Bindings`，把输入区间及其哈希和未绑定计划的身份关联起来。`FixedWidthScan`、`DecodeScan` 在各自的消息内记录文件长度和摘要。
- DuckDB 会在 `data.parquet` 旁寻找 `data.parquet.substrait`，原始文件保持不变。固定 Lance 快照使用 `points.lance.v1.substrait`。也可以写 `loom_scan('data.parquet', substrait := 'p.substrait')` 指定计划。无效计划会导致查询失败。
- 开发用的 Parquet 内嵌模式将已绑定计划存入 `loom.sidecar.v1` 元数据。其他读取器可忽略该键。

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
`values.parquet.substrait`，原文件保持不变。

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
target/release/loom sidecar generate model.safetensors --tensor embeddings.word_embeddings.weight --format fixed-width
```

```sql
SELECT * FROM loom_scan('model.safetensors', substrait := 'model.safetensors.fixed-width.substrait') LIMIT 1;
```

在 MiniLM 的 104 个张量中，这个矩阵对应 30,522 行 `FLOAT[384]`。
同时省略 CLI 的 `--format fixed-width` 和 SQL 的 `substrait` 参数，会生成并自动发现 `model.safetensors.substrait` 中的 `IndexedScan`。
[完整示例](docs/duckdb-safetensors.md)包含模型下载、SQL 近邻查询和两种计划的 SDK 逐字节校验。

## 在 DuckDB 启动后加载新的解码算法

启用 LLVM 的新版扩展能把 Substrait 扩展表中的整数解码程序编译成机器码。
[FooZip 实验](docs/duckdb-foozip.md)先加载扩展再生成文件和三份计划。同一个 DuckDB 进程读取相同的 7 字节，只换计划就能改变解码结果。

```sql
SELECT * FROM loom_scan('assets/foozip/sample.bin', substrait := 'assets/foozip/foozip.substrait');
```

## 用 IR 对 DuckDB 的列做计算

加载扩展后，可以在任意 `BIGINT` 列上调用 `loom_apply('assets/udf/double.substrait', amount)`。
DuckDB 在绑定时验证程序，执行时直接处理向量。更换 IR 文件即可更换计算逻辑。
可选的 `loom_apply_jit` 通过 LLVM ORC 把同一份 IR 编译为一次循环，保留每一步的溢出检查。
两个入口都只接受 Substrait 0.110.0 的 `ExtendedExpression` 标量子集。
例如 `loom_apply_jit('assets/udf/clip.substrait', amount)` 将 `3 * amount + 7` 限制在 0 到 100 之间。
[标量 UDF 示例与性能对照](docs/duckdb-udf.md)列出了支持的运算和原生 C++ UDF 的复测命令。

## 在 DuckDB 里启动本地 HTTP 服务

保持 DuckDB 连接打开，依次运行 `CALL loom_register('score', 'assets/udf/clip.substrait');`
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

程序写出 5 行，每行包含 6 个常量，其中 `out_id = 42`。
可编辑 `assets/quickstart.ron` 或自行编写。

### 3. 转换并验证

```bash
cargo run --release -p loom-cli -- convert assets/quickstart.ron assets/quickstart.substrait
cargo run --release -p loom-cli -- verify-l2core assets/quickstart.substrait
```

IR 格式错误或未通过验证时，`verify-l2core` 返回非零退出码，并把原因写到标准错误。
验证器按循环执行次数计算步数和输出事件预算。游标从零开始，每次按
`cursor + stride` 中的正整数步长推进。

### 4. 将计划绑定到数据文件

```bash
cargo run --release -p loom-cli -- sidecar embed-external assets/data.parquet assets/quickstart.substrait
```

生成 `assets/data.parquet.substrait`。原始 `assets/data.parquet` 不变。

### 5. 运行 DuckDB 扩展

在仓库根目录编译扩展。

```bash
cmake -S contrib/duckdb-ext -B contrib/duckdb-ext/build -DCMAKE_BUILD_TYPE=Release
cmake --build contrib/duckdb-ext/build --parallel 2
```

使用 DuckDB CLI v1.5.3 加载扩展。

```bash
duckdb -unsigned \
  -c "LOAD '$(pwd)/contrib/duckdb-ext/build/loom.duckdb_extension'; SELECT * FROM loom_scan('$(pwd)/assets/data.parquet');"
```

下面的 SQL 对六个解码列执行分组和过滤。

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

离线检查共用 [17 个 L2Core 程序](crates/loom-ffi/tests/semantic_parity.rs)。测试让每个程序经过 Substrait Kernel 编解码，然后对照读操作和验证结果。

| 检查 | 覆盖范围 |
| --- | --- |
| Lean | 模型内的读边界、循环执行次数、写入事件类型和资源预算。另有索引区间和 FSST 输出上限证明。 |
| K Framework | 14 个独立用例和共享程序。共享用例对照终止状态，并对通过的程序逐项核对读取偏移、宽度和写入事件。 |
| Rust | 验证器判定和解释器实际读取的字节。另用 10 组索引窗口对照 Rust 与 Lean 的校验结果和 FSST 解码输出。 |
| DuckDB | SQL 结果与原生读取器逐行比对，覆盖 Lance 快照和 Parquet 文件。 |

查询时 Rust 负责验证计划和输入文件。定宽 L2Core 复制循环走 `loom_scan_open`，索引计划走 `loom_index_open`，通用 L2Core 示例由解释器执行。
Lean 和 K 在离线运行。证明范围限于模型，Protobuf 解析器、Rust 实现、原生代码、Arrow ABI 和文件解析器仍需依靠独立测试。

详见[语义范围和复现命令](contrib/kloom/docs/SEMANTICS.md)。

## 执行过程和信任边界

```text
Substrait Plan + 本地输入                  ExtendedExpression + BIGINT
              │                                            │
  检查模式、扩展、预算和文件绑定                检查类型、函数引用和运算上限
              │                                            │
  已验证的解码程序或读取区间                        受限向量指令
              │                                            │
  解释器 / 扫描器 / DecodeScan JIT             向量循环 / 标量 JIT
              └────────────────── DuckDB ──────────────────┘
```

`Kernel` 使用内部 L2Core 模型和验证器。其他扩展和标量函数各自有对应的校验逻辑。宿主可以用 `loom_route` 判断文件能否走 Loom 读取路径。DuckDB 的 `loom_scan` 遇到验证失败会报错。需要原生 Parquet 读取器时，请使用 `read_parquet`。

BLAKE3 哈希可以发现绑定数据的变化，无法认证计划的发布者，也无法证明所选解码程序符合预期格式。请选择可信生成器，并在扫描期间保持文件不变。

## 仓库结构

| 路径 | 用途 |
|------|------|
| `crates/loom-ir-core` | Substrait Kernel 和 IndexedScan、内部 L2Core 模型、验证器、文件绑定和路由 |
| `crates/loom-substrait-scan` | FixedWidthScan 和 DecodeScan 扩展 |
| `crates/loom-ffi` | C ABI、Rust 解释器、扫描读取、标量验证和指令生成 |
| `crates/loom-parquet-ingress` | Parquet 适配器 — sidecar 提取/嵌入、解码 IR 自动生成、chunk binding 计算 |
| `crates/loom-vortex-ingress` | Vortex 适配器 — 真实 Vortex 文件入口 |
| `crates/loom-lance-ingress` | Lance 适配器、离线文件布局分析和快照解析 |
| `crates/loom-source-ingress` | 共享的源无关合约类型 |
| `crates/loom-cli` | 命令行 — `run`、`verify-l2core`、`convert`、`sidecar` |
| `contrib/duckdb-ext` | C++ DuckDB 扩展（链接 `libloom_ffi.a`） |
| `contrib/kloom` | K 框架 spec-oracle，用于差分验证 |

## 编码

Raw、bitpack、frame-of-reference、dictionary、RLE、FSST、dict-over-FSST、
ALP Float32/Float64。L2Core IR 支持 Boolean、Int32、Int64、Float32、
Float64、Utf8。

## 解码运行时与 JIT

通用 Kernel 程序由 `loom_decode` 调用 L2Core 解释器执行，并返回 Arrow IPC。`loom_decode_carray` 通过 Arrow C Data Interface 导出。定宽和索引读取器可以直接投影所需列。DuckDB 默认构建无需 LLVM。

启用 `LOOM_UDF_JIT` 可使用 `loom_apply_jit`、编译后的 HTTP 函数和 `DecodeScan`。独立的 Rust melior/LLVM 后端会与解释器进行离线差分测试。通用 Kernel 计划仍由解释器或匹配的定宽读取器执行。
