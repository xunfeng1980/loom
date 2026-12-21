#[cfg(feature = "jit")]
use loom_runtime::record::{record_term::Kind as Term, RecordExpr, RecordTerm};
use loom_runtime::{
    builder::{self, PlanBuilder},
    proto::{
        r#type::{self as ty, Nullability},
        Plan, Type,
    },
    record::{record_field::Kind, record_input::Repeat, RecordField, RecordInput},
    Backend, HostCatalog, Program, RunLimits, StreamOptions,
};
#[cfg(feature = "jit")]
use loom_runtime::{Cell, StreamEvent};
use prost::Message;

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
fn counted_header_validates_once_and_requires_exact_eof() {
    let mut layout = counted_layout(true);
    layout.prefix.push(RecordField {
        name: "count".into(),
        kind: Kind::U1.into(),
        ..Default::default()
    });
    layout.count = record_expr(&[Term::Field(1)]);
    let program = Program::load(&global_plan_for(&layout).encode_to_vec()).unwrap();
    let mut input = counted_input(true);
    input.insert(1, 3);
    let catalog = HostCatalog::new().with_input([]);
    let bound = program.bind(&catalog).unwrap();
    assert!(bound.supports_streaming(Backend::Jit));
    let exact = RunLimits {
        max_steps: 12,
        ..RunLimits::default()
    };
    for chunk_bytes in [1, 2, 3, 7, 17] {
        let opts = StreamOptions {
            chunk_bytes,
            max_record_bytes: 5,
            ..options()
        };
        for data in [&input[..], &[7, 0][..]] {
            let expected = program
                .run(&HostCatalog::new().with_input(data), &exact)
                .unwrap();
            let mut rows = vec![];
            bound
                .stream(Backend::Jit, &exact, opts)
                .unwrap()
                .read_from(data, |execution| {
                    rows.extend(execution.rows);
                    Ok(())
                })
                .unwrap();
            assert_eq!(rows, expected);
        }
        for cut in 0..input.len() {
            assert!(bound
                .stream(Backend::Jit, &exact, opts)
                .unwrap()
                .read_from(&input[..cut], |_| panic!("premature result"))
                .is_err());
        }
        for data in [&[9, 3][..], &[7, 0, 0][..], &[&input[..], &[0]].concat()] {
            let mut stream = bound.stream(Backend::Jit, &exact, opts).unwrap();
            assert!(stream.push(data, |_| panic!("premature result")).is_err());
            assert!(stream
                .push(&[], |_| Ok(()))
                .unwrap_err()
                .detail()
                .contains("poisoned"));
        }
        let short = RunLimits {
            max_steps: 11,
            ..exact
        };
        let error = bound
            .stream(Backend::Jit, &short, opts)
            .unwrap()
            .read_from(&input[..], |_| panic!("premature result"))
            .unwrap_err();
        assert!(error.detail().contains("step budget"), "{error}");
    }
}

#[cfg(feature = "jit")]
#[test]
fn stream_keeps_absolute_position_and_index_and_rejects_unknown_total_length() {
    use loom_runtime::record::RecordOp;
    let mut layout = counted_layout(true);
    let op = |op: RecordOp| Term::Op(op.into());
    layout.row[0].valid = record_expr(&[
        op(RecordOp::Position),
        op(RecordOp::Index),
        Term::Integer(1),
        op(RecordOp::Add),
        Term::Integer(5),
        op(RecordOp::Mul),
        op(RecordOp::Eq),
    ]);
    let input = counted_input(true);
    let program = Program::load(&global_plan_for(&layout).encode_to_vec()).unwrap();
    let catalog = HostCatalog::new().with_input([]);
    let bound = program.bind(&catalog).unwrap();
    for chunk_bytes in 1..=input.len() {
        bound
            .stream(
                Backend::Jit,
                &RunLimits::default(),
                StreamOptions {
                    chunk_bytes,
                    max_record_bytes: 5,
                    ..options()
                },
            )
            .unwrap()
            .read_from(&input[..], |execution| {
                assert_eq!(execution.rows, [[Cell::Int(3)]]);
                Ok(())
            })
            .unwrap();
    }
    layout.row[0].valid = record_expr(&[op(RecordOp::Length), Term::Integer(16), op(RecordOp::Eq)]);
    let program = Program::load(&global_plan_for(&layout).encode_to_vec()).unwrap();
    let bound = program.bind(&catalog).unwrap();
    bound.preflight(Backend::Jit).unwrap();
    assert!(!bound.supports_streaming(Backend::Auto));
    assert!(bound
        .stream(Backend::Jit, &RunLimits::default(), options())
        .is_err());
}

#[cfg(feature = "jit")]
#[test]
fn cumulative_text_includes_each_header_value_and_raw_hex_expansion() {
    let mut layout = counted_layout(true);
    layout.prefix[0].hidden = false;
    layout.prefix[0].contents = vec![7; 80];
    let mut input = vec![7; 80];
    input.extend(counted_input(false));
    let program = Program::load(&global_plan_for(&layout).encode_to_vec()).unwrap();
    let catalog = HostCatalog::new().with_input([]);
    let bound = program.bind(&catalog).unwrap();
    for chunk_bytes in [1, 5, 79, 80, input.len()] {
        for max_output_bytes in [479, 480] {
            let limits = RunLimits {
                max_output_bytes,
                ..RunLimits::default()
            };
            let opts = StreamOptions {
                chunk_bytes,
                max_record_bytes: 80,
                max_input_bytes: input.len() as u64,
                window_rows: None,
            };
            let mut rows = vec![];
            let result = bound
                .stream(Backend::Jit, &limits, opts)
                .unwrap()
                .read_from(&input[..], |execution| {
                    rows.extend(execution.rows);
                    Ok(())
                });
            if max_output_bytes == 480 {
                result.unwrap();
                assert_eq!(rows, [[Cell::Int(3)]]);
            } else {
                assert!(result.unwrap_err().detail().contains("text budget"));
                assert!(rows.is_empty());
            }
        }
    }
}

