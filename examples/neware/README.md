# Read a second battery test without rebuilding the reader

An engineer has a Neware NDA file and a report that expects volts, amperes
and a particular definition of elapsed time. Send the original bytes and
the agreed decoder once. The receiving computer needs a [Loom runtime](../../docs/program-distribution.md#standalone-runtime)
with JIT support. It can apply the same checks and units to later files
from the same layout.

## Offline example

Run from the repository root. The two tiny files in `assets/neware` are
synthetic structural fixtures. Each command writes to a new destination.

```sh
cargo build --release --locked -p loom-runner --features jit
reader=target/release/loom-runtime
first=assets/neware/first.loom.tar
"$reader" read "$first"
"$reader" export "$first" --input assets/neware/next.nda -o out-next
"$reader" pack "$first" --input assets/neware/next.nda -o next.loom.tar
"$reader" read next.loom.tar
```

| Input | Record width | Rows | Voltages (V) | Currents (A) |
| --- | ---: | ---: | --- | --- |
| Packaged sample | 52 | 3 | 3.5, 3.75, 4 | −1.25, 0, 0.5 |
| Next sample | 56 | 2 | 3.25, 3.5 | 0.75, −0.25 |

Check `out-next/report.json` for the selected plan and input digests. A
header-only CSV has zero result rows. A rejected input has no CSV.
Keep input paths private when sharing a report. A package includes the
**entire original file**, even if the table exposes only a few columns.
Send only the table when the recipient should see less.

## Reproduce a published result

The following optional producer experiment requires Python 3 with its
standard library and about 3.3 MB of public downloads. Only the first
Python command accesses the network. It verifies the two fixed SHA-256
digests. The reference table stays separate from the source and decoder.

```sh
cargo build --release --locked -p loom-cli --features jit
ex=examples/neware
loom=target/release/loom
python3 "$ex/compare.py" --download public-nda
"$loom" compile "$ex/measurements.sql" --schema "$ex/neware-130-19.ksy" -o measurements.substrait
"$loom" pack measurements.substrait --input public-nda/sintef.nda -o sintef.loom.tar
"$loom" export sintef.loom.tar -o recovered
python3 "$ex/compare.py" recovered/0001.csv public-nda/sintef.bdf.csv --sintef-raw public-nda/sintef.nda
```

The pinned SINTEF pair has 17,587 ordered record IDs, 52,761
exact decimal matches across elapsed seconds, volts and amperes, and
16,812 records strictly above 3.5 V. The checker rejects a changed filter
decision even within the absolute tolerance of 0.000001. It also checks
the original seconds and nanoseconds against the pinned input. This is
agreement with one publication. It does not calibrate an instrument or
validate every BDF column.

## Ask a new question about the same file

Keep `sintef.loom.tar` from the previous step. Suppose a report stores
volts to four decimal places. Which readings strictly above 3.8 V could
be displayed as 3.8000 V? Compile the question on the producer machine.
Only the new plan needs to travel.

```sh
target/release/loom compile examples/neware/review.sql \
    --schema examples/neware/neware-130-19.ksy -o review.substrait
target/release/loom-runtime export review.substrait \
    --data-from sintef.loom.tar -o rechecked
```

Expect records **2107, 13475, 13476**. The open interval excludes
ties at both ends. This example illustrates precision in a report.
It carries no equipment rating. An accurate full-precision table can also
answer this question.

Now ask which instrument steps produced those points. The first CSV
does not contain step IDs. The [second delivery](update/README.md) reads
those fields from the original file without changing the installed runtime.
It also shows how to recognize earlier record layouts with new plans.

## Choose the right clock and layout

| SQL | Kaitai description | Output |
| --- | --- | --- |
| [measurements.sql](measurements.sql) | [130 / 19](neware-130-19.ksy) | Record ID, elapsed seconds rounded through binary32 to match this publication, V, A and two raw clock parts |
| [source-time.sql](source-time.sql) | 130 / 19 | Same columns, elapsed seconds computed directly in binary64 |
| [points.sql](points.sql) | 130 / 19 or [130 / 3](neware-130-3.ksy) | Record ID, V and A only |

The 130 / 3 layout has a step clock and a timestamp. Neither is a declared
elapsed test clock here. Compile `points.sql` separately for each layout
to keep one downstream report without guessing the elapsed time.

```sh
for layout in 19 3; do
  "$loom" compile "$ex/points.sql" --schema "$ex/neware-130-$layout.ksy" -o "points-$layout.substrait"
done
"$loom" export points-19.substrait --input assets/neware/next.nda -o points-next
```

These descriptions accept a **single contiguous section**, little-endian
fields, sequential one-based record IDs, specific headers and a matching
point count in the test trailer. Layout 19 handles the observed 52- and
56-byte tags. Layout 3 handles 88-byte records with a particular metadata
mask and trailer directory. Other layouts, multi-block recordings, NDAX,
auxiliary channels and live writes are outside the example. Validate a new
instrument against a trusted table. Record IDs repeat across files.

The 300,005-row [layout 3 test file](https://github.com/Solid-Energy-Systems/NewareNDA/blob/8f98ca7230cf540dadc17cbd48cb4350a33aed27/tests/nda/mediafire/2-1-6_62%5B12500007%5D.nda)
exceeds the default 8,388,608 steps. This plan needs 28,800,600 steps. Use
`--max-steps 33554432` explicitly for that trusted input. A larger grant
does not change the other host limits. The length-dependent NDA plans use
buffered execution. Use a [streaming aggregate](../../docs/program-distribution.md)
for compatible sequential layouts.

## Sources

- [Battery Datasets for Testing Data Pipelines and Workflow Automation, 0.7.1](https://zenodo.org/records/18986774)
  by Simon Clark, Julian Tolchard, Dennis Kopljar, Christina Schmitt and Elias Barbers.
- [Canonical Dataset Examples of the Battery Data Format, 0.2.0](https://zenodo.org/records/22230066)
  by Simon Clark, Gabe Hege, Thomas Holland and Graham Kimbell. Both source
  records use [CC BY 4.0](https://creativecommons.org/licenses/by/4.0/).
  The example uses the SINTEF G20M7 pair and projects a subset of columns.
- The independently written descriptions draw on the [fastnda record layout](https://github.com/EmpaEconversion/fastnda/blob/ba63191c80e9fab1698ce5551661ed0bdb7273d4/fastnda/nda.py#L795)
  and [test metadata](https://github.com/EmpaEconversion/fastnda/blob/ba63191c80e9fab1698ce5551661ed0bdb7273d4/fastnda/nda_meta.py#L164).
  The [offline fixture generator](fixtures.py) contains no vendor recordings.
  To regenerate in a fresh directory, run `python3 examples/neware/fixtures.py target/release/loom OUTPUT_DIR`.
