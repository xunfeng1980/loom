use prost::Message;
use substrait_l2core::{
    builder::{self, field, filter, literal, named, project, PlanBuilder},
    proto::{
        expression::literal::LiteralType,
        r#type::{self as ty, Nullability},
        Plan, Type,
    },
    record::{record_field::Kind, record_input::Repeat, RecordField, RecordInput},
    Backend, Cell, HostCatalog, PhysicalInput, Program, RunLimits, StreamEvent, StreamOptions,
};

fn integer32() -> Type {
    Type {
        kind: Some(ty::Kind::I32(ty::I32 {
            nullability: Nullability::Required as i32,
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

fn integer64() -> Type {
    Type {
        kind: Some(ty::Kind::I64(ty::I64 {
            nullability: Nullability::Required as i32,
            ..Default::default()
        })),
    }
}

fn record_layout() -> RecordInput {
    RecordInput {
        row: vec![RecordField {
            name: "x".into(),
            kind: Kind::S4le as i32,
            ..Default::default()
        }],
        repeat: Repeat::Eos as i32,
        ..Default::default()
    }
}

fn load(plan: Plan) -> Program {
    Program::load(&plan.encode_to_vec()).unwrap()
}

fn project_plan() -> Plan {
    PlanBuilder::new().root(
        project(builder::record(&record_layout()).unwrap(), vec![field(0)]).unwrap(),
        vec!["x".into()],
    )
}

fn named_plan() -> Plan {
    PlanBuilder::new().root(
        named(
            vec!["sensor".into()],
            builder::schema(vec!["x".into()], vec![integer32()]),
        ),
        vec!["x".into()],
    )
}

fn filter_plan() -> Plan {
    let mut builder = PlanBuilder::new();
    let condition = builder.function(
        "comparison",
        "gt:any_any",
        vec![field(0), literal(LiteralType::I32(1))],
        boolean(),
    );
    builder.root(
        filter(builder::record(&record_layout()).unwrap(), condition),
        vec!["x".into()],
    )
}

fn global_plan() -> Plan {
    let mut builder = PlanBuilder::new();
    let count = builder.measure("aggregate_generic", "count:", vec![], integer64());
    builder.root(
        builder::aggregate(
            builder::record(&record_layout()).unwrap(),
            vec![],
            vec![count],
        )
        .unwrap(),
        vec!["count".into()],
    )
}

fn data() -> Vec<u8> {
    [1_i32, 2, 3].map(i32::to_le_bytes).concat()
}

fn options() -> StreamOptions {
    StreamOptions {
        chunk_bytes: 1,
        max_record_bytes: 4,
        max_input_bytes: 64,
        window_rows: None,
    }
}

#[test]
fn public_stream_api_runs_global_aggregate_filter_and_project() {
    for (plan, expected) in [(project_plan(), vec![1, 2, 3]), (filter_plan(), vec![2, 3])] {
        let program = load(plan);
        let catalog = HostCatalog::new().with_input([]);
        let bound = program.bind(&catalog).unwrap();
        let stream = bound
            .stream(Backend::Interpreter, &RunLimits::default(), options())
            .unwrap();
        assert_eq!(stream.backend(), Backend::Interpreter);
        let mut rows = vec![];
        stream
            .read_from(data().as_slice(), |execution| {
                assert_eq!(execution.backend, Backend::Interpreter);
                rows.extend(execution.rows);
                Ok(())
            })
            .unwrap();
        let values = rows
            .into_iter()
            .map(|row| match row[0] {
                Cell::Int(value) => value,
                ref other => panic!("unexpected cell: {other:?}"),
            })
            .collect::<Vec<_>>();
        assert_eq!(values, expected);
    }

    let program = load(global_plan());
    let catalog = HostCatalog::new().with_input([]);
    let bound = program.bind(&catalog).unwrap();
    let mut stream = bound
        .stream(Backend::Interpreter, &RunLimits::default(), options())
        .unwrap();
    for fragment in data().chunks(3) {
        stream
            .push(fragment, |execution| {
                assert!(execution.rows.is_empty());
                Ok(())
            })
            .unwrap();
    }
    let mut rows = vec![];
    stream
        .finish(|execution| {
            rows.extend(execution.rows);
            Ok(())
        })
        .unwrap();
    assert_eq!(rows, [[Cell::Int(3)]]);
}

#[test]
fn bound_input_is_prefed_and_streaming_can_continue_for_anonymous_and_named() {
    let first = 1_i32.to_le_bytes();
    let second = 2_i32.to_le_bytes();
    let cases = [
        (
            project_plan(),
            HostCatalog::new().with_input(first.as_slice()),
        ),
        (
            named_plan(),
            HostCatalog::new().with_table(
                "sensor",
                PhysicalInput::record(&record_layout(), first.as_slice()).unwrap(),
            ),
        ),
    ];
    for (plan, catalog) in cases {
        let program = load(plan);
        let bound = program.bind(&catalog).unwrap();
        let mut stream = bound
            .stream(Backend::Interpreter, &RunLimits::default(), options())
            .unwrap();
        stream.push(&second, |_| Ok(())).unwrap();
        let mut rows = vec![];
        stream
            .finish(|execution| {
                rows.extend(execution.rows);
                Ok(())
            })
            .unwrap();
        assert_eq!(rows, [[Cell::Int(1)], [Cell::Int(2)]]);
    }
}

#[test]
fn public_stream_events_include_windows_backend_and_end() {
    let program = load(global_plan());
    let catalog = HostCatalog::new().with_input([]);
    let bound = program.bind(&catalog).unwrap();
    let mut stream = bound
        .stream(
            Backend::Interpreter,
            &RunLimits::default(),
            StreamOptions {
                window_rows: Some(2),
                ..options()
            },
        )
        .unwrap();
    let mut windows = vec![];
    stream
        .push_events(&data(), |event| {
            if let StreamEvent::Window(window) = event {
                assert_eq!(window.execution.backend, Backend::Interpreter);
                windows.push((
                    window.window_id,
                    window.first,
                    window.last,
                    window.execution.rows,
                ));
            }
            Ok(())
        })
        .unwrap();
    assert_eq!(windows, [(0, 0, 2, vec![vec![Cell::Int(2)]])]);

    let mut final_windows = vec![];
    let mut ends = vec![];
    stream
        .finish_events(|event| {
            match event {
                StreamEvent::Window(window) => final_windows.push(window.execution.rows),
                StreamEvent::End(end) => ends.push(end),
            }
            Ok(())
        })
        .unwrap();
    assert_eq!(final_windows, [vec![vec![Cell::Int(1)]]]);
    assert_eq!(ends.len(), 1);
    assert_eq!(ends[0].window_count, 2);
    assert_eq!(ends[0].source_rows, 3);
}

#[test]
fn run_limits_and_stream_options_both_bound_input_bytes() {
    for (run_max, stream_max) in [(3, 8), (8, 3)] {
        let program = load(project_plan());
        let catalog = HostCatalog::new().with_input([]);
        let bound = program.bind(&catalog).unwrap();
        let mut stream = bound
            .stream(
                Backend::Interpreter,
                &RunLimits {
                    max_input_bytes: run_max,
                    ..RunLimits::default()
                },
                StreamOptions {
                    max_input_bytes: stream_max,
                    ..options()
                },
            )
            .unwrap();
        let error = stream.push(&4_i32.to_le_bytes(), |_| Ok(())).unwrap_err();
        assert_eq!(error.code(), "input_budget");
        assert!(error.detail().contains("stream input byte limit exceeded"));
    }
}

#[test]
fn jit_streaming_is_explicit_and_auto_reports_the_actual_backend() {
    let program = load(global_plan());
    let catalog = HostCatalog::new().with_input([]);
    let bound = program.bind(&catalog).unwrap();
    let automatic = bound
        .stream(Backend::Auto, &RunLimits::default(), options())
        .unwrap();
    #[cfg(not(feature = "jit"))]
    assert_eq!(automatic.backend(), Backend::Interpreter);
    #[cfg(feature = "jit")]
    assert_eq!(automatic.backend(), Backend::Jit);

    let mut rows = vec![];
    automatic
        .read_from(data().as_slice(), |execution| {
            rows.extend(execution.rows);
            Ok(())
        })
        .unwrap();
    assert_eq!(rows, [[Cell::Int(3)]]);

    #[cfg(not(feature = "jit"))]
    assert!(bound
        .stream(Backend::Jit, &RunLimits::default(), options())
        .is_err());
    #[cfg(feature = "jit")]
    {
        let explicit = bound
            .stream(Backend::Jit, &RunLimits::default(), options())
            .unwrap();
        assert_eq!(explicit.backend(), Backend::Jit);
        let mut rows = vec![];
        explicit
            .read_from(data().as_slice(), |execution| {
                assert_eq!(execution.backend, Backend::Jit);
                rows.extend(execution.rows);
                Ok(())
            })
            .unwrap();
        assert_eq!(rows, [[Cell::Int(3)]]);
    }
}
