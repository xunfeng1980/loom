use anyhow::{bail, Result};
use loom_sql::{
    distribution::{
        run_cli_with_io, HostPolicy, PolicyDenial, Program, StreamEvent, StreamOptions,
    },
    Backend, Cell, Execution, Limits,
};
use serde_json::json;
use std::{
    io::{self, BufRead, BufReader, Read, Write},
    process::{Command, Output, Stdio},
    sync::mpsc,
    thread,
    time::Duration,
};

macro_rules! plan {
    ($name:literal) => {
        Program::load(include_bytes!(concat!(
            "../../../conformance/v1/plans/",
            $name,
            ".substrait"
        )))
        .unwrap()
    };
}
const FIXED: &[u8] = include_bytes!("../../../assets/program-distribution/kaitai/fixed.bin");
const VARIABLE: &[u8] = include_bytes!("../../../assets/program-distribution/kaitai/variable.bin");
const PACKETS: &[u8] = include_bytes!("../../../assets/program-distribution/kaitai/packets.bin");
const SIMPLE: &[u8] = include_bytes!("../../../assets/program-distribution/sensor.bin");
const INTERP: Backend = Backend::Interpreter;
const ENGINES: &[Backend] = &[
    INTERP,
    #[cfg(feature = "jit")]
    Backend::Jit,
];
const DELTA: &[u8] = &[104, 0, 0, 0, 254, 3];

fn runtime_stdin(args: &[&str], input: &[u8]) -> Result<Output> {
    let mut child = Command::new(env!("CARGO_BIN_EXE_loom-runtime"))
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    child.stdin.take().unwrap().write_all(input)?;
    Ok(child.wait_with_output()?)
}

fn ndjson_slice(bytes: &[u8]) -> Vec<serde_json::Value> {
    std::str::from_utf8(bytes)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

fn ndjson(output: &Output) -> Vec<serde_json::Value> {
    ndjson_slice(&output.stdout)
}

fn collect(
    p: &Program,
    b: Backend,
    data: &[u8],
    l: &Limits,
    o: StreamOptions,
) -> Result<Vec<Vec<Vec<Cell>>>> {
    let mut out = vec![];
    p.stream(b, l, &HostPolicy::portable(), o)?
        .read_from(data, |e| {
            assert_eq!(e.backend, b);
            out.push(e.rows);
            Ok(())
        })?;
    Ok(out)
}

fn event_json(event: StreamEvent) -> serde_json::Value {
    match event {
        StreamEvent::Window(window) => json!({
            "type": "window",
            "window_id": window.window_id,
            "first": window.first,
            "last": window.last,
            "backend": window.execution.backend.as_str(),
            "rows": window.execution.rows,
        }),
        StreamEvent::End(end) => json!({
            "type": "end",
            "window_count": end.window_count,
            "source_rows": end.source_rows,
        }),
    }
}

fn collect_events(
    p: &Program,
    b: Backend,
    data: &[u8],
    l: &Limits,
    o: StreamOptions,
) -> Result<Vec<serde_json::Value>> {
    let mut out = Vec::new();
    p.stream(b, l, &HostPolicy::portable(), o)?
        .read_from_events(data, |event| {
            out.push(event_json(event));
            Ok(())
        })?;
    Ok(out)
}

#[test]
fn every_split_preserves_state_and_defers_publication() -> Result<()> {
    let l = Limits::default();
    for (p, bytes, engines) in [
        (plan!("sensor"), SIMPLE, &[INTERP][..]),
        (plan!("temperature"), SIMPLE, &[INTERP][..]),
        (plan!("delta"), DELTA, &[INTERP][..]),
        (plan!("packets"), PACKETS, &[INTERP][..]),
        (plan!("fixed"), FIXED, ENGINES),
        (plan!("variable"), VARIABLE, ENGINES),
    ] {
        let expected = p.run(Some(bytes), &l)?;
        for &backend in engines {
            assert!(p.supports_streaming(backend));
            for i in 0..=bytes.len() {
                let mut s = p.stream(
                    backend,
                    &l,
                    &HostPolicy::portable(),
                    StreamOptions::default(),
                )?;
                let early = |_: Execution| -> Result<()> { panic!("unexpected early publication") };
                s.push(&bytes[..i], early)?;
                s.push(&[], early)?;
                s.push(&bytes[i..], early)?;
                let mut n = 0;
                s.finish(|e| {
                    assert_eq!(e.rows, expected, "{backend:?} split {i}");
                    n += 1;
                    Ok(())
                })?;
                assert_eq!(n, 1);
            }
            for chunk in [1, 2, 3, 7, 13, 31, 4096] {
                let o = StreamOptions {
                    chunk_bytes: chunk,
                    ..Default::default()
                };
                assert_eq!(
                    collect(&p, backend, bytes, &l, o)?,
                    std::slice::from_ref(&expected)
                );
            }
        }
    }
    Ok(())
}

#[test]
fn truncated_tail_failing_validation_or_io_error_publishes_nothing() -> Result<()> {
    let p = plan!("variable");
    let mut corrupt = VARIABLE.to_vec();
    *corrupt.last_mut().unwrap() = 101; // invalid humidity, not requested by SQL
    for &backend in ENGINES {
        for bytes in [&[][..], &VARIABLE[..VARIABLE.len() - 1], &corrupt[..]] {
            let s = p.stream(
                backend,
                &Limits::default(),
                &HostPolicy::portable(),
                StreamOptions {
                    chunk_bytes: 2,
                    ..Default::default()
                },
            )?;
            assert!(s.read_from(bytes, |_| panic!("partial output")).is_err());
        }
        struct Broken;
        impl Read for Broken {
            fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
                Err(io::Error::other("disconnected"))
            }
        }
        let s = p.stream(
            backend,
            &Limits::default(),
            &HostPolicy::portable(),
            StreamOptions::default(),
        )?;
        let e = s
            .read_from(VARIABLE.chain(Broken), |_| panic!("io failure published"))
            .unwrap_err();
        assert_eq!(e.to_string(), "disconnected");
    }
    Ok(())
}

