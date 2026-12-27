---
id: 261226-sc2
completed: 2026-12-27
status: locally-verified
---

# Ship a reader with data, then deliver a new question

A supplier can send the original records and an executable description in one file. The recipient can read the file with the standalone JIT runtime, run the old description on a later recording, or use a new description with the old original. The [Neware walkthrough](../../../examples/neware/README.md) shows all three operations.

## What changed

- Added a constrained USTAR profile with exactly three regular members. The data and Substrait bytes can be recovered using ordinary tools. There is no automatic extraction or installation. The host grants inputs and sets execution limits for every run.
- Added packaging, inspection, local CSV export, rejection reporting and replacement inputs or plans to the runner. A failed recording does not yield a partial CSV. A successful empty selection has a header and a distinct status. The original record bytes stay in the archive.
- Added the dataset path to the C ABI, DuckDB and pandas. The native Python path works without DuckDB. The Apple Silicon build script checks native library dependencies. The macOS reader can use an existing recording with a newly delivered plan.
- Exercised the shipped readers with new layouts and SQL questions after freezing their binaries. Kept the instrument layout, code mappings and units in [the examples](../../../examples/neware/update/README.md). Added checks for finite casts, analysis of cast failure, step accounting, resource limits and packaging.

## Why this scope

[The AnyBlox paper on self-describing data](https://www.vldb.org/pvldb/vol18/p4017-gienieczko.pdf) motivated the handoff. Loom uses its own archive profile and a Substrait read extension. An AnyBlox reader cannot open this profile directly. Public examples of customer questions often include an existing output to reconcile. The useful experiment was to retrieve fields omitted from the original export without asking the customer to send back the recording or to install a new decoder.

For a one-time conversion, a maintained native importer is a strong baseline. For an existing full-precision table, a direct SQL query usually suffices. A supplier that can simply send the three rows can do so more cheaply. An opportunity remains when the customer keeps the original and the supplier can change the decoding or the question using operations already supported in the reader.

## Boundaries

A digest checks integrity. Sender identity, correct implementation of the measurement conversion, authorization to receive the raw bytes, and evidence of capture completeness are separate concerns. Distributing the full package discloses the full original. The trial covers selected layouts only. The readers buffer these recording exports. Existing streaming aggregates have different memory behavior.

See [local verification](261226-sc2-VERIFICATION.md) for commit `55749733`. The remaining product test is a second handoff using someone else's file and actual support workflow. No live customer trial, payment or market-share estimate is implied.
