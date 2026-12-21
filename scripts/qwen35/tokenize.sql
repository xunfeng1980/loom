-- Plain text only. Split into words, map UTF-8 bytes to symbols, then
-- merge the leftmost highest-priority pair per word at each iteration.
WITH RECURSIVE
prompt AS (
    SELECT nfc_normalize(decode(unhex(getvariable('prompt_hex')))) AS txt
), chunks AS (
    SELECT regexp_extract_all(CASE WHEN regexp_matches(txt,'\s\s') THEN
        error('use token IDs for consecutive whitespace') ELSE txt END,
        '(?i:''s|''t|''re|''ve|''m|''ll|''d)|[^\r\n\p{L}\p{N}]?[\p{L}\p{M}]+|\p{N}| ?[^\s\p{L}\p{M}\p{N}]+[\r\n]*|\s*[\r\n]+|\s+') AS parts FROM prompt
), words AS (
    SELECT generate_subscripts(parts,1) AS segment,hex(encode(unnest(parts))) AS bytes_ FROM chunks
), rules AS MATERIALIZED (
    FROM 'target/qwen35/merges.parquet'
), bpe(segment,j,id,step) AS (
    SELECT segment,j,id,0
    FROM words CROSS JOIN LATERAL range(1,len(bytes_)+1,2) r(j)
    JOIN 'target/qwen35/vocab.parquet' ON hex(piece)=substr(bytes_,j,2) AND id<256
    UNION ALL
    (WITH pairs AS (
        SELECT *,lead(id) OVER w AS next_id,lead(j) OVER w AS next_j
        FROM bpe WINDOW w AS (PARTITION BY segment ORDER BY j)
    ), best AS (
        SELECT *,first_value(IF(priority IS NULL,NULL,j)) OVER w AS chosen,
               first_value(next_j) OVER w AS removed
        FROM pairs LEFT JOIN rules ON id=a AND next_id=b
        WINDOW w AS (PARTITION BY segment ORDER BY priority NULLS LAST,j)
    )
    SELECT segment,j,IF(j=chosen,merged,id),step+1
    FROM best WHERE chosen IS NOT NULL AND j<>removed)
), final AS (
    SELECT * FROM bpe QUALIFY step=max(step) OVER (PARTITION BY segment)
)
SELECT string_agg(id::VARCHAR,' ' ORDER BY segment,j) FROM final;
