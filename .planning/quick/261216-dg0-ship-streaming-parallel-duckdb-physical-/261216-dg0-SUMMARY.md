---
status: complete
---

# DuckDB scans across Parquet and Lance file versions

The CI dependency fix is in `7f7ba68`. In `dd6aabe`, the producer maps
multiple Parquet page versions and Lance data-file layouts to the existing
verified fixed-width L2Core operations. In `135a76f`, DuckDB reads projected
windows directly into its vectors and schedules disjoint row ranges. The
original interpreter remains available to nonphysical programs.

The [version matrix](../../../docs/duckdb-file-versions.md) in `76d3b3a`
compares nine original files in one DuckDB process at one and four threads.
All values, SQL types, row positions and filtered aggregates matched the
current readers. PyLance 0.22.0 could read the 2.0 sample but failed to load
the 2.1 and 2.2 inputs. PyArrow 15.0.2 read all five Parquet inputs.

On macOS ARM64 the DuckDB physical smoke test, negative binding cases,
legacy demo, version matrix, workspace Clippy, core invariants and actionlint
passed. The CI interpreter suite passed 184 tests with one K-dependent test
ignored. No remote workflow was triggered.

The tested subset consists of flat fixed-width columns in individual files.
The producer reads the complete host. Each physical bind validates every
range in bounded buffers and execution reads the projected columns again.
Mini-blocks increase the number of bindings and the sidecar size.
