# A new file format through Loom

1. Check that the pinned DuckDB CLI cannot scan a SafeTensors file. Save the existing extension checksum.
2. Produce an external sidecar for a local tensor file, including selecting a weight matrix from a checkpoint. Keep the consumer unchanged.
3. Query the original file in DuckDB. Compare all projected values and a vector query against the reference SDK. Check failures and document reproducible commands.
