use super::{HostPolicy, Program, StreamEvent, StreamOptions, MAX_PROGRAM};
use crate::{Backend, Cell, Limits};
use anyhow::{bail, ensure, Context, Result};
use std::{
    fs::File,
    io::{Read, Write},
};

pub const USAGE: &str = "loom run PROGRAM.substrait [--input FILE|-] [--stream] [--chunk-bytes N] [--max-input-bytes N] [--max-record-bytes N] [--window-rows N] [--output-format legacy|windows-v1] [--backend interp|jit|duckdb|duckdb-native] [--allow CAP,...|none] [--allow-functions SIG,...|none] [--on-error abort|reject] [--reject-nullable] [--max-steps N] [--max-cells N] [--max-bytes N]";

#[derive(Clone, Copy, Eq, PartialEq)]
enum OutputFormat {
    Legacy,
    WindowsV1,
}

#[derive(Default)]
struct OutputProgress {
    next_window_id: u64,
    next_source_row: u64,
    started: bool,
}

#[derive(Debug)]
struct SinkError(anyhow::Error);

impl std::fmt::Display for SinkError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.fmt(f)
    }
}

impl std::error::Error for SinkError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        self.0.source()
    }
}

fn write_output(output: &mut dyn Write, value: &impl serde::Serialize) -> Result<()> {
    (|| {
        serde_json::to_writer(&mut *output, value)?;
        writeln!(output)?;
        output.flush()?;
        Ok(())
    })()
    .map_err(|error| SinkError(error).into())
}

fn error_code(error: &anyhow::Error, progress: &OutputProgress) -> &'static str {
    if error.chain().any(|e| e.is::<super::PolicyDenial>()) {
        return "policy_denied";
    }
    if error.chain().any(|e| e.is::<std::io::Error>()) {
        return "input_io";
    }
    let message = format!("{error:#}");
    if message.contains("budget exceeded") || message.contains("limit exceeded") {
        return "resource_limit";
    }
    if !progress.started {
        "preflight_error"
    } else {
        "invalid_input"
    }
}

#[derive(serde::Serialize)]
struct ErrorEvent<'a> {
    protocol: &'static str,
    r#type: &'static str,
    r#final: bool,
    next_window_id: u64,
    next_source_row: u64,
    error: ErrorDetail<'a>,
}

#[derive(serde::Serialize)]
struct ErrorDetail<'a> {
    code: &'static str,
    message: &'a str,
}
#[cfg(feature = "frontend")]
pub const COMPILE_USAGE: &str = "loom compile (QUERY.sql [--schema FORMAT.ksy] | FORMAT.ksy) -o PROGRAM.substrait [--on-error abort|reject] [--reject-nullable]";
pub const INSPECT_USAGE: &str = "loom inspect PROGRAM.substrait";

fn list(value: &str) -> Vec<&str> {
    if value == "none" {
        vec![]
    } else {
        value.split(',').collect()
    }
}

fn error_policy(policy: HostPolicy, value: &str) -> Result<HostPolicy> {
    match value {
        "abort" => Ok(policy),
        "reject" => Ok(policy.reject_fallible()),
        _ => bail!("expected --on-error abort|reject"),
    }
}

fn read(path: &str, max: usize) -> Result<Vec<u8>> {
    read_checked(path, max, |_| Ok(()))
}

fn read_checked(
    path: &str,
    max: usize,
    check_len: impl FnOnce(usize) -> Result<()>,
) -> Result<Vec<u8>> {
    let file = File::open(path).with_context(|| format!("open {path}"))?;
    let metadata = file.metadata()?;
    ensure!(metadata.is_file(), "expected regular file");
    ensure!(metadata.len() <= max as u64, "file exceeds byte budget");
    check_len(metadata.len() as usize)?;
    let mut bytes = Vec::new();
    file.take(max as u64 + 1).read_to_end(&mut bytes)?;
    ensure!(bytes.len() <= max, "file exceeds byte budget");
    Ok(bytes)
}

