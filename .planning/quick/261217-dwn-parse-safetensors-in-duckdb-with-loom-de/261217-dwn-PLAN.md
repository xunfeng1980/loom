---
phase: quick-261217-dwn
plan: "01"
mode: quick
type: execute
autonomous: true
---

# SafeTensors via the DuckDB decoder SQL entry point

1. Use the existing extension and a standalone SQL query to interpret the length prefix, JSON header, offsets and numeric rows of a local MiniLM checkpoint. Inspect the actual route.
2. Compare all names, shapes and values against the independent SafeTensors SDK. Run the existing Paris token query and compare it with the verified fixed-width path.
3. Document the reproducible SQL example and its limits. Keep the engine unchanged if the existing byte primitives suffice.
