#![cfg(feature = "frontend")]

use loom_sql::{
    distribution::{
        compile as compile_sql, compile_with_schema,
        kaitai::{compile, MAX_KSY},
    },
    MAX_SQL,
};
use prost::Message;
use substrait_prost::Plan;

const SCHEMA: &str = include_str!("../../../assets/program-distribution/sensor.ksy");

fn decoded(source: &str) -> loom_substrait_scan::record::Input {
    let mut plan = Plan::decode(compile(source).unwrap().as_slice()).unwrap();
    plan.execution_behavior = None;
    loom_substrait_scan::record::verify_input(&plan.encode_to_vec()).unwrap()
}

#[test]
fn ksy_budget_is_independent_and_display_metadata_is_inert() {
    let annotated = format!(
        "{SCHEMA}to-string: temperature.to_s\n-webide-representation: '{{temperature}}'\n#{}",
        "k".repeat(MAX_SQL)
    );
    assert_eq!(compile(SCHEMA).unwrap(), compile(&annotated).unwrap());
    assert!(compile(&annotated.replace("to-string", "to-runtime")).is_err());
    assert!(compile(&format!("{SCHEMA}#{}", "k".repeat(MAX_KSY))).is_err());
}

#[cfg(feature = "jit")]
#[test]
fn boolean_guards_require_exactly_the_operands_they_evaluate() {
    use substrait_l2core::{HostCatalog, Program, RunLimits};
    for (op, left, expected) in [("and", "n != 0", false), ("or", "n == 0", true)] {
        let source = format!(
            r#"
meta: {{id: example}}
seq:
  - {{id: n, type: u1}}
  - {{id: extra, type: u1, if: n > 1}}
instances:
  answer: {{value: '{left} {op} extra == 0'}}
"#
        );
        let plan = Program::load(&compile(&source).unwrap()).unwrap();
        let run =
            |input: &[u8]| plan.run(&HostCatalog::new().with_input(input), &RunLimits::default());
        assert_eq!(
            serde_json::json!(run(&[0]).unwrap()),
            serde_json::json!([[0, null, expected]])
        );
        assert_eq!(
            serde_json::json!(run(&[2, 0]).unwrap()),
            serde_json::json!([[2, 0, true]])
        );
        assert!(run(&[1])
            .unwrap_err()
            .to_string()
            .contains("record expression failed"));
    }
}

#[test]
fn a_switched_integer_can_size_the_next_field() {
    use loom_substrait_scan::record::Value::{Int, Null, Text};
    let source = r#"
meta: {id: sample}
seq:
  - {id: tag, type: u1}
  - id: count
    type:
      switch-on: tag
      cases: {1: u1, _: u2be}
  - {id: body, size: count}
"#;
    let input = decoded(source);
    for (data, expected) in [
        (&[1, 1, 2][..], [Int(1), Int(1), Null, Text("02".into())]),
        (&[2, 0, 1, 3][..], [Int(2), Null, Int(1), Text("03".into())]),
    ] {
        let mut rows = vec![];
        input
            .visit(data, 1, 4, |row| {
                rows.push(row.to_vec());
                Ok(())
            })
            .unwrap();
        assert_eq!(rows, [expected]);
        assert!(input
            .visit(&data[..data.len() - 1], 1, 4, |_| Ok(()))
            .is_err());
    }
}

#[test]
fn sizeof_and_forward_instances_are_checked_at_first_use() {
    use loom_substrait_scan::record::Value::{Int, Text};
    let source = r#"
meta: {id: sample}
seq:
  - {id: magic, size: 2, contents: "AB"}
  - {id: len, type: u1}
  - {id: text, type: str, encoding: ASCII, size: payload}
instances:
  payload: {value: len - header}
  header: {value: magic._sizeof + len._sizeof}
"#;
    let layout = decoded(source);
    layout
        .visit(b"AB\x05hi", 1, 20, |row| {
            assert_eq!(
                row,
                &[
                    Text("4142".into()),
                    Int(5),
                    Int(3),
                    Int(2),
                    Text("hi".into())
                ]
            );
            Ok(())
        })
        .unwrap();
    for bad in [
        source.replace("size: 2", "size: 3"),
        source.replace("len - header", "text._sizeof"),
        source.replace("len - header", "payload"),
        source.replace("magic._sizeof", "payload"),
        source.replace("magic._sizeof", "_io.pos"),
    ] {
        assert!(compile(&bad).is_err(), "{bad}");
    }
}

