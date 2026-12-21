LOAD 'target/udf-jit/loom.duckdb_extension';
SET threads=4;
SET memory_limit='3GB';
SET preserve_insertion_order=false;

CREATE FUNCTION rms_scale(x DOUBLE, inv DOUBLE, gamma DOUBLE)
AS x * inv * (1.0 + gamma) USING LOOM;
CREATE FUNCTION product2(x DOUBLE, y DOUBLE) AS x*y USING LOOM;
CREATE FUNCTION residual(x DOUBLE, y DOUBLE) AS x+y USING LOOM;
CREATE FUNCTION innovation(v DOUBLE, prediction DOUBLE, beta DOUBLE)
AS (v-prediction)*beta USING LOOM;
CREATE FUNCTION gated(x DOUBLE, gate DOUBLE, sig DOUBLE)
AS x*gate*sig USING LOOM;
CREATE FUNCTION rotate_pair(x DOUBLE, y DOUBLE, c DOUBLE, s DOUBLE)
AS x*c+y*s USING LOOM;

CREATE MACRO var_(key_) AS getvariable(key_);
CREATE MACRO weights(n) AS TABLE
    FROM read_parquet('target/qwen35/layers.' || var_('layer') || '.' || n || '.parquet');
CREATE MACRO vector_(n) AS (SELECT w::DOUBLE[] FROM weights(n));
CREATE MACRO mv(n, vec_) AS (
    SELECT list(list_inner_product(w::DOUBLE[], vec_) ORDER BY i) FROM weights(n)
);
CREATE MACRO sigmoid_(x) AS (1.0/(1.0+exp(-x)));
CREATE MACRO inv_rms(vec_) AS (1.0/sqrt(list_inner_product(vec_,vec_)/len(vec_)+1e-6));
CREATE MACRO norm_(vec_,gamma_) AS
    list_transform(vec_,lambda x_,j_: rms_scale(x_,inv_rms(vec_),gamma_[j_]));
CREATE MACRO add_(left_,right_) AS
    list_transform(left_,lambda x_,j_: residual(x_, right_[j_]));
CREATE MACRO head_(vec_,h_,size_) AS vec_[(h_)*size_+1:(h_+1)*size_];

CREATE TEMP TABLE conv_history(l INTEGER,t INTEGER, raw_vec DOUBLE[]);
CREATE TEMP TABLE delta_history(l INTEGER,t INTEGER,h INTEGER,k DOUBLE[],d DOUBLE[],log_decay DOUBLE);
CREATE TEMP TABLE kv_history(l INTEGER,t INTEGER,h INTEGER,k DOUBLE[],v DOUBLE[]);
CREATE TEMP TABLE generated(t INTEGER, id INTEGER, logit DOUBLE);
CREATE TEMP VIEW embedding AS FROM 'target/qwen35/embed_tokens.parquet';
CREATE TEMP VIEW vocab AS FROM 'target/qwen35/vocab.parquet';
SET VARIABLE layer=0;
SET VARIABLE pos=0;
