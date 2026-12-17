//! Opt-in integration suite with a real DuckDB CLI and LLVM. Every backend
//! receives the same loaded object, including when an earlier call failed.
#![cfg(all(feature = "duckdb", feature = "jit", feature = "frontend"))]
use loom_sql::{
    distribution::{compile, Program},
    Backend, Limits,
};
use prost::Message;
use serde_json::json;
use substrait_prost::{plan_rel, rel::RelType, rel_common::EmitKind, Plan};

const PLAN: &[u8] = include_bytes!("fixtures/analyze.substrait");
const DATA: &[u8] = include_bytes!("../../../assets/program-distribution/sensor.bin");
const DATA2: &[u8] = include_bytes!("../../../assets/program-distribution/sensor2.bin");
const ENGINES: [Backend; 3] = [Backend::Interpreter, Backend::Jit, Backend::DuckDb];

fn compare(p: &Program, input: Option<&[u8]>, expected: serde_json::Value) {
    let mut first = None;
    for backend in ENGINES {
        let result = p
            .run_with_backend(input, backend, &Limits::default())
            .unwrap_or_else(|e| panic!("{backend:?}: {e:#}"));
        assert_eq!(result.backend, backend);
        assert_eq!(json!(result.rows), expected, "{backend:?}");
        assert_eq!(
            first.get_or_insert_with(|| result.rows.clone()),
            &result.rows
        );
    }
}

#[test]
fn one_checked_tree_three_actual_backends() {
    let p = Program::load(PLAN).unwrap();
    compare(&p, Some(DATA), json!([[3, 20, 31, 75, 25.0]]));
    compare(&p, Some(DATA2), json!([[4, 21, 50, 132, 33.0]]));
    compare(&p, Some(&[0; 20]), json!([[0, null, null, null, null]]));
    let words: Vec<_> = [20i32, 21, 21]
        .into_iter()
        .flat_map(i32::to_le_bytes)
        .collect();
    compare(&p, Some(&words), json!([[3, 20, 21, 62, 62.0 / 3.0]]));
    let p = Program::load(
        &compile("SELECT min(value), max(value), sum(value), avg(value) FROM input_i32le").unwrap(),
    )
    .unwrap();
    let words: Vec<_> = [i32::MIN, i32::MAX]
        .into_iter()
        .flat_map(i32::to_le_bytes)
        .collect();
    compare(
        &p,
        Some(&words),
        json!([[-2147483648_i64, 2147483647, -1, -0.5]]),
    );
    let p = Program::load(
        &compile("SELECT count(*),count(x),sum(x),avg(x) FROM (VALUES (1),(NULL),(4)) AS t(x)")
            .unwrap(),
    )
    .unwrap();
    compare(&p, None, json!([[3, 2, 5, 2.5]]));
    let foo = Program::load(&compile(include_str!("../examples/foozip.sql")).unwrap()).unwrap();
    compare(
        &foo,
        Some(include_bytes!("../../../assets/foozip/sample.bin")),
        json!([[214]]),
    );
}

#[test]
fn cached_execution_never_carries_grants_or_overrides_limits() {
    let p = Program::load(PLAN).unwrap();
    let l = Limits::default();
    let foo = Program::load(&compile(include_str!("../examples/foozip.sql")).unwrap()).unwrap();
    for backend in ENGINES {
        let ok = p.run_with_backend(Some(DATA), backend, &l).unwrap();
        for (input, limits, reason) in [
            (None, l, "requires --input"),
            (Some(&DATA[..19]), l, "incomplete input row"),
            (Some(DATA), Limits { max_steps: 4, ..l }, "step budget"),
            (Some(DATA), Limits { max_cells: 4, ..l }, "cell budget"),
            (Some(DATA), Limits { max_bytes: 20, ..l }, "byte budget"),
        ] {
            let error = p.run_with_backend(input, backend, &limits).unwrap_err();
            assert!(error.to_string().contains(reason), "{backend:?}: {error:#}");
        }
        let err = foo
            .run_with_backend(Some(&[255, 255, 255, 127, 1]), backend, &l)
            .unwrap_err();
        assert!(err.to_string().contains("overflow"), "{backend:?}: {err:#}");
        assert_eq!(
            p.run_with_backend(Some(DATA), backend, &l).unwrap().rows,
            ok.rows
        );
    }
}

#[test]
fn explicitly_requested_backends_never_silently_retry() {
    let p = Program::load(&compile(include_str!("../examples/report.sql")).unwrap()).unwrap();
    assert!(p.run(None, &Limits::default()).is_ok());
    for b in [Backend::DuckDb, Backend::Jit] {
        assert!(p.run_with_backend(None, b, &Limits::default()).is_err());
    }
    let p = Program::load(PLAN).unwrap();
    let huge = vec![0; 4 * 1025];
    let err = p
        .run_with_backend(Some(&huge), Backend::DuckDb, &Limits::default())
        .unwrap_err();
    assert!(err.to_string().contains("row limit"));
}

#[test]
fn non_identity_emit_is_respected_or_refused() {
    let mut tree = Plan::decode(PLAN).unwrap();
    let Some(plan_rel::RelType::Root(r)) = &mut tree.relations[0].rel_type else {
        panic!()
    };
    let Some(RelType::Aggregate(a)) = &mut r.input.as_mut().unwrap().rel_type else {
        panic!()
    };
    let Some(EmitKind::Emit(map)) = &mut a.common.as_mut().unwrap().emit_kind else {
        panic!()
    };
    map.output_mapping.swap(1, 2);
    let p = Program::load(&tree.encode_to_vec()).unwrap();
    for b in [Backend::Interpreter, Backend::DuckDb] {
        let r = p
            .run_with_backend(Some(DATA), b, &Limits::default())
            .unwrap();
        assert_eq!(json!(r.rows), json!([[3, 31, 20, 75, 25.0]]));
    }
    assert!(p
        .run_with_backend(Some(DATA), Backend::Jit, &Limits::default())
        .is_err());
}
