#![cfg(feature = "jit")]

use prost::Message;
use substrait_l2core::{
    builder::{self, field, sort, PlanBuilder},
    proto::{sort_field::SortDirection, Plan, Type},
    record::{
        record_field::Kind, record_input::Repeat, record_term::Kind as Term, RecordExpr,
        RecordField, RecordInput, RecordOp, RecordTerm,
    },
    Backend, Cell, HostCatalog, Program, RunLimits,
};

fn names(fields: &[RecordField]) -> Vec<String> {
    fields
        .iter()
        .filter(|field| !field.hidden && field.kind() != Kind::Group)
        .map(|field| field.name.clone())
        .collect()
}

fn program(layout: &RecordInput) -> Program {
    let plan = PlanBuilder::new().root(builder::record(layout).unwrap(), names(&layout.row));
    Program::load(&plan.encode_to_vec()).unwrap()
}

fn run(program: &Program, data: &[u8]) -> Vec<Vec<Cell>> {
    program
        .run(&HostCatalog::new().with_input(data), &RunLimits::default())
        .unwrap()
}

fn expr(terms: &[Term]) -> Option<RecordExpr> {
    Some(RecordExpr {
        terms: terms
            .iter()
            .map(|&kind| RecordTerm { kind: Some(kind) })
            .collect(),
    })
}

fn op(op: RecordOp) -> Term {
    Term::Op(op.into())
}

#[test]
fn every_integer_width_preserves_endianness_and_signedness() {
    use Kind::*;
    let kinds = [
        U1, S1, U2le, U2be, S2le, S2be, U4le, U4be, S4le, S4be, U8le, U8be, S8le, S8be,
    ];
    let labels = [
        "u1", "s1", "u2le", "u2be", "s2le", "s2be", "u4le", "u4be", "s4le", "s4be", "u8le", "u8be",
        "s8le", "s8be",
    ];
    let layout = RecordInput {
        row: kinds
            .iter()
            .zip(labels)
            .map(|(&kind, name)| RecordField {
                name: name.into(),
                kind: kind.into(),
                ..Default::default()
            })
            .collect(),
        repeat: Repeat::Eos.into(),
        ..Default::default()
    };
    let mut data = vec![255, 128];
    data.extend(0xfedcu16.to_le_bytes());
    data.extend(0x1234u16.to_be_bytes());
    data.extend((-32767i16).to_le_bytes());
    data.extend((-12345i16).to_be_bytes());
    data.extend(0x87654321u32.to_le_bytes());
    data.extend(0x89abcdefu32.to_be_bytes());
    data.extend(i32::MIN.to_le_bytes());
    data.extend((-2_000_000_001i32).to_be_bytes());
    let u8le_offset = data.len();
    data.extend((i64::MAX as u64).to_le_bytes());
    let u8be_offset = data.len();
    data.extend(0x0123456789abcdefu64.to_be_bytes());
    data.extend(i64::MIN.to_le_bytes());
    data.extend((-1_234_567_891i64).to_be_bytes());
    assert_eq!(data.len(), 58);

    let program = program(&layout);
    assert_eq!(
        run(&program, &data),
        [[
            Cell::Int(255),
            Cell::Int(-128),
            Cell::Int(0xfedc),
            Cell::Int(0x1234),
            Cell::Int(-32767),
            Cell::Int(-12345),
            Cell::Int(0x87654321),
            Cell::Int(0x89abcdef),
            Cell::Int(i32::MIN.into()),
            Cell::Int(-2_000_000_001),
            Cell::Int(i64::MAX),
            Cell::Int(0x0123456789abcdef),
            Cell::Int(i64::MIN),
            Cell::Int(-1_234_567_891),
        ]]
    );

    for (offset, label) in [(u8le_offset + 7, "u8le"), (u8be_offset, "u8be")] {
        let mut overflow = data.clone();
        overflow[offset] |= 0x80;
        let error = program
            .run(
                &HostCatalog::new().with_input(overflow),
                &RunLimits::default(),
            )
            .unwrap_err()
            .to_string();
        assert!(
            error.contains(&format!("field {label}: unsigned value exceeds i64")),
            "{error}"
        );
    }
}

