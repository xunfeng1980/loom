-- Gated DeltaNet. h is zero-based. Lists use DuckDB's one-based indexes.
SET VARIABLE a=mv('linear_attn.in_proj_a',var_('xn'));
SET VARIABLE b=mv('linear_attn.in_proj_b',var_('xn'));
SET VARIABLE z=mv('linear_attn.in_proj_z',var_('xn'));
SET VARIABLE dt=vector_('linear_attn.dt_bias');
SET VARIABLE alog=vector_('linear_attn.A_log');
SET VARIABLE gn=vector_('linear_attn.norm');
INSERT INTO conv_history
SELECT var_('layer'),var_('pos'),mv('linear_attn.in_proj_qkv',var_('xn'));
DELETE FROM conv_history WHERE l=var_('layer') AND t<=var_('pos')-4;
-- Keep the four most recent samples in chronological order.
SET VARIABLE qkv=(
    WITH samples AS (
        SELECT i,any_value(w::DOUBLE[]) AS kernel,list(raw_vec[i+1] ORDER BY t) AS x
        FROM weights('linear_attn.conv1d') CROSS JOIN conv_history
        WHERE l=var_('layer') GROUP BY i
    )
    SELECT list(loom_conv(kernel,x) ORDER BY i) FROM samples
);

-- One JIT call per head. The result contains the new rank-one state
-- record (K, delta, cumulative log decay) and the gated output.
CREATE OR REPLACE TEMP TABLE updates AS
WITH past AS (
    SELECT h,flatten(list(frame ORDER BY t)) AS frames
    FROM delta_history WHERE l=var_('layer') GROUP BY h
)
SELECT h,loom_delta(
    list_concat(head_(var_('qkv'),h,128),head_(var_('qkv'),h+16,128),
                head_(var_('qkv'),h+32,128),head_(var_('z'),h,128),var_('gn'),
                [var_('a')[h+1],var_('b')[h+1],var_('dt')[h+1],var_('alog')[h+1]]),
    CASE WHEN var_('pos')=0 THEN repeat([0.0::DOUBLE],257) ELSE frames END
) AS result
FROM range(16) r(h) LEFT JOIN past USING(h);

INSERT INTO delta_history
SELECT var_('layer'),var_('pos'),h,result[:257] FROM updates;
SET VARIABLE context_vec=(SELECT flatten(list(result[258:] ORDER BY h)) FROM updates);
SET VARIABLE attn=mv('linear_attn.out_proj',var_('context_vec'));
