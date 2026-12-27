#![cfg(all(feature = "frontend", feature = "jit"))]

use loom_decode::record::verify_input;
use loom_runtime::{Backend, HostCatalog, Program, RunLimits, StreamOptions};
use loom_sql::distribution::{compile_with_schema, kaitai::compile};
use prost::Message;
use serde_json::{json, Value};
use substrait_prost::Plan;

const PACKETS: &str = include_str!("../../../assets/program-distribution/kaitai/sensor.ksy");
const DATA: &[u8] = include_bytes!("../../../assets/program-distribution/kaitai/packets.bin");

fn program(sql: &str) -> Program {
    program_with(PACKETS, sql)
}

fn program_with(schema: &str, sql: &str) -> Program {
    let bytes = compile_with_schema(sql, schema).unwrap();
    Program::load(&bytes).unwrap()
}

fn run(program: &Program, data: &[u8], limits: &RunLimits) -> Result<Value, String> {
    let catalog = HostCatalog::new().with_input(data);
    program
        .run(&catalog, limits)
        .map(|rows| json!({"columns": program.schema().names, "rows": rows}))
        .map_err(|error| error.to_string())
}

#[test]
fn packets_match_partial_projection_empty_filter_and_exact_header_steps() {
    let aggregate = program(include_str!(
        "../../../assets/program-distribution/kaitai/analyze.sql"
    ));
    assert_eq!(
        run(&aggregate, DATA, &RunLimits::default()).unwrap()["rows"],
        json!([[3, 25.0, 31]])
    );

    let projected = program("SELECT station, temperature FROM sensor WHERE has_quality");
    assert_eq!(
        run(&projected, DATA, &RunLimits::default()).unwrap()["rows"],
        json!([[2, 18], [1, 20], [3, 31]])
    );
    let quality = program("SELECT quality, tenths FROM sensor");
    assert_eq!(
        run(&quality, DATA, &RunLimits::default()).unwrap()["rows"],
        json!([[null, -50], [91, 180], [99, 200], [null, 240], [93, 310]])
    );
    let filtered = program("SELECT count(*) FROM sensor WHERE temperature > 1000");
    assert_eq!(
        run(&filtered, DATA, &RunLimits::default()).unwrap()["rows"],
        json!([[0]])
    );

    let mut plan = Plan::decode(compile(PACKETS).unwrap().as_slice()).unwrap();
    plan.execution_behavior = None;
    let input = verify_input(&plan.encode_to_vec()).unwrap();
    let (header, row) = input.step_cost();
    let exact = header + 5 * row;
    let steps = RunLimits {
        max_steps: exact,
        ..RunLimits::default()
    };
    assert_eq!(
        run(&aggregate, DATA, &steps).unwrap()["rows"],
        json!([[3, 25.0, 31]])
    );
    let short = RunLimits {
        max_steps: exact - 1,
        ..RunLimits::default()
    };
    assert!(run(&aggregate, DATA, &short)
        .unwrap_err()
        .contains("step budget"));
}

