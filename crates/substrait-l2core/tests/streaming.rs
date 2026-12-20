use prost::Message;
#[cfg(feature = "jit")]
use substrait_l2core::record::{record_term::Kind as Term, RecordExpr, RecordTerm};
use substrait_l2core::{
    builder::{self, PlanBuilder},
    proto::{
        r#type::{self as ty, Nullability},
        Plan, Type,
    },
    record::{record_field::Kind, record_input::Repeat, RecordField, RecordInput},
    Backend, Cell, HostCatalog, Program, RunLimits, StreamEvent, StreamOptions,
};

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

fn global_plan_for(layout: &RecordInput) -> Plan {
    let mut builder = PlanBuilder::new();
    let count = builder.measure("aggregate_generic", "count:", vec![], integer64());
    builder.root(
        builder::aggregate(builder::record(layout).unwrap(), vec![], vec![count]).unwrap(),
        vec!["count".into()],
    )
}

fn global_plan() -> Plan {
    global_plan_for(&record_layout())
}

fn options() -> StreamOptions {
    StreamOptions {
        chunk_bytes: 1,
        max_record_bytes: 4,
        max_input_bytes: 64,
        window_rows: None,
    }
}

#[cfg(feature = "jit")]
fn record_expr(terms: &[Term]) -> Option<RecordExpr> {
    Some(RecordExpr {
        terms: terms
            .iter()
            .map(|&kind| RecordTerm { kind: Some(kind) })
            .collect(),
    })
}

#[cfg(feature = "jit")]
fn counted_layout(prefixed: bool) -> RecordInput {
    RecordInput {
        prefix: prefixed
            .then(|| RecordField {
                name: "magic".into(),
                kind: Kind::Bytes.into(),
                hidden: true,
                contents: vec![7],
                ..Default::default()
            })
            .into_iter()
            .collect(),
        row: vec![
            RecordField {
                name: "x".into(),
                kind: Kind::S4le.into(),
                ..Default::default()
            },
            RecordField {
                name: "tag".into(),
                kind: Kind::Bytes.into(),
                hidden: true,
                size: record_expr(&[Term::Integer(1)]),
                ..Default::default()
            },
        ],
        repeat: Repeat::Count.into(),
        count: record_expr(&[Term::Integer(3)]),
        ..Default::default()
    }
}

#[cfg(feature = "jit")]
fn counted_input(prefixed: bool) -> Vec<u8> {
    let mut input = prefixed.then_some(7).into_iter().collect::<Vec<_>>();
    for value in [1_i32, 2, 3] {
        input.extend(value.to_le_bytes());
        input.push(0);
    }
    input
}

#[test]
fn interpreter_tag_is_rejected_before_streaming() {
    let program = Program::load(&global_plan().encode_to_vec()).unwrap();
    let catalog = HostCatalog::new().with_input([]);
    let bound = program.bind(&catalog).unwrap();
    let error = bound
        .stream(Backend::Interpreter, &RunLimits::default(), options())
        .err()
        .unwrap();
    assert_eq!(error.code(), "backend_unavailable");
    assert!(!bound.supports_streaming(Backend::Interpreter));
}

#[test]
fn automatic_streaming_is_jit_or_unavailable() {
    let program = Program::load(&global_plan().encode_to_vec()).unwrap();
    let catalog = HostCatalog::new().with_input([]);
    let bound = program.bind(&catalog).unwrap();
    let stream = bound.stream(Backend::Auto, &RunLimits::default(), options());
    #[cfg(not(feature = "jit"))]
    assert_eq!(stream.err().unwrap().code(), "backend_unavailable");
    #[cfg(feature = "jit")]
    {
        let stream = stream.unwrap();
        assert_eq!(stream.backend(), Backend::Jit);
        let input = [1_i32, 2, 3].map(i32::to_le_bytes).concat();
        let mut rows = vec![];
        stream
            .read_from(input.as_slice(), |execution| {
                assert_eq!(execution.backend, Backend::Jit);
                rows.extend(execution.rows);
                Ok(())
            })
            .unwrap();
        assert_eq!(rows, [[Cell::Int(3)]]);
    }
}

#[cfg(feature = "jit")]
#[test]
fn jit_streaming_rejects_windows_instead_of_falling_back() {
    let program = Program::load(&global_plan().encode_to_vec()).unwrap();
    let catalog = HostCatalog::new().with_input([]);
    let bound = program.bind(&catalog).unwrap();
    let error = bound
        .stream(
            Backend::Auto,
            &RunLimits::default(),
            StreamOptions {
                window_rows: Some(2),
                ..options()
            },
        )
        .err()
        .unwrap();
    assert!(error.detail().contains("backend_unavailable"));
}