#[test]
fn hidden_group_fields_are_checked_and_charge_exact_steps() {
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
                valid: expr(&[op(RecordOp::Current), Term::Integer(1), op(RecordOp::Le)]),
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
    let plan = PlanBuilder::new().root(builder::record(&layout).unwrap(), vec!["n".into()]);
    let program = Program::load(&plan.encode_to_vec()).unwrap();
    let mut data = [0u8; 18];
    data[8] = 4;
    data[16] = 1;
    data[17] = 8;
    let catalog = HostCatalog::new().with_input(data);
    let bound = program.bind(&catalog).unwrap();
    let usage = bound.usage_upper(Backend::Jit).unwrap();
    assert_eq!(usage.steps, 12);
    assert_eq!(
        bound
            .run_with_backend(
                Backend::Jit,
                &RunLimits {
                    max_steps: 11,
                    ..RunLimits::default()
                },
            )
            .unwrap_err()
            .code(),
        "step_budget"
    );
    assert_eq!(
        bound
            .run_with_backend(
                Backend::Jit,
                &RunLimits {
                    max_steps: 12,
                    ..RunLimits::default()
                },
            )
            .unwrap()
            .rows,
        [[Cell::Int(4)], [Cell::Int(8)]]
    );

    for (tag, reason) in [
        (2u64, "record validation failed"),
        (u64::MAX, "unsigned value exceeds i64"),
    ] {
        data[9..17].copy_from_slice(&tag.to_be_bytes());
        let error = program
            .run(&HostCatalog::new().with_input(data), &RunLimits::default())
            .unwrap_err()
            .to_string();
        assert!(
            error.contains(&format!("record 1 field tag: {reason}")),
            "{error}"
        );
    }
}

#[test]
fn required_bigint_sort_uses_the_full_signed_domain() {
    let layout = RecordInput {
        row: vec![
            RecordField {
                name: "timestamp".into(),
                kind: Kind::S8le.into(),
                ..Default::default()
            },
            RecordField {
                name: "temperature".into(),
                kind: Kind::S2le.into(),
                ..Default::default()
            },
        ],
        repeat: Repeat::Eos.into(),
        ..Default::default()
    };
    let read = builder::record(&layout).unwrap();
    let plan = PlanBuilder::new().root(
        sort(read, vec![(field(0), SortDirection::AscNullsLast)]),
        vec!["timestamp".into(), "temperature".into()],
    );
    let program = Program::load(&plan.encode_to_vec()).unwrap();
    let data = [i64::MAX, i64::MIN, 0]
        .into_iter()
        .zip([-100i16, 0, 20])
        .flat_map(|(timestamp, temperature)| {
            timestamp
                .to_le_bytes()
                .into_iter()
                .chain(temperature.to_le_bytes())
        })
        .collect::<Vec<_>>();
    assert_eq!(
        run(&program, &data),
        [
            [Cell::Int(i64::MIN), Cell::Int(0)],
            [Cell::Int(0), Cell::Int(20)],
            [Cell::Int(i64::MAX), Cell::Int(-100)],
        ]
    );
}

#[test]
fn generic_float_aggregate_is_rejected_without_auto_fallback() {
    let layout = RecordInput {
        row: vec![RecordField {
            name: "x".into(),
            kind: Kind::F8le.into(),
            ..Default::default()
        }],
        repeat: Repeat::Eos.into(),
        ..Default::default()
    };
    let mut builder = PlanBuilder::new();
    let output = Type {
        kind: Some(substrait_l2core::proto::r#type::Kind::Fp64(
            substrait_l2core::proto::r#type::Fp64 {
                nullability: substrait_l2core::proto::r#type::Nullability::Nullable as i32,
                ..Default::default()
            },
        )),
    };
    let sum = builder.measure("arithmetic", "sum:fp64", vec![field(0)], output);
    let aggregate =
        builder::aggregate(builder::record(&layout).unwrap(), vec![], vec![sum]).unwrap();
    let plan: Plan = builder.root(aggregate, vec!["x".into()]);
    let program = Program::load(&plan.encode_to_vec()).unwrap();
    let catalog = HostCatalog::new().with_input(1.0f64.to_le_bytes());
    for backend in [Backend::Jit, Backend::Auto, Backend::Interpreter] {
        let error = program
            .run_with_backend(&catalog, backend, &RunLimits::default())
            .unwrap_err();
        assert_eq!(error.code(), "backend_unavailable", "{backend:?}: {error}");
    }
}

