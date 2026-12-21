-- Eight gated query heads share two KV heads. Text positions use the
-- same index for all three RoPE axes. Rotate the first 64 of 256 channels.
SET VARIABLE qg=mv('self_attn.q_proj',var_('xn'));
SET VARIABLE keys_=mv('self_attn.k_proj',var_('xn'));
SET VARIABLE values_=mv('self_attn.v_proj',var_('xn'));
SET VARIABLE k_norm=vector_('self_attn.k_norm');
SET VARIABLE q_norm=vector_('self_attn.q_norm');
CREATE OR REPLACE TEMP TABLE rotated AS
WITH inputs AS (
    SELECT h,head_(var_('qg'),2*h,256) AS vec,var_('q_norm') AS gamma FROM range(8) r(h)
    UNION ALL
    SELECT h+8,head_(var_('keys_'),h,256),var_('k_norm') FROM range(2) r(h)
), normalized AS (
    SELECT h,vec,gamma,inv_rms(vec) AS inv FROM inputs
), channels AS (
    SELECT h,list_transform(vec,lambda x,j: rms_scale(x,inv,gamma[j])) AS u FROM normalized
), pairs AS (
    SELECT h,j,u[j] AS a,u[1+(j-1+32)%64] AS b,
           var_('pos') / pow(1e7,((j-1)%32)/32.0) AS angle
    FROM channels CROSS JOIN range(1,257) r(j)
)
SELECT h,list(CASE WHEN j<=64 THEN
           rotate_pair(a,b,cos(angle),IF(j<=32,-sin(angle),sin(angle))) ELSE a END ORDER BY j) AS vec
FROM pairs GROUP BY h;
INSERT INTO kv_history
SELECT var_('layer'),var_('pos'),h-8,vec,head_(var_('values_'),h-8,256)
FROM rotated WHERE h>=8;

SET VARIABLE context_vec=(
    WITH scores AS (
        SELECT q.h,list_inner_product(q.vec,kv.k)/16 AS score,kv.v
        FROM rotated q JOIN kv_history kv ON kv.h=q.h//4
        WHERE q.h<8 AND kv.l=var_('layer')
    ), stable AS (
        SELECT h,v,exp(score-max(score) OVER (PARTITION BY h)) AS p FROM scores
    ), expanded AS (
        SELECT h,generate_subscripts(v,1) AS j,unnest(v) AS val,p FROM stable
    ), result AS (
        SELECT h,j,sum(product2(val,p))/sum(p) AS y FROM expanded GROUP BY h,j
    )
    SELECT list(product2(y,sigmoid_(var_('qg')[h*512+256+j])) ORDER BY h,j) FROM result
);
SET VARIABLE attn=mv('self_attn.o_proj',var_('context_vec'));
