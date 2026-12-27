---
id: 261226-sc2
status: passed-locally
date: 2026-12-27
---

# Verification

The suites below share cases. Counts are per invocation.

| Local check | Observed |
| --- | --- |
| Runtime, JIT, SQL, runner, CLI and FFI release tests with JIT and datasets | 259 passed, 3 ignored by default |
| Explicit runs of those three tests, with the compute node built | 3 passed |
| `bash scripts/runtime-validation-test.sh` | 369 Rust tests passed and script checks completed |
| Release workspace with no default features, excluding loom-lance-ingress | 278 passed |
| Native DuckDB features, FFI and DuckDB package suites | 186 passed |
| DuckDB extension and pandas integration tests | 12 and 10 passed |
| Regression library cases under fuzz | 14 passed |
| Format, targeted Clippy, architecture, core, typed ABI and no-JIT DuckDB smoke | Passed |
| Ten real-producer fixtures in the core Kaitai suite | 10 matched, 37 structural truncations rejected |
| Upstream Kaitai trial | 19 reference parses, 6 original JIT matches, 12 compile refusals, 13 reduced layouts matched separately |
| 40 portable runtime cases on macOS and Linux arm64 | Same result digest |

## Check the data handoff

1. Follow [the offline example](../../../examples/neware/README.md#offline-example) and run a new file through the old program. The samples use 52- and 56-byte recordings.
2. Download the pinned [SINTEF raw file](https://zenodo.org/records/18986774) and [BDF example](https://zenodo.org/records/22230066) with the supplied producer check. Time, voltage and current matched for 17,587 rows. The original bytes also matched after independent tar readback. Substrait Protobuf 0.110.0 recovered the plan envelope and RecordInput type URL.
3. Compile the [follow-up question](../../../examples/neware/update/steps-3.8.sql) with its own schema and use the old package as input. It selected 2107 in step 2, then 13475 and 13476 in step 5. A fresh rule changed the available fields without changing the executable.
4. Reuse the original binaries with two more layout programs against [fastnda's paired test files](https://github.com/EmpaEconversion/fastnda/tree/ba63191c80e9fab1698ce5551661ed0bdb7273d4/tests/test_data). Under the default budget, complete exports with every voltage within 60 µV of the paired positions increased from 3/10 to 8/10. One explicit retry with 33,554,432 steps for the v26 file brought this to 9/10. At 1 µV those counts were 0, 5 and 6. The remaining recording had 12 bytes matching the start of a 59-byte record. The reader refused to export it. The cause of that tail is unknown.
5. The original standalone reader, DuckDB and standalone Python produced matching canonical record ID, voltage and current columns across ten successful inputs totaling 675,347 rows. This includes an additional 300,005-row input outside the paired panel. The comparison across hosts checks consistency. It cannot establish physical accuracy. The SIM reference current differed by more than 1 µA on 11,514 rows.

The test panel was already visible and includes inputs used for development. A supplier manually selected rules by version and refined the 86-byte rule for a metadata variant. Layout checks alone can accept repeated or skipped record IDs. Check sequence numbers separately on full tables. No complete NDA or Kaitai compatibility is implied.

macOS builds were locally signed. The Linux reader ran in an isolated arm64 virtual machine with Debian 13 libraries. A physical board, remote CI, Apple notarization, human workflow testing and independent security review remain outside these results.