#[test]
fn variable_records_charge_steps_and_limit_buffered_rows_separately() {
    const SCHEMA: &str = r#"meta: {id: ticks, endian: le}
seq:
  - contents: [171]
  - {id: readings, type: reading, repeat: eos}
types:
  reading:
    seq:
      - {id: tick, type: u1}
      - {id: extra, type: u1, if: "tick == 0"}
"#;
    let mut plan = Plan::decode(compile(SCHEMA).unwrap().as_slice()).unwrap();
    plan.execution_behavior = None;
    let (header, row) = verify_input(&plan.encode_to_vec()).unwrap().step_cost();
    let max_rows = loom_decode::program::MAX_ROWS as usize;
    let n = (max_rows - header) / row + 1;
    let exact = header + n * row;
    assert!(n < max_rows && exact > max_rows);
    let mut data = vec![1; n + 1];
    data[0] = 171;
    let agg = program_with(SCHEMA, "SELECT count(*) FROM ticks");
    let filtered = program_with(SCHEMA, "SELECT tick FROM ticks WHERE tick = 0");
    let grant = |max_steps| RunLimits {
        max_steps,
        ..RunLimits::default()
    };
    assert_eq!(
        run(&agg, &data, &grant(exact)).unwrap()["rows"],
        json!([[n]])
    );
    assert_eq!(
        run(&filtered, &data, &grant(exact)).unwrap()["rows"],
        json!([])
    );
    for program in [&agg, &filtered] {
        assert!(run(program, &data, &grant(exact - 1))
            .unwrap_err()
            .contains("step budget"));
    }
    let catalog = HostCatalog::new().with_input([]);
    let bound = agg.bind(&catalog).unwrap();
    let opts = StreamOptions {
        chunk_bytes: 8192,
        max_record_bytes: 16,
        max_input_bytes: data.len() as u64,
        window_rows: None,
    };
    for limit in [exact, exact - 1] {
        let limits = grant(limit);
        let mut stream = bound.stream(Backend::Jit, &limits, opts).unwrap();
        let mut chunks = data.chunks(8192);
        let result =
            chunks.try_for_each(|chunk| stream.push(chunk, |_| panic!("premature result")));
        if limit < exact {
            assert!(result.unwrap_err().to_string().contains("step budget"));
        } else {
            result.unwrap();
            let mut rows = Vec::new();
            stream
                .finish(|execution| {
                    rows.extend(execution.rows);
                    Ok(())
                })
                .unwrap();
            assert_eq!(json!(rows), json!([[n]]));
        }
    }

    // A larger step allowance must not waive the buffered scan's row cap.
    data.resize(max_rows + 2, 1);
    let limits = grant(header + (max_rows + 1) * row);
    let error = run(&agg, &data, &limits).unwrap_err();
    assert!(error.contains("record row budget"), "{error}");
    assert!(!error.contains("step_budget"), "{error}");
}

#[test]
fn packets_validate_filtered_fields_and_reject_truncation_without_rows() {
    let filtered = program("SELECT count(*) FROM sensor WHERE temperature > 1000");
    let mut invalid = DATA.to_vec();
    invalid[5..7].copy_from_slice(&(-101i16).to_le_bytes());
    let error = run(&filtered, &invalid, &RunLimits::default()).unwrap_err();
    assert!(error.contains("validation"), "{error}");
    for cut in [0, 1, 3, 4, DATA.len() - 1] {
        let error = run(&filtered, &DATA[..cut], &RunLimits::default()).unwrap_err();
        assert!(
            error.contains("truncated") || error.contains("incomplete"),
            "cut {cut}: {error}"
        );
    }
}

const MEASUREMENTS: &str = r#"meta: {id: measurements, endian: le}
seq:
  - {id: readings, type: reading, repeat: eos}
types:
  reading:
    seq:
      - {id: tick, type: s4}
      - {id: count_value, type: u4}
      - {id: level, type: f8}
"#;

#[test]
fn unit_conversion_preserves_the_sign_and_precision_of_each_input() {
    let program = program_with(
        MEASUREMENTS,
        "SELECT CAST(tick AS DOUBLE) * 0.001 AS seconds, \
         CAST(count_value AS DOUBLE) AS full_count, \
         CAST(CAST(count_value AS REAL) AS DOUBLE) AS rounded_count, \
         CAST(CAST(level AS REAL) AS DOUBLE) AS single_value FROM measurements",
    );
    let mut data = Vec::new();
    data.extend((-1250i32).to_le_bytes());
    data.extend(u32::MAX.to_le_bytes());
    data.extend(10.001f64.to_le_bytes());
    assert_eq!(
        run(&program, &data, &RunLimits::default()).unwrap()["rows"],
        json!([[
            -1.25,
            u32::MAX as f64,
            (u32::MAX as f32) as f64,
            10.001f32 as f64
        ]])
    );
    for ty in ["INTEGER", "BIGINT"] {
        let sql = format!("SELECT CAST(level AS {ty}) FROM measurements");
        assert!(compile_with_schema(&sql, MEASUREMENTS).is_err());
    }
}

