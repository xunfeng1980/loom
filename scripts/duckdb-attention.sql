-- Synthetic scaled dot-product attention for one query, two keys and scalar values.
-- The Loom functions run the dot product and weighting. DuckDB handles softmax and SUM.
CREATE FUNCTION dot4(q0 FLOAT, q1 FLOAT, q2 FLOAT, q3 FLOAT,
                     k0 FLOAT, k1 FLOAT, k2 FLOAT, k3 FLOAT)
AS q0*k0 + q1*k1 + q2*k2 + q3*k3
USING LOOM;

CREATE FUNCTION weighted_value(prob DOUBLE, v DOUBLE)
AS prob * v
USING LOOM;

WITH kv(k0,k1,k2,k3,v) AS (
    VALUES (1,0,1,0,10), (0,1,0,1,20)
), logits AS (
    SELECT dot4(1,2,3,4,k0,k1,k2,k3) / sqrt(4) AS z, v FROM kv
), weights AS (
    SELECT exp(z - max(z) OVER ()) AS w, v FROM logits
), probabilities AS (
    SELECT w / sum(w) OVER () AS p, v FROM weights
)
SELECT sum(weighted_value(p,v)) AS attention FROM probabilities;
