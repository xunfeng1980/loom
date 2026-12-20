# Compatibility with 19 upstream Kaitai schemas

**Six of 19 unmodified schemas matched the official parser on their synthetic samples.**
They cover UDP datagrams, TCP segments, gzip archives, binary STL triangles,
Shapefile index records and Linux glibc utmp records. Twelve failed to
compile. The AU schema compiled and left four audio bytes unread, which
Loom rejected during JIT execution under its exact EOF rule.
[Per-format results](results.md) include the first diagnostic, input sizes,
row counts and column counts.

A **match** requires the original KSY, the entire binary input, and
agreement on every output column and row. A **projection** is a separate,
smaller KSY for selected fields. The 13 passing projections contribute
zero additional original matches. Even a projection that consumes all
input bytes can leave embedded structures opaque.

## Where the results apply

The direct matches exercise a length-delimited datagram, a counted list
of triangles with nested vectors, and fixed records repeated to EOF with
and without a file header. These are candidates for relational extraction.
The synthetic inputs include one datagram, one triangle, two null shapes
and one login. In particular the null-shape example exercises offsets
but has only zero bounding coordinates.

The TCP sample has no options, so its conditional options column is NULL
and its empty body is an empty byte string. The gzip parser reports the
compressed body as bytes. Neither parser inflates it or verifies its CRC.
The gzip sample has no extra subfields. Loom reserves nullable columns for
up to four such subfields and rejects a fifth.

The [projections](projections/) illustrate narrower uses. Each link in the
[results](results.md) opens the exact schema tested.

| Input to the projection | What the example extracts | Limits |
| --- | --- | --- |
| Entire TCP segment and PCAP capture | TCP flags and header fields, timestamped packet rows with raw bodies | The TCP sample is a SYN with no options or payload. The capture uses little-endian PCAP 2.4, microseconds and raw IP. |
| Entire PNG and WAV files | PNG dimensions, chunk lengths and bytes, PCM parameters and data | No PNG decompression or CRC verification. WAV has a 16-byte PCM format chunk immediately followed by unpadded audio. |
| DNS, gzip, ZIP, SQLite, ELF, BMP, GIF, AU and GGUF prefixes | Counts, metadata or a single ZIP local file | See the byte lengths in the report. ZIP uses zero flags and an ASCII name. ELF is 64-bit little-endian. GGUF is little-endian. |
| BSON and MessagePack | Official parsers verify a one-entry map | Loom refused both original schemas. No projections were tested. |

The first compiler failures involve positioned reads or custom streams
(DNS, ZIP, SQLite, WAV and GGUF), type parameters (PCAP and ELF),
computed endianness in Exif (PNG), an empty bitmap class (BMP), the
128-field expansion limit (GIF) and recursive types (BSON and MessagePack).
Further unsupported features can follow the first failure.
This deliberately varied set is a regression
suite. One synthetic sample per schema cannot establish compatibility
with every variant or estimate general format coverage.

## Reproduce

Use a Unix-like system with Node.js 22 or newer, npm, Python 3.9 or
newer, curl, tar and the Rust build prerequisites. Run from the repository
root. Set `LOOM` to use another frontend-enabled executable.

```sh
cargo build --locked --release -p loom-cli --features jit
npm ci --ignore-scripts --prefix conformance/kaitai
node conformance/kaitai/check.cjs --jit
```

The first run downloads a pinned tarball into
`target/program-demo/ilf-compat/`. Each run checks the SHA-256 before
extracting into a fresh temporary directory. With the dependencies
installed and the archive cached, rerun without network access.

```sh
node conformance/kaitai/check.cjs --offline --jit
```