#[cfg(feature = "frontend")]
pub fn compile_cli(mut args: impl Iterator<Item = String>) -> Result<()> {
    let path = args.next().context(COMPILE_USAGE)?;
    if matches!(path.as_str(), "-h" | "--help") {
        println!("{COMPILE_USAGE}");
        return Ok(());
    }
    let mut output = None;
    let mut schema = None;
    let mut policy = HostPolicy::portable();
    let mut seen = std::collections::HashSet::new();
    while let Some(flag) = args.next() {
        ensure!(seen.insert(flag.clone()), "duplicate option {flag}");
        match flag.as_str() {
            "-o" | "--output" if output.is_none() => {
                output = Some(args.next().context(COMPILE_USAGE)?)
            }
            "--schema" => schema = Some(args.next().context(COMPILE_USAGE)?),
            "--on-error" => policy = error_policy(policy, &args.next().context(COMPILE_USAGE)?)?,
            "--reject-nullable" => policy = policy.reject_nullable(),
            _ => bail!(COMPILE_USAGE),
        }
    }
    let output = output.context(COMPILE_USAGE)?;
    let source = read(&path, crate::MAX_SQL)?;
    let text = std::str::from_utf8(&source)?;
    let bytes = if let Some(name) = schema {
        ensure!(!path.ends_with(".ksy"), "--schema needs a SQL query");
        let spec = read(&name, crate::MAX_SQL)?;
        super::compile_with_schema(text, std::str::from_utf8(&spec)?)?
    } else if path.ends_with(".ksy") {
        super::kaitai::compile(text)?
    } else {
        super::compile(text)?
    };
    if seen.contains("--on-error") || seen.contains("--reject-nullable") {
        policy.authorize(&Program::load(&bytes)?)?;
    }
    File::create_new(&output)
        .with_context(|| format!("create {output}"))?
        .write_all(&bytes)?;
    Ok(())
}

/// Explain only the checked portable tree. No data access or backend dispatch.
pub fn inspect_cli(mut args: impl Iterator<Item = String>) -> Result<()> {
    let path = args.next().context(INSPECT_USAGE)?;
    ensure!(args.next().is_none(), INSPECT_USAGE);
    if matches!(path.as_str(), "-h" | "--help") {
        println!("{INSPECT_USAGE}");
        return Ok(());
    }
    let program = Program::load(&read(&path, MAX_PROGRAM)?)?;
    let input = program.decoder.as_ref().map(|decoder| match decoder {
        super::Decoder::Record(input) => {
            let layout = input.layout();
            let (header_steps, row_steps) = input.step_cost();
            let fields = |slice: &[loom_substrait_scan::record::RecordField]| {
                slice.iter().map(|f| serde_json::json!({
                    "name": f.name, "kind": f.kind().as_str_name(), "hidden": f.hidden,
                    "conditional": f.when.is_some(), "validated": f.valid.is_some() || !f.contents.is_empty(),
                    "children": f.children, "sized": f.size.is_some() || f.size_eos,
                })).collect::<Vec<_>>()
            };
            serde_json::json!({
                "kind": "record", "max_bytes": input.max_bytes(),
                "repeat": layout.repeat().as_str_name(),
                "fixed_stride": input.fixed_layout().map(|layout| layout.stride),
                "min_rows": usize::from(layout.repeat() != loom_substrait_scan::record::record_input::Repeat::Count),
                "header_steps": header_steps, "row_steps": row_steps,
                "prefix": fields(&layout.prefix), "row": fields(&layout.row),
            })
        }
        super::Decoder::Fold(decoder) => {
            let (first, next) = decoder.instructions();
            serde_json::json!({
                "kind": "buffer", "max_bytes": decoder.max_bytes(),
                "header_steps": 0, "row_steps": 1, "min_rows": 1,
                "first": first.iter().map(|op| op.as_str_name()).collect::<Vec<_>>(),
                "next": next.iter().map(|op| op.as_str_name()).collect::<Vec<_>>(),
            })
        }
    });
    let report = serde_json::json!({
        "profile": super::PRODUCER,
        "input": input,
        "backends": program.backend_capabilities(),
        "streaming": {
            "interp": program.supports_streaming(Backend::Interpreter),
            "jit": program.supports_streaming(Backend::Jit),
            "duckdb": false,
            "duckdb-native": false,
            "window_rows": program.supports_streaming(Backend::Interpreter),
        },
        "requirements": program.requirements(),
        "fallibility": program.fallibility(),
    });
    println!("{}", serde_json::to_string_pretty(&report)?);
    Ok(())
}