#[test]
fn non_finite_results_abort_live_rows_but_not_dead_branches() {
    let mut data = Vec::new();
    for (tick, value) in [(0_i32, 1.25_f64), (1, f64::MAX)] {
        data.extend(tick.to_le_bytes());
        data.extend(0u32.to_le_bytes());
        data.extend(value.to_le_bytes());
    }
    let execute = |sql| {
        run(
            &program_with(MEASUREMENTS, sql),
            &data,
            &RunLimits::default(),
        )
    };
    for sql in [
        "SELECT CAST(level AS REAL) FROM measurements",
        "SELECT level * 2.0 FROM measurements",
        "SELECT tick FROM measurements WHERE CAST(level AS REAL) > 0.0",
    ] {
        let err = execute(sql).unwrap_err();
        assert!(err.contains("non-finite"), "{sql}: {err}");
    }
    assert_eq!(
        execute("SELECT CASE WHEN tick = 0 THEN CAST(level AS REAL) ELSE NULL END AS v FROM measurements").unwrap()["rows"],
        json!([[1.25], [null]])
    );
    assert_eq!(
        execute("SELECT level * 2.0 AS v FROM measurements WHERE tick = 0").unwrap()["rows"],
        json!([[2.5]])
    );
}

const UDP: &str = r#"meta: {id: udp_datagram, endian: be}
seq:
  - {id: src_port, type: u2}
  - {id: dst_port, type: u2}
  - {id: length, type: u2}
  - {id: checksum, type: u2}
  - {id: body, size: length - 8}
"#;

const STL: &str = r#"meta: {id: stl, endian: le}
seq:
  - {id: header, size: 80}
  - {id: num_triangles, type: u4}
  - {id: triangles, type: triangle, repeat: expr, repeat-expr: num_triangles}
types:
  triangle:
    seq:
      - {id: normal, type: vec3d}
      - {id: vertices, type: vec3d, repeat: expr, repeat-expr: 3}
      - {id: abr, type: u2}
  vec3d:
    seq:
      - {id: x, type: f4}
      - {id: y, type: f4}
      - {id: z, type: f4}
"#;

const SHX: &str = r#"meta: {id: shapefile_index, endian: le}
seq:
  - {id: header, type: file_header}
  - {id: records, type: record, repeat: eos}
types:
  file_header:
    seq:
      - {id: file_code, contents: [0, 0, 39, 10]}
      - {id: unused_field_1, contents: [0, 0, 0, 0]}
      - {id: unused_field_2, contents: [0, 0, 0, 0]}
      - {id: unused_field_3, contents: [0, 0, 0, 0]}
      - {id: unused_field_4, contents: [0, 0, 0, 0]}
      - {id: unused_field_5, contents: [0, 0, 0, 0]}
      - {id: file_length, type: s4be}
      - {id: version, contents: [232, 3, 0, 0]}
      - {id: shape_type, type: s4}
      - {id: bounding_box, type: bounds}
  record:
    seq:
      - {id: offset, type: s4be}
      - {id: content_length, type: s4be}
  bounds:
    seq:
      - {id: x, type: min_max}
      - {id: y, type: min_max}
      - {id: z, type: min_max}
      - {id: m, type: min_max}
  min_max:
    seq:
      - {id: min, type: f8be}
      - {id: max, type: f8be}
"#;

const UTMP: &str = r#"meta: {id: glibc_utmp, endian: le}
seq:
  - {id: records, size: 384, type: record, repeat: eos}
