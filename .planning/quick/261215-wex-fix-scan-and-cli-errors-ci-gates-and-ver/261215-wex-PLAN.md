# Repair SQL and verification failure handling

1. Reproduce invalid sidecar counts and verifier exit status. Return errors at the SQL and CLI boundaries and retain diagnostic context.
2. Align bounded loop progress and weighted resource accounting in the IR verifier and interpreter. Exercise exact bounds, nested and empty loops, branches, runtime checks and overflow.
3. Restore executable CI checks against current workspace paths, run real DuckDB queries and record validation.
