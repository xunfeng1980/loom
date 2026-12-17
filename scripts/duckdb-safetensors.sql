-- MiniLM example for loom_decode_sql. Set the checkpoint variable to a local file.
-- The 8-byte prefix is a little-endian unsigned integer, bounded here to 100 MB.
WITH src AS MATERIALIZED (
    SELECT content FROM read_blob(getvariable('checkpoint'))
), header AS (
    SELECT 8 + CASE WHEN loom_i32le(content, 4) = 0
                      AND loom_i32le(content, 0) BETWEEN 2 AND 100000000
                      AND loom_i32le(content, 0) <= octet_length(content) - 8
                    THEN loom_i32le(content, 0)
                    ELSE error('Invalid SafeTensors header length') END AS base,
           octet_length(content) AS file_size, content
    FROM src
), tensors AS (
    -- Offsets are relative to the payload, after the 8-byte prefix and JSON.
    -- DuckDB uses one-based inclusive slices for the header.
    SELECT key AS tensor, value->>'dtype' AS dtype, (value->'shape')::INTEGER[] AS shape,
           (value->'data_offsets')::BIGINT[] AS offsets, base, file_size
    FROM (SELECT decode(content[9:base])::JSON AS metadata, base, file_size FROM header),
         json_each(metadata)
    WHERE key <> '__metadata__'
), layout AS (
    SELECT *, CASE dtype WHEN 'F32' THEN 4 WHEN 'I64' THEN 8 END AS width,
           CASE WHEN len(shape) = 1 THEN 1 ELSE shape[1] END AS nrows,
           shape[-1] AS ncols,
           lag(offsets[2], 1, 0) OVER (ORDER BY offsets[1]) AS prev_end,
           max(offsets[2]) OVER () AS data_size,
           count(*) OVER (PARTITION BY tensor) AS copies
    FROM tensors
), checked AS MATERIALIZED (
    -- MiniLM uses nonempty vectors and matrices. Check every byte span
    -- before expanding the row numbers or projecting one tensor.
    SELECT tensor, dtype, shape, base + offsets[1] AS start_byte, nrows, ncols, width
    FROM layout
    WHERE CASE WHEN copies = 1 AND width IS NOT NULL AND len(shape) IN (1, 2)
                    AND nrows > 0 AND ncols > 0 AND len(offsets) = 2
                    AND offsets[1] = prev_end AND data_size = file_size - base
                    AND offsets[2] - offsets[1] = nrows::BIGINT * ncols * width
               THEN true ELSE error('Invalid or unsupported SafeTensors layout') END
), positions AS (
    SELECT *, unnest(range(nrows)) AS row_id FROM checked
), rows_in_file AS (
    SELECT tensor, dtype, shape, row_id, ncols,
           start_byte + row_id * ncols * width AS pos
    FROM positions
)
-- Read from the shared BLOB at zero-based offsets. The BIT cast preserves
-- the IEEE 754 pattern. For I64 combine a signed high word and unsigned low word.
SELECT tensor, dtype, shape, row_id,
       CASE WHEN dtype = 'F32' THEN list_transform(range(ncols),
           lambda j: loom_i32le(content, (pos + 4 * j)::INTEGER)::BIT::FLOAT) END AS f32,
       CASE WHEN dtype = 'I64' THEN list_transform(range(ncols),
           lambda j: loom_i32le(content, (pos + 8 * j + 4)::INTEGER)::BIGINT * 4294967296
                   + (loom_i32le(content, (pos + 8 * j)::INTEGER)::BIGINT & 4294967295)) END AS i64
FROM rows_in_file CROSS JOIN src;