#[test]
fn stream_budgets_and_denials_survive_fragmentation() -> Result<()> {
    let p = plan!("variable");
    let o = StreamOptions {
        chunk_bytes: 1,
        max_record_bytes: 9,
        max_input_bytes: 35,
        window_rows: None,
    };
    let l = Limits {
        max_steps: 113,
        max_cells: 3,
        ..Limits::default()
    };
    for &backend in ENGINES {
        assert_eq!(
            json!(collect(&p, backend, VARIABLE, &l, o)?),
            json!([[[3, 67.0, 150]]])
        );
        let err = p
            .stream(backend, &l, &HostPolicy::default(), o)
            .err()
            .unwrap();
        assert!(err.is::<PolicyDenial>());
        let short_steps = if backend == INTERP { 112 } else { 79 };
        for limit in [
            Limits {
                max_steps: short_steps,
                ..l
            },
            Limits { max_cells: 2, ..l },
            Limits { max_bytes: 1, ..l },
        ] {
            assert!(collect(&p, backend, VARIABLE, &limit, o).is_err());
        }
        for options in [
            StreamOptions {
                chunk_bytes: 0,
                ..o
            },
            StreamOptions {
                max_record_bytes: 8,
                ..o
            },
            StreamOptions {
                max_input_bytes: 34,
                ..o
            },
            StreamOptions {
                window_rows: Some(0),
                ..o
            },
        ] {
            assert!(collect(&p, backend, VARIABLE, &l, options).is_err());
        }
        // Decoded bytes become lowercase hex. Budget applies to all chunks.
        let bytes = VARIABLE.repeat(100);
        let o = StreamOptions {
            chunk_bytes: 11,
            ..Default::default()
        };
        let l = Limits {
            max_bytes: 1999,
            ..Limits::default()
        };
        assert!(collect(&p, backend, &bytes, &l, o).is_err());
        let exact = Limits {
            max_bytes: 2000,
            ..l
        };
        assert_eq!(
            json!(collect(&p, backend, &bytes, &exact, o)?),
            json!([[[300, 67.0, 150]]])
        );
        let mut s = p.stream(backend, &l, &HostPolicy::portable(), o)?;
        let bad = [0, 0, 0, 0, 255];
        assert!(s.push(&bad, |_| Ok(())).is_err());
        assert!(s.push(VARIABLE, |_| Ok(())).is_err());
        assert!(s.finish(|_| panic!("poisoned output")).is_err());
    }
    Ok(())
}

