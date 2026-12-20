#![cfg(all(feature = "frontend", feature = "duckdb"))]

use anyhow::Result;
use loom_sql::{compile, Backend, Limits};

#[test]
fn aggregate_shape_alone_does_not_prove_leaf_support() -> Result<()> {
    for literal in ["2147483648", "1.5", "TRUE", "'x'"] {
        let sql = format!("SELECT count(*) FROM (VALUES ({literal})) AS t(x)");
        let q = compile(&sql, None)?;
        let error = q.run(Backend::DuckDb, &Limits::default()).unwrap_err();
        assert!(error.to_string().contains("unsupported DuckDB"));
    }
    Ok(())
}

#[test]
fn native_reference_is_not_an_execution_target() -> Result<()> {
    let query = compile("SELECT 1", None)?;
    let error = query
        .run(Backend::DuckDbNative, &Limits::default())
        .unwrap_err();
    assert!(error.to_string().contains("backend_unavailable"));
    Ok(())
}

#[test]
fn explicit_reference_runs_only_a_supported_aggregate() -> Result<()> {
    if std::env::var_os("DUCKDB_CLI").is_none() {
        return Ok(());
    }
    let query = compile("SELECT count(*) AS n FROM (VALUES (1), (2)) AS t(x)", None)?;
    let execution = query.run(Backend::DuckDb, &Limits::default())?;
    assert_eq!(execution.backend, Backend::DuckDb);
    assert_eq!(execution.rows, [[loom_sql::Cell::Int(2)]]);
    Ok(())
}
