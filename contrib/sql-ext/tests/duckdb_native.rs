#![cfg(all(feature = "frontend", feature = "duckdb-native"))]

//! Run with DUCKDB_LIBRARY set to the absolute path of the DuckDB C library.
use loom_sql::{
    distribution::{compile_with_schema, BackendCapability, HostPolicy, PolicyDenial, Program},
    Backend, Limits,
};
use serde_json::json;
use std::process::Command;

const SCHEMA: &str = include_str!("../../../assets/program-distribution/kaitai/fixed.ksy");
const SQL: &str = include_str!("../../../assets/program-distribution/kaitai/analyze.sql");
const DATA: &[u8] = include_bytes!("../../../assets/program-distribution/kaitai/fixed.bin");
const SIMPLE: &[u8] = include_bytes!("../../../assets/program-distribution/sensor.bin");
const SENSOR: &[u8] = include_bytes!("../../../conformance/v1/plans/sensor.substrait");
const NATIVE: Backend = Backend::DuckDbNative;

fn program(sql: &str, schema: &str) -> Program {
    Program::load(&compile_with_schema(sql, schema).unwrap()).unwrap()
}

fn compare(p: &Program, input: &[u8]) {
    let l = Limits::default();
    let actual = p.prepare(NATIVE).unwrap().run(Some(input), &l).unwrap();
    assert_eq!(actual.backend, NATIVE);
    #[cfg(feature = "jit")]
    if let Ok(jit) = p.prepare(Backend::Jit) {
        assert_eq!(jit.run(Some(input), &l).unwrap().rows, actual.rows);
    }
}

#[test]
fn same_aggregate_spans_chunks_including_final_partial_chunk() {
    let p = program(SQL, SCHEMA);
    assert!(matches!(
        p.backend_capabilities().duckdb_native,
        BackendCapability::Supported {
            max_input_rows: Some(4_194_304)
        }
    ));
    let q = p.prepare(NATIVE).unwrap();
    let mut data = DATA.repeat(1301);
    let l = Limits {
        max_steps: 6505 * 12,
        max_cells: 3,
        ..Limits::default()
    };
    let good = q.run(Some(&data), &l).unwrap();
    assert_eq!(json!(good.rows), json!([[3903, 25.0, 31]]));
    #[cfg(feature = "jit")]
    assert_eq!(p.run(Some(&data), &l).unwrap(), good.rows);
    #[cfg(feature = "jit")]
    assert_eq!(
        p.prepare(Backend::Jit)
            .unwrap()
            .run(Some(&data), &l)
            .unwrap()
            .rows,
        good.rows
    );
    let denied = q
        .run_authorized(Some(&[]), &l, &HostPolicy::default())
        .unwrap_err();
    assert!(denied.is::<PolicyDenial>());
    for tighter in [
        Limits {
            max_steps: l.max_steps - 1,
            ..l
        },
        Limits { max_cells: 2, ..l },
        Limits {
            max_bytes: 1024,
            ..l
        },
    ] {
        assert!(q.run(Some(&data), &tighter).is_err());
    }
    assert!(q.run(Some(&[]), &l).is_err());
    assert!(q.run(Some(&data[..data.len() - 1]), &l).is_err());
    // Last record is rejected even though the WHERE predicate would remove it.
    data[6504 * 16 + 12..6504 * 16 + 14].copy_from_slice(&(-101_i16).to_le_bytes());
    let e = q.run(Some(&data), &l).unwrap_err().to_string();
    assert!(e.contains("record 6504 field temperature"), "{e}");
    assert_eq!(
        json!(q.run(Some(DATA), &l).unwrap().rows),
        json!([[3, 25.0, 31]])
    );
}

