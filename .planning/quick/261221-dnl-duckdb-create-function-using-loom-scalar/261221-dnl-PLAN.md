# DuckDB SQL-defined scalar demo

- Recognize CREATE FUNCTION name(x BIGINT) AS expression USING LOOM inside the extension. Limit this demo to a single input and the checked scalar operators.
- Lower to the same L2S1 scalar JIT, without a file or a SQL fallback. Register only in the current DuckDB session.
- Run score, differential and rejection checks on DuckDB 1.5.3. Document scope and invocation.