pub fn run_cli(args: impl Iterator<Item = String>) -> Result<()> {
    run_cli_with_io(args, std::io::stdin().lock(), std::io::stdout().lock())
}

#[doc(hidden)]
pub fn run_cli_with_io(
    args: impl Iterator<Item = String>,
    mut input: impl Read,
    mut output: impl Write,
) -> Result<()> {
    let args = args.collect::<Vec<_>>();
    let format = if args
        .windows(2)
        .any(|arg| arg == ["--output-format", "windows-v1"])
    {
        OutputFormat::WindowsV1
    } else {
        OutputFormat::Legacy
    };
    let mut progress = OutputProgress::default();
    let result = run_cli_inner(
        args.into_iter(),
        format,
        &mut progress,
        &mut input,
        &mut output,
    );
    if let Err(error) = result {
        if format == OutputFormat::WindowsV1 && !error.chain().any(|e| e.is::<SinkError>()) {
            let message = format!("{error:#}");
            write_output(
                &mut output,
                &ErrorEvent {
                    protocol: "loom-window-output/v1",
                    r#type: "error",
                    r#final: true,
                    next_window_id: progress.next_window_id,
                    next_source_row: progress.next_source_row,
                    error: ErrorDetail {
                        code: error_code(&error, &progress),
                        message: &message,
                    },
                },
            )?;
        }
        return Err(error);
    }
    Ok(())
}

