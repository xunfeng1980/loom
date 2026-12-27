# A second delivery to a frozen reader

An engineer has already sent the [SINTEF recording](../README.md) and an
approved reader. A colleague asks for the instrument steps that produced
three readings. The analyst also has older files from a previous machine.
Both tasks can be tested without updating the reader.

## Producer

Start in the repository root. The developer CLI builds four plans from the
sources here. Python 3 only creates **synthetic** test files and drives the
CLI. The optional reader check runs the example on the producer's computer.

```sh
cargo build --release --locked -p loom-runner -p loom-cli --features jit
python3 examples/neware/update/make_demo.py target/release/loom update-kit \
    --reader target/release/loom-runtime
```

## Recipient

Use the previously built `loom-runtime`. The commands consume the new plans,
the example files, and optionally the package you retained in the first
experiment. Use fresh output directories.

```sh
reader=target/release/loom-runtime
"$reader" export update-kit/first-22.loom.tar -o first22
"$reader" export update-kit/first-22.loom.tar --input update-kit/next-23.nda -o later23
"$reader" export update-kit/nda8.substrait --input update-kit/finished-8.nda -o valid8
"$reader" export update-kit/incomplete8.substrait --input update-kit/incomplete-8.nda -o why
```

The first two tables have the same three columns. Version 22 yields two
measurements. Version 23 yields 3.4999, 3.5000 and 3.5001 V. Only the last
reading is strictly above 3.5 V. The finished version 8 sample yields two
records. The diagnostic on the incomplete file yields just
`INCOMPLETE,2,3,12,59`. The next record header is present but only 12 of
59 bytes are available. It produces no measurement values.

The measurement rule must reject that same file. Expect a nonzero exit
code and only a report in `refused8`.

```sh
"$reader" export update-kit/nda8.substrait --input update-kit/incomplete-8.nda -o refused8
```

To get the previously unreported steps, reuse the **public** SINTEF package
from the [producer walkthrough](../README.md#reproduce-a-published-result).

```sh
"$reader" export update-kit/steps-3.8.substrait --data-from sintef.loom.tar -o steps
```

| Record | Step | Type |
| ---: | ---: | --- |
| 2107 | 2 | CC_Chg |
| 13475 | 5 | CC_DChg |
| 13476 | 5 | CC_DChg |

## What each definition checks

- [steps](steps.ksy) accepts four observed step codes in 130/19 records.
  The [query](steps-3.8.sql) reads the one-based cycle and instrument step
  number. The display name is a mapping for these captures. Validate
  unfamiliar modes against an independent report.
- [points86](points86.ksy) projects positive-range, single-section
  records from examples of versions 22, 23, 26 and 29. It validates directory
  lengths, the optional metadata extension, accepted slot tags and index
  bounds. The [query](points86.sql) excludes status slots. The observed
  222,330-row version 26 sample requires a separate step grant such as
  `--max-steps 33554432`. Review before increasing the grant for that file.
- [nda8](nda8.ksy) accepts one opening marker, sequential records and one
  closing marker. [incomplete8](incomplete8.ksy) is a separate diagnostic
  for an unclosed version 8 stream with 5 to 58 trailing bytes, measurement
  tag and matching next ID. It does not recover partial data or determine
  why the input ended there.

The 86-byte rule does **not** check consecutive IDs across status slots.
For full tables verify record IDs against row positions and compare the
count with a trusted reference. An unmatched expected count, duplicate or
gap calls for inspection. A contiguous prefix alone cannot certify a
complete capture. This example check works on a trusted local export.

```sql
-- DuckDB. Expect max_id = n, n > 0 and bad = 0. Compare n separately.
SELECT count(*) AS n, max(record_index) AS max_id,
       count(*) FILTER (WHERE record_index IS DISTINCT FROM ord) AS bad
FROM read_csv('later23/0001.csv') WITH ORDINALITY AS t(record_index, volts, amps, ord);
```

Scale factors are binary64 approximations. For a strict cutoff near a
representable tick, compare the integer field before conversion, e.g.
`voltage_raw > 38000` for 3.8 V on the 86-byte layout. Do not reuse
the scale or time convention from one device for a different layout.
Only the described projections have been tested.

Field references come from fastnda's [version 8](https://github.com/EmpaEconversion/fastnda/blob/ba63191c80e9fab1698ce5551661ed0bdb7273d4/fastnda/nda.py#L345),
[86-byte](https://github.com/EmpaEconversion/fastnda/blob/ba63191c80e9fab1698ce5551661ed0bdb7273d4/fastnda/nda.py#L551)
and [BTS9](https://github.com/EmpaEconversion/fastnda/blob/ba63191c80e9fab1698ce5551661ed0bdb7273d4/fastnda/nda.py#L936)
definitions and [range conversion](https://github.com/EmpaEconversion/fastnda/blob/ba63191c80e9fab1698ce5551661ed0bdb7273d4/fastnda/utils.py#L98).
The original test captures and reference tables are in the
[upstream test directory](https://github.com/EmpaEconversion/fastnda/tree/ba63191c80e9fab1698ce5551661ed0bdb7273d4/tests/test_data).
No external recordings are bundled here.
