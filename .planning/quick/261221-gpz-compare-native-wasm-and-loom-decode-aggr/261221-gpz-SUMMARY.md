# Native, Wasm and Loom comparison

- 49aa7ff adds native and Wasm hosts around the same C loop.
- 3758b65 adds SQL, the record schema, the in-process Loom example and the differential driver.
- c6428f5 records the [observed timings and policy probes](../../../docs/compute-comparison.md).

Smoke and full trials passed on Apple M1. All three computed [547297, 46525941] on the 8 MiB fixture. The 186 warm samples per host gave median latencies of 0.280 ms native, 0.491 ms Wasm and 0.995 ms Loom. The full local JSON is in target/compute-comparison.json. Rust formatting, example Clippy and Ruff passed.

The sensitive sum and changed threshold shared the baseline permission requirements. A separate column grant refused every anonymous layout. These measurements use synthetic local inputs and trusted builds. Production code and policy are unchanged.