fn run_cli_inner(
    mut args: impl Iterator<Item = String>,
    format: OutputFormat,
    progress: &mut OutputProgress,
    input_reader: &mut dyn Read,
    output: &mut dyn Write,
) -> Result<()> {
    let path = args.next().context(USAGE)?;
    if matches!(path.as_str(), "-h" | "--help") {
        println!("{USAGE}");
        return Ok(());
    }
    let (mut backend, mut input) = (Backend::Interpreter, None);
    let mut limits = Limits::default();
    let mut stream = StreamOptions::default();
    let (mut allow, mut functions, mut errors, mut reject_null) = (None, None, None, false);
    let mut seen = std::collections::HashSet::new();
    while let Some(flag) = args.next() {
        ensure!(seen.insert(flag.clone()), "duplicate option {flag}");
        if flag == "--stream" {
            continue;
        }
        if flag == "--reject-nullable" {
            reject_null = true;
            continue;
        }
        let value = args.next().context(USAGE)?;
        match flag.as_str() {
            "--input" => input = Some(value),
            "--allow" => allow = Some(value),
            "--allow-functions" => functions = Some(value),
            "--on-error" => errors = Some(value),
            "--backend" => {
                backend = match value.as_str() {
                    "interp" | "interpreter" => Backend::Interpreter,
                    "jit" => Backend::Jit,
                    "duckdb" => Backend::DuckDb,
                    "duckdb-native" => Backend::DuckDbNative,
                    _ => anyhow::bail!(USAGE),
                }
            }
            "--chunk-bytes" => stream.chunk_bytes = value.parse()?,
            "--max-input-bytes" => stream.max_input_bytes = value.parse()?,
            "--max-record-bytes" => stream.max_record_bytes = value.parse()?,
            "--window-rows" => stream.window_rows = Some(value.parse()?),
            "--output-format" => {
                ensure!(matches!(value.as_str(), "legacy" | "windows-v1"), USAGE)
            }
            "--max-steps" => limits.max_steps = value.parse()?,
            "--max-cells" => limits.max_cells = value.parse()?,
            "--max-bytes" => limits.max_bytes = value.parse()?,
            _ => anyhow::bail!(USAGE),
        }
    }
    let streaming = input.as_deref() == Some("-")
        || [
            "--stream",
            "--chunk-bytes",
            "--max-input-bytes",
            "--max-record-bytes",
            "--window-rows",
        ]
        .iter()
        .any(|flag| seen.contains(*flag));
    ensure!(
        format == OutputFormat::Legacy || streaming,
        "--output-format windows-v1 requires streaming execution"
    );
    let program = Program::load(&read(&path, MAX_PROGRAM)?)?;
    let mut policy = match allow {
        Some(v) => HostPolicy::only(&list(&v))?,
        None => HostPolicy::portable(),
    };
    if let Some(v) = functions {
        policy = policy.with_functions(&list(&v))?;
    }
    if let Some(v) = errors {
        policy = error_policy(policy, &v)?;
    }
    if reject_null {
        policy = policy.reject_nullable();
    }
    // A denied computation must not even open the caller's input file.
    policy.authorize(&program)?;
    program.check_input(input.is_some())?;
    let columns = program.columns()?;
    #[derive(serde::Serialize)]
    struct Output<'a> {
        columns: &'a [String],
        rows: Vec<Vec<Cell>>,
    }
    #[derive(serde::Serialize)]
    struct WindowOutput<'a> {
        protocol: &'static str,
        r#type: &'static str,
        window_id: u64,
        first: u64,
        last: u64,
        r#final: bool,
        backend: &'static str,
        columns: &'a [String],
        rows: Vec<Vec<Cell>>,
    }
    #[derive(serde::Serialize)]
    struct EndOutput {
        protocol: &'static str,
        r#type: &'static str,
        r#final: bool,
        window_count: u64,
        source_rows: u64,
    }
    let emit_event = |event: StreamEvent| -> Result<()> {
        match event {
            StreamEvent::Window(window) => {
                write_output(
                    output,
                    &WindowOutput {
                        protocol: "loom-window-output/v1",
                        r#type: "window",
                        window_id: window.window_id,
                        first: window.first,
                        last: window.last,
                        r#final: false,
                        backend: window.execution.backend.as_str(),
                        columns,
                        rows: window.execution.rows,
                    },
                )?;
                progress.next_window_id = window.window_id + 1;
                progress.next_source_row = window.last;
            }
            StreamEvent::End(end) => write_output(
                output,
                &EndOutput {
                    protocol: "loom-window-output/v1",
                    r#type: "end",
                    r#final: true,
                    window_count: end.window_count,
                    source_rows: end.source_rows,
                },
            )?,
        }
        Ok(())
    };
    if streaming {
        let name = input.context("stream requires --input")?;
        let session = program.stream(backend, &limits, &policy, stream)?;
        let mut file = if name == "-" {
            None
        } else {
            let file = File::open(&name).with_context(|| format!("open {name}"))?;
            let metadata = file.metadata()?;
            ensure!(metadata.is_file(), "expected regular file or --input -");
            ensure!(
                metadata.len() <= stream.max_input_bytes,
                "stream input byte limit exceeded"
            );
            Some(file)
        };
        let reader: &mut dyn Read = match &mut file {
            Some(file) => file,
            None => input_reader,
        };
        progress.started = true;
        return match format {
            OutputFormat::Legacy => session.read_from(reader, |result| {
                write_output(
                    output,
                    &Output {
                        columns,
                        rows: result.rows,
                    },
                )
            }),
            OutputFormat::WindowsV1 => session.read_from_events(reader, emit_event),
        };
    }
    let prepared = program.prepare(backend)?;
    let bytes = input
        .zip(program.decoder.as_ref())
        .map(|(name, decoder)| {
            read_checked(&name, decoder.max_bytes(), |len| {
                if let super::Decoder::Record(record) = decoder {
                    if let Some(layout) = record.fixed_layout() {
                        layout
                            .rows(len, limits.max_steps)
                            .map_err(anyhow::Error::msg)?;
                    }
                }
                super::check_len(decoder, len, prepared.backend(), &limits)
            })
        })
        .transpose()?;
    write_output(
        output,
        &Output {
            columns,
            rows: prepared
                .run_authorized(bytes.as_deref(), &limits, &policy)?
                .rows,
        },
    )
}
