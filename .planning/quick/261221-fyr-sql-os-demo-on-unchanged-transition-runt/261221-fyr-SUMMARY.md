# SQL OS on the existing transition runtime

- d854892 adds six SQL projections, a 5,958-byte plan, a 25-event trace in two encodings and an optional binary adapter.
- 4e38763 checks the plan against a separate set-based model, compares shipped artifacts and exercises grant, framing and budget failures.
- 1b450f0 documents [standalone replay](../../../scripts/sql-os/README.md) and the host boundary.

On macOS arm64, 8 SQL OS tests and 6 TCP transition tests passed. The
finite exploration covered 1,067 reachable active states with word values
0 and −1. A separate 10-seed test generated 1,000 events. The shipped plan
matched a fresh compile byte for byte. A directory with only loom-runtime,
os.substrait and events.jsonl replayed the 25 events with PATH=/nonexistent.

The release binaries were unchanged before and after the task (SHA-256).

```text
126430705a2408979b71abcb2e01a96084cc8f6777e19af81861f5bbd19fa686  target/release/loom
6f4faef6c2678c0ff818b0f5d25abd90f1be63248aa23276b2723dd48e5e8143  target/release/loom-runtime
```

This is a user-space simulation on the generic transition interface. A trusted
host controls initial state, events, grants and limits and can see all memory.
Binary framing uses the Python adapter. JSONL replay needs only the runtime.
