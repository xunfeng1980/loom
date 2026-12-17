use anyhow::{bail, Result};
use loom_sql::{
    distribution::{HostPolicy, PolicyDenial, Program, StreamOptions},
    Backend, Cell, Execution, Limits,
};
use serde_json::json;
use std::{
    io::{self, BufRead, BufReader, Read, Write},
    process::{Command, Stdio},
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
        max_steps: 80,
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
        for limit in [
            Limits { max_steps: 79, ..l },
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