types:
  record:
    seq:
      - {id: ut_type, type: s4}
      - {id: pid, type: s4}
      - {id: line, type: str, encoding: UTF-8, size: 32}
      - {id: id, type: str, encoding: UTF-8, size: 4}
      - {id: user, type: str, encoding: UTF-8, size: 32}
      - {id: host, type: str, encoding: UTF-8, size: 256}
      - {id: exit, type: u4}
      - {id: session, type: s4}
      - {id: tv, type: timeval}
      - {id: addr_v6, size: 16}
      - {id: reserved, size: 20}
  timeval:
    seq:
      - {id: sec, type: u4}
      - {id: usec, type: s4}
"#;

#[test]
fn real_records_stream_identically_at_every_split_and_fail_closed() {
    let samples: [(&str, &str, &[u8], usize, usize); 4] = [
        (
            UDP,
            "SELECT count(*), sum(length) FROM udp_datagram",
            include_bytes!("../../../conformance/kaitai/real/files/isolated-test-net.udp"),
            35,
            4,
        ),
        (
            STL,
            "SELECT count(*), max(abr) FROM stl WHERE abr >= 0",
            include_bytes!("../../../conformance/kaitai/real/files/tetrahedron-numpy-stl.stl"),
            84,
            85,
        ),
        (
            SHX,
            "SELECT count(*), sum(content_length) FROM shapefile_index WHERE offset > 0",
            include_bytes!(
                "../../../conformance/kaitai/real/files/natural-earth-110m-countries.shx"
            ),
            100,
            0,
        ),
        (
            UTMP,
            "SELECT count(*), max(pid) FROM glibc_utmp WHERE pid >= 0",
            include_bytes!("../../../conformance/kaitai/real/files/fictional-multi.glibc.utmp"),
            384,
            8,
        ),
    ];
    for (schema, sql, data, cap, corrupt) in samples {
        let plan = program_with(schema, sql);
        let limits = RunLimits::default();
        let expected = plan
            .run(&HostCatalog::new().with_input(data), &limits)
            .unwrap_or_else(|e| panic!("{sql}: {e}"));
        let catalog = HostCatalog::new().with_input([]);
        let bound = plan.bind(&catalog).unwrap();
        assert!(bound.supports_streaming(Backend::Jit), "{sql}");
        let opts = StreamOptions {
            chunk_bytes: data.len(),
            max_record_bytes: cap,
            max_input_bytes: data.len() as u64 + 1,
            window_rows: None,
        };
        for split in 0..=data.len() {
            let mut stream = bound
                .stream(
                    Backend::Jit,
                    &limits,
                    StreamOptions {
                        chunk_bytes: if split == 0 { 1 } else { data.len() },
                        ..opts
                    },
                )
                .unwrap();
            for chunk in [&data[..split], &data[split..]] {
                stream.push(chunk, |_| panic!("premature result")).unwrap();
                assert!(stream.peak_retained_bytes() <= 2 * cap);
            }
            let mut rows = Vec::new();
            stream
                .finish(|execution| {
                    assert_eq!(execution.backend, Backend::Jit);
                    rows.extend(execution.rows);
                    Ok(())
                })
                .unwrap();
            assert_eq!(rows, expected, "{sql} split {split}");
        }

        let mut invalid = data.to_vec();
        if schema == STL {
            invalid[84..88].copy_from_slice(&f32::NAN.to_le_bytes());
        } else {
            invalid[corrupt] = 255;
        }
        for chunk_bytes in [1, 13, data.len()] {
            let opts = StreamOptions {
                chunk_bytes,
                ..opts
            };
            for bad in [
                &data[..data.len() - 1],
                &invalid[..],
                &[data, &[0]].concat(),
            ] {
                let result = bound
                    .stream(Backend::Jit, &limits, opts)
                    .unwrap()
                    .read_from(bad, |_| panic!("premature result"));
                assert!(result.is_err(), "{sql} chunk {chunk_bytes}");
            }
            let too_small = StreamOptions {
                max_record_bytes: cap - 1,
                ..opts
            };
            if let Ok(stream) = bound.stream(Backend::Jit, &limits, too_small) {
                assert!(stream.read_from(data, |_| panic!("over budget")).is_err());
            }
        }
    }
}