#[test]
fn byte_limit_commits_the_same_windows_regardless_of_read_size() -> Result<()> {
    let plan = plan!("sensor");
    let expected = collect(
        &plan,
        INTERP,
        &SIMPLE[..8],
        &Limits::default(),
        StreamOptions::default(),
    )?;
    for chunk_bytes in [1, 7, SIMPLE.len()] {
        let opts = StreamOptions {
            chunk_bytes,
            window_rows: Some(2),
            max_input_bytes: 8,
            ..Default::default()
        };
        for reader in [true, false] {
            let mut session =
                plan.stream(INTERP, &Limits::default(), &HostPolicy::portable(), opts)?;
            let mut out = Vec::new();
            let emit = |e: Execution| {
                out.push(e.rows);
                Ok(())
            };
            let error = if reader {
                session.read_from(SIMPLE, emit)
            } else {
                session.push(SIMPLE, emit)
            }
            .unwrap_err();
            assert!(error
                .to_string()
                .contains("stream input byte limit exceeded"));
            assert_eq!(out, expected);
        }
    }
    Ok(())
}

#[test]
fn windows_count_source_rows_and_never_reset_grants_steps_or_decoder() -> Result<()> {
    let p = plan!("sensor");
    let mut o = StreamOptions {
        chunk_bytes: 1,
        window_rows: Some(2),
        ..Default::default()
    };
    let l = Limits::default();
    assert_eq!(
        json!(collect(&p, INTERP, SIMPLE, &l, o)?),
        json!([
            [[0, null, null, null, null]],
            [[2, 20, 24, 44, 22.0]],
            [[1, 31, 31, 31, 31.0]]
        ])
    );
    let exact = &SIMPLE[..16];
    assert_eq!(collect(&p, INTERP, exact, &l, o)?.len(), 2);
    assert!(collect(&p, INTERP, SIMPLE, &Limits { max_cells: 14, ..l }, o).is_err());
    assert!(collect(&p, INTERP, SIMPLE, &Limits { max_steps: 4, ..l }, o).is_err());
    let mut s = p.stream(INTERP, &l, &HostPolicy::portable(), o)?;
    assert!(s.push(SIMPLE, |_| bail!("sink closed")).is_err());
    assert!(s.finish(|_| panic!("sink failure was ignored")).is_err());
    o.window_rows = Some(1);
    assert_eq!(
        json!(collect(&plan!("delta"), INTERP, DELTA, &l, o)?),
        json!([[[104]], [[null]], [[105]]])
    );
    Ok(())
}

