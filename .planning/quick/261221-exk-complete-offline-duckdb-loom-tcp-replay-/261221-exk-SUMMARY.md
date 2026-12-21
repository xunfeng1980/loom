# Offline TCP replay

Commit ab3e6fc adds a standalone SQL fixture and usage notes. The DuckDB CLI
reported LOOM_L2S1_JIT for tcp_u32 and tcp_next. DuckDB SQL owns the trace
and state transitions. No network access or runtime changes.

The 18-event replay passed all state, sequence, payload and wrap arithmetic
checks. Scripted loss and retries delivered Hello Loom once. Both endpoints
closed after the final ACK and simulated 2MSL expiry. Separate mutations of
the final ACK, payload and header size each failed as expected.
