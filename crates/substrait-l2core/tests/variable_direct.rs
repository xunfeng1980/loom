#![cfg(feature = "jit")]

use prost::Message;
use substrait_l2core::{
    builder::{self, aggregate, field, filter, project, PlanBuilder},
    proto::{
        expression::literal::LiteralType,
        r#type::{self as ty, Nullability},
        Plan, Type,
    },
    record::{
        record_field::Kind, record_input::Repeat, record_term::Kind as Term, RecordExpr,
        RecordField, RecordInput, RecordOp, RecordTerm,
    },
    Backend, Cell, HostCatalog, Program, RunLimits, StreamOptions,
};

const DATA: &[u8] = include_bytes!("../../../assets/program-distribution/kaitai/variable.bin");

fn integer32(nullable: bool) -> Type {
    Type {
        kind: Some(ty::Kind::I32(ty::I32 {
            nullability: nullability(nullable),
            ..Default::default()
        })),
    }
}

fn integer64(nullable: bool) -> Type {
    Type {
        kind: Some(ty::Kind::I64(ty::I64 {
            nullability: nullability(nullable),
            ..Default::default()
        })),
    }
}

fn double(nullable: bool) -> Type {
    Type {
        kind: Some(ty::Kind::Fp64(ty::Fp64 {
            nullability: nullability(nullable),
            ..Default::default()
        })),
    }
}

fn boolean() -> Type {
    Type {
        kind: Some(ty::Kind::Bool(ty::Boolean {
            nullability: Nullability::Required as i32,
            ..Default::default()
        })),
    }
}

