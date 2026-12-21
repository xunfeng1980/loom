-- Tied embedding matrix. Score every vocabulary entry, including padding.
SET VARIABLE final_g=(SELECT w::DOUBLE[] FROM 'target/qwen35/norm.parquet');
SET VARIABLE final_x=norm_(var_('x'),var_('final_g'));
INSERT INTO generated
SELECT var_('pos')+1,i,list_inner_product(w::DOUBLE[],var_('final_x')) AS score
FROM embedding ORDER BY score DESC,i LIMIT 1;
SELECT t,id,hex(piece) AS token_bytes,logit FROM generated LEFT JOIN vocab USING(id)
WHERE t=var_('pos')+1;
