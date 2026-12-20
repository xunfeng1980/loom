#![cfg(feature = "frontend")]

use loom_sql::{
    distribution::{compile as compile_sql, compile_with_schema, kaitai::compile},
    MAX_SQL,
};
use prost::Message;
use substrait_prost::Plan;

const SCHEMA: &str = include_str!("../../../assets/program-distribution/sensor.ksy");

#[test]
fn repeated_sensor_field_compiles_deterministically_to_l2s1() {
    let plan = compile(SCHEMA).unwrap();
    let explicit = r#"
seq: [{type: 's4le', repeat: eos, id: temperature}]
meta: {id: alternate} # No inherited byte order needed
"#;
    assert_eq!(plan, compile(explicit).unwrap());
    let decoded = Plan::decode(plan.as_slice()).unwrap();
    assert_eq!(decoded.version.unwrap().producer, "substrait-l2core/1");
}

#[test]
fn equivalent_signed_and_unsigned_layouts_have_stable_plan_bytes() {
    for kind in ["s1", "u1", "s2le"] {
        let source =
            format!("meta: {{id: packet}}\nseq: [{{id: raw_1, type: {kind}, repeat: eos}}]");
        let plan = compile(&source).unwrap();
        assert_eq!(plan, compile(&source).unwrap());
        if kind == "s2le" {
            let inherited = SCHEMA.replace("temperature", "raw_1").replace("s4", "s2");
            assert_eq!(plan, compile(&inherited).unwrap());
        }
    }
}

#[test]
fn sql_and_kaitai_producers_match_versioned_l2s1_fixtures() {
    let fixture =
        |name| std::fs::read(format!("../../conformance/v1/plans/{name}.substrait")).unwrap();
    assert_eq!(
        compile_sql(include_str!(
            "../../../assets/program-distribution/analyze.sql"
        ))
        .unwrap(),
        fixture("sensor")
    );
    assert_eq!(compile(SCHEMA).unwrap(), fixture("temperature"));
    for name in ["sensor", "fixed", "variable"] {
        assert_eq!(
            compile_with_schema(
                include_str!("../../../assets/program-distribution/kaitai/analyze.sql"),
                &std::fs::read_to_string(format!(
                    "../../assets/program-distribution/kaitai/{name}.ksy"
                ))
                .unwrap(),
            )
            .unwrap(),
            fixture(if name == "sensor" { "packets" } else { name })
        );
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