fn nullability(nullable: bool) -> i32 {
    (if nullable {
        Nullability::Nullable
    } else {
        Nullability::Required
    }) as i32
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

fn variable_layout() -> RecordInput {
    RecordInput {
        repeat: Repeat::Eos.into(),
        row: vec![
            RecordField {
                name: "sample".into(),
                kind: Kind::Group.into(),
                hidden: true,
                children: 4,
                ..Default::default()
            },
            RecordField {
                name: "temperature".into(),
                kind: Kind::S2le.into(),
                valid: expr(&[
                    op(RecordOp::Current),
                    Term::Integer(-100),
                    op(RecordOp::Ge),
                    op(RecordOp::Current),
                    Term::Integer(150),
                    op(RecordOp::Le),
                    op(RecordOp::And),
                ]),
                ..Default::default()
            },
            RecordField {
                name: "len_payload".into(),
                kind: Kind::U1.into(),
                ..Default::default()
            },
            RecordField {
                name: "payload".into(),
                kind: Kind::Bytes.into(),
                size: expr(&[Term::Field(2)]),
                ..Default::default()
            },
            RecordField {
                name: "humidity".into(),
                kind: Kind::U2be.into(),
                valid: expr(&[op(RecordOp::Current), Term::Integer(100), op(RecordOp::Le)]),
                ..Default::default()
            },
        ],
        ..Default::default()
    }
}

fn load(plan: &Plan) -> Program {
    Program::load(&plan.encode_to_vec()).unwrap()
}

fn aggregate_plan() -> Plan {
    let mut builder = PlanBuilder::new();
    let predicate = builder.function(
        "comparison",
        "gte:any_any",
        vec![field(0), builder::literal(LiteralType::I32(20))],
        boolean(),
    );
    let count = builder.measure("aggregate_generic", "count:", vec![], integer64(false));
    let avg = builder.measure(
        "arithmetic",
        "avg:fp64",
        vec![builder::cast(field(0), double(true))],
        double(true),
    );
    let max = builder.measure("arithmetic", "max:i32", vec![field(0)], integer32(true));
    let input = filter(builder::record(&variable_layout()).unwrap(), predicate);
    builder.root(
        aggregate(input, vec![], vec![count, avg, max]).unwrap(),
        vec!["count".into(), "avg".into(), "max".into()],
    )
}

fn run(program: &Program, data: &[u8], limits: &RunLimits) -> Vec<Vec<Cell>> {
    program
        .run(&HostCatalog::new().with_input(data), limits)
        .unwrap()
}

fn reference(
    layout: &RecordInput,
    data: &[u8],
    columns: &[usize],
) -> Result<Vec<Vec<Cell>>, String> {
    use loom_substrait_scan::record::Value;
    let input = loom_substrait_scan::record::verify_input(
        &loom_substrait_scan::record::encode(layout)?,
    )?;
    let mut rows = Vec::new();
    input.visit(data, 128, 1 << 20, |values| {
        rows.push(
            columns
                .iter()
                .map(|&column| match &values[column] {
                    Value::Null => Cell::Null,
                    Value::Int(value) => Cell::Int(*value),
                    Value::Text(value) => Cell::Text(value.as_str().into()),
                    Value::Bool(value) => Cell::Bool(*value),
                    Value::Float(_) | Value::Double(_) => unreachable!(),
                })
                .collect(),
        );
        Ok(())
    })?;
    Ok(rows)
}

#[test]
fn cursor_aggregates_after_variable_spans_and_checks_complete_rows() {
    let program = load(&aggregate_plan());
    let execution = program
        .run_with_backend(
            &HostCatalog::new().with_input(DATA),
            Backend::Jit,
            &RunLimits::default(),
        )
        .unwrap();
    assert_eq!(execution.backend, Backend::Jit);
    assert_eq!(execution.rows.len(), 1);
    assert_eq!(execution.rows[0][0], Cell::Int(3));
    let Cell::Double(avg) = &execution.rows[0][1] else {
        panic!("expected AVG double")
    };
    assert_eq!(avg.get(), 67.0);
    assert_eq!(execution.rows[0][2], Cell::Int(150));

    for end in 0..=DATA.len() {
        let result = program.run(
            &HostCatalog::new().with_input(&DATA[..end]),
            &RunLimits::default(),
        );
        assert_eq!(
            result.is_ok(),
            [7, 16, 21, 27, 35].contains(&end),
            "prefix {end}: {result:?}"
        );
    }
}

#[test]
fn filtered_and_unselected_fields_remain_validated() {
    let program = load(&aggregate_plan());
    for (byte, value, field) in [(0, 155, "temperature"), (15, 101, "humidity")] {
        let mut bad = DATA.to_vec();
        bad[byte] = value;
        let error = program
            .run(&HostCatalog::new().with_input(bad), &RunLimits::default())
            .unwrap_err()
            .to_string();
        assert!(
            error.contains(&format!("field {field}: record validation failed")),
            "{error}"
        );
    }

    let mut bad = DATA.to_vec();
    bad[9] = 255;
    let error = program
        .run(&HostCatalog::new().with_input(bad), &RunLimits::default())
        .unwrap_err()
        .to_string();
    assert!(
        error.contains("record 1 field payload: truncated record"),
        "{error}"
    );
    assert_eq!(run(&program, DATA, &RunLimits::default()).len(), 1);
}

#[test]
fn every_consumed_field_counts_toward_exact_budgets() {
    let program = load(&aggregate_plan());
    let exact = RunLimits {
        max_steps: 80,
        ..RunLimits::default()
    };
    assert_eq!(run(&program, DATA, &exact)[0][0], Cell::Int(3));
    for limits in [
        RunLimits {
            max_steps: 79,
            ..exact
        },
        RunLimits {
            max_output_cells: 2,
            ..exact
        },
        RunLimits {
            max_output_bytes: 1,
            ..exact
        },
        RunLimits {
            max_input_bytes: DATA.len() - 1,
            ..exact
        },
    ] {
        assert!(
            program
                .run(&HostCatalog::new().with_input(DATA), &limits)
                .unwrap_err()
                .to_string()
                .contains("budget"),
            "limits {limits:?}"
        );
    }
}

#[test]
fn variable_text_budget_has_an_exact_cumulative_boundary() {
    let program = load(&aggregate_plan());
    let mut data = vec![0, 0, 100];
    data.resize(105, 0);
    let tight = RunLimits {
        max_output_bytes: 399,
        ..RunLimits::default()
    };
    assert_eq!(run(&program, &data, &tight).len(), 1);
    data.extend_from_within(..);
    let error = program
        .run(&HostCatalog::new().with_input(data.as_slice()), &tight)
        .unwrap_err()
        .to_string();
    assert!(error.contains("record text budget exceeded"), "{error}");
    let exact = RunLimits {
        max_output_bytes: 400,
        ..tight
    };
    assert_eq!(run(&program, &data, &exact)[0][0], Cell::Int(0));
}

#[test]
fn negative_and_oversized_lengths_never_form_an_address() {
    let mut layout = variable_layout();
    layout.row[2].kind = Kind::S8be.into();
    let read = builder::record(&layout).unwrap();
    let plan = PlanBuilder::new().root(
        project(read, vec![field(3), field(1)]).unwrap(),
        vec!["humidity".into(), "len_payload".into()],
    );
    let program = load(&plan);
    for length in [i64::MIN, -1, 0, 1, 2, i64::MAX] {
        let mut data = vec![20, 0];
        data.extend(length.to_be_bytes());
        data.extend([255, 0, 45]);
        let result = program.run(&HostCatalog::new().with_input(data), &RunLimits::default());
        assert_eq!(result.is_ok(), length == 1, "length {length}: {result:?}");
        if length == 1 {
            assert_eq!(result.unwrap(), [[Cell::Int(45), Cell::Int(1)]]);
        }
    }
}

#[test]
fn hidden_variable_fields_remain_checked() {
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
                valid: expr(&[op(RecordOp::Current), Term::Integer(1), op(RecordOp::Le)]),
                ..Default::default()
            },
        ],
        ..Default::default()
    };
    let plan = PlanBuilder::new().root(builder::record(&layout).unwrap(), vec!["n".into()]);
    let program = load(&plan);
    let limits = RunLimits {
        max_output_bytes: 320,
        ..RunLimits::default()
    };
    let mut data = 200u64.to_be_bytes().to_vec();
    data.resize(208, 0xff);
    data.extend(1u64.to_be_bytes());
    assert_eq!(run(&program, &data, &limits), [[Cell::Int(200)]]);
    for (tag, reason) in [
        (2u64, "record validation failed"),
        (u64::MAX, "unsigned value exceeds i64"),
    ] {
        data[208..].copy_from_slice(&tag.to_be_bytes());
        let error = program
            .run(&HostCatalog::new().with_input(data.as_slice()), &limits)
            .unwrap_err()
            .to_string();
        assert!(
            error.contains(&format!("record 0 field tag: {reason}")),
            "{error}"
        );
    }
}