#[test]
fn visible_prefix_text_survives_reused_chunk_storage() {
    let schema = r#"meta: {id: labels, endian: le}
seq:
  - {id: tag, type: str, encoding: UTF-8, size: 3}
  - {id: samples, type: sample, repeat: eos}
types:
  sample:
    seq:
      - {id: value, type: u1}
"#;
    let program = program_with(schema, "SELECT count(*) FROM labels WHERE tag = 'abc'");
    let catalog = HostCatalog::new().with_input([]);
    let bound = program.bind(&catalog).unwrap();
    let mut stream = bound
        .stream(
            Backend::Jit,
            &RunLimits::default(),
            StreamOptions {
                chunk_bytes: 3,
                max_record_bytes: 3,
                max_input_bytes: 9,
                window_rows: None,
            },
        )
        .unwrap();
    let mut storage = *b"abc";
    stream
        .push(&storage, |_| panic!("premature result"))
        .unwrap();
    storage.fill(0xff);
    stream
        .push(&storage, |_| panic!("premature result"))
        .unwrap();
    stream
        .push(&storage, |_| panic!("premature result"))
        .unwrap();
    let mut rows = vec![];
    stream
        .finish(|execution| {
            rows.extend(execution.rows);
            Ok(())
        })
        .unwrap();
    assert_eq!(json!(rows), json!([[6]]));
}

fn frozen(path: &str) -> Value {
    serde_json::from_str(path).unwrap()
}

#[test]
fn udp_dynamic_payload_matches_real_input_and_all_filtered_query() {
    let data = include_bytes!("../../../conformance/kaitai/real/files/isolated-test-net.udp");
    let projected = program_with(
        UDP,
        "SELECT src_port, dst_port, length, checksum FROM udp_datagram",
    );
    assert_eq!(
        run(&projected, data, &RunLimits::default()).unwrap()["rows"],
        json!([[42423, 42424, 35, 33849]])
    );
    let filtered = program_with(UDP, "SELECT count(*) FROM udp_datagram WHERE src_port = 0");
    assert_eq!(
        run(&filtered, data, &RunLimits::default()).unwrap()["rows"],
        json!([[0]])
    );
    for cut in [0, 1, 7, 19, data.len() - 1] {
        let error = run(&filtered, &data[..cut], &RunLimits::default()).unwrap_err();
        assert!(
            error.contains("truncated") || error.contains("incomplete"),
            "cut {cut}: {error}"
        );
    }
}

#[test]
fn stl_header_count_nested_repeats_and_float_checks_match_real_input() {
    let data = include_bytes!("../../../conformance/kaitai/real/files/tetrahedron-numpy-stl.stl");
    let projected = program_with(STL, "SELECT num_triangles, abr FROM stl");
    assert_eq!(
        run(&projected, data, &RunLimits::default()).unwrap()["rows"],
        json!([[4, 0], [4, 0], [4, 0], [4, 0]])
    );
    let filtered = program_with(STL, "SELECT count(*) FROM stl WHERE abr <> 0");
    assert_eq!(
        run(&filtered, data, &RunLimits::default()).unwrap()["rows"],
        json!([[0]])
    );
    let mut non_finite = data.to_vec();
    non_finite[84..88].copy_from_slice(&f32::INFINITY.to_le_bytes());
    assert!(run(&filtered, &non_finite, &RunLimits::default()).is_err());
    let mut unchecked = data[..84].to_vec();
    unchecked[80..84].copy_from_slice(&u32::MAX.to_le_bytes());
    assert!(run(&filtered, &unchecked, &RunLimits::default()).is_err());
}

