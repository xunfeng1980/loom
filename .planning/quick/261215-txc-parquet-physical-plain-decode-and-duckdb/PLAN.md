# Physical Parquet integer scan

1. Parse a single row group of flat, required, uncompressed PLAIN V1 integer pages. Generate slice-relative L2Core and verify file, range and IR bindings.
2. Expose generation via the CLI and enforce the physical contract on both FFI outputs while preserving explicit demo programs.
3. Compare all rows in DuckDB and test invalid layouts, stale sidecars, filters and aggregates.
