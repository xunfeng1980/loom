# Project state

Loom accepts Substrait 0.110.0 Protobuf for read-only relational queries,
physical reads and scalar expressions. Physical plans use typed read extensions.
The current execution model is policy-governed and bounded, with host-owned
grants and limits on every run.

Quick task 261226-sc2 completed locally on 2026-12-27. [Self-decoding datasets](quick/261226-sc2-ship-self-decoding-datasets-for-standalo/261226-sc2-SUMMARY.md)
let the recipient use an existing reader with a new recording or a new question about the original bytes.

Quick task 261221-ivj completed on 2026-12-21. [Four-way aggregate comparison](quick/261221-ivj-publish-four-way-aggregate-policy-compar/261221-ivj-SUMMARY.md)
measures Native, Wasm and two Loom policy modes against the same oracle.

Quick task 261221-gxb completed on 2026-12-21. [Host-defined aggregate authorization](quick/261221-gxb-semantic-verification-for-trusted-record/261221-gxb-SUMMARY.md)
checks a trusted record layout, allowed fields and global aggregates before input access.

Quick task 261221-gpz completed on 2026-12-21. [Native, Wasm and Loom comparison](quick/261221-gpz-compare-native-wasm-and-loom-decode-aggr/261221-gpz-SUMMARY.md)
measures record aggregation and probes pre-input grants and output disclosure.

Quick task 261221-g7t completed on 2026-12-21. [MCP order policy](quick/261221-g7t-loom-sql-policy-engine-for-mcp-orders/261221-g7t-SUMMARY.md)
uses a session-scoped SQL transition for dispatch quotas and reply field selection.

Quick task 261221-fyr completed on 2026-12-21. [SQL OS](quick/261221-fyr-sql-os-demo-on-unchanged-transition-runt/261221-fyr-SUMMARY.md)
runs process scheduling and memory ownership in one plan on the unchanged transition runtime.

Quick task 261221-foa completed on 2026-12-21. [Standalone demo runs](quick/261221-foa-standalone-qwen-and-binary-tcp-via-loom-/261221-foa-SUMMARY.md)
cover Qwen text generation and binary TCP replay without DuckDB or Python.

Quick task 261221-fas completed on 2026-12-21. [Bounded state transitions](quick/261221-fas-verified-state-transitions-and-bounded-a/261221-fas-SUMMARY.md)
combine SQL rules into a single L2S1 plan with host action grants and session budgets.

Quick task 261221-f5i completed on 2026-12-21. [Loom SQL state transitions](quick/261221-f5i-run-live-tcp-decisions-through-loom-jit/261221-f5i-SUMMARY.md)
cover live TCP decisions through bounded BIGINT CASE projections.

Quick task 261221-ezi completed on 2026-12-21. [Python loopback client](quick/261221-ezi-loopback-python-client-for-duckdb-loom-t/261221-ezi-SUMMARY.md)
exercises the simplified TCP state machine over local UDP with live DuckDB responses.

Quick task 261221-exk completed on 2026-12-21. [Offline TCP replay](quick/261221-exk-complete-offline-duckdb-loom-tcp-replay-/261221-exk-SUMMARY.md)
checks both endpoints with DuckDB SQL and Loom JIT sequence arithmetic.

Quick task 261221-epg completed on 2026-12-21. [SIMD matrix precision proof](quick/261221-epg-llvm-simd-matvec-fp32-and-bf16-proof-in-/261221-epg-SUMMARY.md)
covers ordered FP64, FP32 and BF16-rounded matrix operands in the DuckDB SQL demo.

Quick task 261221-ed2 completed on 2026-12-21. [Tensor JIT replay](quick/261221-ed2-verified-l2s1-matrix-and-attention-jit-f/261221-ed2-SUMMARY.md)
covers matrix-vector tiles and both attention types in the Qwen3.5 SQL demo.
Rebuild the JIT extension and rerun weight preparation before use.

Quick task 261221-e58 completed on 2026-12-21. [Qwen3.5-0.8B generation](quick/261221-e58-full-text-generation-demo-for-qwen3-5-0-/261221-e58-SUMMARY.md)
covers SQL tokenization, all 24 text blocks and greedy decoding in DuckDB with
Loom scalar JIT functions. See the [demo](../scripts/qwen35/README.md).

