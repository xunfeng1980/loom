# Unify specialized execution and named record binding

1. Authorize scalar and input-pinned decode programs through HostPolicy and charge RunLimits before execution. Preserve the public DuckDB calls and use explicit host profiles.
2. Move the packed NamedTable scalar mapping from C ABI code to the runtime. Keep the public error classes and exact name binding.
3. Test denials, resource boundaries, late failures, reuse and host compatibility. Record the resulting architecture and limits. No push.
