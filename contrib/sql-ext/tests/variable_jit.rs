#![cfg(all(feature = "frontend", feature = "jit"))]

use loom_sql::{
    distribution::{compile_with_schema, HostPolicy, PolicyDenial, Program},
    Backend, Cell, Limits,
};
use serde_json::json;

const VARIABLE: &str = include_str!("../../../assets/program-distribution/kaitai/variable.ksy");
const DATA: &[u8] = include_bytes!("../../../assets/program-distribution/kaitai/variable.bin");
const SQL: &str = include_str!("../../../assets/program-distribution/kaitai/analyze.sql");

fn program(schema: &str, sql: &str) -> Program {
    Program::load(&compile_with_schema(sql, schema).unwrap()).unwrap()
}

#[test]
fn cursor_fuses_aggregate_and_reads_after_variable_spans() {
    let p = program(VARIABLE, SQL);
    let q = p.prepare(Backend::Jit).unwrap();
    let limits = Limits::default();
    let result = q.run(Some(DATA), &limits).unwrap();
    assert_eq!(result.backend, Backend::Jit);
    assert_eq!(json!(result.rows), json!([[3, 67.0, 150]]));
    assert_eq!(result.rows, p.run(Some(DATA), &limits).unwrap());
    assert_eq!(
        q.run(Some(&DATA[..7]), &limits).unwrap().cache_hit,
        Some(true)
    );
    assert!(q
        .run_authorized(Some(DATA), &limits, &HostPolicy::default())
        .unwrap_err()
        .is::<PolicyDenial>());
    assert!(q.run(None, &limits).is_err());
    let p = program(
        VARIABLE,
        "SELECT temperature, humidity + 1, len_payload FROM sensor WHERE humidity > 0",
    );
    let q = p.prepare(Backend::Auto).unwrap();
    assert_eq!(q.backend(), Backend::Jit);
    let r = q.run(Some(DATA), &limits).unwrap();
    assert_eq!(r.rows, p.run(Some(DATA), &limits).unwrap());
    assert_eq!(r.rows[1], vec![Cell::Int(20), Cell::Int(51), Cell::Int(0)]);
}

#[test]
fn eos_requires_complete_rows_before_any_filter() {
    let p = program(VARIABLE, SQL);
    let q = p.prepare(Backend::Jit).unwrap();
    let l = Limits::default();
    for end in 0..=DATA.len() {
        let data = Some(&DATA[..end]);
        let got = q.run(data, &l);
        let expected = p.run(data, &l);
        assert_eq!(got.is_ok(), [7, 16, 21, 27, 35].contains(&end), "end {end}");
        assert_eq!(got.ok().map(|r| r.rows), expected.ok(), "end {end}");
    }
    // The first two records fail the WHERE condition. Neither this nor
    // the lack of humidity in SQL permits skipping either validation.
    for (byte, value, field) in [(0, 155, "temperature"), (15, 101, "humidity")] {
        let mut bad = DATA.to_vec();
        bad[byte] = value;
        let error = q.run(Some(&bad), &l).unwrap_err().to_string();
        assert!(
            error.contains(&format!("field {field}: record validation failed")),
            "{error}"
        );
        assert!(p.run(Some(&bad), &l).is_err());
    }
    let mut bad = DATA.to_vec();
    bad[9] = 255;
    assert!(q
        .run(Some(&bad), &l)
        .unwrap_err()
        .to_string()
        .contains("record 1 field payload: truncated record"));
    assert_eq!(
        q.run(Some(DATA), &l).unwrap().rows,
        p.run(Some(DATA), &l).unwrap()
    );
}

#[test]
fn limits_charge_every_consumed_field_even_on_filtered_rows() {
    let p = program(VARIABLE, SQL);
    let q = p.prepare(Backend::Jit).unwrap();
    // Group, four fields, seven temperature and three humidity predicate
    // terms, and the size reference make 16 steps per input row.
    let l = Limits {
        max_steps: 113,
        ..Limits::default()
    };
    let jit_limits = Limits { max_steps: 80, ..l };
    assert_eq!(
        q.run(Some(DATA), &jit_limits).unwrap().rows,
        p.run(Some(DATA), &l).unwrap()
    );
    for tight in [
        Limits { max_steps: 79, ..l },
        Limits { max_cells: 2, ..l },
        Limits { max_bytes: 1, ..l },
    ] {
        assert!(q
            .run(Some(DATA), &tight)
            .unwrap_err()
            .to_string()
            .contains("budget"));
        assert!(p.run(Some(DATA), &tight).is_err());
    }
    let mut data = vec![0, 0, 100];
    data.resize(105, 0);
    let tight = Limits {
        max_bytes: 399,
        ..l
    };
    assert_eq!(
        q.run(Some(&data), &tight).unwrap().rows,
        p.run(Some(&data), &tight).unwrap()
    );
    data.extend_from_within(..);
    assert!(q
        .run(Some(&data), &tight)
        .unwrap_err()
        .to_string()
        .contains("record text budget exceeded"));
    assert!(p.run(Some(&data), &tight).is_err());
    let exact = Limits {
        max_bytes: 400,
        ..tight
    };
    assert_eq!(
        q.run(Some(&data), &exact).unwrap().rows,
        p.run(Some(&data), &exact).unwrap()
    );
}

