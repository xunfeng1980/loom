---
status: complete
---

# Distribute verified SQL programs to ARM64 Linux

- c862b5a added the typed DecodeInput contract. The decoder derives record
  widths before opening data. File-bound DecodeScan remains a separate type.
  DuckDB refuses execution of a runtime-only input.
- d29f1dd added `loom compile`, `loom run`, a closed interpreter profile
  and a runtime build without a SQL parser. Embedded callers can reuse
  the checked program with new host-provided buffers.
- 88f6717 added [packaging instructions](../../../docs/program-distribution.md),
  dependency checks and a QEMU regression step in CI.

## Local verification

The macOS ARM64 compiler generated a 648-byte Plan from analyze.sql
without sensor data. Its SHA-256 was
`898946030e032dce865415082466f728297feef0b0a40e80bca80761bd9daca5`.
After unpacking and checking the archive, a Linux 7.0.14-linuxkit aarch64
VM under Apple Virtualization ran the static 5,834,368-byte binary on a
read-only filesystem with no network adapter. The guest contained a
test launcher, runtime, program and data. No developer tools were present.

| Input | Result |
| --- | --- |
| sensor.bin | [3, 20, 31, 75, 25.0] |
| sensor2.bin | [4, 21, 50, 132, 33.0] |
| 19-byte partial record file | Exit 1, incomplete input row, no result |

A second VM run with the same executable completed all seven existing
standalone examples, including FooZip (214), fused (656) and the grouped
left join. A truncated program was rejected before any input access.

The core, scan, CLI and SQL release suite passed 126 tests. Independent
SQL builds passed 4 parser-free, 25 debug and 31 JIT release tests.
Workspace Clippy, portable runtime Clippy, changed-file formatting,
CI YAML parsing, and core invariants passed. Remote CI was not run.

This covers the versioned SQL interpreter profile, one optional input and
a virtual ARM64 Linux device. Program verification and SHA-256 checksums
do not establish publisher identity. The release package is generated
under target/program-demo and can be recreated with the build script.
