-- The host binds one VARBINARY column, source_bytes.content.
-- The first four bytes hold a little-endian INTEGER. Subsequent bytes are signed deltas.
WITH RECURSIVE decoded(pos, val) AS (
    SELECT 5, from_big_endian_32(reverse(substr(content, 1, 4)))
    FROM source_bytes
    UNION ALL
    SELECT pos + 1, val + bitwise_right_shift_arithmetic(
        from_big_endian_32(substr(content, pos, 1) || X'000000'), 24)
    FROM decoded CROSS JOIN source_bytes
    WHERE pos <= length(content)
),
scored AS (
    SELECT val * 3 + 7 AS score FROM decoded WHERE val > 103
)
SELECT sum(score) AS total FROM scored;