#[test]
fn shx_header_magic_mixed_endian_and_eos_rows_match_frozen_columns() {
    let data =
        include_bytes!("../../../conformance/kaitai/real/files/natural-earth-110m-countries.shx");
    let expected = frozen(include_str!("../../../conformance/kaitai/real/expected/shapefile-index-natural-earth-110m-countries.json"));
    let expected_rows = expected["rows"]
        .as_array()
        .unwrap()
        .iter()
        .map(|row| json!([row[17].clone(), row[18].clone()]))
        .collect::<Vec<_>>();
    let projected = program_with(SHX, "SELECT offset, content_length FROM shapefile_index");
    assert_eq!(
        run(&projected, data, &RunLimits::default()).unwrap()["rows"],
        Value::Array(expected_rows)
    );
    let filtered = program_with(SHX, "SELECT count(*) FROM shapefile_index WHERE offset < 0");
    assert_eq!(
        run(&filtered, data, &RunLimits::default()).unwrap()["rows"],
        json!([[0]])
    );
    let mut bad_magic = data.to_vec();
    bad_magic[0] = 1;
    assert!(run(&filtered, &bad_magic, &RunLimits::default())
        .unwrap_err()
        .contains("validation"));
}

#[test]
fn utmp_bounded_groups_nested_integers_and_text_checks_match_frozen_columns() {
    let data = include_bytes!("../../../conformance/kaitai/real/files/fictional-multi.glibc.utmp");
    let expected = frozen(include_str!(
        "../../../conformance/kaitai/real/expected/glibc-utmp-fictional-multi.json"
    ));
    let expected_rows = expected["rows"]
        .as_array()
        .unwrap()
        .iter()
        .map(|row| {
            json!([
                row[0].clone(),
                row[1].clone(),
                row[7].clone(),
                row[8].clone(),
                row[9].clone()
            ])
        })
        .collect::<Vec<_>>();
    let projected = program_with(
        UTMP,
        "SELECT ut_type, pid, session, tv_sec, tv_usec FROM glibc_utmp",
    );
    assert_eq!(
        run(&projected, data, &RunLimits::default()).unwrap()["rows"],
        Value::Array(expected_rows)
    );
    let filtered = program_with(UTMP, "SELECT count(*) FROM glibc_utmp WHERE pid < 0");
    assert_eq!(
        run(&filtered, data, &RunLimits::default()).unwrap()["rows"],
        json!([[0]])
    );
    assert!(run(&filtered, &data[..data.len() - 1], &RunLimits::default()).is_err());
    let mut invalid_utf8 = data.to_vec();
    invalid_utf8[8] = 0xff;
    assert!(run(&filtered, &invalid_utf8, &RunLimits::default())
        .unwrap_err()
        .contains("validation"));
}

const CONDITIONAL_GROUP: &str = r#"meta: {id: conditional, endian: le}
seq:
  - {id: present, type: u1}
  - {id: grouped, type: group, if: present > 0}
types:
  group:
    seq:
      - {id: x, type: u1}
    instances:
      positive: {value: x > 0}
"#;

const BOUNDED_GROUP: &str = r#"meta: {id: bounded, endian: le}
seq:
  - {id: n, type: u1}
  - {id: packet, type: packet, size: n}
  - {id: tail, type: u1}
types:
  packet:
    seq:
      - {id: a, type: u1, valid: {expr: _io.pos == 1}}
    instances:
      size: {value: _io.size}
"#;

#[test]
fn skipped_group_consumes_nothing_and_preserves_computed_boolean_type() {
    let program = program_with(
        CONDITIONAL_GROUP,
        "SELECT present, grouped_x, grouped_positive FROM conditional",
    );
    assert_eq!(
        run(&program, &[0], &RunLimits::default()).unwrap()["rows"],
        json!([[0, null, null]])
    );
    assert_eq!(
        run(&program, &[1, 7], &RunLimits::default()).unwrap()["rows"],
        json!([[1, 7, true]])
    );
    assert!(run(&program, &[0, 0], &RunLimits::default()).is_err());
}

