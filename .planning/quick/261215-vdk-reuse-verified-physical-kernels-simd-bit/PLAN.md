# Physical kernel reuse and SQL benchmark

1. Separate a closed verified template from a checked input binding. Parameterize physical addresses and loop limits, cache only machine code, and reject malformed input even after hits.
2. Lower the packed branch to SIMD with a scalar tail. Differentially test row counts and input changes.
3. Run the same DuckDB SQL over real flight records using a native reference and the four decoding paths. Count compilations, hits and validation steps, time the full scan including SQL, and retain the raw results and a reproduction command.
