#![cfg(feature = "frontend")]

use loom_sql::{
    distribution::{compile_with_schema, kaitai, Capability, HostPolicy, Program},
    Backend, Cell, Limits,
};
use prost::Message;
use serde_json::{json, to_value};
use substrait_prost::{plan_rel, read_rel::ReadType, rel, Plan};

const SQL: &str = include_str!("../../../assets/program-distribution/kaitai/analyze.sql");
const SIMPLE: &str = include_str!("../../../assets/program-distribution/sensor.ksy");
const FIRST: &[u8] = include_bytes!("../../../assets/program-distribution/sensor.bin");
const SECOND: &[u8] = include_bytes!("../../../assets/program-distribution/sensor2.bin");
const SCHEMA: &str = include_str!("../../../assets/program-distribution/kaitai/sensor.ksy");
const PACKETS: &[u8] = include_bytes!("../../../assets/program-distribution/kaitai/packets.bin");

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
        Backend::Interpreter,
        #[cfg(feature = "jit")]
        Backend::Jit,
        #[cfg(all(feature = "duckdb", feature = "jit"))]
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
fn packet_rows_match_kaitai_struct_0_11() {
    // Expected values from the official JS compiler and runtime for sensor.ksy.
    // Header fields are broadcast, conditionally absent members become SQL NULL.
    let bytes = compile_with_schema("SELECT * FROM sensor", SCHEMA).unwrap();
    assert_eq!(bytes, kaitai::compile(SCHEMA).unwrap());
    let p = Program::load(&bytes).unwrap();
    assert_eq!(
        p.columns().unwrap(),
        [
            "num_samples",
            "has_quality",
            "station",
            "temperature",
            "quality",
            "len_name",
            "name",
            "tenths",
        ]
    );
    let limits = Limits::default();
    let rows = p.run(Some(PACKETS), &limits).unwrap();
    assert_eq!(
        to_value(rows).unwrap(),
        json!([
            [5, false, 1, -5, null, 3, "北", -50],
            [5, true, 2, 18, 91, 3, "lab", 180],
            [5, true, 1, 20, 99, 3, "北", 200],
            [5, false, 2, 24, null, 3, "lab", 240],
            [5, true, 3, 31, 93, 7, "outdoor", 310]
        ])
    );
    assert!(p.fallibility().outputs[4].nullable);
    let grouped = compile_with_schema(
        "SELECT station, count(quality) AS available, max(tenths) AS peak FROM sensor GROUP BY station ORDER BY station",
        SCHEMA,
    ).unwrap();
    let rows = Program::load(&grouped)
        .unwrap()
        .run(Some(PACKETS), &limits)
        .unwrap();
    assert_eq!(
        to_value(rows).unwrap(),
        json!([[1, 1, 200], [2, 1, 240], [3, 1, 310]])
    );
    let p = Program::load(&compile_with_schema(SQL, SCHEMA).unwrap()).unwrap();
    assert_eq!(
        to_value(p.run(Some(PACKETS), &limits).unwrap()).unwrap(),
        json!([[3, 25.0, 31]])
    );
    for backend in [Backend::Jit, Backend::DuckDb] {
        assert!(p.run_with_backend(Some(PACKETS), backend, &limits).is_err());
    }
    assert_eq!(
        p.run_with_backend(Some(PACKETS), Backend::Auto, &limits)
            .unwrap()
            .backend,
        Backend::Interpreter
    );
}