#[test]
fn bounded_group_uses_local_position_length_and_parent_padding() {
    let program = program_with(
        BOUNDED_GROUP,
        "SELECT n, packet_a, packet_size, tail FROM bounded",
    );
    assert_eq!(
        run(&program, &[3, 7, 0, 0, 9], &RunLimits::default()).unwrap()["rows"],
        json!([[3, 7, 3, 9]])
    );
    assert!(run(&program, &[4, 7, 0, 0, 9], &RunLimits::default()).is_err());
}

fn normalized(value: &Value) -> Value {
    match value {
        Value::Number(number) => json!(number.as_f64().unwrap()),
        Value::Array(values) => Value::Array(values.iter().map(normalized).collect()),
        Value::Object(values) => Value::Object(
            values
                .iter()
                .map(|(key, value)| (key.clone(), normalized(value)))
                .collect(),
        ),
        _ => value.clone(),
    }
}

fn assert_full(schema: &str, data: &[u8], expected: Value) {
    let program = Program::load(&compile(schema).unwrap()).unwrap();
    let actual = run(&program, data, &RunLimits::default()).unwrap();
    assert_eq!(actual["columns"], expected["columns"]);
    assert_eq!(normalized(&actual["rows"]), normalized(&expected["rows"]));
}

#[test]
fn original_layouts_project_every_column_with_owned_results() {
    assert_full(
        UDP,
        include_bytes!("../../../conformance/kaitai/real/files/isolated-test-net.udp"),
        frozen(include_str!(
            "../../../conformance/kaitai/real/expected/udp-isolated-test-net.json"
        )),
    );
    assert_full(
        STL,
        include_bytes!("../../../conformance/kaitai/real/files/tetrahedron-numpy-stl.stl"),
        frozen(include_str!(
            "../../../conformance/kaitai/real/expected/stl-numpy-stl-tetrahedron.json"
        )),
    );
    assert_full(
        SHX,
        include_bytes!("../../../conformance/kaitai/real/files/natural-earth-110m-countries.shx"),
        frozen(include_str!(
            "../../../conformance/kaitai/real/expected/shapefile-index-natural-earth-110m-countries.json"
        )),
    );
    assert_full(
        UTMP,
        include_bytes!("../../../conformance/kaitai/real/files/fictional-multi.glibc.utmp"),
        frozen(include_str!(
            "../../../conformance/kaitai/real/expected/glibc-utmp-fictional-multi.json"
        )),
    );
}

#[test]
fn record_checked_division_modulus_and_short_circuit() {
    let schema = r#"meta: {id: ratios, endian: le}
seq:
  - {id: a, type: s1}
  - {id: b, type: s1}
instances:
  quotient: {value: a / b}
  remainder: {value: a % b}
"#;
    let q = program_with(schema, "SELECT quotient, remainder FROM ratios");
    let limits = RunLimits::default();
    assert_eq!(
        run(&q, &[249, 3], &limits).unwrap()["rows"],
        json!([[-2, 2]])
    );
    for bytes in [[1, 0], [1, 255]] {
        assert!(run(&q, &bytes, &limits).is_err());
    }
    let guarded = r#"meta: {id: guards}
seq:
  - {id: n, type: u1}
instances:
  a: {value: 'n != 0 and 1 / n == 1'}
  b: {value: 'n == 0 or 1 / n == 1'}
"#;
    let q = program_with(guarded, "SELECT a, b FROM guards");
    assert_eq!(
        run(&q, &[0], &limits).unwrap()["rows"],
        json!([[false, true]])
    );
    assert_eq!(
        run(&q, &[1], &limits).unwrap()["rows"],
        json!([[true, true]])
    );
}
