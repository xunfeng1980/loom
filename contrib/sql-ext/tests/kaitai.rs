#![cfg(feature = "frontend")]

use loom_sql::{
    distribution::{fallibility::Risk, kaitai::compile, Capability, HostPolicy, Program},
    Backend, Cell, Limits, MAX_SQL,
};

const SCHEMA: &str = include_str!("../../../assets/program-distribution/sensor.ksy");
const SENSOR: &[u8] = include_bytes!("../../../assets/program-distribution/sensor.bin");
const SECOND: &[u8] = include_bytes!("../../../assets/program-distribution/sensor2.bin");

const ENGINES: &[Backend] = &[
    Backend::Interpreter,
    #[cfg(feature = "jit")]
    Backend::Jit,
    #[cfg(all(feature = "duckdb", feature = "jit"))]
    Backend::DuckDb,
];

fn check_rows(program: &Program, bytes: &[u8], values: &[i64]) {
    let rows: Vec<_> = values.iter().map(|&v| [Cell::Int(v)]).collect();
    for &backend in ENGINES {
        let result = program
            .run_with_backend(Some(bytes), backend, &Limits::default())
            .unwrap_or_else(|e| panic!("{backend:?}: {e:#}"));
        assert_eq!(result.backend, backend);
        assert_eq!(result.rows, rows, "{backend:?}");
    }
}

#[test]
fn repeated_sensor_field_compiles_without_data_and_rebinds() {
    let plan = compile(SCHEMA).unwrap();
    let explicit = r#"
seq: [{type: 's4le', repeat: eos, id: temperature}]
meta: {id: alternate} # No inherited byte order needed
"#;
    // Both layouts describe the same output column and byte contract.
    assert_eq!(plan, compile(explicit).unwrap());
    let program = Program::load(&plan).unwrap();
    assert_eq!(program.columns().unwrap(), ["temperature"]);
    assert_eq!(
        program.requirements().capabilities,
        [Capability::Decode].into()
    );
    assert!(program.requirements().functions.is_empty());
    assert!(HostPolicy::default().authorize(&program).is_err());
    let report = program.fallibility();
    assert_eq!(report.risks, [Risk::InvalidInput].into());
    assert!(!report.outputs[0].nullable);
    check_rows(&program, SENSOR, &[-5, 18, 20, 24, 31]);
    check_rows(&program, SECOND, &[33, 16, 28, 50, 21, 19]);
    let limits = Limits::default();
    for &backend in ENGINES {
        for input in [None, Some(&[][..]), Some(&SENSOR[..3]), Some(&SENSOR[..19])] {
            assert!(program.run_with_backend(input, backend, &limits).is_err());
        }
        let tight = Limits {
            max_steps: 4,
            ..limits
        };
        assert!(program
            .run_with_backend(Some(SENSOR), backend, &tight)
            .is_err());
    }
    check_rows(&program, &i32::MIN.to_le_bytes(), &[i32::MIN.into()]);
}

#[test]
fn signed_and_unsigned_reads_preserve_width_and_order() {
    for (kind, bytes, values) in [
        ("s1", &[128, 127, 255, 0][..], &[-128, 127, -1, 0][..]),
        ("u1", &[128, 127, 255, 0], &[128, 127, 255, 0]),
        ("s2le", &[0, 128, 255, 127, 1, 2], &[-32768, 32767, 513]),
    ] {
        let source =
            format!("meta: {{id: packet}}\nseq: [{{id: raw_1, type: {kind}, repeat: eos}}]");
        let plan = compile(&source).unwrap();
        let program = Program::load(&plan).unwrap();
        assert_eq!(program.columns().unwrap(), ["raw_1"]);
        check_rows(&program, bytes, values);
        if kind == "s2le" {
            let inherited = SCHEMA.replace("temperature", "raw_1").replace("s4", "s2");
            assert_eq!(plan, compile(&inherited).unwrap());
            assert!(program.run(Some(&bytes[..5]), &Limits::default()).is_err());
        }
    }
}

#[test]
fn rejects_unsupported_or_ambiguous_schemas() {
    for source in [
        String::new(),
        "seq: []".into(),
        SCHEMA.replace("  id: sensor\n", ""),
        SCHEMA.replace("sensor", "9invalid"),
        SCHEMA.replace("temperature", "null"),
        SCHEMA.replace("temperature", "bad-name"),
        SCHEMA.replace("temperature", &"x".repeat(65)),
        SCHEMA.replace("temperature", "x FROM secret"),
        SCHEMA.replace("  endian: le\n", ""),
        SCHEMA.replace("endian: le", "endian: unknown"),
        SCHEMA.replace("s4", "s3be"),
        SCHEMA.replace("s4", "u5"),
        SCHEMA.replace("s4", "custom_type"),
        SCHEMA.replace("s4", "{switch-on: flag}"),
        SCHEMA.replace("repeat: eos", "repeat: expr"),
        SCHEMA.replace("repeat: eos", "repeat: expr\n    repeat-expr: missing"),
        SCHEMA.replace("repeat: eos", "repeat: until"),
        SCHEMA.replace("sensor", "sensor\n  id: other"),
        SCHEMA.replace("sensor", "sensor\n  imports: [other]"),
        SCHEMA.replace("temperature", "&field temperature"),
        SCHEMA.replace("temperature", "!!str temperature"),
        format!("{SCHEMA}    type: s4\n"),
        format!("{SCHEMA}    if: flag\n"),
        format!("{SCHEMA}    size: 4\n"),
        format!("{SCHEMA}    process: xor(42)\n"),
        format!("{SCHEMA}  - id: extra\n    type: s1\n"),
        format!("{SCHEMA}types: []\n"),
        format!("{SCHEMA}instances: []\n"),
        format!("{SCHEMA}meta: {{id: other}}\n"),
        format!("{SCHEMA}---\n{SCHEMA}"),
        format!("{SCHEMA}\0"),
        format!("{SCHEMA}#{}", "a".repeat(MAX_SQL)),
        "[".repeat(MAX_SQL),
    ] {
        assert!(
            compile(&source).is_err(),
            "unexpectedly compiled {source:?}"
        );
    }
}