Quick task 261221-dut completed on 2026-12-21. [Multi-argument SQL scalars](quick/261221-dut-multi-argument-numeric-loom-udfs-for-duc/261221-dut-SUMMARY.md)
covers numeric arguments and the first RMSNorm and in_proj_a projection of
[Qwen3.5-0.8B](../scripts/duckdb-qwen35.sql).

Quick task 261221-dnl completed on 2026-12-21. [SQL-defined DuckDB scalars](quick/261221-dnl-duckdb-create-function-using-loom-scalar/261221-dnl-SUMMARY.md)
covers session-local CREATE FUNCTION USING LOOM and the existing L2S1 JIT.
See the [score example](../scripts/duckdb-create-function.sql).

Quick task 261221-d9h completed on 2026-12-21. [Standalone file decoding](quick/261221-d9h-run-file-bound-decode-plans-and-discover/261221-d9h-SUMMARY.md)
covers pinned single-file scans, adjacent plan discovery and L2S1 JIT execution
without DuckDB. See [file distribution](../docs/program-distribution.md#read-a-file-with-its-plan).

Quick task 261221-cwu completed on 2026-12-21. [Specialized execution and packed input](quick/261221-cwu-unify-specialized-execution-policy-and-n/261221-cwu-SUMMARY.md)
covers shared scalar and decode policy, per-batch and whole-scan budgets,
and runtime-owned NamedTable binding.

Quick task 261221-bgr completed on 2026-12-21. [Runtime and adapter boundaries](quick/261221-bgr-separate-loom-compiler-runtime-hosts-and/261221-bgr-SUMMARY.md)
covers the host-independent C ABI, separate SQL and LLVM dependencies, typed
DuckDB rendering, deferred readers, shared gateway workers and CI checks.
See [workspace migration](../docs/architecture.md).

Quick task 261221-aob completed on 2026-12-21. [Shared execution and host policy](quick/261221-aob-converge-l2s1-policies-hosts-and-runtime/261221-aob-SUMMARY.md)
covers L2S1 binding, scoped MCP and compute workers, the separate JIT and
DuckDB adapter, and final-only record streaming across three hosts.

Quick task 261221-0d6 completed on 2026-12-21. [Native Python and DuckDB](../contrib/pandas-ext/README.md)
execute the same bounded L2S1 files as the JIT CLI. Python only needs DuckDB
for explicit relational delegation. See the [host comparison](quick/261221-0d6-arrow-hosts-python-and-duckdb/261221-0d6-SUMMARY.md).

Quick task 261220-ww5 completed on 2026-12-21. [Standalone runtime and streaming](../docs/program-distribution.md#standalone-runtime)
and [local submission](../docs/compute-node.md) use L2S1 and LLVM.
The current Kaitai evidence covers 6/19 original layouts, 13/13 distinct
reductions and 10 independent files across four formats. See the
[verification summary](quick/261220-ww5-l2s1-streaming-and-distributed-compute/261220-ww5-SUMMARY.md)
for cross-architecture coverage and limits.

Current runtime assurance uses executable Rust schema/nullability tests plus
L2S1, IR, Record, CLI and sensor validation. The former Lean/K models, formal
parity tests and evidence checkers have been removed. Run
`bash scripts/runtime-validation-test.sh` for the focused runtime gate.

Quick task 261217-ilf on 2026-12-17 added [bounded streaming and variable
record JIT](../docs/program-distribution.md#stream-files-and-pipes).
The [20-format corpus](../conformance/kaitai/results.md) matched four
original schemas and 14 separate projections on synthetic inputs.
The portable corpus covers 43 cases per backend and two malformed plans.

Quick task 261217-i8r on 2026-12-17 added [fixed record execution on LLVM
and native DuckDB vectors](../docs/program-distribution.md#run-fixed-records-on-native-backends).
The same program runs on the standalone ARM64 interpreter. Conditional
and variable-length records still require the interpreter. The conformance
corpus covers 41 cases per backend and two malformed programs.

Quick task 261217-hx3 on 2026-12-17 added [prepared programs and backend
checks](../docs/program-distribution.md#reuse-a-program-in-a-rust-host).
EOF streams now require at least one full row in both decoder formats.
The host and ARM64 device report backend support before opening data.
Each execution checks fresh grants, input and resource limits.

Quick task 261217-gy9 on 2026-12-17 added [SQL over Kaitai records](../docs/kaitai.md).
The same SQL can use either an anonymous integer stream or structured
records. Both compiled programs ran in an ARM64 Linux VM without source
parsers. Structured RecordInput currently requires the interpreter.
The portable corpus now has 38 execution cases and two invalid plans.

Quick task 261217-gh4 on 2026-12-17 added a bounded Kaitai Struct frontend,
per-run function and operator grants, and a conservative check for possible
data errors and nullable outputs. The [portable test corpus](../conformance/README.md)
checks 36 cases on each of the three executors plus two invalid plans.
Both the SQL and the Kaitai sensor programs ran in an ARM64 Linux VM.

Quick task 261217-fhu on 2026-12-17 separated checked plans from DuckDB SQL.
[Portable programs](../docs/program-distribution.md#choose-an-executor-on-the-development-machine)
support explicit execution on the interpreter, LLVM JIT and a bounded DuckDB
host adapter. Each call checks its input and budgets. The ARM64 Linux package
keeps the interpreter alone.

Quick task 261217-f2t on 2026-12-17 added [program distribution](../docs/program-distribution.md).
A 648-byte Substrait program compiled on macOS ran unchanged against two
sensor files in an ARM64 Linux VM. The static interpreter requires no SQL
parser or database. It rejected a partial record and a truncated program.

Quick task 261217-ejr on 2026-12-17 expanded the independent
[SQL runtime](../contrib/sql-ext/README.md) with typed groups, bounded
hash joins, recursive state, sorting and optional LLVM ORC execution.
The interpreter and JIT agreed on seven examples. The fused million-row
query produced 249,625,000 with a 4.306 ms warm JIT median on macOS arm64.

Quick task 261217-e52 on 2026-12-17 added the standalone
[SQL frontend and interpreter](../contrib/sql-ext/README.md). Four SQL
examples produced verified Substrait plans and ran without a database.
The FooZip example combines DecodeScan, a filter and SUM in one plan.

Quick task 261217-e0v on 2026-12-17 extracted all 387 packets from the MDN
flower MP4 via [trusted SQL fallback](../docs/duckdb-sql.md#inspect-an-mp4-through-trusted-sql-fallback).
All packet hashes matched FFprobe and all 150 video frames matched FFmpeg.

Quick task 261217-dwn on 2026-12-17 decoded all 104 MiniLM tensors using
[trusted DuckDB SQL](../docs/duckdb-safetensors.md#decode-minilm-using-duckdb-sql-alone).
Native fallback matched all 22,713,728 values in the SafeTensors SDK.
The verified fixed-width plan remained faster for the Paris query.

Quick task 261217-dnj on 2026-12-17 added opt-in
[recursive SQL decoding](../docs/duckdb-foozip.md#write-the-decoder-as-a-recursive-duckdb-query).
The DuckDB extension can compile a bounded byte recurrence to a verified
DecodeScan and run it with LLVM. Unmatched trusted queries use DuckDB.
Both builds matched native results for all 22 TPC-H queries at SF 0.01.

Quick task 261217-cyo on 2026-12-17 unified [public DuckDB SQL](../docs/duckdb-sql.md)
with the bound audit producer. All 22 TPC-H queries matched native results
through inline and exported plans at SF 0.01 and 0.1. The
[plan host](../contrib/duckdb-ext/host/README.md) enforces revocable grants.
The Linux GCC duplicate symbols were resolved in a cross-link check.
Native Linux execution remains to be confirmed.

Quick task 261217-cmv on 2026-12-17 brought DuckDB audit coverage to
22/22 TPC-H queries using exact decimal multiplication and signed 128-bit
sums. Local replay matched the native results at SF 0.01 and 0.1.

Quick task 261217-c7a added a
[pandas-style frontend](../contrib/pandas-ext/README.md) that emits binary
Substrait plans for the existing CLI verifier and DuckDB execution path.

Quick task 261217-bsa expanded DuckDB
[audit](../contrib/duckdb-ext/README.md) with DATE, DECIMAL, join,
subquery and CTE mappings. On macOS arm64 the complete verification count
rose to 18/22 TPC-H queries, with all 22 native results unchanged.

Quick task 261217-bcp isolated
the SQL producer in the DuckDB extension and added opt-in
[whole-query audit](../contrib/duckdb-ext/README.md). The observer inspects
bound read-only queries and records decisions without enforcing them.

Quick task 261217-b0w added [SQL export and inline queries](../docs/duckdb-sql.md)
for a restricted DuckDB SELECT profile.

Quick task 261217-1lc separated
[validation, DuckDB capabilities and authorization](../docs/substrait.md#check-each-stage-separately).
Tests cover all 26 relation forms at validation time, including three opaque
extension envelopes. The read-only backend executes examples of 19 forms.

Quick task 261217-10h ran on 2026-12-17. It removed
Docker isolation testing and added offline validation and DuckDB execution of
[read-only query plans](../docs/substrait.md#run-a-complete-query-plan).
Support is limited to the documented operators, functions and types.

On 2026-12-17, quick task 261217-0e2 consolidated the Rust workspace,
removed unused source and retired helpers, and moved shared version fixtures
to [assets/versions](../assets/versions/README.md). See the [runtime guide](../docs/runtime.md)
for Rust migration notes, directory roles and checks.

Quick task 261217-09b refined the original Loom logo and
shortened both READMEs around the MiniLM query. The [guides](../docs/README.md)
cover the CLI, DuckDB, plan format and runtime.

Quick task 261216-wy6 retired L2IR, LIX1 and the custom
scalar wire format. Regenerate old artifacts using the [producer guide](../docs/substrait.md).

### Quick Tasks Completed

| ID | Description | Date | Commit | Directory |
| --- | --- | --- | --- | --- |
| 261215-txc | Physical PLAIN integer decoding and DuckDB verification | 2026-12-15 | 6f018b8 | [Summary](quick/261215-txc-parquet-physical-plain-decode-and-duckdb/SUMMARY.md) |
| 261215-uvl | Four-way RLE, bitpacking and FSST decoder benchmark | 2026-12-15 | aa04478 | [Summary](quick/261215-uvl-four-way-rle-bitpacking-fsst-decoder-ben/SUMMARY.md) |
| 261215-vdk | Physical kernel cache, separate validation, SIMD and DuckDB flight SQL | 2026-12-15 | b9f9526 | [Summary](quick/261215-vdk-reuse-verified-physical-kernels-simd-bit/SUMMARY.md) |
| 261215-voc | Direct DuckDB vector JIT and matched SQL benchmark | 2026-12-15 | 291924a | [Summary](quick/261215-voc-duckdb-direct-vector-physical-backend-an/SUMMARY.md) |
| 261215-w00 | Verified batch cache for direct DuckDB flight scans | 2026-12-15 | ff42677 | [Summary](quick/261215-w00-cache-verified-duckdb-physical-batches-a/261215-w00-SUMMARY.md) |
| 261215-wex | SQL and CLI failures, loop budgets and CI regression tests | 2026-12-15 | 337280e | [Summary](quick/261215-wex-fix-scan-and-cli-errors-ci-gates-and-ver/261215-wex-SUMMARY.md) |
| 261216-0e3 | Link DuckDB v1.5.3 privately in the Linux extension | 2026-12-16 | 65f3955 | [Summary](quick/261216-0e3-fix-linux-duckdb-extension-linking-and-v/261216-0e3-SUMMARY.md) |
| 261216-dg0 | Verified parallel DuckDB scans across Parquet and Lance versions | 2026-12-16 | 76d3b3a | [Summary](quick/261216-dg0-ship-streaming-parallel-duckdb-physical-/261216-dg0-SUMMARY.md) |
| 261216-e2h | Frozen consumer, Lance snapshots, nullable AI columns and FSST | 2026-12-16 | 7b4c2f8 | [Summary](quick/261216-e2h-frozen-duckdb-ci-and-lance-snapshots-wit/261216-e2h-SUMMARY.md) |
| 261216-gfx | Slice-relative addressing, shared verification corpus and FSST bounds | 2026-12-16 | 392ae06 | [Summary](quick/261216-gfx-align-lean-k-rust-and-prove-indexed-fsst/261216-gfx-SUMMARY.md) |
| 261216-guu | SafeTensors and MiniLM in DuckDB | 2026-12-16 | c31dfca | [Summary](quick/261216-guu-read-safetensors-weights-via-unchanged-d/261216-guu-SUMMARY.md) |
| 261216-hc8 | H.264 MP4 packet and frame trial with the existing reader | 2026-12-16 | 1a877d5 (tested) | [Summary](quick/261216-hc8-trial-one-h264-mp4-through-the-existing-/261216-hc8-SUMMARY.md) |
| 261216-hlo | Standalone L2Core CLI and HTTP status example | 2026-12-16 | 73223fe | [Summary](quick/261216-hlo-standalone-l2core-cli-for-http-status/261216-hlo-SUMMARY.md) |
| 261216-hqa | Explicit CLI input operations and dry run | 2026-12-16 | 0862512 | [Summary](quick/261216-hqa-bind-cli-ir-to-explicit-host-operations/261216-hqa-SUMMARY.md) |
| 261216-hvf | Sensor plan verification, local reporting and 25 cases | 2026-12-16 | 69853ed | [Summary](quick/261216-hvf-verify-and-execute-sensor-report-plans/261216-hvf-SUMMARY.md) |
| 261216-ic8 | Isolated Docker sensor worker, host broker and probes | 2026-12-16 | 325b942 | [Summary](quick/261216-ic8-isolate-loom-sensor-ir-in-docker-with-ho/261216-ic8-SUMMARY.md) |
| 261216-iju | Offline Codex CLI in front of the isolated Loom worker | 2026-12-16 | 1adc54f | [Summary](quick/261216-iju-run-codex-cli-inside-a-network-isolated-/261216-iju-SUMMARY.md) |
| 261216-oty | Standalone MCP order gateway and 26 cases on Parquet and Lance | 2026-12-16 | 33d8bcc | [Summary](quick/261216-oty-build-standalone-loom-mcp-server-and-run/261216-oty-SUMMARY.md) |
| 261216-p6y | Live Codex MCP trial with synthetic orders and five recorded scenarios | 2026-12-16 | a3af6c5 | [Summary](quick/261216-p6y-trial-native-codex-cli-against-loom-mcp-/261216-p6y-SUMMARY.md) |
| 261216-ri5 | Optional DuckDB backend and one HTTP order status over MCP | 2026-12-16 | 971d214 | [Summary](quick/261216-ri5-decouple-mcp-core-and-test-a-read-only-h/261216-ri5-SUMMARY.md) |
| 261216-sx6 | Live MCP operation registry, scoped provider tokens and in-flight revocation | 2026-12-16 | 068ba55 | [Summary](quick/261216-sx6-register-read-only-http-operations-at-ru/261216-sx6-SUMMARY.md) |
| 261216-tpf | Bounded exploration and replay of 20 MCP revocation schedules | 2026-12-16 | cbb5697 | [Summary](quick/261216-tpf-explore-deterministic-mcp-revocation/261216-tpf-SUMMARY.md) |
| 261216-ty1 | Verified vector UDFs in DuckDB and native baselines | 2026-12-16 | ebad88a | [Summary](quick/261216-ty1-duckdb-verified-vector-udf-mvp/261216-ty1-SUMMARY.md) |
| 261216-uln | Fused LLVM scalar UDFs and cached DuckDB performance | 2026-12-16 | 058f348 | [Summary](quick/261216-uln-jit-fused-duckdb-scalar-udf-benchmark/261216-uln-SUMMARY.md) |
| 261216-v41 | DuckDB SQL service with loopback HTTP and pinned UDF plans | 2026-12-16 | 056c0e5 | [Summary](quick/261216-v41-duckdb-sql-register-serve-services-stop-/261216-v41-SUMMARY.md) |
| 261216-vmx | Direct Substrait scalar UDFs and LLVM clip comparison | 2026-12-16 | 25bc10d | [Summary](quick/261216-vmx-direct-substrait-clip-udf-llvm-jit-and-n/261216-vmx-SUMMARY.md) |
| 261216-w74 | SafeTensors via Substrait extension tables and LIX1 in DuckDB | 2026-12-16 | 26b9c16 | [Summary](quick/261216-w74-substrait-extensiontable-safetensors-duc/261216-w74-SUMMARY.md) |
| 261216-wnx | FooZip and alternate decode programs on a frozen DuckDB JIT extension | 2026-12-16 | d3485dc | [Summary](quick/261216-wnx-foozip-substrait-decode-ir-jit-on-frozen/261216-wnx-SUMMARY.md) |
| 261216-vxi | Substrait-only scalar functions | 2026-12-16 | bf25be7 | [Summary](quick/261216-vxi-use-only-substrait-for-scalar-udfs-and-r/261216-vxi-SUMMARY.md) |
| 261216-wy6 | Typed physical plans, file bindings, verification and DuckDB | 2026-12-17 | 17a726d, e8f30fe | [Summary](quick/261216-wy6-unify-loom-public-wire-formats-on-substr/261216-wy6-SUMMARY.md) |
| 261217-09b | Original logo refinement and short bilingual READMEs | 2026-12-17 | 68ed8d1, 02c91a3 | [Summary](quick/261217-09b-redesign-loom-logo-and-streamline-biling/261217-09b-SUMMARY.md) |
| 261217-0e2 | Remove obsolete code and docs, simplify Rust package and fixture layout | 2026-12-17 | 1704cc7, 6266369, aefe3b0, 07665d4, 7c4b7ae, 13e442f | [Summary](quick/261217-0e2-clean-obsolete-loom-docs-and-code-and-re/261217-0e2-SUMMARY.md) |
| 261217-10h | Remove Docker isolation tests and execute read-only Substrait query plans | 2026-12-17 | 5d2d6ee, 16d66bb, ddae976, 4906567 | [Summary](quick/261217-10h-remove-docker-isolation-tests-and-suppor/261217-10h-SUMMARY.md) |
| 261217-1lc | Validate all 26 relation forms and separate capabilities from grants | 2026-12-17 | bd385d6, e598df1, e76021b | [Summary](quick/261217-1lc-validate-all-substrait-relation-forms-an/261217-1lc-SUMMARY.md) |
| 261217-b0w | Compile restricted DuckDB SELECTs to Substrait and run inline | 2026-12-17 | 9f3585d, 98118c0, 7c9aaf0, 4b665f0, e5d8a4d | [Summary](quick/261217-b0w-compile-duckdb-select-statements-into-su/261217-b0w-SUMMARY.md) |
| 261217-bcp | Isolate DuckDB SQL and audit ordinary bound queries | 2026-12-17 | 4560688, dae4691, 4bb4621, 3522a01 | [Summary](quick/261217-bcp-isolate-duckdb-sql-under-the-extension-a/261217-bcp-SUMMARY.md) |
| 261217-bsa | Expand DuckDB audit coverage for dates, decimals and joins | 2026-12-17 | b29ac36, b453c6a, c105180 | [Summary](quick/261217-bsa-expand-duckdb-audit-date-decimal-and-joi/261217-bsa-SUMMARY.md) |
| 261217-c7a | Add a lazy pandas frontend and replay SQL and pandas plans | 2026-12-17 | 534f1c6, d8d211c, 908944e | [Summary](quick/261217-c7a-add-a-lazy-pandas-ext-frontend-with-veri/261217-c7a-SUMMARY.md) |
| 261217-cmv | Verify all 22 DuckDB TPC-H queries with exact numeric results | 2026-12-17 | 1547b93, 115486d | [Summary](quick/261217-cmv-verify-remaining-duckdb-tpc-h-decimal-mu/261217-cmv-SUMMARY.md) |
| 261217-cyo | Unify bound SQL, enforce current grants and fix Linux DuckDB linking | 2026-12-17 | 4c1c6a1, 42d9710, 6c9e192, 9f1354c | [Summary](quick/261217-cyo-unify-duckdb-bound-sql-plans-enforce-rev/261217-cyo-SUMMARY.md) |
| 261217-dnj | Compile trusted recursive decoder SQL with native DuckDB fallback | 2026-12-17 | 87676ef, 073c6b9, 2e4599a | [Summary](quick/261217-dnj-try-duckdb-sql-recursive-foozip-decoding/261217-dnj-SUMMARY.md) |
| 261217-dwn | Decode MiniLM using trusted DuckDB SQL fallback and verify all tensors against the SDK | 2026-12-17 | 22803e2 | [Summary](quick/261217-dwn-parse-safetensors-in-duckdb-with-loom-de/261217-dwn-SUMMARY.md) |
| 261217-e0v | Read MP4 packets in DuckDB SQL and check packet and frame hashes | 2026-12-17 | 42654fc | [Summary](quick/261217-e0v-parse-h264-mp4-packets-via-duckdb-loom-d/261217-e0v-SUMMARY.md) |
| 261217-e52 | Run a bounded SQL subset through verified Substrait without DuckDB | 2026-12-17 | 4208862, e987673 | [Summary](quick/261217-e52-run-trino-style-sql-as-verified-substrai/261217-e52-SUMMARY.md) |
| 261217-ejr | Extend standalone SQL with reports, resource bounds and LLVM execution | 2026-12-17 | aa4bb51, 55e67d1, 9e3e80e, af1f7b0 | [Summary](quick/261217-ejr-extend-standalone-sql-grouping-joins-rec/261217-ejr-SUMMARY.md) |
| 261217-f2t | Distribute verified SQL programs to a parser-free ARM64 Linux runtime | 2026-12-17 | c862b5a, d29f1dd, 88f6717 | [Summary](quick/261217-f2t-distribute-verified-sql-programs-to-pars/261217-f2t-SUMMARY.md) |
| 261217-fhu | Separate plan validation and enforce per-run grants across three executors | 2026-12-17 | d93cf1b, f64fc35, a5e3f32 | [Summary](quick/261217-fhu-separate-verified-plans-from-duckdb-lowe/261217-fhu-SUMMARY.md) |
| 261217-gh4 | Add a portable conformance suite, host grants, fallibility checks and Kaitai schemas | 2026-12-17 | 29a5eb6, 9ae5675, 0a9a858 | [Summary](quick/261217-gh4-portable-conformance-capabilities-fallib/261217-gh4-SUMMARY.md) |
| 261217-gy9 | Compile SQL with Kaitai schemas and verify nested records on ARM64 Linux | 2026-12-17 | 1984a2b, 9976a79, ef56299 | [Summary](quick/261217-gy9-compose-portable-sql-with-verified-kaita/261217-gy9-SUMMARY.md) |
| 261217-hx3 | Prepare typed decoders, unify EOF reads and check backend support before input I/O | 2026-12-17 | 98101ea, 99b01d7 | [Summary](quick/261217-hx3-unify-portable-decoder-semantics-prepare/261217-hx3-SUMMARY.md) |
| 261217-i8r | Execute fixed records on LLVM and native DuckDB vectors | 2026-12-17 | 7012eb0, a4d29ef, 3d700f6 | [Summary](quick/261217-i8r-implement-fixed-record-llvm-jit-and-nati/261217-i8r-SUMMARY.md) |
| 261217-ilf | Test 20 upstream Kaitai schemas and stream variable records on LLVM and the interpreter | 2026-12-17 | 3e2fb09, e2c49cb, 78bfeed | [Summary](quick/261217-ilf-test-twenty-kaitai-formats-jit-variable-/261217-ilf-SUMMARY.md) |
| 261220-skp | Plan L2S1 JIT P0 coverage, types, records and streaming | 2026-12-20 | 1f9aae0 | [Summary](quick/261220-skp-plan-l2s1-jit-p0-coverage-types-records-/261220-skp-SUMMARY.md) |
| 261220-ww5 | Stream complex L2S1 aggregates, extend Kaitai, share process JIT kernels and distribute plans to a standalone runtime or loopback worker | 2026-12-21 | f22bd7b, 5e28780, c9960ae, 45db125, 3e6eca7, d83aa8e, 4d500a5 | [Summary](quick/261220-ww5-l2s1-streaming-and-distributed-compute/261220-ww5-SUMMARY.md) |
| 261221-0d6 | Execute L2S1 directly in Python and DuckDB with Arrow C Data and test parity with the CLI | 2026-12-21 | 33b53c0, 37fdcd6, 19f01d9, 6d01961, b381b74, d99b765 | [Summary](quick/261221-0d6-arrow-hosts-python-and-duckdb/261221-0d6-SUMMARY.md) |
| 261221-aob | Converge host policy, JIT dependencies, DuckDB rendering and stream publication | 2026-12-21 | 6081da1, 46e86e3, 6f24912, d62e7b1, 79039c8, 7a5aa75, 6df4107 | [Summary](quick/261221-aob-converge-l2s1-policies-hosts-and-runtime/261221-aob-SUMMARY.md) |
| 261221-bgr | Separate compiler, runtime and adapters and gate workspace dependencies | 2026-12-21 | 1474060, 916dbc3, 6152159, bedd8ae, e3050d4, dbefee3, 90f71a8a | [Summary](quick/261221-bgr-separate-loom-compiler-runtime-hosts-and/261221-bgr-SUMMARY.md) |
| 261221-cwu | Enforce specialized execution policy and move packed NamedTable binding into the runtime | 2026-12-21 | 89bef1a, 0146564 | [Summary](quick/261221-cwu-unify-specialized-execution-policy-and-n/261221-cwu-SUMMARY.md) |
| 261221-d9h | Run verified file-bound scans in the standalone runtime and discover sibling plans | 2026-12-21 | 24c6006, f75af34 | [Summary](quick/261221-d9h-run-file-bound-decode-plans-and-discover/261221-d9h-SUMMARY.md) |
| 261221-dnl | Demonstrate SQL-defined DuckDB scalar functions with the existing L2S1 JIT | 2026-12-21 | c5bcdc2, fa84b9b | [Summary](quick/261221-dnl-duckdb-create-function-using-loom-scalar/261221-dnl-SUMMARY.md) |
| 261221-dut | Extend numeric SQL functions and check a Qwen3.5 projection | 2026-12-21 | 99bc02e, 22d2343 | [Summary](quick/261221-dut-multi-argument-numeric-loom-udfs-for-duc/261221-dut-SUMMARY.md) |
| 261221-e58 | Generate text using DuckDB and Loom SQL with Qwen3.5-0.8B | 2026-12-21 | 486876d, 584ff2f | [Summary](quick/261221-e58-full-text-generation-demo-for-qwen3-5-0-/261221-e58-SUMMARY.md) |
| 261221-ed2 | Run Qwen3.5 matrix projections and attention on verified LLVM kernels | 2026-12-21 | a24e026, cadfc07, 8c62714 | [Summary](quick/261221-ed2-verified-l2s1-matrix-and-attention-jit-f/261221-ed2-SUMMARY.md) |
| 261221-ivj | Publish four-way aggregate benchmark | 2026-12-21 | 2e4dd9c, dfb0766, a3e3c17 | [Summary](quick/261221-ivj-publish-four-way-aggregate-policy-compar/261221-ivj-SUMMARY.md) |
| 261221-gxb | Authorize fixed record aggregates before input | 2026-12-21 | 795e337, 7548ef9, cad46c9, 13b8eb2 | [Summary](quick/261221-gxb-semantic-verification-for-trusted-record/261221-gxb-SUMMARY.md) |
| 261221-gpz | Compare record computation and verification | 2026-12-21 | 49aa7ff, 3758b65, c6428f5 | [Summary](quick/261221-gpz-compare-native-wasm-and-loom-decode-aggr/261221-gpz-SUMMARY.md) |
| 261221-g7t | Authorize registered MCP order reads with SQL | 2026-12-21 | 6f684e3, caf2b03, 9d8bbed, af7661b | [Summary](quick/261221-g7t-loom-sql-policy-engine-for-mcp-orders/261221-g7t-SUMMARY.md) |
| 261221-fyr | Simulate a kernel in SQL | 2026-12-21 | d854892, 4e38763, 1b450f0 | [Summary](quick/261221-fyr-sql-os-demo-on-unchanged-transition-runt/261221-fyr-SUMMARY.md) |
| 261221-foa | Run Qwen and TCP via the CLI | 2026-12-21 | aa8e998, 412de22, cfe2f00 | [Summary](quick/261221-foa-standalone-qwen-and-binary-tcp-via-loom-/261221-foa-SUMMARY.md) |
| 261221-fas | Execute bounded state transitions with action grants | 2026-12-21 | 0323104, f4f6076, 33a9bfc, c50b2ef | [Summary](quick/261221-fas-verified-state-transitions-and-bounded-a/261221-fas-SUMMARY.md) |
| 261221-f5i | Run live TCP protocol rules through Loom SQL | 2026-12-21 | 4ae7e37, c929417 | [Summary](quick/261221-f5i-run-live-tcp-decisions-through-loom-jit/261221-f5i-SUMMARY.md) |
| 261221-ezi | Connect a Python client to the DuckDB SQL loopback server | 2026-12-21 | 98726a3 | [Summary](quick/261221-ezi-loopback-python-client-for-duckdb-loom-t/261221-ezi-SUMMARY.md) |
| 261221-exk | Replay offline TCP with DuckDB and Loom JIT | 2026-12-21 | ab3e6fc | [Summary](quick/261221-exk-complete-offline-duckdb-loom-tcp-replay-/261221-exk-SUMMARY.md) |
| 261221-epg | Verify SIMD FP64, FP32 and BF16 matrix projections | 2026-12-21 | 13d845d, 36b4932 | [Summary](quick/261221-epg-llvm-simd-matvec-fp32-and-bf16-proof-in-/261221-epg-SUMMARY.md) |
| 261226-sc2 | Ship a portable reader with a repeatable dataset handoff | 2026-12-27 | 55749733 | [Summary](quick/261226-sc2-ship-self-decoding-datasets-for-standalo/261226-sc2-SUMMARY.md) |
