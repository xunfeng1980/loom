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
SET VARIABLE qkv=(
    WITH convolution AS (
        SELECT i,sum(product2(w[4+t-var_('pos')],raw_vec[i+1])) AS v
        FROM weights('linear_attn.conv1d') CROSS JOIN conv_history
        WHERE l=var_('layer') GROUP BY i
    )
    SELECT list(product2(v,sigmoid_(v)) ORDER BY i) FROM convolution
);

-- Store each rank-one state update as (k, d, cumulative log decay).
-- For a short context the two reads, k^T S and q^T S, then need just
-- dot products with previous keys and weighted sums of previous deltas.
CREATE OR REPLACE TEMP TABLE heads AS
WITH raw AS (
    SELECT h,head_(var_('qkv'),h,128) AS q0,head_(var_('qkv'),h+16,128) AS k0,
           head_(var_('qkv'),h+32,128) AS v, sigmoid_(var_('b')[h+1]) AS beta,
           var_('a')[h+1]+var_('dt')[h+1] AS dt
    FROM range(16) r(h)
), scaled AS (
    SELECT *, 1/sqrt(list_inner_product(q0,q0)+1e-6)/sqrt(128) AS qs,
           1/sqrt(list_inner_product(k0,k0)+1e-6) AS ks FROM raw
)
SELECT h,list_transform(q0, lambda x: product2(x,qs)) AS q,
       list_transform(k0, lambda x: product2(x,ks)) AS k,v,beta,
       coalesce(prev.log_decay,0) - exp(var_('alog')[h+1]) *
         (greatest(dt,0)+ln(1+exp(-abs(dt)))) AS log_decay
FROM scaled LEFT JOIN (
    SELECT h,log_decay FROM delta_history WHERE l=var_('layer') AND t=var_('pos')-1
) prev USING(h);

CREATE OR REPLACE TEMP TABLE updates AS
WITH past AS (
    SELECT h, old.d, exp(cur.log_decay-old.log_decay) AS decay,
           list_inner_product(cur.k,old.k) AS kk, list_inner_product(cur.q,old.k) AS qk
    FROM heads cur JOIN delta_history old USING(h) WHERE old.l=var_('layer')
), expanded AS (
    SELECT h, generate_subscripts(d,1) AS j, unnest(d) AS dv, decay*kk AS pk, decay*qk AS pq
    FROM past
), memory AS (
    SELECT h,j,sum(dv*pk) AS prediction,sum(dv*pq) AS prior FROM expanded GROUP BY h,j
), current_values AS (
    SELECT h,generate_subscripts(v,1) AS j,unnest(v) AS val,beta,list_inner_product(q,k) AS self_score
    FROM heads
), changes AS (
    SELECT h,j,innovation(val,coalesce(prediction,0),beta) AS delta,
           coalesce(prior,0) AS prior,self_score FROM current_values LEFT JOIN memory USING(h,j)
)
SELECT h,j,delta,residual(prior,product2(self_score,delta)) AS y FROM changes;

INSERT INTO delta_history
SELECT var_('layer'),var_('pos'),h,k,d,log_decay
FROM heads JOIN (SELECT h,list(delta ORDER BY j) AS d FROM updates GROUP BY h) USING(h);
SET VARIABLE context_vec=(
    WITH normalized AS (
        SELECT h,j,y / sqrt(avg(y*y) OVER (PARTITION BY h)+1e-6) * var_('gn')[j] AS yn,
               var_('z')[h*128+j] AS z FROM updates
    )
    SELECT list(gated(yn,z,sigmoid_(z)) ORDER BY h,j) FROM normalized
);
SET VARIABLE attn=mv('linear_attn.out_proj',var_('context_vec'));