#[cfg(feature = "jit")]
#[test]
fn eof_publishes_one_window_then_end_and_pushes_publish_nothing() {
    let program = Program::load(&global_plan().encode_to_vec()).unwrap();
    let catalog = HostCatalog::new().with_input([]);
    let bound = program.bind(&catalog).unwrap();
    let mut stream = bound
        .stream(Backend::Jit, &RunLimits::default(), options())
        .unwrap();
    let input = [4_i32, 5, 6].map(i32::to_le_bytes).concat();
    let mut pushed = 0;
    for byte in input {
        stream
            .push_events(&[byte], |_| {
                pushed += 1;
                Ok(())
            })
            .unwrap();
    }
    assert_eq!(pushed, 0);
    let mut events = vec![];
    stream
        .finish_events(|event| {
            events.push(event);
            Ok(())
        })
        .unwrap();
    assert_eq!(events.len(), 2);
    match &events[0] {
        StreamEvent::Window(window) => {
            assert_eq!((window.window_id, window.first, window.last), (0, 0, 3));
            assert_eq!(window.execution.rows, [[Cell::Int(3)]]);
        }
        StreamEvent::End(_) => panic!("EOF preceded the result window"),
    }
    match &events[1] {
        StreamEvent::End(end) => {
            assert_eq!((end.window_count, end.source_rows), (1, 3));
        }
        StreamEvent::Window(_) => panic!("missing EOF event"),
    }
}

#[cfg(feature = "jit")]
#[test]
fn truncated_eof_fails_and_exceeded_input_poisons_the_session() {
    let program = Program::load(&global_plan().encode_to_vec()).unwrap();
    let catalog = HostCatalog::new().with_input([]);
    let bound = program.bind(&catalog).unwrap();
    let stream = bound
        .stream(Backend::Jit, &RunLimits::default(), options())
        .unwrap();
    assert!(stream.finish_events(|_| Ok(())).is_err());

    let mut stream = bound
        .stream(Backend::Jit, &RunLimits::default(), options())
        .unwrap();
    stream.push_events(&[0, 0], |_| Ok(())).unwrap();
    let error = stream.finish_events(|_| Ok(())).err().unwrap();
    assert!(error.detail().contains("truncated record"));

    let mut stream = bound
        .stream(
            Backend::Jit,
            &RunLimits::default(),
            StreamOptions {
                max_input_bytes: 1,
                ..options()
            },
        )
        .unwrap();
    assert!(stream
        .push_events(&1_i32.to_le_bytes(), |_| Ok(()))
        .is_err());
    let error = stream.push_events(&[], |_| Ok(())).err().unwrap();
    assert!(error.detail().contains("stream is poisoned"));
}

#[cfg(feature = "jit")]
#[test]
fn chunk_sizes_bound_retained_fragments_and_track_their_peak() {
    let program = Program::load(&global_plan().encode_to_vec()).unwrap();
    let catalog = HostCatalog::new().with_input([]);
    let bound = program.bind(&catalog).unwrap();
    let input = 16_385_i32.to_le_bytes().repeat(16_385);
    for (chunk_bytes, expected_peak) in [(1, 4), (3, 4), (65_533, 4), (65_536, 0)] {
        let mut stream = bound
            .stream(
                Backend::Jit,
                &RunLimits::default(),
                StreamOptions {
                    chunk_bytes,
                    max_input_bytes: input.len() as u64,
                    ..options()
                },
            )
            .unwrap();
        stream.push(&input, |_| panic!("premature result")).unwrap();
        assert_eq!(stream.retained_bytes(), 0);
        assert_eq!(stream.peak_retained_bytes(), expected_peak);
        let mut emissions = 0;
        stream
            .finish(|execution| {
                emissions += 1;
                assert_eq!(execution.rows, [[Cell::Int(16_385)]]);
                Ok(())
            })
            .unwrap();
        assert_eq!(emissions, 1);
    }
}

