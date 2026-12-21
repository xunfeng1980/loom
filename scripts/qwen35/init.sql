LOAD 'target/udf-jit/loom.duckdb_extension';
SET threads=4;
SET memory_limit='3GB';
SET preserve_insertion_order=false;

CREATE FUNCTION residual(x DOUBLE, y DOUBLE) AS x+y USING LOOM;

CREATE MACRO var_(key_) AS getvariable(key_);
CREATE MACRO weights(n) AS TABLE
    FROM read_parquet('target/qwen35/layers.' || var_('layer') || '.' || n || '.parquet');
CREATE MACRO vector_(n) AS (SELECT w::DOUBLE[] FROM weights(n));
-- Only the matrix operation changes precision. Restore the existing
-- DOUBLE list ABI for the rest of the SQL graph.
CREATE MACRO project_tile(w_, x_) AS (
    CASE coalesce(var_('matvec_mode'),'fp64')
        WHEN 'fp64' THEN loom_matvec(w_::DOUBLE[],x_::DOUBLE[])
        WHEN 'fp32' THEN loom_matvec_f32(w_::FLOAT[],x_::FLOAT[])::DOUBLE[]
        WHEN 'bf16' THEN loom_matvec_bf16(w_::FLOAT[],x_::FLOAT[])::DOUBLE[]
        ELSE error('invalid matrix precision')
    END
);
-- Each matrix tile holds up to 32 contiguous rows.
CREATE MACRO mv(n, vec_) AS (
    SELECT flatten(list(project_tile(w,vec_) ORDER BY i)) FROM weights(n||'.tiles')
);
CREATE MACRO norm_(vec_,gamma_) AS loom_rms(vec_,gamma_);
CREATE MACRO add_(left_,right_) AS
    list_transform(left_,lambda x_,j_: residual(x_, right_[j_]));
CREATE MACRO head_(vec_,h_,size_) AS vec_[(h_)*size_+1:(h_+1)*size_];

CREATE TEMP TABLE conv_history(l INTEGER,t INTEGER, raw_vec DOUBLE[]);
CREATE TEMP TABLE delta_history(l INTEGER,t INTEGER,h INTEGER,frame DOUBLE[]);
CREATE TEMP TABLE kv_history(l INTEGER,t INTEGER,h INTEGER,k DOUBLE[],v DOUBLE[]);
CREATE TEMP TABLE generated(t INTEGER, id INTEGER, logit DOUBLE);
CREATE TEMP VIEW embedding AS FROM 'target/qwen35/embed_tokens.tiles.parquet';
CREATE TEMP VIEW vocab AS FROM 'target/qwen35/vocab.parquet';
SET VARIABLE layer=0;
SET VARIABLE pos=0;
