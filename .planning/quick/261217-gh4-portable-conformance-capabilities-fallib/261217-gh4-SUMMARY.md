---
status: complete
---

# Portable policies and Kaitai input

- 29a5eb6 checks required capabilities and exact function signatures on
  every authorized call. `loom inspect` reports the verified input,
  fallible operations and nullable fields. Hosts may reject possible
  data errors or nullable output types before opening input. The default
  preserves the closed portable instruction set and aborts on error.
- 9ae5675 publishes a [versioned conformance suite](../../../conformance/README.md)
  and Rust runner. All nine binary fixtures were reproduced byte for byte.
- 0a9a858 packages a 168-byte temperature scan and a 648-byte SQL analysis,
  checks both in CI and documents [host policy](../../../docs/program-distribution.md).

## Local checks

All 74 release tests in the developer CLI, portable SQL and scan crates
passed with JIT and DuckDB. Eight tests passed under the separate
parser-free feature configuration. Formatting and Clippy passed for the
changed crates. Remote CI has not run on these commits.

The 36 execution cases per backend included the following observations.
The runner also rejected both malformed plans at load time.

| Backend | Rows | Policy denial | Data or limit error | Unsupported |
| --- | ---: | ---: | ---: | ---: |
| Interpreter | 11 | 13 | 12 | 0 |
| LLVM | 10 | 13 | 12 | 1 |
| DuckDB | 8 | 13 | 11 | 4 |

Four integer layouts at 1, 7, 117, 1,024 and 1,025 records produced
60 CLI checks against independent little-endian decoding. The DuckDB CLI
adapter correctly refused all four inputs exceeding its 1,024-row bound.

On an ARM64 Linux VM the static interpreter ran both programs on both
sensor files. It rejected a missing decode grant, a missing aggregate
grant, a statically fallible scan and a partial record. The device includes
neither SQL nor YAML parsing. The Kaitai frontend accepts only one
repeated integer field. A record is required. The fallibility pass
conservatively includes every branch and does not model all value ranges.
