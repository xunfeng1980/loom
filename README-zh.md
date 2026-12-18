<h1 align="center">
  <img src="assets/loom-logo-minimal.svg" width="104" alt=""><br>
  Loom
</h1>

<p align="center"><a href="docs/runtime.md#what-the-host-must-check">验证</a>并执行 Substrait 查询计划、表达式和解码程序。</p>

<p align="center">
  <a href="docs/cli.md">快速上手</a> ·
  <a href="docs/README.md">文档</a> ·
  <a href="README.md">English</a>
</p>

**随数据一起分发解码程序。** 一份 `.substrait` 计划描述如何将原始字节读成表格。Loom 校验计划和输入文件后，DuckDB 就能查询这张表。文件布局变了，只要 Loom 支持所需的操作，更新计划即可，无需重新编译扩展。生产环境使用标准 Substrait 的 [L2S1 子集](docs/substrait.md#l2s1-production-profile)，支持 `NamedTable`、`VirtualTable` 和类型化 `ExtensionTable`；旧 Kernel 计划没有生产回退路径，旧实现仅作为独立 reference 测试 oracle。

## 在 DuckDB 里查询模型文件

一份 **267 字节**的计划就能让 DuckDB 直接读取 MiniLM 的 SafeTensors 文件。按[示例步骤](docs/duckdb-safetensors.md#run-the-readme-example)生成计划、加载 Loom，就可以查询词表大小和向量维度。

```sql
SELECT count(*) AS tokens, array_length(first(vec)) AS dimensions
FROM loom_scan(
    'model.safetensors',
    substrait := 'model.safetensors.fixed-width.substrait'
) AS weights(vec);
```

查询结果为 **30,522 个词元，每个向量 384 维**。还可以用 SQL [找出与 `paris` 最相近的词元](docs/duckdb-safetensors.md#find-the-nearest-tokens-to-paris)。

## 继续探索

- [用 Kaitai 描述二进制记录，再用 SQL 查询](docs/kaitai.md)。
- [把 SQL 编译成程序，在 ARM64 Linux 上重复执行](docs/program-distribution.md)。设备只需独立运行时和输入数据。
- [用解释器、LLVM JIT 和 DuckDB 执行同一份计划](docs/program-distribution.md#choose-an-executor-on-the-development-machine)，对照结果与拒绝条件。
- 用同一个 DuckDB 扩展[读取 Parquet 和 Lance](docs/duckdb.md)。
- [对一列数据执行标量表达式](docs/duckdb-udf.md)，可选用 LLVM JIT。
- [运行完整的 Substrait 查询计划](docs/substrait.md#run-a-complete-query-plan)，了解 [Loom 会做哪些检查](docs/runtime.md#what-runs)。