[The harness](check.cjs) generates the [samples](samples.py), compiles
the unmodified upstream schemas and their imports with the official
JavaScript compiler, and parses each complete sample. It then invokes
`loom compile` on the original file with [explicit import grants](../../docs/kaitai.md#granting-imports-at-compilation)
from that same archive. Supported plans run directly through
`substrait-l2core` with `loom run`. The harness compares ordered names and values after
[flattening](cases.cjs) nested fields, repeating parent fields for each row and
converting byte arrays to hexadecimal. It also requires both parsers to fail
on a structural truncation of each directly matched sample, with no rows
emitted by Loom. The gzip test cuts inside the ten-byte fixed header because
removing only the last byte shortens the opaque compressed span. The other
matched samples lose their last byte. The AU test independently checks the
official parser's unread byte count and the exact JIT rejection reason.

For each projection the harness compares the corresponding fields of
the original parser with **both** the official parser generated from
the reduced KSY and Loom JIT when supported. A projection uses the exact
slice declared in [cases.cjs](cases.cjs). Generated parsers are executed
locally. Only use trusted schemas and compiler packages.

Missing dependencies, an unexpected acceptance or refusal, a changed
diagnostic, or differences in values or column order fail the test.
When a previously rejected schema compiles, add a complete row adapter
in [cases.cjs](cases.cjs), run `node conformance/kaitai/check.cjs --update`
and review the diff to [results.md](results.md).

## Real-producer samples

The independent core suite keeps four whole real-producer inputs under
[`real/files/`](real/files/), with immutable provenance, SHA-256 and license
evidence in [`real/manifest.json`](real/manifest.json). It covers UDP, binary
STL, Natural Earth SHX and fictional glibc utmp records. Frozen
[`expected/`](real/expected/) matrices are reviewed artifacts; normal checks
never regenerate them.

```sh
node conformance/kaitai/real-check.cjs --offline --suite core
```

Each case compares the original KSY through the official parser and an
independent native byte reader, then requests Loom buffered and one-byte
streaming execution. Unsupported L2S1 shapes must fail closed. Nineteen
structural truncations must fail without Loom rows. The zero-length utmp case is
recorded separately: the official parser accepts zero records while Loom rejects
it. The SHX case also exposes the upstream schema's big-endian bounding-box
declaration; the native reader validates the actual little-endian file bounds.
See [real-results.md](real-results.md) for the separate four-case results.
`--update-expected` and `--update` are explicit review-only regeneration flags.

## Incremental and LLVM checks

The same suite requests the four original matches and 13 projections one
byte at a time. Current upstream layouts do not execute through the L2S1 JIT
stream runner, so the expected result is `backend_unavailable` with no rows,
not 16 successful Loom stream matches. The TCP projection additionally
requires the total input length and must reject streaming. Successful variable
record incremental execution is covered separately by fuzz and
`scripts/stream-input.py`.

```sh
cargo build --locked --release -p loom-cli --features jit
node conformance/kaitai/check.cjs --offline --jit
```

These tests support trying sequential telemetry records and packet
or container metadata. Verify the exact schema and representative
production files before relying on a particular variant.

## Sources

- The [Kaitai format library](https://github.com/kaitai-io/kaitai_struct_formats/tree/dec30633bf27276ce2135e1bf294a1eeb9c716a7)
  is pinned at `dec30633bf27276ce2135e1bf294a1eeb9c716a7`.
  The codeload tarball SHA-256 is
  `d905b6c0b4f54e65fbb754872cd599d0565663d2fb9a528544039642c678f5c4`.
  Upstream licenses each schema separately. The 20 entry schemas
  declare CC0-1.0 except WAV (BSD-3-Clause-Attribution). Consult each
  imported file's own
  `meta.license` and notices. Upstream sources and generated parsers
  remain in the build directory during testing.
- [package-lock.json](package-lock.json) pins the official
  `kaitai-struct-compiler` and `kaitai-struct` JavaScript runtime at
  0.11.0 and `yaml` at 2.9.1. These are test-only dependencies.
- The reduced layouts and the synthetic sample generator are local
  test fixtures. The original KSY files are linked from the results.