#[cfg(feature = "jit")]
#[test]
fn exact_cumulative_step_and_input_limits_reject_one_less_without_output() {
    let program = Program::load(&global_plan().encode_to_vec()).unwrap();
    let catalog = HostCatalog::new().with_input([]);
    let bound = program.bind(&catalog).unwrap();
    let input = [1_i32, 2, 3].map(i32::to_le_bytes).concat();
    for max_steps in [2, 3] {
        let mut stream = bound
            .stream(
                Backend::Jit,
                &RunLimits {
                    max_steps,
                    ..RunLimits::default()
                },
                options(),
            )
            .unwrap();
        let result = stream.push(&input, |_| panic!("premature result"));
        if max_steps == 2 {
            assert!(result.unwrap_err().detail().contains("step budget"));
            assert!(stream.push(&[], |_| Ok(())).is_err());
        } else {
            result.unwrap();
            stream.finish(|_| Ok(())).unwrap();
        }
    }

    let mut stream = bound
        .stream(
            Backend::Jit,
            &RunLimits {
                max_input_bytes: input.len() - 1,
                ..RunLimits::default()
            },
            options(),
        )
        .unwrap();
    assert!(stream.push(&input, |_| panic!("premature result")).is_err());
    assert!(stream.push(&[], |_| Ok(())).is_err());
}

#[cfg(feature = "jit")]
#[test]
fn count_header_is_charged_once_across_chunks_with_exact_step_budget() {
    let program = Program::load(&global_plan_for(&counted_layout(false)).encode_to_vec()).unwrap();
    let input = counted_input(false);
    let exact = RunLimits {
        max_steps: 10,
        ..RunLimits::default()
    };
    assert_eq!(
        program
            .run(&HostCatalog::new().with_input(input.clone()), &exact)
            .unwrap(),
        [[Cell::Int(3)]]
    );
    let catalog = HostCatalog::new().with_input([]);
    let bound = program.bind(&catalog).unwrap();
    for chunk_bytes in [1, 3, 5, 16] {
        let mut emissions = 0;
        bound
            .stream(
                Backend::Jit,
                &exact,
                StreamOptions {
                    chunk_bytes,
                    max_record_bytes: 5,
                    max_input_bytes: input.len() as u64,
                    window_rows: None,
                },
            )
            .unwrap()
            .read_from(input.as_slice(), |execution| {
                emissions += 1;
                assert_eq!(execution.rows, [[Cell::Int(3)]]);
                Ok(())
            })
            .unwrap();
        assert_eq!(emissions, 1);
    }

    let mut trailing = input.clone();
    trailing.extend(4_i32.to_le_bytes());
    trailing.push(0);
    for chunk_bytes in [1, 3, 5, 16] {
        for data in [&trailing, &input[..10]] {
            let mut emissions = 0;
            let error = bound
                .stream(
                    Backend::Jit,
                    &RunLimits::default(),
                    StreamOptions {
                        chunk_bytes,
                        max_record_bytes: 5,
                        max_input_bytes: trailing.len() as u64,
                        window_rows: None,
                    },
                )
                .unwrap()
                .read_from(data, |_| {
                    emissions += 1;
                    Ok(())
                })
                .unwrap_err();
            assert_eq!(emissions, 0);
            assert!(
                error.detail().contains("trailing bytes") || error.detail().contains("truncated"),
                "chunk_bytes={chunk_bytes}, input_bytes={}: {error}",
                data.len()
            );
        }
    }

    let mut stream = bound
        .stream(
            Backend::Jit,
            &RunLimits {
                max_steps: 9,
                ..RunLimits::default()
            },
            StreamOptions {
                chunk_bytes: 1,
                max_record_bytes: 5,
                max_input_bytes: input.len() as u64,
                window_rows: None,
            },
        )
        .unwrap();
    let error = stream
        .push(&input, |_| panic!("premature result"))
        .unwrap_err();
    assert!(error.detail().contains("step budget"), "{error}");
    assert!(stream.push(&[], |_| Ok(())).is_err());
}

#[cfg(feature = "jit")]
#[test]
fn header_prefix_is_buffered_only_and_stream_preflight_fails_closed() {
    let program = Program::load(&global_plan_for(&counted_layout(true)).encode_to_vec()).unwrap();
    let input = counted_input(true);
    assert_eq!(
        program
            .run(
                &HostCatalog::new().with_input(input.clone()),
                &RunLimits::default(),
            )
            .unwrap(),
        [[Cell::Int(3)]]
    );
    let catalog = HostCatalog::new().with_input([]);
    let bound = program.bind(&catalog).unwrap();
    bound.preflight(Backend::Jit).unwrap();
    assert!(!bound.supports_streaming(Backend::Jit));
    let error = bound
        .stream(
            Backend::Jit,
            &RunLimits::default(),
            StreamOptions {
                chunk_bytes: 1,
                max_record_bytes: 5,
                max_input_bytes: input.len() as u64,
                window_rows: None,
            },
        )
        .err()
        .unwrap();
    assert_eq!(error.code(), "backend_unavailable");
    assert!(
        error.detail().contains("header prefixes require buffered"),
        "{error}"
    );
}