#[test]
fn nested_repeats_null_pad_and_reject_overflow_including_unread_substream_bytes() {
    use loom_substrait_scan::record::Value::{Int, Null};
    let base = r#"
meta: {id: example}
seq:
  - {id: len, type: u1}
  - {id: group, type: numbers, size: len}
  - {id: tail, type: u1}
types:
  numbers:
    seq:
      - {id: xs, type: u1, repeat: eos}
"#;
    assert!(compile(&base.replace("type: u1, repeat", "type: b4, repeat")).is_err());
    assert!(
        compile("meta: {id: bits}\nseq: [{id: flag, type: b1, valid: {expr: _io.eof}}]").is_err()
    );
    for mode in [
        "eos",
        "expr, repeat-expr: _parent.len",
        "until, repeat-until: _ == 0",
    ] {
        let layout = decoded(&base.replace("repeat: eos", &format!("repeat: {mode}")));
        let mut rows = vec![];
        layout
            .visit(&[2, 7, 0, 9], 1, 0, |row| {
                rows.push(row.to_vec());
                Ok(())
            })
            .unwrap();
        assert_eq!(rows, [[Int(2), Int(7), Int(0), Null, Null, Int(9)]]);
        assert!(layout
            .visit(&[5, 1, 2, 3, 4, 0, 9], 1, 0, |_| Ok(()))
            .is_err());
        assert!(layout.visit(&[2, 7], 1, 0, |_| Ok(())).is_err());
        #[cfg(feature = "jit")]
        {
            use substrait_l2core::{HostCatalog, Program, RunLimits};
            let bytes = compile_with_schema(
                "SELECT tail FROM example",
                &base.replace("repeat: eos", &format!("repeat: {mode}")),
            )
            .unwrap();
            let program = Program::load(&bytes).unwrap();
            let run = |input: &[u8]| {
                program.run(&HostCatalog::new().with_input(input), &RunLimits::default())
            };
            assert_eq!(
                serde_json::json!(run(&[2, 7, 0, 9]).unwrap()),
                serde_json::json!([[9]])
            );
            let failure = run(&[5, 1, 2, 3, 4, 0, 9]).unwrap_err().to_string();
            assert!(failure.contains("validation"), "{mode}: {failure}");
        }
    }
}

#[test]
fn explicit_imports_are_bounded_and_never_reach_the_wire() {
    use loom_sql::distribution::kaitai::{compile_with_imports, MAX_IMPORTS};
    use std::collections::BTreeMap;
    let schema = "meta: {id: demo, imports: [/lib/container]}\nseq: [{id: packet, type: packet}]";
    let container = "meta: {id: packet, imports: [value]}\nseq: [{id: part, type: leaf}]";
    let leaf = "meta: {id: leaf, endian: be}\nseq: [{id: n, type: u2, valid: 42}]";
    let imports = BTreeMap::from([
        ("lib/container".to_owned(), container.to_owned()),
        ("lib/value".to_owned(), leaf.to_owned()),
    ]);
    let plan = compile_with_imports(schema, &imports, None).unwrap();
    let inline = "meta: {id: demo}\nseq: [{id: packet, type: packet}]\ntypes:\n  packet:\n    seq: [{id: part, type: leaf}]\n  leaf:\n    seq: [{id: n, type: u2be, valid: 42}]";
    assert_eq!(plan, compile(inline).unwrap());
    assert!(!String::from_utf8_lossy(&plan).contains("lib/container"));
    assert!(compile_with_imports(schema, &imports, Some("SELECT packet_part_n FROM demo")).is_ok());
    for bad in [
        "../value",
        "a//b",
        "x\\y",
        "https://host/secret",
        "/lib/missing",
    ] {
        assert!(
            compile_with_imports(&schema.replace("/lib/container", bad), &imports, None).is_err()
        );
    }
    for bad in [
        container.replace("packet", "demo"),
        container.replace("value", "container"),
    ] {
        let mut invalid = imports.clone();
        invalid.insert("lib/container".into(), bad);
        assert!(compile_with_imports(schema, &invalid, None).is_err());
    }
    let many = (0..=MAX_IMPORTS)
        .map(|i| (i.to_string(), leaf.to_owned()))
        .collect();
    assert!(compile_with_imports(schema, &many, None).is_err());
}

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
        format!("{SCHEMA}#{}", "a".repeat(MAX_KSY)),
        "[".repeat(MAX_SQL),
    ] {
        assert!(
            compile(&source).is_err(),
            "unexpectedly compiled {source:?}"
        );
    }
}
