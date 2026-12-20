#![cfg(all(feature = "frontend", feature = "jit"))]

use loom_sql::{
    distribution::{compile_with_schema, kaitai, HostPolicy, PolicyDenial, Program},
    Backend, Cell, Limits,
};
use loom_substrait_scan::record::{
    self, record_field::Kind, record_input::Repeat, record_term::Kind as Term, RecordExpr,
    RecordField, RecordInput, RecordOp, RecordTerm,
};
use prost::Message;
use serde_json::json;
use substrait_prost::Plan;

const FIXED: &str = include_str!("../../../assets/program-distribution/kaitai/fixed.ksy");
const SQL: &str = include_str!("../../../assets/program-distribution/kaitai/analyze.sql");

fn program(schema: &str, sql: &str) -> Program {
    Program::load(&compile_with_schema(sql, schema).unwrap()).unwrap()
}

fn sensors(temperatures: &[i16]) -> Vec<u8> {
    let mut data = vec![];
    for &t in temperatures {
        data.extend(i64::MIN.to_le_bytes());
        data.extend(u32::MAX.to_be_bytes());
        data.extend(t.to_le_bytes());
        data.extend(0xfedc_u16.to_be_bytes());
    }
    data
}

#[test]
fn one_kernel_rebinds_files_without_reusing_grants_or_limits() {
    let p = program(FIXED, SQL);
    assert!(p.backend_capabilities().jit.supported());
    let q = p.prepare(Backend::Auto).unwrap();
    assert_eq!(q.backend(), Backend::Jit);
    let data = sensors(&[-100, 19, 20, 31, 150]);
    let l = Limits::default();
    let run = |data: &[u8], limits: &Limits| q.run(Some(data), limits);
    let cold = run(&data, &l).unwrap();
    assert_eq!(cold.cache_hit, Some(false));
    assert_eq!(cold.rows, p.run(Some(&data), &l).unwrap());
    assert_eq!(json!(cold.rows), json!([[3, 67.0, 150]]));
    let denied = q
        .run_authorized(Some(&[]), &l, &HostPolicy::default())
        .unwrap_err();
    assert!(denied.is::<PolicyDenial>());
    assert!(q.run(None, &l).is_err());
    assert_eq!(json!(run(&[], &l).unwrap().rows), json!([[0, null, null]]));
    for n in 0..data.len() {
        if n % 16 != 0 {
            assert!(run(&data[..n], &l).is_err(), "accepted {n} bytes");
        }
    }
    for tight in [
        Limits { max_steps: 5, ..l },
        Limits { max_bytes: 1, ..l },
        Limits { max_cells: 2, ..l },
    ] {
        assert!(run(&data, &tight)
            .unwrap_err()
            .to_string()
            .contains("budget"));
    }
    let warm = run(&sensors(&[19]), &l).unwrap();
    assert_eq!(warm.cache_hit, Some(true));
    assert_eq!(json!(warm.rows), json!([[0, null, null]]));
    let changed = program(&FIXED.replace("max: 150", "max: 151"), SQL);
    let other = changed
        .run_with_backend(Some(&sensors(&[151])), Backend::Jit, &l)
        .unwrap();
    assert_eq!(other.cache_hit, Some(false));
    assert_eq!(json!(other.rows), json!([[1, 151.0, 151]]));
    for value in [-101, 151] {
        let invalid = sensors(&[22, value]);
        let error = run(&invalid, &l).unwrap_err().to_string();
        assert!(
            error.contains("record 1 field temperature: record validation failed"),
            "{error}"
        );
    }
    assert_eq!(run(&data, &l).unwrap().rows, cold.rows);
}

#[test]
fn required_wide_projection_does_not_reserve_a_null_sentinel() {
    let mut bytes = vec![0];
    bytes.extend(sensors(&[-100, 0, 20, 23]));
    let input = Some(&bytes[1..]);
    let l = Limits::default();
    for sql in [
        "SELECT * FROM sensor",
        "SELECT device_id, temperature * 3, timestamp, humidity >= 100 FROM sensor WHERE temperature >= 20",
        "SELECT count(timestamp), count(device_id), sum(temperature), min(humidity) FROM sensor",
        "WITH warm AS (SELECT temperature + 1 AS t FROM sensor WHERE humidity > 0) SELECT max(t), avg(t) FROM warm",
    ] {
        let p = program(FIXED, sql);
        let jit = p.run_with_backend(input, Backend::Jit, &l).unwrap();
        assert_eq!(jit.rows, p.run(input, &l).unwrap(), "{sql}");
    }
}

#[test]
fn required_bigint_sort_uses_the_full_signed_domain() {
    let mut data = sensors(&[-100, 0, 20]);
    data[0..8].copy_from_slice(&i64::MAX.to_le_bytes());
    data[16..24].copy_from_slice(&i64::MIN.to_le_bytes());
    data[32..40].copy_from_slice(&0_i64.to_le_bytes());
    let p = program(
        FIXED,
        "SELECT timestamp, temperature FROM sensor ORDER BY timestamp ASC NULLS LAST",
    );
    let execution = p
        .run_with_backend(Some(&data), Backend::Jit, &Limits::default())
        .unwrap();
    assert_eq!(
        json!(execution.rows),
        json!([[i64::MIN, 0], [0, 20], [i64::MAX, -100],])
    );
}

