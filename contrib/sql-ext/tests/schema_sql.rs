#![cfg(all(feature = "frontend", feature = "jit"))]

use loom_sql::{
    distribution::{compile_with_schema, kaitai, Capability, Program},
    Backend, Limits,
};
use prost::Message;
use serde_json::{json, to_value};
use substrait_prost::{plan_rel, read_rel::ReadType, rel, Plan};

const SQL: &str = include_str!("../../../assets/program-distribution/kaitai/analyze.sql");
const SIMPLE: &str = include_str!("../../../assets/program-distribution/sensor.ksy");
const FIRST: &[u8] = include_bytes!("../../../assets/program-distribution/sensor.bin");
const SECOND: &[u8] = include_bytes!("../../../assets/program-distribution/sensor2.bin");
const SCHEMA: &str = include_str!("../../../assets/program-distribution/kaitai/sensor.ksy");

#[test]
fn one_compilation_rebinds_across_files_and_backends() {
    let bytes = compile_with_schema(SQL, SIMPLE).unwrap();
    let p = Program::load(&bytes).unwrap();
    assert_eq!(
        p.requirements().capabilities,
        [
            Capability::Decode,
            Capability::Compare,
            Capability::Aggregate
        ]
        .into()
    );
    for backend in [
        Backend::Jit,
        #[cfg(feature = "duckdb")]
        Backend::DuckDb,
    ] {
        for (data, expected) in [
            (FIRST, json!([[3, 25.0, 31]])),
            (SECOND, json!([[4, 33.0, 50]])),
            (&FIRST[..8], json!([[0, null, null]])),
        ] {
            let result = p
                .run_with_backend(Some(data), backend, &Limits::default())
                .unwrap();
            assert_eq!(result.backend, backend);
            assert_eq!(to_value(result.rows).unwrap(), expected);
        }
    }
    assert_eq!(compile_with_schema(SQL, SIMPLE).unwrap(), bytes);
    assert_eq!(
        compile_with_schema("SELECT * FROM sensor", SIMPLE).unwrap(),
        kaitai::compile(SIMPLE).unwrap()
    );
}

#[test]
fn table_field_and_input_are_bound_exactly_once() {
    for sql in [
        "SELECT value FROM sensor",
        "SELECT temperature FROM samples",
        "SELECT 1",
        "SELECT value FROM input_i32le",
        "SELECT a.temperature FROM sensor a JOIN sensor b ON a.temperature=b.temperature",
        "WITH sensor(temperature) AS (VALUES (100)) SELECT * FROM sensor",
        "SELECT * FROM sensor s JOIN input_i32le t ON s.temperature=t.value",
    ] {
        assert!(compile_with_schema(sql, SIMPLE).is_err(), "{sql}");
    }
    let sql = "WITH warm AS (SELECT s.temperature AS x FROM sensor s WHERE s.temperature >= 20)
               SELECT min(x) AS low, sum(x) AS total FROM warm";
    let p = Program::load(&compile_with_schema(sql, SIMPLE).unwrap()).unwrap();
    assert_eq!(p.columns().unwrap(), ["low", "total"]);
    assert_eq!(
        to_value(p.run(Some(FIRST), &Limits::default()).unwrap()).unwrap(),
        json!([[20, 75]])
    );
}

#[test]
fn unsupported_record_execution_does_not_fall_back() {
    let p = Program::load(&compile_with_schema(SQL, SCHEMA).unwrap()).unwrap();
    let limits = Limits::default();
    for backend in [Backend::Jit, Backend::DuckDb] {
        assert!(p.run_with_backend(Some(&[][..]), backend, &limits).is_err());
    }
    let error = p
        .run_with_backend(Some(&[][..]), Backend::Auto, &limits)
        .unwrap_err();
    assert!(error.to_string().contains("backend_unavailable"));
}

#[test]
fn tampered_wire_is_reverified_without_yaml() {
    let bytes = kaitai::compile(SCHEMA).unwrap();
    for i in 0..4 {
        let mut plan = Plan::decode(bytes.as_slice()).unwrap();
        let Some(plan_rel::RelType::Root(root)) = &mut plan.relations[0].rel_type else {
            unreachable!()
        };
        let Some(rel::RelType::Read(r)) = &mut root.input.as_mut().unwrap().rel_type else {
            unreachable!()
        };
        let Some(ReadType::ExtensionTable(ext)) = &mut r.read_type else {
            unreachable!()
        };
        let payload = &mut ext.detail.as_mut().unwrap().value;
        match i {
            0 => payload.extend([0xf8, 0x07, 0x00]),
            1 => r.base_schema.as_mut().unwrap().names[0] = "other".into(),
            2 => plan.expected_type_urls = vec![loom_substrait_scan::program::INPUT_URL.into()],
            _ => {
                let mut layout =
                    loom_substrait_scan::record::RecordInput::decode(payload.as_slice()).unwrap();
                layout.row[0].kind = 999;
                *payload = layout.encode_to_vec();
            }
        }
        assert!(Program::load(&plan.encode_to_vec()).is_err());
    }
}