fn fixed_text(name: &str, kind: Kind, len: i64) -> RecordField {
    RecordField {
        name: name.into(),
        kind: kind.into(),
        size: expr(&[Term::Integer(len)]),
        ..Default::default()
    }
}

#[derive(Debug, PartialEq)]
enum PlainCell {
    Null,
    Int(i64),
    Float(f32),
    Double(f64),
    Text(String),
    Bool(bool),
}

fn plain_rows(rows: Vec<Vec<Cell>>) -> Vec<Vec<PlainCell>> {
    rows.into_iter()
        .map(|row| {
            row.into_iter()
                .map(|cell| match cell {
                    Cell::Null => PlainCell::Null,
                    Cell::Int(value) => PlainCell::Int(value),
                    Cell::Float(value) => PlainCell::Float(value.get()),
                    Cell::Double(value) => PlainCell::Double(value.get()),
                    Cell::Text(value) => PlainCell::Text(value.to_string()),
                    Cell::Bool(value) => PlainCell::Bool(value),
                })
                .collect()
        })
        .collect()
}

fn reference_rows(layout: &RecordInput, data: &[u8]) -> Vec<Vec<PlainCell>> {
    use loom_substrait_scan::record::Value;
    let bytes = loom_substrait_scan::record::encode(layout).unwrap();
    let input = loom_substrait_scan::record::verify_input(&bytes).unwrap();
    let mut rows = Vec::new();
    input
        .visit(data, 128, 1 << 20, |values| {
            rows.push(
                values
                    .iter()
                    .map(|value| match value {
                        Value::Null => PlainCell::Null,
                        Value::Int(value) => PlainCell::Int(*value),
                        Value::Float(value) => PlainCell::Float(*value),
                        Value::Double(value) => PlainCell::Double(*value),
                        Value::Text(value) => PlainCell::Text(value.clone()),
                        Value::Bool(value) => PlainCell::Bool(*value),
                    })
                    .collect::<Vec<_>>(),
            );
            Ok(())
        })
        .unwrap();
    rows
}

#[test]
fn fixed_float_utf8_and_bytes_match_independent_reader() {
    let layout = RecordInput {
        row: vec![
            RecordField {
                name: "i64".into(),
                kind: Kind::S8le.into(),
                ..Default::default()
            },
            RecordField {
                name: "f32le".into(),
                kind: Kind::F4le.into(),
                ..Default::default()
            },
            RecordField {
                name: "f32be".into(),
                kind: Kind::F4be.into(),
                ..Default::default()
            },
            RecordField {
                name: "f64le".into(),
                kind: Kind::F8le.into(),
                ..Default::default()
            },
            RecordField {
                name: "f64be".into(),
                kind: Kind::F8be.into(),
                ..Default::default()
            },
            fixed_text("utf8", Kind::Utf8, 3),
            fixed_text("raw", Kind::Bytes, 2),
            fixed_text("ascii", Kind::Ascii, 2),
        ],
        repeat: Repeat::Eos.into(),
        ..Default::default()
    };
    let mut data = i64::MIN.to_le_bytes().to_vec();
    data.extend(1.25f32.to_le_bytes());
    data.extend((-2.5f32).to_be_bytes());
    data.extend(3.75f64.to_le_bytes());
    data.extend((-0.0f64).to_be_bytes());
    data.extend(b"a\0b");
    data.extend([0x00, 0xff]);
    data.extend(b"hi");
    assert_eq!(
        plain_rows(run(&program(&layout), &data)),
        reference_rows(&layout, &data)
    );
}

