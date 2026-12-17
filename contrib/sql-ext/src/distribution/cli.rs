use super::{HostPolicy, Program, StreamOptions, MAX_PROGRAM};
use crate::{Backend, Cell, Execution, Limits};
use anyhow::{bail, ensure, Context, Result};
use std::{
    fs::File,
    io::{Read, Write},
};

pub const USAGE: &str = "loom run PROGRAM.substrait [--input FILE|-] [--stream] [--chunk-bytes N] [--max-input-bytes N] [--max-record-bytes N] [--window-rows N] [--backend interp|jit|duckdb|duckdb-native] [--allow CAP,...|none] [--allow-functions SIG,...|none] [--on-error abort|reject] [--reject-nullable] [--max-steps N] [--max-cells N] [--max-bytes N]";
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

pub fn run_cli(mut args: impl Iterator<Item = String>) -> Result<()> {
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
            "--max-steps" => limits.max_steps = value.parse()?,
            "--max-cells" => limits.max_cells = value.parse()?,
            "--max-bytes" => limits.max_bytes = value.parse()?,
            _ => anyhow::bail!(USAGE),
        }
    }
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
    let emit = |result: Execution| -> Result<()> {
        let mut stdout = std::io::stdout().lock();
        serde_json::to_writer(
            &mut stdout,
            &Output {
                columns,
                rows: result.rows,
            },
        )?;
        writeln!(stdout)?;
        stdout.flush()?;
        Ok(())
    };
    if input.as_deref() == Some("-")
        || [
            "--stream",
            "--chunk-bytes",
            "--max-input-bytes",
            "--max-record-bytes",
            "--window-rows",
        ]
        .iter()
        .any(|flag| seen.contains(*flag))
    {
        let name = input.context("stream requires --input")?;
        let session = program.stream(backend, &limits, &policy, stream)?;
        if name == "-" {
            return session.read_from(std::io::stdin().lock(), emit);
        }
        let file = File::open(&name).with_context(|| format!("open {name}"))?;
        let metadata = file.metadata()?;
        ensure!(metadata.is_file(), "expected regular file or --input -");
        ensure!(
            metadata.len() <= stream.max_input_bytes,
            "stream input byte limit exceeded"
        );
        return session.read_from(file, emit);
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
    emit(prepared.run_authorized(bytes.as_deref(), &limits, &policy)?)
}