#[test]
fn variable_full_text_and_computed_sizes_match_independent_reader() {
    let exposed_layout = variable_layout();
    let exposed = PlanBuilder::new().root(
        builder::record(&exposed_layout).unwrap(),
        vec![
            "temperature".into(),
            "len_payload".into(),
            "payload".into(),
            "humidity".into(),
        ],
    );
    let mut computed_layout = variable_layout();
    computed_layout.row[3].size = expr(&[Term::Field(2), Term::Integer(1), op(RecordOp::Add)]);
    let computed_size = PlanBuilder::new().root(
        project(
            builder::record(&computed_layout).unwrap(),
            vec![field(0), field(1), field(3)],
        )
        .unwrap(),
        vec![
            "temperature".into(),
            "len_payload".into(),
            "humidity".into(),
        ],
    );
    for (plan, layout, columns) in [
        (exposed, exposed_layout, &[0, 1, 2, 3][..]),
        (computed_size, computed_layout, &[0, 1, 3][..]),
    ] {
        let program = load(&plan);
        let expected = reference(&layout, DATA, columns);
        for backend in [Backend::Jit, Backend::Auto] {
            let actual = program.run_with_backend(
                &HostCatalog::new().with_input(DATA),
                backend,
                &RunLimits::default(),
            );
            match (&expected, actual) {
                (Ok(expected), Ok(actual)) => assert_eq!(&actual.rows, expected, "{backend:?}"),
                (Err(_), Err(error)) => {
                    assert_ne!(error.code(), "backend_unavailable", "{backend:?}: {error}")
                }
                (expected, actual) => panic!("{backend:?}: expected {expected:?}, got {actual:?}"),
            }
        }
    }
}

#[test]
fn streaming_avg_preserves_order_beyond_the_exact_integer_domain() {
    const N: usize = 1025 * 4096;
    let layout = RecordInput {
        row: vec![RecordField {
            name: "x".into(),
            kind: Kind::S4le.into(),
            ..Default::default()
        }],
        repeat: Repeat::Eos.into(),
        ..Default::default()
    };
    let mut builder = PlanBuilder::new();
    let count = builder.measure("aggregate_generic", "count:", vec![], integer64(false));
    let sum = builder.measure("arithmetic", "sum:i32", vec![field(0)], integer64(true));
    let avg = builder.measure(
        "arithmetic",
        "avg:fp64",
        vec![builder::cast(field(0), double(true))],
        double(true),
    );
    let plan = builder.root(
        aggregate(
            builder::record(&layout).unwrap(),
            vec![],
            vec![count, sum, avg],
        )
        .unwrap(),
        vec!["count".into(), "sum".into(), "avg".into()],
    );
    let program = load(&plan);
    let catalog = HostCatalog::new().with_input([]);
    let bound = program.bind(&catalog).unwrap();
    let mut stream = bound
        .stream(
            Backend::Jit,
            &RunLimits {
                max_steps: N,
                ..RunLimits::default()
            },
            StreamOptions::default(),
        )
        .unwrap();
    let value = i32::MAX;
    let block = value.to_le_bytes().repeat(4096);
    let mut ordered = 0.0;
    for _ in 0..1025 {
        stream.push(&block, |_| panic!("premature result")).unwrap();
        for _ in 0..4096 {
            ordered += f64::from(value);
        }
    }
    let exact = i64::from(value) * N as i64;
    assert_ne!(ordered, exact as f64);
    stream
        .finish(|execution| {
            assert_eq!(execution.rows.len(), 1);
            let row = &execution.rows[0];
            assert_eq!(row[0], Cell::Int(N as i64));
            assert_eq!(row[1], Cell::Int(exact));
            let Cell::Double(avg) = &row[2] else {
                panic!("expected AVG double")
            };
            assert_eq!(avg.get().to_bits(), (ordered / N as f64).to_bits());
            Ok(())
        })
        .unwrap();
}
