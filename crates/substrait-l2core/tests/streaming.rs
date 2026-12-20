use prost::Message;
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

fn options() -> StreamOptions {
    StreamOptions {
        chunk_bytes: 1,
        max_record_bytes: 4,
        max_input_bytes: 64,
        window_rows: None,
    }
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
