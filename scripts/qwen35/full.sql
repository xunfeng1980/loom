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
)
SELECT h,loom_rope(vec,list_append(gamma,var_('pos')::DOUBLE)) AS vec FROM inputs;
INSERT INTO kv_history
SELECT var_('layer'),var_('pos'),h-8,vec,head_(var_('values_'),h-8,256)
FROM rotated WHERE h>=8;

SET VARIABLE context_vec=(
    WITH history AS (
        SELECT h,flatten(list(list_concat(k,v) ORDER BY t)) AS frames
        FROM kv_history WHERE l=var_('layer') GROUP BY h
    )
    SELECT flatten(list(loom_attention(
        list_concat(q.vec,head_(var_('qg'),2*q.h+1,256)),kv.frames
    ) ORDER BY q.h))
    FROM rotated q JOIN history kv ON kv.h=q.h//4 WHERE q.h<8
);
SET VARIABLE attn=mv('self_attn.o_proj',var_('context_vec'));