#[test]
fn all_integer_widths_have_exact_endianness_and_signedness() {
    let schema = r#"
meta: {id: numbers}
seq: [{id: items, type: row, repeat: eos}]
types:
  row:
    seq:
      - {id: a, type: u1}
      - {id: b, type: s2be}
      - {id: c, type: s4le}
      - {id: d, type: u4le}
      - {id: e, type: s8be}
      - {id: f, type: u8le}
      - {id: g, type: u2le}
      - {id: h, type: s4be}
      - {id: i, type: s1}
"#;
    let mut data = vec![255];
    data.extend((-32767i16).to_be_bytes());
    data.extend(i32::MIN.to_le_bytes());
    data.extend(0x87654321u32.to_le_bytes());
    data.extend((-1_234_567_891i64).to_be_bytes());
    data.extend(i64::MAX.to_le_bytes());
    data.extend(0xfedcu16.to_le_bytes());
    data.extend((-2_000_000_001i32).to_be_bytes());
    data.push(128);
    let p = program(schema, "SELECT * FROM numbers");
    let l = Limits::default();
    let q = p.prepare(Backend::Jit).unwrap();
    assert_eq!(
        q.run(Some(&data), &l).unwrap().rows,
        p.run(Some(&data), &l).unwrap()
    );
    data[26] = 128; // high bit of f
    let error = q.run(Some(&data), &l).unwrap_err().to_string();
    assert!(
        error.contains("field f: unsigned value exceeds i64"),
        "{error}"
    );
}

#[test]
fn hidden_fields_are_validated_and_count_toward_the_exact_step_budget() {
    // KSY exposes scalar fields. Construct a verified wire program with a
    // hidden scalar inside an unsized group to cover the general case.
    let layout = RecordInput {
        repeat: Repeat::Eos.into(),
        row: vec![
            RecordField {
                name: "group".into(),
                kind: Kind::Group.into(),
                hidden: true,
                children: 2,
                ..Default::default()
            },
            RecordField {
                name: "tag".into(),
                kind: Kind::U8be.into(),
                hidden: true,
                valid: Some(RecordExpr {
                    terms: [
                        Term::Op(RecordOp::Current.into()),
                        Term::Integer(1),
                        Term::Op(RecordOp::Le.into()),
                    ]
                    .into_iter()
                    .map(|kind| RecordTerm { kind: Some(kind) })
                    .collect(),
                }),
                ..Default::default()
            },
            RecordField {
                name: "n".into(),
                kind: Kind::U1.into(),
                ..Default::default()
            },
        ],
        ..Default::default()
    };
    let mut plan = Plan::decode(&*record::encode(&layout).unwrap()).unwrap();
    let envelope = Plan::decode(&*kaitai::compile(FIXED).unwrap()).unwrap();
    plan.version = envelope.version;
    plan.execution_behavior = envelope.execution_behavior;
    let p = Program::load(&plan.encode_to_vec()).unwrap();
    let q = p.prepare(Backend::Jit).unwrap();
    let l = Limits {
        max_steps: 12,
        ..Limits::default()
    };
    let mut data = [0u8; 18];
    data[8] = 4;
    data[16] = 1;
    data[17] = 8;
    assert!(q.run(Some(&data), &Limits { max_steps: 11, ..l }).is_err());
    assert_eq!(
        q.run(Some(&data), &l).unwrap().rows,
        [[Cell::Int(4)], [Cell::Int(8)]]
    );
    assert!(p.run(Some(&data), &Limits { max_steps: 11, ..l }).is_err());
    assert_eq!(
        p.run(Some(&data), &Limits { max_steps: 12, ..l }).unwrap(),
        [[Cell::Int(4)], [Cell::Int(8)]]
    );
    for (tag, reason) in [
        (2u64, "record validation failed"),
        (u64::MAX, "unsigned value exceeds i64"),
    ] {
        data[9..17].copy_from_slice(&tag.to_be_bytes());
        let error = q.run(Some(&data), &l).unwrap_err().to_string();
        assert!(
            error.contains(&format!("record 1 field tag: {reason}")),
            "{error}"
        );
        assert!(p.run(Some(&data), &l).is_err());
    }
}

#[test]
fn unsupported_plans_are_refused_during_preparation() {
    for sql in [
        "SELECT avg(timestamp) FROM sensor",
        "SELECT sum(device_id) FROM sensor",
        "SELECT timestamp + 1 FROM sensor",
        "SELECT timestamp IS NULL FROM sensor",
        "SELECT count(*) FROM sensor GROUP BY temperature",
    ] {
        let p = program(FIXED, sql);
        assert!(p.prepare(Backend::Jit).is_err(), "{sql}");
        assert!(p
            .prepare(Backend::Auto)
            .unwrap_err()
            .to_string()
            .contains("backend_unavailable"));
    }
    for schema in [
        FIXED.replace("type: s8le", "type: f8le"),
        FIXED.replace("type: u2be", "type: u2be\n        if: temperature > 0"),
        FIXED.replace("min: -100\n          max: 150", "expr: _ % 2 == 0"),
    ] {
        let p = program(&schema, SQL);
        assert!(p.prepare(Backend::Jit).is_err(), "{schema}");
        assert!(p
            .prepare(Backend::Auto)
            .unwrap_err()
            .to_string()
            .contains("backend_unavailable"));
    }
}
