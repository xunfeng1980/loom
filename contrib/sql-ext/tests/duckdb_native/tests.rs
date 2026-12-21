use super::*;
use anyhow::bail;

const COUNT: &str = "SELECT COUNT(*) FROM loom_input()";

fn enabled() -> bool {
    std::env::var_os("DUCKDB_LIBRARY").is_some()
}

#[test]
fn mixed_vectors_are_sequential_and_trimmed() -> Result<()> {
    if !enabled() {
        return Ok(());
    }
    let size = vector_size()?;
    let n = size * 2 + 1;
    let mut visits = Vec::new();
    let answer = execute(
        "SELECT COUNT(*), CAST(SUM(c0) AS BIGINT), MAX(c1), AVG(c0) FROM loom_input()",
        &[false, true],
        n,
        &[false, false, false, true],
        |start, vectors| {
            let [Vector::I32(a), Vector::I64(b)] = vectors else {
                bail!("incorrect input types")
            };
            ensure!(a.len() == b.len());
            visits.push((start, a.len()));
            for (i, (a, b)) in a.iter_mut().zip(b.iter_mut()).enumerate() {
                *a = (start + i) as i32;
                *b = i64::MIN + i64::from(*a);
            }
            Ok(())
        },
    )?;
    assert_eq!(visits, [(0, size), (size, size), (size * 2, 1)]);
    assert_eq!(
        answer,
        [vec![
            Cell::Int(n as i64),
            Cell::Int((n * size) as i64),
            Cell::Int(i64::MIN + n as i64 - 1),
            Cell::double(size as f64)?,
        ]]
    );
    Ok(())
}

#[test]
fn empty_input_preserves_aggregate_nulls() -> Result<()> {
    if !enabled() {
        return Ok(());
    }
    let answer = execute(
        "SELECT COUNT(*), CAST(MIN(c0) AS BIGINT), AVG(c0) FROM loom_input()",
        &[false],
        0,
        &[false, false, true],
        |_, _| bail!("unexpected fill"),
    )?;
    assert_eq!(answer, [vec![Cell::Int(0), Cell::Null, Cell::Null]]);
    Ok(())
}

#[test]
fn late_decoder_failure_and_unwind_stay_inside_the_boundary() -> Result<()> {
    if !enabled() {
        return Ok(());
    }
    let size = vector_size()?;
    let error = execute(COUNT, &[false], size + 1, &[false], |offset, _| {
        ensure!(offset == 0, "last field out of range");
        Ok(())
    })
    .unwrap_err();
    assert_eq!(error.to_string(), "last field out of range");
    let error = execute(COUNT, &[true], 1, &[false], |_, _| panic!("decoder panic")).unwrap_err();
    assert!(error.to_string().contains("panic"));
    let ok = execute(COUNT, &[true], size, &[false], |_, _| Ok(()))?;
    assert_eq!(ok, [vec![Cell::Int(size as i64)]]);
    Ok(())
}

#[test]
fn result_shape_types_and_consumption_are_checked() {
    if !enabled() {
        return;
    }
    for (sql, reason) in [
        ("SELECT missing FROM loom_input()", "rejected"),
        ("SELECT 1::BIGINT", "consume all input"),
        (
            "SELECT c0::BIGINT FROM loom_input()",
            "one DuckDB aggregate",
        ),
        ("SELECT MIN(c0) FROM loom_input()", "result type"),
        (
            "SELECT COUNT(*), COUNT(*) FROM loom_input()",
            "result width",
        ),
    ] {
        let error = execute(sql, &[false], 2, &[false], |_, _| Ok(())).unwrap_err();
        assert!(error.to_string().contains(reason), "{sql} produced {error}");
    }
}

#[test]
fn database_is_private_and_external_access_is_off() -> Result<()> {
    if !enabled() {
        return Ok(());
    }
    let sql = "SELECT CAST(current_setting('enable_external_access') AS BIGINT), \
               CAST(current_setting('threads') AS BIGINT), COUNT(*) FROM loom_input()";
    let row = execute(sql, &[false], 1, &[false; 3], |_, _| Ok(()))?;
    assert_eq!(row, [vec![Cell::Int(0), Cell::Int(1), Cell::Int(1)]]);
    Ok(())
}

#[test]
fn impossible_predicates_cannot_skip_record_validation() -> Result<()> {
    if !enabled() {
        return Ok(());
    }
    let n = vector_size()? + 1;
    for predicate in ["1=2", "c0 > 30 AND c0 < 20"] {
        let sql = format!("{COUNT} WHERE {predicate}");
        let mut seen = 0;
        let answer = execute(&sql, &[false], n, &[false], |_, vectors| {
            let [Vector::I32(data)] = vectors else {
                bail!("wrong type")
            };
            seen += data.len();
            Ok(())
        })?;
        assert_eq!(seen, n);
        assert_eq!(answer, [vec![Cell::Int(0)]]);
        let error = execute(&sql, &[false], n, &[false], |offset, _| {
            ensure!(offset == 0, "invalid final record");
            Ok(())
        })
        .unwrap_err();
        assert_eq!(error.to_string(), "invalid final record");
    }
    Ok(())
}

#[cfg(all(feature = "frontend", feature = "jit"))]
#[test]
fn native_vectors_match_verified_jit_across_chunk_boundary() -> Result<()> {
    use substrait_l2core::{Backend, HostCatalog, Program, RunLimits};
    if !enabled() {
        return Ok(());
    }
    let size = vector_size()?;
    let values: Vec<i32> = (0..=size).map(|i| (i % 101) as i32 - 50).collect();
    let expected = execute(
        "SELECT COUNT(*), CAST(SUM(c0) AS BIGINT) FROM loom_input() WHERE c0 >= 7",
        &[false],
        values.len(),
        &[false, false],
        |start, vectors| {
            let [Vector::I32(batch)] = vectors else {
                bail!("expected one integer vector")
            };
            batch.copy_from_slice(&values[start..start + batch.len()]);
            Ok(())
        },
    )?;
    let input: Vec<u8> = values.into_iter().flat_map(i32::to_le_bytes).collect();
    let bytes = loom_sql::distribution::compile(
        "SELECT count(*), sum(value) FROM input_i32le WHERE value >= 7",
    )?;
    let actual = Program::load(&bytes)?.run_with_backend(
        &HostCatalog::new().with_input(input),
        Backend::Jit,
        &RunLimits::default(),
    )?;
    assert_eq!(actual.rows, expected);
    Ok(())
}