#[test]
fn negative_and_oversized_lengths_never_form_an_address() {
    let schema = VARIABLE.replace("type: u1", "type: s8be");
    let p = program(&schema, "SELECT humidity, len_payload FROM sensor");
    let q = p.prepare(Backend::Jit).unwrap();
    let l = Limits::default();
    for length in [i64::MIN, -1, 0, 1, 2, i64::MAX] {
        let mut data = vec![20, 0];
        data.extend(length.to_be_bytes());
        data.extend([255, 0, 45]);
        let got = q.run(Some(&data), &l);
        assert_eq!(got.is_ok(), length == 1);
        assert_eq!(got.ok().map(|r| r.rows), p.run(Some(&data), &l).ok());
    }
}

#[test]
fn hidden_and_unselected_fields_remain_checked() {
    use loom_sql::distribution::kaitai;
    use loom_substrait_scan::record::{
        self, record_field::Kind, record_input::Repeat, record_term::Kind as Term, RecordExpr,
        RecordField, RecordInput, RecordOp, RecordTerm,
    };
    use prost::Message;
    use substrait_prost::Plan;
    let expr = |terms: &[Term]| {
        Some(RecordExpr {
            terms: terms
                .iter()
                .map(|&kind| RecordTerm { kind: Some(kind) })
                .collect(),
        })
    };
    let layout = RecordInput {
        repeat: Repeat::Eos.into(),
        row: vec![
            RecordField {
                name: "n".into(),
                kind: Kind::U8be.into(),
                ..Default::default()
            },
            RecordField {
                name: "payload".into(),
                kind: Kind::Bytes.into(),
                hidden: true,
                size: expr(&[Term::Field(0)]),
                ..Default::default()
            },
            RecordField {
                name: "tag".into(),
                kind: Kind::U8be.into(),
                hidden: true,
                valid: expr(&[
                    Term::Op(RecordOp::Current.into()),
                    Term::Integer(1),
                    Term::Op(RecordOp::Le.into()),
                ]),
                ..Default::default()
            },
        ],
        ..Default::default()
    };
    let mut plan = Plan::decode(&*record::encode(&layout).unwrap()).unwrap();
    let envelope = Plan::decode(&*kaitai::compile(VARIABLE).unwrap()).unwrap();
    plan.version = envelope.version;
    plan.execution_behavior = envelope.execution_behavior;
    let p = Program::load(&plan.encode_to_vec()).unwrap();
    let q = p.prepare(Backend::Jit).unwrap();
    let l = Limits {
        max_bytes: 320,
        ..Limits::default()
    };
    let mut data = 200u64.to_be_bytes().to_vec();
    data.resize(208, 0xff);
    data.extend(1u64.to_be_bytes());
    assert_eq!(q.run(Some(&data), &l).unwrap().rows, [[Cell::Int(200)]]);
    for (tag, message) in [
        (2u64, "record validation failed"),
        (u64::MAX, "unsigned value exceeds i64"),
    ] {
        data[208..].copy_from_slice(&tag.to_be_bytes());
        let err = q.run(Some(&data), &l).unwrap_err().to_string();
        assert!(
            err.contains(&format!("record 0 field tag: {message}")),
            "{err}"
        );
        assert!(p.run(Some(&data), &l).is_err());
    }
}

#[test]
fn unsupported_byte_uses_and_unlowered_constraints_fail_at_preflight() {
    for sql in [
        "SELECT * FROM sensor",
        "SELECT payload FROM sensor",
        "SELECT count(payload) FROM sensor",
        "SELECT count(*) FROM sensor WHERE payload IS NOT NULL",
    ] {
        let p = program(VARIABLE, sql);
        assert!(p.prepare(Backend::Jit).is_err(), "{sql}");
        assert!(p
            .prepare(Backend::Auto)
            .unwrap_err()
            .to_string()
            .contains("backend_unavailable"));
    }
    for schema in [
        VARIABLE.replace(
            "size: len_payload",
            "type: str\n        encoding: UTF-8\n        size: len_payload",
        ),
        VARIABLE.replace("size: len_payload", "size: len_payload + 1"),
        VARIABLE.replace(
            "size: len_payload",
            "size: len_payload\n        terminator: 0",
        ),
        VARIABLE.replace(
            "size: len_payload",
            "size: len_payload\n        pad-right: 0",
        ),
        VARIABLE.replace(
            "size: len_payload",
            "size: len_payload\n        if: temperature > 0",
        ),
        VARIABLE.replace("max: 100", "expr: _ % 2 == 0"),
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

#[test]
fn streaming_avg_preserves_order_beyond_the_exact_integer_domain() -> anyhow::Result<()> {
    use loom_sql::distribution::StreamOptions;
    const N: usize = 1025 * 4096;
    let l = Limits {
        max_steps: N * 16,
        ..Limits::default()
    };
    let schema = VARIABLE
        .replace("s2le", "s4le")
        .replace("max: 150", "max: 2147483647");
    let p = program(
        &schema,
        "SELECT count(*), sum(temperature), avg(temperature) FROM sensor",
    );
    let mut stream = p.stream(
        Backend::Jit,
        &l,
        &HostPolicy::portable(),
        StreamOptions::default(),
    )?;
    // The exact integer sum and the ordered floating-point accumulation are
    // deliberately distinguishable; streaming preserves the latter.
    let v = i32::MAX;
    let sample = [v.to_le_bytes().as_slice(), &[0, 0, 0]].concat();
    let block = sample.repeat(4096);
    let mut ordered = 0.0;
    for _ in 0..1025 {
        stream.push(&block, |_| panic!("premature result"))?;
        for _ in 0..4096 {
            ordered += f64::from(v);
        }
    }
    let exact = i64::from(v) * N as i64;
    assert_ne!(ordered, exact as f64);
    stream.finish(|result| {
        assert_eq!(json!(result.rows), json!([[N, exact, ordered / N as f64]]));
        Ok(())
    })?;
    Ok(())
}