#[test]
fn fixed_text_and_float_filter_projection_and_count_execute_in_llvm() {
    let layout = RecordInput {
        row: vec![
            fixed_text("text", Kind::Utf8, 3),
            fixed_text("raw", Kind::Bytes, 2),
            RecordField {
                name: "value".into(),
                kind: Kind::F8be.into(),
                ..Default::default()
            },
        ],
        repeat: Repeat::Eos.into(),
        ..Default::default()
    };
    let data = [
        b"abc".as_slice(),
        &[0x00, 0xff],
        &1.5f64.to_be_bytes(),
        b"xyz",
        &[0x00, 0xff],
        &(-2.0f64).to_be_bytes(),
    ]
    .concat();
    let mut builder = PlanBuilder::new();
    let predicate = builder.function(
        "comparison",
        "equal:any_any",
        vec![
            field(1),
            builder::literal(
                substrait_l2core::proto::expression::literal::LiteralType::String("00ff".into()),
            ),
        ],
        Type {
            kind: Some(substrait_l2core::proto::r#type::Kind::Bool(
                substrait_l2core::proto::r#type::Boolean {
                    nullability: substrait_l2core::proto::r#type::Nullability::Required as i32,
                    ..Default::default()
                },
            )),
        },
    );
    let projected = builder::project(
        builder::filter(builder::record(&layout).unwrap(), predicate),
        vec![field(0), field(1), field(2)],
    )
    .unwrap();
    let plan = builder.root(projected, names(&layout.row));
    let program = Program::load(&plan.encode_to_vec()).unwrap();
    assert_eq!(
        plain_rows(run(&program, &data)),
        vec![
            vec![
                PlainCell::Text("abc".into()),
                PlainCell::Text("00ff".into()),
                PlainCell::Double(1.5),
            ],
            vec![
                PlainCell::Text("xyz".into()),
                PlainCell::Text("00ff".into()),
                PlainCell::Double(-2.0),
            ],
        ]
    );
}

#[test]
fn fixed_typed_rejects_non_finite_invalid_text_and_truncation() {
    for (kind, bytes) in [
        (Kind::F4le, f32::NAN.to_le_bytes().to_vec()),
        (Kind::F4be, f32::INFINITY.to_be_bytes().to_vec()),
        (Kind::F8le, f64::NEG_INFINITY.to_le_bytes().to_vec()),
        (Kind::F8be, f64::NAN.to_be_bytes().to_vec()),
    ] {
        let layout = RecordInput {
            row: vec![RecordField {
                name: "number".into(),
                kind: kind.into(),
                ..Default::default()
            }],
            repeat: Repeat::Eos.into(),
            ..Default::default()
        };
        let error = program(&layout)
            .run(&HostCatalog::new().with_input(bytes), &RunLimits::default())
            .unwrap_err()
            .to_string();
        assert!(error.contains("non-finite floating-point"), "{error}");
    }
    for (kind, bytes, label) in [
        (Kind::Utf8, vec![0xf0, 0x80, 0x80, 0x80], "text"),
        (Kind::Ascii, vec![0x80, b'a'], "ascii"),
    ] {
        let len = bytes.len() as i64;
        let mut hidden = fixed_text(label, kind, len);
        hidden.hidden = true;
        let layout = RecordInput {
            row: vec![
                hidden,
                RecordField {
                    name: "n".into(),
                    kind: Kind::U1.into(),
                    ..Default::default()
                },
            ],
            repeat: Repeat::Eos.into(),
            ..Default::default()
        };
        let error = program(&layout)
            .run(
                &HostCatalog::new().with_input([bytes, vec![1]].concat()),
                &RunLimits::default(),
            )
            .unwrap_err()
            .to_string();
        assert!(error.contains(label), "{error}");
        let error = program(&layout)
            .run(
                &HostCatalog::new().with_input(vec![0; len as usize]),
                &RunLimits::default(),
            )
            .unwrap_err()
            .to_string();
        assert!(error.contains("truncated record"), "{error}");
    }
}

#[test]
fn raw_hex_expansion_is_charged_before_publication() {
    let raw = RecordInput {
        row: vec![fixed_text("raw", Kind::Bytes, 9)],
        repeat: Repeat::Eos.into(),
        ..Default::default()
    };
    let utf8 = RecordInput {
        row: vec![fixed_text("text", Kind::Utf8, 9)],
        repeat: Repeat::Eos.into(),
        ..Default::default()
    };
    let bytes = b"abcdefghi";
    let utf8_program = program(&utf8);
    let raw_program = program(&raw);
    let budget = (0..1024)
        .find(|&max_output_bytes| {
            utf8_program
                .run(
                    &HostCatalog::new().with_input(bytes),
                    &RunLimits {
                        max_output_bytes,
                        ..RunLimits::default()
                    },
                )
                .is_ok()
        })
        .expect("UTF-8 must fit the default output budget");
    let error = raw_program
        .run(
            &HostCatalog::new().with_input(bytes),
            &RunLimits {
                max_output_bytes: budget,
                ..RunLimits::default()
            },
        )
        .unwrap_err()
        .to_string();
    assert!(error.contains("budget"), "{error}");
    assert_eq!(
        plain_rows(run(&raw_program, bytes)),
        vec![vec![PlainCell::Text("616263646566676869".into())]]
    );
}

