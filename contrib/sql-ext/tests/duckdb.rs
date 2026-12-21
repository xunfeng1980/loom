#![cfg(all(feature = "frontend", feature = "duckdb"))]

#[path = "support/duckdb.rs"]
mod reference;
use anyhow::Result;
use loom_jit::{Cell, Limits};

#[test]
fn aggregate_shape_alone_does_not_prove_leaf_support() {
    for literal in ["2147483648", "1.5", "TRUE", "'x'"] {
        let sql = format!("SELECT count(*) FROM (VALUES ({literal})) AS t(x)");
        let error = reference::run(&sql, None, &Limits::default()).unwrap_err();
        assert!(error.to_string().contains("unsupported DuckDB"));
    }
}

#[test]
fn unsupported_projection_never_reaches_the_reference_engine() {
    let error = reference::run("SELECT 1", None, &Limits::default()).unwrap_err();
    assert!(error.is::<reference::Unsupported>());
}

#[test]
fn supported_aggregates_match_the_independent_reference() -> Result<()> {
    if std::env::var_os("DUCKDB_CLI").is_none() {
        return Ok(());
    }
    let cases = [
        (
            "SELECT count(*) AS n FROM (VALUES (1), (2)) AS t(x)",
            None,
            2,
        ),
        (
            include_str!("../examples/foozip.sql"),
            Some(include_bytes!("../../../assets/foozip/sample.bin").as_slice()),
            214,
        ),
    ];
    for (sql, input, expected) in cases {
        let rows = reference::run(sql, input, &Limits::default())?;
        assert_eq!(rows, [[Cell::Int(expected)]]);
        #[cfg(feature = "jit")]
        {
            use substrait_l2core::{HostCatalog, Program, RunLimits};
            let program = Program::load(&loom_sql::distribution::compile(sql)?)?;
            let mut catalog = HostCatalog::new();
            if let Some(bytes) = input {
                catalog.set_input(bytes);
            }
            assert_eq!(program.run(&catalog, &RunLimits::default())?, rows);
        }
    }
    Ok(())
}
