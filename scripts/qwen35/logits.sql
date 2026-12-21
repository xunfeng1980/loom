-- Tied embedding matrix. Score every vocabulary entry, including padding.
SET VARIABLE final_g=(SELECT w::DOUBLE[] FROM 'target/qwen35/norm.parquet');
SET VARIABLE final_x=norm_(var_('x'),var_('final_g'));
INSERT INTO generated
WITH tiles AS (
    SELECT i,loom_matvec(w::DOUBLE[],var_('final_x')) AS logits FROM embedding
), scores AS (
    SELECT i*32+generate_subscripts(logits,1)-1 AS id,unnest(logits) AS score FROM tiles
)
SELECT var_('pos')+1,id,score FROM scores ORDER BY score DESC,id LIMIT 1;
SELECT t,id,hex(piece) AS token_bytes,logit FROM generated LEFT JOIN vocab USING(id)
WHERE t=var_('pos')+1;