#[cfg(feature = "jit")]
#[test]
fn typed_stream_checks_hidden_floats_and_text_across_splits() {
    let mut layout = record_layout();
    layout.row.push(RecordField {
        name: "f".into(),
        kind: Kind::F4be.into(),
        hidden: true,
        ..Default::default()
    });
    layout.row.push(RecordField {
        name: "t".into(),
        kind: Kind::Utf8.into(),
        size: record_expr(&[Term::Integer(2)]),
        ..Default::default()
    });
    let program = Program::load(&global_plan_for(&layout).encode_to_vec()).unwrap();
    let catalog = HostCatalog::new().with_input([]);
    let bound = program.bind(&catalog).unwrap();
    let opts = StreamOptions {
        max_record_bytes: 10,
        ..options()
    };
    let mut data = [0; 20];
    data[8..10].copy_from_slice("ø".as_bytes());
    for bad in [None, Some(14), Some(18)] {
        let mut bytes = data;
        if let Some(at) = bad {
            bytes[at..at + 2].copy_from_slice(&[0xff, 0xff]);
        }
        let mut rows = vec![];
        let result = bound
            .stream(Backend::Jit, &RunLimits::default(), opts)
            .unwrap()
            .read_from(&bytes[..], |execution| {
                rows.extend(execution.rows);
                Ok(())
            });
        if bad.is_some() {
            assert!(result.is_err());
            assert!(rows.is_empty());
        } else {
            result.unwrap();
            assert_eq!(rows, [[Cell::Int(2)]]);
        }
    }
}

#[cfg(feature = "jit")]
#[test]
fn bounded_and_unsized_terminators_consume_different_spans() {
    let mut layout = record_layout();
    layout.repeat = Repeat::Once.into();
    layout.row = vec![
        RecordField {
            name: "label".into(),
            kind: Kind::Ascii.into(),
            size: record_expr(&[Term::Integer(4)]),
            terminator: Some(0),
            ..Default::default()
        },
        RecordField {
            name: "raw".into(),
            kind: Kind::Bytes.into(),
            terminator: Some(0),
            ..Default::default()
        },
        RecordField {
            name: "rest".into(),
            kind: Kind::Ascii.into(),
            size_eos: true,
            terminator: Some(0),
            ..Default::default()
        },
    ];
    let plan = PlanBuilder::new().root(
        builder::record(&layout).unwrap(),
        vec!["label".into(), "raw".into(), "rest".into()],
    );
    let program = Program::load(&plan.encode_to_vec()).unwrap();
    let limits = RunLimits::default();
    let data = [b'a', 0, 255, 255, 0xba, 0xdc, 0, b'b', 0, 255];
    let rows = program
        .run(&HostCatalog::new().with_input(data), &limits)
        .unwrap();
    assert_eq!(
        rows,
        [[
            Cell::Text("a".into()),
            Cell::Text("badc".into()),
            Cell::Text("b".into())
        ]]
    );
    assert!(program
        .run(&HostCatalog::new().with_input(&data[..6]), &limits)
        .is_err());
}

#[cfg(feature = "jit")]
#[test]
fn hidden_computed_and_bytes_predicates_are_enforced_in_both_modes() {
    use loom_runtime::record::RecordOp;
    for kind in [Kind::Value, Kind::Bytes] {
        let mut layout = record_layout();
        layout.row.push(RecordField {
            name: "guard".into(),
            kind: kind.into(),
            hidden: true,
            size: (kind == Kind::Bytes).then(|| record_expr(&[Term::Integer(1)]).unwrap()),
            value: (kind == Kind::Value).then(|| record_expr(&[Term::Field(0)]).unwrap()),
            valid: record_expr(&[
                Term::Field(0),
                Term::Integer(1),
                Term::Op(RecordOp::Eq.into()),
            ]),
            ..Default::default()
        });
        let program = Program::load(&global_plan_for(&layout).encode_to_vec()).unwrap();
        let limits = RunLimits::default();
        let catalog = HostCatalog::new().with_input([]);
        let bound = program.bind(&catalog).unwrap();
        let mut input = 2_i32.to_le_bytes().to_vec();
        if kind == Kind::Bytes {
            input.push(0);
        }
        let buffered = program
            .run(&HostCatalog::new().with_input(&input[..]), &limits)
            .unwrap_err();
        let streamed = bound
            .stream(
                Backend::Jit,
                &limits,
                StreamOptions {
                    max_record_bytes: 5,
                    ..options()
                },
            )
            .unwrap()
            .read_from(&input[..], |_| panic!("invalid row emitted"))
            .unwrap_err();
        for error in [buffered, streamed] {
            assert!(
                error.detail().contains("guard: record validation failed"),
                "{error}"
            );
        }
    }
}
