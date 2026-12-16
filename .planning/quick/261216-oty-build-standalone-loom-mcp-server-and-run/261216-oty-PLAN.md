# Standalone Loom MCP server

1. Expose loom.capabilities, loom.verify and loom.execute over local stdio. Accept a closed order aggregation IR. The host binds the file, controls release and keeps the execution policy out of client inputs. Revalidate every execution before invoking DuckDB loom_scan on a verified Loom sidecar. No Docker.
2. Exercise the server over MCP using an independent client with real Parquet and Lance files. Check totals and regional amounts, reject raw identifiers, external uploads and expressions, and check runtime denials. Record reproducible setup, results and limitations.
