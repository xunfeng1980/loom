<h1 align="center">
  <img src="assets/loom-logo-minimal.svg" width="104" alt=""><br>
  Loom
</h1>

<p align="center"><a href="docs/runtime.md#what-the-host-must-check">策略治理、有界执行</a> Substrait 查询计划、表达式和解码程序。</p>

<p align="center">
  <a href="docs/cli.md">快速上手</a> ·
  <a href="docs/README.md">文档</a> ·
  <a href="README.md">English</a>
</p>

**把原件和读法一起发给同事。** 对方拿到一个 `.loom.tar` 文件，用带 LLVM JIT 的 Loom 读取器在本地导出 CSV。下一批原件到了，可以继续用包里的读法。

## 试读两批文件

```sh
cargo build --release --locked -p loom-runner --features jit
reader=target/release/loom-runtime
"$reader" read assets/neware/first.loom.tar
"$reader" export assets/neware/first.loom.tar --input assets/neware/next.nda -o next-batch
```

第一份有 3 条记录，每条 52 字节。第二份有 2 条，每条 56 字节。查看 `next-batch/0001.csv` 和 `report.json`。以上是自制样例，也可以[用公开电池数据逐行核对](examples/neware/README.md)，或[在 DuckDB、pandas 打开同一个包](docs/program-distribution.md#one-file-for-the-recipient)。

包内包含完整原件、[Substrait 计划](docs/substrait.md#l2s1-production-profile)和校验和。权限与资源上限由本机决定。新布局用得上现有操作时，换计划即可。需要新操作时，仍须更新读取器。 同事后来想看第一张表里没有的工步，也可以[只补发一份读法](examples/neware/README.md#ask-a-new-question-about-the-same-file)。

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

- [在 Python、DuckDB 和 CLI 中执行同一份计划](contrib/pandas-ext/README.md)。Python 可独立返回 pandas 或 Arrow 结果，无需安装 DuckDB。
- [独立运行编译好的计划](docs/program-distribution.md#standalone-runtime)，或[提交给本机数据节点](docs/compute-node.md)。
- [用 Kaitai 描述二进制记录，再用 SQL 查询](docs/kaitai.md)。
- [把 SQL 编译成唯一的 `substrait-l2core/1` 计划](docs/program-distribution.md)，由同一个 Loom JIT Runtime 执行支持的完整计划。
- JIT 尚未实现的计划在规划阶段[明确交给宿主执行](docs/runtime.md#what-runs)，显式 JIT 或执行失败不回退。
- 用同一个 DuckDB 扩展[读取 Parquet 和 Lance](docs/duckdb.md)。
- [对一列数据执行标量表达式](docs/duckdb-udf.md)，可选用 LLVM JIT。
- [运行完整的 Substrait 查询计划](docs/substrait.md#run-a-complete-query-plan)，了解 [Loom 会做哪些检查](docs/runtime.md#what-runs)。
