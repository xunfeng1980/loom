# DuckDB vector lowering

Implement a verified chunked output target for the existing run-end, one-bit and FSST templates. Keep the buffered path as a baseline. Test unaligned and partial output, input and output bounds, and DuckDB inline string boundaries. Measure first-use and warm SQL timings on identical real input, and compare all rows and groups.
