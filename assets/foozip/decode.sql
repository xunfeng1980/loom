WITH RECURSIVE
  src AS (SELECT content FROM read_blob('assets/foozip/sample.bin')),
  decoded(pos, val) AS (
      SELECT 4, loom_i32le(content, 0) FROM src
      UNION ALL
      SELECT pos + 1, val + loom_i8(content, pos)
      FROM decoded CROSS JOIN src
      WHERE pos < octet_length(content)
  )
SELECT val AS value FROM decoded ORDER BY pos;
