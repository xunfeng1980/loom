# File compatibility fixtures

These files share the required columns `id: Int32`, `score: Int64`,
`ratio32: Float32` and `ratio64: Float64`.

| id | score | ratio32 | ratio64 |
| ---: | ---: | ---: | ---: |
| 1 | 10 | 1.25 | 1.5 |
| 2 | 20 | -2.5 | 2.5 |
| 3 | 30 | 3.75 | 3.5 |

| File | Writer | Expected behavior |
| --- | --- | --- |
| `plain-pyarrow-15.parquet` | PyArrow 15.0.2, uncompressed PLAIN | Read all three rows |
| `rust-lance-6.lance/` | Rust lance 6.0.0, physical file version 2.1 | Read all three rows from the data fragment |
| `dictionary-parquet-57.parquet` | Rust parquet 57.0.0, dictionary encoded | The fixed-width generator must reject the dictionary layout |

The [DuckDB file matrix](../../docs/duckdb-file-versions.md) uses the first
two files alongside seven generated ones. The [Parquet tests](../../contrib/duckdb-ext/rust/tests/physical_parquet.rs)
also check the negative case. The [Lance layout tests](../../formats/lance-layout/src/lib.rs)
use the same fragment for corruption checks.