#[test]
fn bad_input_and_denied_reads_never_return_partial_results() {
    let bytes = compile_with_schema(SQL, SCHEMA).unwrap();
    let p = Program::load(&bytes).unwrap();
    let limits = Limits::default();
    for i in 0..PACKETS.len() {
        assert!(
            p.run(Some(&PACKETS[..i]), &limits).is_err(),
            "truncated at {i}"
        );
    }
    for (i, value) in [(0, 0), (3, 4), (6, 4), (8, 255), (7, 255)] {
        let mut bad = PACKETS.to_vec();
        bad[i] = value;
        assert!(p.run(Some(&bad), &limits).is_err(), "invalid field at {i}");
    }
    assert!(p.run(None, &limits).is_err());
    for tight in [
        Limits {
            max_steps: 4,
            ..limits
        },
        Limits {
            max_bytes: 2,
            ..limits
        },
    ] {
        assert!(p.run(Some(PACKETS), &tight).is_err());
    }
    let policy = HostPolicy::only(&["decode", "compare", "aggregate"]).unwrap();
    assert!(policy
        .authorize(&p)
        .unwrap_err()
        .to_string()
        .contains("arithmetic"));
    let checked = loom_substrait_scan::validate_plan(&bytes, 0).unwrap();
    assert!(checked.authorize(&[], Some("file.bin")).is_err());
    assert!(loom_substrait_scan::duckdb::bind_decoded(&checked, &[7]).is_err());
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
            0 => payload.extend([0xf8, 0x07, 0x00]), // unknown field inside Any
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

#[test]
fn a_wide_schema_allows_star_or_a_named_subset_within_the_profile() {
    let mut schema = String::from("meta: {id: sensor}\nseq:\n");
    for i in 0..32 {
        schema.push_str(&format!("  - {{id: x{i}, type: u1}}\n"));
    }
    let input: Vec<_> = (0..32).collect();
    let plan = compile_with_schema("SELECT * FROM sensor", &schema).unwrap();
    let p = Program::load(&plan).unwrap();
    assert_eq!(p.columns().unwrap().len(), 32);
    assert_eq!(
        to_value(p.run(Some(&input), &Limits::default()).unwrap()).unwrap(),
        json!([input])
    );
    let plan = compile_with_schema("SELECT x31, x0 FROM sensor", &schema).unwrap();
    let p = Program::load(&plan).unwrap();
    assert_eq!(
        to_value(p.run(Some(&input), &Limits::default()).unwrap()).unwrap(),
        json!([[31, 0]])
    );
    schema.push_str("  - {id: extra, type: u1}\n");
    assert!(compile_with_schema("SELECT x0 FROM sensor", &schema).is_err());
}

#[test]
fn the_same_sql_can_read_big_endian_temperatures_and_fractional_values() {
    let limits = Limits::default();
    for (kind, data, expected) in [
        (
            "s2be",
            [18_i16, 20, 24, 31]
                .into_iter()
                .flat_map(i16::to_be_bytes)
                .collect::<Vec<_>>(),
            json!([[3, 25.0, 31]]),
        ),
        (
            "u4le",
            [18_u32, 20, 24, 31]
                .into_iter()
                .flat_map(u32::to_le_bytes)
                .collect(),
            json!([[3, 25.0, 31]]),
        ),
        (
            "f4le",
            [19.75_f32, 20.25, 24.5, 31.0]
                .into_iter()
                .flat_map(f32::to_le_bytes)
                .collect(),
            json!([[3, 25.25, 31.0]]),
        ),
        (
            "f8be",
            [19.75_f64, 20.25, 24.5, 31.0]
                .into_iter()
                .flat_map(f64::to_be_bytes)
                .collect(),
            json!([[3, 25.25, 31.0]]),
        ),
    ] {
        let bytes = compile_with_schema(SQL, &SIMPLE.replace("s4", kind)).unwrap();
        let p = Program::load(&bytes).unwrap();
        assert_eq!(
            to_value(p.run(Some(&data), &limits).unwrap()).unwrap(),
            expected,
            "{kind}"
        );
    }
}

#[test]
fn f4_stays_fp32_through_projection_arithmetic_and_aggregates() {
    let schema = SIMPLE.replace("s4", "f4le");
    let p = Program::load(
        &compile_with_schema(
            "SELECT temperature, temperature + CAST(1 AS REAL) FROM sensor",
            &schema,
        )
        .unwrap(),
    )
    .unwrap();
    let data = [20.25_f32, -0.0]
        .into_iter()
        .flat_map(f32::to_le_bytes)
        .collect::<Vec<_>>();
    let rows = p.run(Some(&data), &Limits::default()).unwrap();
    assert!(matches!(rows[0][0], Cell::Float(v) if v.get() == 20.25));
    assert!(matches!(rows[0][1], Cell::Float(v) if v.get() == 21.25));
    assert!(matches!(rows[1][0], Cell::Float(v) if v.get().to_bits() == 0));

    let p = Program::load(
        &compile_with_schema(
            "SELECT sum(temperature), max(temperature), avg(temperature) FROM sensor",
            &schema,
        )
        .unwrap(),
    )
    .unwrap();
    let rows = p.run(Some(&data), &Limits::default()).unwrap();
    assert!(matches!(rows[0][0], Cell::Double(v) if v.get() == 20.25));
    assert!(matches!(rows[0][1], Cell::Float(v) if v.get() == 20.25));
    assert!(matches!(rows[0][2], Cell::Double(v) if v.get() == 10.125));

    let p = Program::load(
        &compile_with_schema("SELECT temperature * CAST(2 AS REAL) FROM sensor", &schema).unwrap(),
    )
    .unwrap();
    let error = p
        .run(Some(&f32::MAX.to_le_bytes()), &Limits::default())
        .unwrap_err();
    assert!(error.to_string().contains("REAL overflow"), "{error}");
}