#[test]
fn utf8_validator_matches_standard_library_on_boundaries() {
    for bytes in [
        b"a\0b".as_slice(),
        "é".as_bytes(),
        "北".as_bytes(),
        "😀".as_bytes(),
        &[0x80],
        &[0xc0, 0xaf],
        &[0xe2, 0x82],
        &[0xed, 0xa0, 0x80],
        &[0xf0, 0x80, 0x80, 0x80],
        &[0xf4, 0x90, 0x80, 0x80],
        &[0xf5, 0x80, 0x80, 0x80],
    ] {
        let layout = RecordInput {
            row: vec![fixed_text("text", Kind::Utf8, bytes.len() as i64)],
            repeat: Repeat::Eos.into(),
            ..Default::default()
        };
        let result =
            program(&layout).run(&HostCatalog::new().with_input(bytes), &RunLimits::default());
        if let Ok(text) = std::str::from_utf8(bytes) {
            assert_eq!(
                plain_rows(result.unwrap()),
                vec![vec![PlainCell::Text(text.into())]],
                "{bytes:?}"
            );
        } else {
            assert!(result.is_err(), "accepted invalid UTF-8 {bytes:?}");
        }
    }
}

#[test]
fn bigint_sum_of_i64_min_is_not_null() {
    let layout = RecordInput {
        row: vec![RecordField {
            name: "x".into(),
            kind: Kind::S8le.into(),
            ..Default::default()
        }],
        repeat: Repeat::Eos.into(),
        ..Default::default()
    };
    let mut builder = PlanBuilder::new();
    let output = Type {
        kind: Some(substrait_l2core::proto::r#type::Kind::I64(
            substrait_l2core::proto::r#type::I64 {
                nullability: substrait_l2core::proto::r#type::Nullability::Nullable as i32,
                ..Default::default()
            },
        )),
    };
    let sum = builder.measure("arithmetic", "sum:i64", vec![field(0)], output);
    let aggregate =
        builder::aggregate(builder::record(&layout).unwrap(), vec![], vec![sum]).unwrap();
    let program = Program::load(
        &builder
            .root(aggregate, vec!["total".into()])
            .encode_to_vec(),
    )
    .unwrap();
    let data = [i64::MIN.to_le_bytes(), 0i64.to_le_bytes()].concat();
    assert_eq!(run(&program, &data), [[Cell::Int(i64::MIN)]]);
}

#[test]
fn unaligned_float_loads_and_fp32_comparison_match_reference() {
    let layout = RecordInput {
        row: vec![
            RecordField {
                name: "tag".into(),
                kind: Kind::U1.into(),
                ..Default::default()
            },
            RecordField {
                name: "single".into(),
                kind: Kind::F4be.into(),
                ..Default::default()
            },
            RecordField {
                name: "double".into(),
                kind: Kind::F8le.into(),
                ..Default::default()
            },
        ],
        repeat: Repeat::Eos.into(),
        ..Default::default()
    };
    let data = [
        &[7][..],
        &1.5f32.to_be_bytes(),
        &(-4.25f64).to_le_bytes(),
        &[8],
        &2.5f32.to_be_bytes(),
        &5.5f64.to_le_bytes(),
    ]
    .concat();
    assert_eq!(
        plain_rows(run(&program(&layout), &data)),
        reference_rows(&layout, &data)
    );
    let mut builder = PlanBuilder::new();
    let boolean = Type {
        kind: Some(substrait_l2core::proto::r#type::Kind::Bool(
            substrait_l2core::proto::r#type::Boolean {
                nullability: substrait_l2core::proto::r#type::Nullability::Required as i32,
                ..Default::default()
            },
        )),
    };
    let predicate = builder.function(
        "comparison",
        "equal:any_any",
        vec![
            field(1),
            builder::literal(substrait_l2core::proto::expression::literal::LiteralType::Fp32(1.5)),
        ],
        boolean,
    );
    let filtered = builder::filter(builder::record(&layout).unwrap(), predicate);
    let program =
        Program::load(&builder.root(filtered, names(&layout.row)).encode_to_vec()).unwrap();
    assert_eq!(plain_rows(run(&program, &data))[0][0], PlainCell::Int(7));
}