#[test]
fn a_pipe_publishes_one_window_before_eof_and_rejects_a_partial_tail() -> Result<()> {
    let mut child = Command::new(env!("CARGO_BIN_EXE_loom-runtime"))
        .args([
            "run",
            "../../conformance/v1/plans/variable.substrait",
            "--input",
            "-",
            "--window-rows",
            "5",
            "--chunk-bytes",
            "3",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let mut writer = child.stdin.take().unwrap();
    let mut reader = BufReader::new(child.stdout.take().unwrap());
    let (tx, rx) = mpsc::channel();
    let t = thread::spawn(move || {
        let mut first = String::new();
        reader.read_line(&mut first).unwrap();
        let _ = tx.send(first);
        let mut tail = String::new();
        reader.read_to_string(&mut tail).unwrap();
        tail
    });
    writer.write_all(VARIABLE)?;
    writer.flush()?;
    let first = rx.recv_timeout(Duration::from_secs(5));
    writer.write_all(&VARIABLE[..2])?;
    drop(writer);
    let result = child.wait_with_output()?;
    assert!(t.join().unwrap().is_empty());
    let line = serde_json::from_str::<serde_json::Value>(&first?)?;
    assert_eq!(line["rows"], json!([[3, 67.0, 150]]));
    assert!(!result.status.success());
    assert!(String::from_utf8_lossy(&result.stderr).contains("truncated"));
    Ok(())
}

#[test]
fn explicit_unsupported_streaming_never_attempts_input_io() {
    for (plan, b) in [
        ("report", "interp"),
        ("fixed", "duckdb-native"),
        ("packets", "jit"),
    ] {
        let r = Command::new(env!("CARGO_BIN_EXE_loom-runtime"))
            .args([
                "run",
                &format!("../../conformance/v1/plans/{plan}.substrait"),
                "--stream",
                "--input",
                "absent-do-not-open",
                "--backend",
                b,
            ])
            .output()
            .unwrap();
        assert!(!r.status.success() && r.stdout.is_empty());
        let message = String::from_utf8_lossy(&r.stderr);
        assert!(!message.contains("absent-do-not-open"), "{message}");
    }
}

#[test]
fn legacy_window_boundaries_filtering_and_arbitrary_splits_are_stable() -> Result<()> {
    let p = plan!("sensor");
    let l = Limits::default();
    let o = StreamOptions {
        chunk_bytes: 3,
        window_rows: Some(2),
        ..Default::default()
    };
    let expected = json!([
        [[0, null, null, null, null]],
        [[2, 20, 24, 44, 22.0]],
        [[1, 31, 31, 31, 31.0]]
    ]);
    assert_eq!(json!(collect(&p, INTERP, SIMPLE, &l, o)?), expected);
    assert_eq!(collect(&p, INTERP, &SIMPLE[..16], &l, o)?.len(), 2);
    assert_eq!(
        json!(collect(&p, INTERP, &[0; 20], &l, o)?),
        json!([
            [[0, null, null, null, null]],
            [[0, null, null, null, null]],
            [[0, null, null, null, null]]
        ])
    );
    for split in 0..=SIMPLE.len() {
        let mut s = p.stream(INTERP, &l, &HostPolicy::portable(), o)?;
        let mut out = Vec::new();
        let mut emit = |e: Execution| {
            out.push(e.rows);
            Ok(())
        };
        s.push(&SIMPLE[..split], &mut emit)?;
        s.push(&[], &mut emit)?;
        s.push(&SIMPLE[split..], &mut emit)?;
        s.finish(&mut emit)?;
        assert_eq!(json!(out), expected, "split {split}");
    }
    Ok(())
}

#[test]
fn legacy_later_error_and_every_sink_stage_keep_their_contract() -> Result<()> {
    let p = plan!("sensor");
    let l = Limits::default();
    let o = StreamOptions {
        window_rows: Some(2),
        ..Default::default()
    };
    let s = p.stream(INTERP, &l, &HostPolicy::portable(), o)?;
    let mut out = Vec::new();
    let error = s
        .read_from(&SIMPLE[..15], |e: Execution| {
            out.push(e.rows);
            Ok(())
        })
        .unwrap_err();
    assert!(error.to_string().contains("incomplete input row"));
    assert_eq!(out.len(), 1, "the pending second window was published");

    let mut s = p.stream(INTERP, &l, &HostPolicy::portable(), o)?;
    let mut calls = 0;
    assert!(s
        .push(SIMPLE, |_| -> Result<()> {
            calls += 1;
            bail!("first sink failed")
        })
        .is_err());
    assert_eq!(calls, 1);
    assert!(s.push(&[], |_| Ok(())).is_err());
    assert!(s.finish(|_| Ok(())).is_err());

    let mut s = p.stream(INTERP, &l, &HostPolicy::portable(), o)?;
    let mut calls = 0;
    assert!(s
        .push(SIMPLE, |_| -> Result<()> {
            calls += 1;
            if calls == 2 {
                bail!("middle sink failed")
            }
            Ok(())
        })
        .is_err());
    assert_eq!(calls, 2);

    let mut s = p.stream(
        INTERP,
        &l,
        &HostPolicy::portable(),
        StreamOptions::default(),
    )?;
    s.push(SIMPLE, |_| panic!("published before finish"))?;
    assert_eq!(
        s.finish(|_| bail!("finish sink failed"))
            .unwrap_err()
            .to_string(),
        "finish sink failed"
    );
    Ok(())
}

#[cfg(feature = "frontend")]
#[test]
fn legacy_count_zero_and_empty_projection_are_distinct() -> Result<()> {
    let schema =
        "meta: {id: samples}\nseq:\n  - {id: value, type: u1, repeat: expr, repeat-expr: 0}\n";
    for (sql, expected) in [
        ("SELECT count(*) AS n FROM samples", json!([[[0]]])),
        ("SELECT value FROM samples", json!([[]])),
    ] {
        let p = Program::load(&loom_sql::distribution::compile_with_schema(sql, schema)?)?;
        assert_eq!(
            json!(collect(
                &p,
                INTERP,
                &[],
                &Limits::default(),
                StreamOptions::default()
            )?),
            expected
        );
        assert_eq!(
            json!(collect_events(
                &p,
                INTERP,
                &[],
                &Limits::default(),
                StreamOptions::default()
            )?),
            json!([
                {"type":"window","window_id":0,"first":0,"last":0,"backend":"interp","rows":expected[0].clone()},
                {"type":"end","window_count":1,"source_rows":0}
            ])
        );
    }
    Ok(())
}

#[test]
fn window_events_match_legacy_rows_and_survive_every_outer_split() -> Result<()> {
    let p = plan!("sensor");
    let l = Limits::default();
    let o = StreamOptions {
        chunk_bytes: 2,
        window_rows: Some(2),
        ..Default::default()
    };
    let legacy = collect(&p, INTERP, SIMPLE, &l, o)?;
    let expected = json!([
        {"type":"window","window_id":0,"first":0,"last":2,"backend":"interp","rows":[[0,null,null,null,null]]},
        {"type":"window","window_id":1,"first":2,"last":4,"backend":"interp","rows":[[2,20,24,44,22.0]]},
        {"type":"window","window_id":2,"first":4,"last":5,"backend":"interp","rows":[[1,31,31,31,31.0]]},
        {"type":"end","window_count":3,"source_rows":5}
    ]);
    let events = collect_events(&p, INTERP, SIMPLE, &l, o)?;
    assert_eq!(json!(events), expected);
    for (event, rows) in events[..3].iter().zip(legacy) {
        assert_eq!(event["rows"], json!(rows));
    }
    for split in 0..=SIMPLE.len() {
        let mut s = p.stream(INTERP, &l, &HostPolicy::portable(), o)?;
        let mut events = Vec::new();
        let mut emit = |event| {
            events.push(event_json(event));
            Ok(())
        };
        s.push_events(&SIMPLE[..split], &mut emit)?;
        s.push_events(&[], &mut emit)?;
        s.push_events(&SIMPLE[split..], &mut emit)?;
        s.finish_events(&mut emit)?;
        assert_eq!(json!(events), expected, "split {split}");
    }
    assert_eq!(
        json!(collect_events(&p, INTERP, &SIMPLE[..16], &l, o)?),
        json!([
            expected[0].clone(),
            expected[1].clone(),
            {"type":"end","window_count":2,"source_rows":4}
        ])
    );
    let filtered = collect_events(&p, INTERP, &[0; 20], &l, o)?;
    assert_eq!(filtered.len(), 4);
    for (id, event) in filtered[..3].iter().enumerate() {
        assert_eq!(event["window_id"], id);
        assert_eq!(event["first"], id * 2);
        assert_eq!(event["last"], (id * 2 + 2).min(5));
        assert_eq!(event["rows"], json!([[0, null, null, null, null]]));
    }
    assert_eq!(
        filtered[3],
        json!({"type":"end","window_count":3,"source_rows":5})
    );
    Ok(())
}

#[test]
fn no_window_events_use_the_actual_backend_and_existing_jit_row_count() -> Result<()> {
    let l = Limits::default();
    for (p, bytes, source_rows) in [(plan!("fixed"), FIXED, 5), (plan!("variable"), VARIABLE, 5)] {
        for &backend in ENGINES {
            let legacy = collect(&p, backend, bytes, &l, StreamOptions::default())?;
            let events = collect_events(&p, backend, bytes, &l, StreamOptions::default())?;
            assert_eq!(events.len(), 2);
            assert_eq!(events[0]["type"], "window");
            assert_eq!(events[0]["window_id"], 0);
            assert_eq!(events[0]["first"], 0);
            assert_eq!(events[0]["last"], source_rows);
            assert_eq!(events[0]["backend"], backend.as_str());
            assert_eq!(events[0]["rows"], json!(legacy[0]));
            assert_eq!(
                events[1],
                json!({"type":"end","window_count":1,"source_rows":source_rows})
            );
        }
    }
    Ok(())
}

#[test]
fn event_errors_have_no_end_and_emit_or_end_sink_failures_poison() -> Result<()> {
    let p = plan!("sensor");
    let l = Limits::default();
    let o = StreamOptions {
        window_rows: Some(2),
        ..Default::default()
    };
    let s = p.stream(INTERP, &l, &HostPolicy::portable(), o)?;
    let mut events = Vec::new();
    assert!(s
        .read_from_events(&SIMPLE[..15], |event| {
            events.push(event_json(event));
            Ok(())
        })
        .is_err());
    assert_eq!(events.len(), 1);
    assert_eq!(events[0]["type"], "window");

    let mut s = p.stream(INTERP, &l, &HostPolicy::portable(), o)?;
    assert!(s
        .push_events(SIMPLE, |_| bail!("event sink failed"))
        .is_err());
    assert!(s.push_events(&[], |_| Ok(())).is_err());
    assert!(s
        .finish_events(|_| panic!("poisoned event output"))
        .is_err());

    let mut s = p.stream(
        INTERP,
        &l,
        &HostPolicy::portable(),
        StreamOptions::default(),
    )?;
    s.push_events(SIMPLE, |_| panic!("published before EOF"))?;
    let mut windows = 0;
    let mut ends = 0;
    assert_eq!(
        s.finish_events(|event| {
            match event {
                StreamEvent::Window(_) => {
                    windows += 1;
                    Ok(())
                }
                StreamEvent::End(_) => {
                    ends += 1;
                    bail!("end sink failed")
                }
            }
        })
        .unwrap_err()
        .to_string(),
        "end sink failed"
    );
    assert_eq!((windows, ends), (1, 1));
    Ok(())
}

#[test]
fn runtime_legacy_is_byte_exact_and_windows_v1_is_chunk_invariant() -> Result<()> {
    let base = [
        "run",
        "../../conformance/v1/plans/sensor.substrait",
        "--input",
        "-",
        "--window-rows",
        "2",
    ];
    let legacy = runtime_stdin(&base, SIMPLE)?;
    assert!(legacy.status.success(), "{legacy:?}");
    let expected_legacy = concat!(
        "{\"columns\":[\"samples\",\"low\",\"high\",\"total\",\"mean\"],\"rows\":[[0,null,null,null,null]]}\n",
        "{\"columns\":[\"samples\",\"low\",\"high\",\"total\",\"mean\"],\"rows\":[[2,20,24,44,22.0]]}\n",
        "{\"columns\":[\"samples\",\"low\",\"high\",\"total\",\"mean\"],\"rows\":[[1,31,31,31,31.0]]}\n"
    );
    assert_eq!(String::from_utf8(legacy.stdout)?, expected_legacy);
    let explicit = runtime_stdin(
        &[&base[..], &["--output-format", "legacy"]].concat(),
        SIMPLE,
    )?;
    assert!(explicit.status.success());
    assert_eq!(String::from_utf8(explicit.stdout)?, expected_legacy);

    let expected = json!([
        {"protocol":"loom-window-output/v1","type":"window","window_id":0,"first":0,"last":2,"final":false,"backend":"interp","columns":["samples","low","high","total","mean"],"rows":[[0,null,null,null,null]]},
        {"protocol":"loom-window-output/v1","type":"window","window_id":1,"first":2,"last":4,"final":false,"backend":"interp","columns":["samples","low","high","total","mean"],"rows":[[2,20,24,44,22.0]]},
        {"protocol":"loom-window-output/v1","type":"window","window_id":2,"first":4,"last":5,"final":false,"backend":"interp","columns":["samples","low","high","total","mean"],"rows":[[1,31,31,31,31.0]]},
        {"protocol":"loom-window-output/v1","type":"end","final":true,"window_count":3,"source_rows":5}
    ]);
    for chunk in ["1", "2", "3", "64"] {
        let output = runtime_stdin(
            &[
                &base[..],
                &["--chunk-bytes", chunk, "--output-format", "windows-v1"],
            ]
            .concat(),
            SIMPLE,
        )?;
        assert!(output.status.success(), "{output:?}");
        assert_eq!(json!(ndjson(&output)), expected, "chunk {chunk}");
    }
    let exact = runtime_stdin(
        &[
            &base[..],
            &["--chunk-bytes", "3", "--output-format", "windows-v1"],
        ]
        .concat(),
        &SIMPLE[..16],
    )?;
    assert!(exact.status.success());
    let exact = ndjson(&exact);
    assert_eq!(exact.len(), 3);
    assert_eq!(exact[2]["type"], "end");
    assert_eq!(exact[2]["window_count"], 2);
    assert_eq!(exact[2]["source_rows"], 4);
    Ok(())
}

#[test]
fn runtime_windows_v1_errors_are_terminal_and_preflight_never_opens_input() -> Result<()> {
    let output = runtime_stdin(
        &[
            "run",
            "../../conformance/v1/plans/sensor.substrait",
            "--input",
            "-",
            "--window-rows",
            "2",
            "--output-format",
            "windows-v1",
        ],
        &SIMPLE[..15],
    )?;
    assert!(!output.status.success());
    let events = ndjson(&output);
    assert_eq!(events.len(), 2);
    assert_eq!(events[0]["type"], "window");
    assert_eq!(events[1]["protocol"], "loom-window-output/v1");
    assert_eq!(events[1]["type"], "error");
    assert_eq!(events[1]["final"], true);
    assert_eq!(events[1]["next_window_id"], 1);
    assert_eq!(events[1]["next_source_row"], 2);
    assert_eq!(events[1]["error"]["code"], "invalid_input");
    assert!(String::from_utf8_lossy(&output.stderr).contains("incomplete input row"));

    for (extra, code) in [
        (&["--stream", "--allow", "none"][..], "policy_denied"),
        (&[][..], "preflight_error"),
        (&["--stream", "--window-rows", "0"][..], "preflight_error"),
    ] {
        let output = Command::new(env!("CARGO_BIN_EXE_loom-runtime"))
            .args([
                "run",
                "../../conformance/v1/plans/sensor.substrait",
                "--input",
                "absent-do-not-open",
                "--output-format",
                "windows-v1",
            ])
            .args(extra)
            .output()?;
        assert!(!output.status.success());
        let events = ndjson(&output);
        assert_eq!(events.len(), 1);
        assert_eq!(events[0]["type"], "error");
        assert_eq!(events[0]["final"], true);
        assert_eq!(events[0]["next_window_id"], 0);
        assert_eq!(events[0]["next_source_row"], 0);
        assert_eq!(events[0]["error"]["code"], code);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(!stderr.contains("absent-do-not-open"), "{stderr}");
    }
    Ok(())
}

#[test]
fn windows_v1_late_input_io_preserves_the_published_prefix_and_legacy_behavior() -> Result<()> {
    struct Broken;
    impl Read for Broken {
        fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
            Err(io::Error::other("disconnected"))
        }
    }
    let args = [
        "../../conformance/v1/plans/sensor.substrait",
        "--input",
        "-",
        "--window-rows",
        "2",
    ]
    .into_iter()
    .map(String::from)
    .collect::<Vec<_>>();
    for format in ["windows-v1", "legacy"] {
        let mut output = Vec::new();
        let result = run_cli_with_io(
            args.iter()
                .cloned()
                .chain(["--output-format".into(), format.into()]),
            (&SIMPLE[..8]).chain(Broken),
            &mut output,
        );
        assert_eq!(result.as_ref().map(|_| 0).unwrap_or(1), 1);
        assert_eq!(result.unwrap_err().to_string(), "disconnected");
        if format == "windows-v1" {
            let events = ndjson_slice(&output);
            assert_eq!(events.len(), 2);
            assert_eq!(events[0]["type"], "window");
            assert_eq!(events[0]["window_id"], 0);
            assert_eq!(events[0]["first"], 0);
            assert_eq!(events[0]["last"], 2);
            assert_eq!(events[1]["type"], "error");
            assert_eq!(events[1]["final"], true);
            assert_eq!(events[1]["next_window_id"], 1);
            assert_eq!(events[1]["next_source_row"], 2);
            assert_eq!(events[1]["error"]["code"], "input_io");
            assert!(events.iter().all(|event| event["type"] != "end"));
        } else {
            assert_eq!(
                String::from_utf8(output)?,
                "{\"columns\":[\"samples\",\"low\",\"high\",\"total\",\"mean\"],\"rows\":[[0,null,null,null,null]]}\n"
            );
        }
    }
    Ok(())
}

#[test]
fn runtime_windows_v1_late_resource_limit_preserves_the_published_prefix() -> Result<()> {
    let base = [
        "run",
        "../../conformance/v1/plans/sensor.substrait",
        "--input",
        "-",
        "--window-rows",
        "2",
        "--max-cells",
        "9",
    ];
    let output = runtime_stdin(
        &[&base[..], &["--output-format", "windows-v1"]].concat(),
        SIMPLE,
    )?;
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    let events = ndjson(&output);
    assert_eq!(events.len(), 2);
    assert_eq!(events[0]["type"], "window");
    assert_eq!(events[0]["window_id"], 0);
    assert_eq!(events[0]["first"], 0);
    assert_eq!(events[0]["last"], 2);
    assert_eq!(events[1]["type"], "error");
    assert_eq!(events[1]["final"], true);
    assert_eq!(events[1]["next_window_id"], 1);
    assert_eq!(events[1]["next_source_row"], 2);
    assert_eq!(events[1]["error"]["code"], "resource_limit");
    assert!(events.iter().all(|event| event["type"] != "end"));

    let legacy = runtime_stdin(&base, SIMPLE)?;
    assert_eq!(legacy.status.code(), Some(1), "{legacy:?}");
    assert_eq!(
        String::from_utf8(legacy.stdout)?,
        "{\"columns\":[\"samples\",\"low\",\"high\",\"total\",\"mean\"],\"rows\":[[0,null,null,null,null]]}\n"
    );
    assert!(String::from_utf8_lossy(&legacy.stderr).contains("result cell budget exceeded"));
    Ok(())
}

#[test]
fn runtime_windows_v1_broken_stdout_is_not_a_recursive_error_event() -> Result<()> {
    let mut child = Command::new(env!("CARGO_BIN_EXE_loom-runtime"))
        .args([
            "run",
            "../../conformance/v1/plans/temperature.substrait",
            "--input",
            "-",
            "--window-rows",
            "1",
            "--output-format",
            "windows-v1",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    drop(child.stdout.take());
    let _ = child.stdin.take().unwrap().write_all(&SIMPLE.repeat(1000));
    let output = child.wait_with_output()?;
    assert!(!output.status.success());
    assert!(output.stdout.is_empty());
    Ok(())
}

#[cfg(feature = "jit")]
#[test]
fn runtime_windows_v1_reports_the_actual_jit_backend() -> Result<()> {
    let output = runtime_stdin(
        &[
            "run",
            "../../conformance/v1/plans/fixed.substrait",
            "--input",
            "-",
            "--backend",
            "jit",
            "--output-format",
            "windows-v1",
        ],
        FIXED,
    )?;
    assert!(output.status.success(), "{output:?}");
    let events = ndjson(&output);
    assert_eq!(events.len(), 2);
    assert_eq!(events[0]["type"], "window");
    assert_eq!(events[0]["backend"], "jit");
    assert_eq!(events[0]["first"], 0);
    assert_eq!(events[0]["last"], 5);
    assert_eq!(events[1]["type"], "end");
    assert_eq!(events[1]["source_rows"], 5);
    Ok(())
}

#[test]
fn reader_never_requests_unbounded_buffers_or_uses_a_short_read_as_eof() -> Result<()> {
    struct Feed {
        bytes: usize,
        interrupted: bool,
    }
    impl Read for Feed {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            assert!(buf.len() <= 17);
            if !self.interrupted {
                self.interrupted = true;
                return Err(io::ErrorKind::Interrupted.into());
            }
            let n = buf.len().min(7);
            self.bytes += n;
            buf[..n].fill(0);
            Ok(n)
        }
    }
    let mut reader = Feed {
        bytes: 0,
        interrupted: false,
    };
    let p = plan!("sensor");
    let o = StreamOptions {
        chunk_bytes: 17,
        max_input_bytes: 1024,
        ..Default::default()
    };
    let s = p.stream(INTERP, &Limits::default(), &HostPolicy::portable(), o)?;
    assert!(s
        .read_from(&mut reader, |_| panic!("oversized stream emitted"))
        .is_err());
    assert_eq!(reader.bytes, 1025);
    Ok(())
}