#[test]
fn column_order_endian_and_wide_integer_extremes() {
    let mut input = vec![0]; // deliberately misalign the i64 and i32 reads
    input.extend(DATA);
    input[1..9].copy_from_slice(&i64::MIN.to_le_bytes());
    input[9..13].copy_from_slice(&u32::MAX.to_be_bytes());
    input[17..25].copy_from_slice(&i64::MAX.to_le_bytes());
    for sql in [
        "SELECT max(device_id), min(timestamp), max(timestamp), sum(temperature), avg(humidity), count(*) FROM sensor",
        "SELECT max(temperature), min(humidity), max(device_id) FROM sensor WHERE temperature > 100",
        "WITH x AS (SELECT humidity AS a, temperature AS b FROM sensor) SELECT avg(b), max(a), count(b) FROM x WHERE a > 25000",
        "SELECT count(*) FROM sensor WHERE humidity > 25000",
    ] {
        compare(&program(sql, SCHEMA), &input[1..]);
    }
}

#[test]
fn validation_survives_projection_and_count() {
    let bad = [DATA, DATA].concat();
    let mut corrupt = bad.clone();
    corrupt[9 * 16 + 12..9 * 16 + 14].copy_from_slice(&151_i16.to_le_bytes());
    for sql in [
        "SELECT count(*) FROM sensor",
        "SELECT max(humidity) FROM sensor WHERE humidity > 50000",
    ] {
        let p = program(sql, SCHEMA);
        compare(&p, &bad);
        let err = p
            .prepare(NATIVE)
            .unwrap()
            .run(Some(&corrupt), &Limits::default())
            .unwrap_err();
        assert!(
            err.to_string().contains("record 9 field temperature"),
            "{err}"
        );
    }
    let p = program(SQL, &SCHEMA.replace("s8le", "u8le"));
    let mut overflow = DATA.to_vec();
    overflow[7] = 0xff;
    let e = p
        .prepare(NATIVE)
        .unwrap()
        .run(Some(&overflow), &Limits::default())
        .unwrap_err();
    assert!(e.to_string().contains("unsigned value exceeds i64"), "{e}");
}

#[test]
fn simple_integer_streams_exceed_the_cli_adapter_limit() {
    let p = Program::load(SENSOR).unwrap();
    compare(&p, &SIMPLE.repeat(1281));
    for (kind, data) in [
        ("s1", vec![255, 20, 42]),
        ("u1", vec![255, 20, 42]),
        ("s2le", vec![255, 255, 20, 0, 42, 0]),
    ] {
        let schema =
            format!("meta: {{id: sensor}}\nseq: [{{id: temperature,type: {kind},repeat: eos}}]");
        compare(&program(SQL, &schema), &data.repeat(2049));
    }
}

#[test]
fn unsupported_shapes_fail_during_preparation() {
    for sql in [
        "SELECT * FROM sensor",
        "SELECT max(temperature + 1) FROM sensor",
        "SELECT sum(timestamp) FROM sensor",
        "SELECT humidity, count(*) FROM sensor GROUP BY humidity",
    ] {
        let p = program(sql, SCHEMA);
        assert!(matches!(
            p.backend_capabilities().duckdb_native,
            BackendCapability::Unsupported { .. }
        ));
        assert!(p.prepare(NATIVE).is_err());
    }
    let p = Program::load(include_bytes!(
        "../../../conformance/v1/plans/packets.substrait"
    ))
    .unwrap();
    assert!(p.prepare(NATIVE).is_err());
}

#[test]
fn missing_library_and_explicit_grants_never_trigger_a_cli_or_fallback() {
    let invoke = |extra: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_loom-runtime"))
            .env_remove("DUCKDB_LIBRARY")
            .env("DUCKDB_CLI", "not-executable")
            .env("PATH", "")
            .args([
                "run",
                "../../conformance/v1/plans/sensor.substrait",
                "--backend",
                "duckdb-native",
                "--input",
                "../../assets/program-distribution/sensor.bin",
            ])
            .args(extra)
            .output()
            .unwrap()
    };
    for (extra, expected) in [
        (&[][..], "DUCKDB_LIBRARY"),
        (&["--allow", "none"][..], "capability denied"),
    ] {
        let result = invoke(extra);
        assert!(!result.status.success() && result.stdout.is_empty());
        let err = String::from_utf8_lossy(&result.stderr);
        assert!(err.contains(expected), "{err}");
    }
}
