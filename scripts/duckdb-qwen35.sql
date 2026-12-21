-- Run sh scripts/fetch-qwen35-slices.sh first. Token 0 through the first
-- input RMSNorm and one projection of Qwen3.5-0.8B's linear attention.
LOAD 'target/udf-jit/loom.duckdb_extension';

CREATE FUNCTION rms_scale(x DOUBLE, inv_rms DOUBLE, gamma DOUBLE)
AS x * inv_rms * (1.0 + gamma) USING LOOM;

CREATE FUNCTION qwen_product(x DOUBLE, w DOUBLE) AS x * w USING LOOM;

-- Check the three slices before decoding their little-endian BF16 values.
CREATE TEMP TABLE slices AS
SELECT 'x' AS tensor, CASE WHEN sha256(content) =
    '662b0bc908258b0b33e7d06b60d1ca180604b865b204e4e725a87935543e6aec'
    THEN hex(content) ELSE error('wrong embedding slice') END AS h
FROM read_blob('target/qwen35/embedding0.bf16')
UNION ALL
SELECT 'gamma', CASE WHEN sha256(content) =
    '032420ad60956b0e62b5f4afbfc3a51a7148c79946f746ea4eb6b0ceb6c67e37'
    THEN hex(content) ELSE error('wrong norm slice') END
FROM read_blob('target/qwen35/norm.bf16')
UNION ALL
SELECT 'w', CASE WHEN sha256(content) =
    'e5197a79fc1daa00d06a0c04fd11a97ac3c10a6bd6460e957fd8383700d5d87b'
    THEN hex(content) ELSE error('wrong projection slice') END
FROM read_blob('target/qwen35/in_proj_a.bf16');

CREATE TEMP TABLE elements AS
WITH pieces AS (
    SELECT tensor, regexp_extract_all(h, '....') AS chunks FROM slices
), split_words AS (
    SELECT tensor, unnest(chunks) AS word, generate_subscripts(chunks,1)-1 AS pos FROM pieces
), words AS (
    SELECT tensor, pos, ('0x'||substr(word,3,2)||substr(word,1,2))::INTEGER AS bits
    FROM split_words
), fields AS (
    SELECT tensor, pos, bits >> 15 AS signbit, (bits >> 7) & 255 AS e, bits & 127 AS m
    FROM words
)
SELECT tensor, pos,
       CASE WHEN e = 255 THEN error('non-finite BF16')
            ELSE ((1-2*signbit) * (IF(e=0,0,1) + m/128.0) * pow(2,greatest(e,1)-127))::DOUBLE
       END AS v
FROM fields;

-- Use DOUBLE throughout to check the math independently of BF16 rounding.
WITH input AS (
    SELECT pos, v, 1.0/sqrt(avg(qwen_product(v,v)) OVER () + 1e-6) AS inv_rms
    FROM elements WHERE tensor='x'
), normalized AS (
    SELECT x.pos, rms_scale(x.v,x.inv_rms,g.v) AS v
    FROM input x JOIN elements g USING (pos) WHERE g.tensor='gamma'
)
SELECT w.pos // 1024 AS channel, fsum(qwen_product(x.v,w.v) ORDER BY x.pos) AS projection
FROM elements w JOIN normalized x ON x.pos = w.pos % 1024
WHERE w.tensor='w'
GROUP BY channel ORDER BY channel;
