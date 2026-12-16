-- Run in a directory containing the MiniLM checkpoint, Substrait plan and vocab.txt.
-- Vocab line 1 describes tensor row 0. DuckDB ordinality starts at 1 for both.
WITH weights AS MATERIALIZED (
    SELECT ordinality, "embeddings.word_embeddings.weight" AS vec
    FROM loom_scan('model.safetensors') WITH ORDINALITY
), tokens AS MATERIALIZED (
    SELECT ordinality, token
    FROM read_csv('vocab.txt', delim='\t', quote='', header=false,
                  auto_detect=false, columns={'token':'VARCHAR'}) WITH ORDINALITY
), query AS (
    SELECT w.ordinality, w.vec
    FROM weights w JOIN tokens USING (ordinality)
    WHERE token = 'paris'
)
SELECT w.ordinality - 1 AS token_id, t.token,
       array_cosine_similarity(w.vec, q.vec) AS similarity
FROM weights w JOIN tokens t USING (ordinality) CROSS JOIN query q
WHERE w.ordinality <> q.ordinality
ORDER BY similarity DESC, token_id
LIMIT 5;
