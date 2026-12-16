# Explore deterministic MCP revocation

1. Build a bounded test harness for the existing order IR. Enumerate legal client and registrar event orders and response faults. Compare the model with the real stdio server and a gated local API. Record stable traces, support replay and use model-only negative controls to check the oracle.
2. Run both server builds, compare recorded traces and document the results and limits. Keep production dispatch and authorization unchanged.
