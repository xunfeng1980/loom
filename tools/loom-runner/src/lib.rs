use std::collections::HashSet;
use std::fs::File;
use std::io::{self, Read, Write};

use loom_runtime::{
    Backend, FileProgram, HostCatalog, HostPolicy, InputStream, Program, RunLimits, StreamOptions,
    MAX_PLAN_BYTES,
};

mod aggregate_policy;
#[cfg(feature = "jit")]
mod qwen;
#[cfg(feature = "jit")]
mod tcp;
#[cfg(feature = "jit")]
mod transition;
#[cfg(feature = "jit")]
fn is_qwen(bytes: &[u8]) -> bool {
    static PLAN: std::sync::OnceLock<Vec<u8>> = std::sync::OnceLock::new();
    PLAN.get_or_init(loom_runtime::QwenProgram::encode)
        .as_slice()
        == bytes
}
#[cfg(feature = "jit")]
pub use transition::{transition, TRANSITION_USAGE};

pub const USAGE: &str = "loom run PROGRAM.substrait [--input FILE|-] [--stream] [--chunk-bytes N] [--max-record-bytes N] [--max-input-bytes N] [--max-steps N] [--max-cells N] [--max-bytes N] [--max-scratch-bytes N] [--allow-capabilities CSV] [--allow-functions CSV] [--aggregate-policy FILE]\n  Qwen JIT: --input TEXT [--model-dir DIR] [--max-new-tokens N] [--raw]\n  TCP JIT: --input FILE|- [--allow-actions JSON]";
pub const READ_USAGE: &str = "loom read FILE [run options except --input]  (loads FILE.substrait)";
pub const INSPECT_USAGE: &str =
    "loom inspect PROGRAM.substrait [--allow-capabilities CSV] [--allow-functions CSV]";
pub const VERIFY_USAGE: &str = "loom verify PROGRAM.substrait [--input FILE|-] [--stream] [--allow-capabilities CSV] [--allow-functions CSV] [--aggregate-policy FILE]";

pub fn run(args: Vec<String>) -> Result<(), String> {
    run_or_verify(args, false, false)
}

/// Discover one exact sibling. The plan never chooses a data path.
pub fn read(mut args: Vec<String>) -> Result<(), String> {
    let Some(path) = args.first() else {
        return Err(READ_USAGE.into());
    };
    if matches!(path.as_str(), "-h" | "--help") {
        println!("{READ_USAGE}");
        return Ok(());
    }
    if path.is_empty() || path == "-" || path.starts_with("--") {
        return Err(READ_USAGE.into());
    }
    let sibling = format!("{path}.substrait");
    args.splice(0..0, [sibling, "--input".into()]);
    run_or_verify(args, false, true)
}

/// Verify the same L2S1 plan and binding shape without opening the input.
pub fn verify(args: Vec<String>) -> Result<(), String> {
    run_or_verify(args, true, false)
}

fn run_or_verify(args: Vec<String>, verify: bool, _adjacent: bool) -> Result<(), String> {
    let usage = if verify { VERIFY_USAGE } else { USAGE };
    let Some(path) = args.first() else {
        return Err(usage.into());
    };
    if matches!(path.as_str(), "-h" | "--help") {
        println!("{usage}");
        return Ok(());
    }
    let bytes = read_plan(path)?;
    #[cfg(feature = "jit")]
    if _adjacent && (is_qwen(&bytes) || bytes == tcp::PLAN) {
        return Err("demo profiles require explicit loom run PLAN".into());
    }
    run_plan(&bytes, &args[1..], verify)
}

fn host_policy(capabilities: Option<&str>, functions: Option<&str>) -> Result<HostPolicy, String> {
    fn csv(value: &str) -> Vec<&str> {
        if value.is_empty() {
            vec![]
        } else {
            value.split(',').collect()
        }
    }
    let mut policy = match capabilities {
        Some(v) => HostPolicy::only(&csv(v)).map_err(|e| e.to_string())?,
        None => HostPolicy::portable(),
    };
    if let Some(v) = functions {
        policy = policy.with_functions(&csv(v)).map_err(|e| e.to_string())?;
    }
    Ok(policy)
}

pub fn inspect(args: Vec<String>) -> Result<(), String> {
    let Some(path) = args.first() else {
        return Err(INSPECT_USAGE.into());
    };
    if matches!(path.as_str(), "-h" | "--help") {
        println!("{INSPECT_USAGE}");
        return Ok(());
    }
    let (mut capabilities, mut functions) = (None, None);
    for pair in args[1..].chunks(2) {
        let [flag, value] = pair else {
            return Err(INSPECT_USAGE.into());
        };
        match flag.as_str() {
            "--allow-capabilities" if capabilities.is_none() => capabilities = Some(value.as_str()),
            "--allow-functions" if functions.is_none() => functions = Some(value.as_str()),
            _ => return Err(INSPECT_USAGE.into()),
        }
    }
    let policy = host_policy(capabilities, functions)?;
    let bytes = read_plan(path)?;
    #[cfg(feature = "jit")]
    if is_qwen(&bytes) {
        println!("{}", qwen::inspect(&bytes, &policy)?);
        return Ok(());
    }
    let pinned = FileProgram::parse(&bytes).map_err(|e| e.to_string())?;
    let portable;
    let (profile, hash, schema, requirements, fallibility, bounds, access) =
        if let Some(file) = &pinned {
            let access = match file.preflight(&policy) {
                Ok(()) => "buffered",
                Err(e) if e.code() == "backend_unavailable" => "unavailable",
                Err(e) => return Err(e.to_string()),
            };
            (
                file.profile(),
                file.hash(),
                file.schema(),
                file.requirements(),
                file.fallibility(),
                file.static_bounds(),
                Some(access),
            )
        } else {
            portable = Program::load(&bytes).map_err(|e| e.to_string())?;
            let program = &portable;
            policy
                .authorize(program)
                .map_err(|e| format!("bind_input/policy_denied: {e}"))?;

            // Shape-only binding for the anonymous CLI input. No file is opened
            // or access granted by inspection. The run path repeats preflight.
            let empty = HostCatalog::new()
                .with_policy(policy)
                .with_input(Vec::new());
            let access = program.bind(&empty).ok().map(|bound| {
                if bound.preflight(Backend::Jit).is_err() {
                    "unavailable"
                } else if bound.supports_streaming(Backend::Jit) {
                    "sequential"
                } else {
                    "buffered"
                }
            });
            (
                loom_runtime::builder::PRODUCER,
                program.hash(),
                program.schema(),
                program.requirements(),
                program.fallibility(),
                program.static_bounds(),
                access,
            )
        };
    let mut report = serde_json::json!({
        "anonymous_input_access": access,
        "profile": profile,
        "hash": hash.to_string(),
        "columns": schema.names,
        "requirements": requirements,
        "fallibility": fallibility,
        "static_bounds": {
            "max_steps": bounds.max_steps,
            "max_input_bytes": bounds.max_input_bytes,
            "max_output_cells": bounds.max_output_cells,
            "max_output_bytes": bounds.max_output_bytes,
            "max_scratch_bytes": bounds.max_scratch_bytes,
        },
    });
    if let Some(file) = pinned {
        report["file_binding"] =
            serde_json::json!({"size":file.input_size(), "digest":file.input_digest()});
    }
    println!(
        "{}",
        serde_json::to_string_pretty(&report).map_err(|e| e.to_string())?
    );
    Ok(())
}

fn run_plan(bytes: &[u8], args: &[String], verify: bool) -> Result<(), String> {
    let mut input = None;
    #[cfg(feature = "jit")]
    let model = is_qwen(bytes);
    #[cfg(feature = "jit")]
    let mut actions = Vec::from([0, 1, 2, 3, 4, 5, 6, 7, 8]);
    #[cfg(feature = "jit")]
    let (mut dir, mut raw, mut count) = ("target/qwen35", false, 16usize);
    let mut limits = RunLimits::default();
    #[cfg(feature = "jit")]
    if model {
        limits = qwen::limits();
    }
    let mut options = StreamOptions::default();
    let mut capabilities = None;
    let mut functions = None;
    let mut aggregate_policy = None;
    let mut streaming = false;
    let mut stream_option = false;
    let mut seen = HashSet::new();
    let mut args = args.iter();
    while let Some(flag) = args.next() {
        if !seen.insert(flag) {
            return Err(format!("duplicate option {flag}"));
        }
        #[cfg(feature = "jit")]
        if model && flag == "--raw" {
            raw = true;
            continue;
        }
        if flag == "--stream" {
            streaming = true;
            continue;
        }
        let value = args.next().ok_or(USAGE)?;
        match flag.as_str() {
            "--input" => input = Some(value),
            #[cfg(feature = "jit")]
            "--allow-actions" if bytes == tcp::PLAN => {
                actions = transition::words(value.as_bytes())?
            }
            #[cfg(feature = "jit")]
            "--model-dir" if model => dir = value,
            #[cfg(feature = "jit")]
            "--max-new-tokens" if model => count = value.parse().map_err(|_| USAGE)?,
            "--chunk-bytes" => {
                stream_option = true;
                options.chunk_bytes = value.parse().map_err(|_| USAGE)?;
            }
            "--max-record-bytes" => {
                stream_option = true;
                options.max_record_bytes = value.parse().map_err(|_| USAGE)?;
            }
            "--max-input-bytes" => limits.max_input_bytes = value.parse().map_err(|_| USAGE)?,
            "--max-steps" => limits.max_steps = value.parse().map_err(|_| USAGE)?,
            "--max-cells" => limits.max_output_cells = value.parse().map_err(|_| USAGE)?,
            "--allow-capabilities" => capabilities = Some(value.as_str()),
            "--allow-functions" => functions = Some(value.as_str()),
            "--aggregate-policy" => aggregate_policy = Some(value.as_str()),
            "--max-scratch-bytes" => limits.max_scratch_bytes = value.parse().map_err(|_| USAGE)?,
            "--max-bytes" => limits.max_output_bytes = value.parse().map_err(|_| USAGE)?,
            _ => return Err(USAGE.into()),
        }
    }
    let policy = host_policy(capabilities, functions)?;
    if stream_option && !streaming {
        return Err(USAGE.into());
    }
    #[cfg(feature = "jit")]
    if aggregate_policy.is_some() && (model || bytes == tcp::PLAN) {
        return Err(aggregate_policy::UNSUPPORTED.into());
    }
    #[cfg(feature = "jit")]
    if model {
        if streaming {
            return Err("Qwen requires bounded prompt text".into());
        }
        let program = loom_runtime::QwenProgram::load_authorized(bytes, &policy)
            .map_err(|e| e.to_string())?;
        if verify {
            println!(
                "Verified Qwen3.5-0.8B graph and tensor grants. Weights are checked at execution."
            );
            return Ok(());
        }
        let text = input.ok_or("Qwen requires --input TEXT")?;
        println!(
            "{}",
            qwen::run(program, std::path::Path::new(dir), text, raw, count, limits)?
        );
        return Ok(());
    }
    #[cfg(feature = "jit")]
    if bytes == tcp::PLAN {
        if streaming {
            return Err("TCP replay requires buffered input".into());
        }
        return tcp::run(input.map(String::as_str), &policy, limits, &actions, verify);
    }
    options.max_input_bytes = u64::try_from(limits.max_input_bytes).map_err(|_| USAGE)?;
    if streaming && input.is_none() {
        return Err("execute/unsupported_streaming: --stream requires --input FILE|-".into());
    }

    if let Some(file) = FileProgram::parse(bytes).map_err(|e| e.to_string())? {
        if aggregate_policy.is_some() {
            return Err(aggregate_policy::UNSUPPORTED.into());
        }
        let path = input.ok_or("bind_input/missing_input: file-bound plans require --input")?;
        if streaming {
            return Err(
                "execute/unsupported_streaming: file-bound plans require a verified buffer".into(),
            );
        }
        file.preflight(&policy).map_err(|e| e.to_string())?;
        if verify {
            println!("Verified file plan {} and JIT binding shape. The input digest and budgets are checked at execution.", file.hash());
            return Ok(());
        }
        file.check_limits(&limits).map_err(|e| e.to_string())?;
        let data = read_input(path, file.input_size())?;
        let rows = file
            .run(data, &policy, &limits)
            .map_err(|e| e.to_string())?;
        return write_rows(&file.schema().names, rows);
    }
    let program = Program::load(bytes).map_err(|e| e.to_string())?;
    let policy = match aggregate_policy {
        Some(path) => aggregate_policy::load(path, policy)?,
        None => policy,
    };
    if verify {
        let mut catalog = HostCatalog::new().with_policy(policy);
        if input.is_some() {
            catalog.set_input(Vec::new());
        }
        let bound = program.bind(&catalog).map_err(|e| e.to_string())?;
        bound.preflight(Backend::Jit).map_err(|e| e.to_string())?;
        if streaming {
            bound
                .stream(Backend::Jit, &limits, options)
                .map_err(|e| e.to_string())?;
        }
        println!("Verified L2S1 JIT plan {} and binding shape. Input contents and runtime budgets are checked at execution.",program.hash());
        return Ok(());
    }
    if let Some(path) = input {
        let empty = HostCatalog::new()
            .with_policy(policy.clone())
            .with_input(Vec::new());
        let preflight = program.bind(&empty).map_err(|e| e.to_string())?;
        preflight
            .preflight(Backend::Jit)
            .map_err(|e| e.to_string())?;
        if streaming {
            if !preflight.supports_streaming(Backend::Jit) {
                return Err(
                    "execute/backend_unavailable: JIT streaming requires a supported global RecordInput aggregate without windows or total-length-dependent fields"
                        .into(),
                );
            }
            let stream = preflight
                .stream(Backend::Jit, &limits, options)
                .map_err(|e| e.to_string())?;
            let reader = open_input(path)?;
            return run_stream(&program, stream, reader);
        }
    }
    // Stop reading at the plan ceiling even if the caller grants more.
    let max = program
        .static_bounds()
        .max_input_bytes
        .unwrap_or(usize::MAX)
        .min(limits.max_input_bytes);
    let catalog = match input {
        Some(path) => HostCatalog::new().with_input(read_input(path, max)?),
        None => HostCatalog::new(),
    }
    .with_policy(policy);
    let rows = program.run(&catalog, &limits).map_err(|e| e.to_string())?;
    write_rows(&program.schema().names, rows)
}

fn run_stream(
    program: &Program,
    stream: InputStream<'_>,
    reader: InputReader,
) -> Result<(), String> {
    let mut rows = None;
    stream
        .read_from(reader, |execution| {
            if rows.replace(execution.rows).is_some() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "windowless stream emitted more than one result",
                ));
            }
            Ok(())
        })
        .map_err(|e| e.to_string())?;
    let rows = rows.ok_or("windowless stream ended without a result")?;
    write_rows(&program.schema().names, rows)
}

fn write_rows(columns: &[String], rows: Vec<Vec<loom_runtime::Cell>>) -> Result<(), String> {
    let mut output = io::stdout().lock();
    serde_json::to_writer(
        &mut output,
        &serde_json::json!({"columns": columns, "rows": rows}),
    )
    .map_err(|e| e.to_string())?;
    writeln!(output).map_err(|e| e.to_string())
}

enum InputReader {
    File(File),
    Stdin(io::Stdin),
}

impl Read for InputReader {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        match self {
            Self::File(file) => file.read(buffer),
            Self::Stdin(stdin) => stdin.read(buffer),
        }
    }
}

fn open_input(path: &str) -> Result<InputReader, String> {
    if path == "-" {
        return Ok(InputReader::Stdin(io::stdin()));
    }
    let file = File::open(path).map_err(|e| format!("open {path}: {e}"))?;
    if !file
        .metadata()
        .map_err(|e| format!("metadata {path}: {e}"))?
        .is_file()
    {
        return Err("expected regular file".into());
    }
    Ok(InputReader::File(file))
}

fn read_plan(path: &str) -> Result<Vec<u8>, String> {
    read_bounded_file(path, MAX_PLAN_BYTES, "plan")
}

fn read_bounded_file(path: &str, max: usize, kind: &str) -> Result<Vec<u8>, String> {
    let file = File::open(path).map_err(|e| format!("open {path}: {e}"))?;
    if !file
        .metadata()
        .map_err(|e| format!("metadata {path}: {e}"))?
        .is_file()
    {
        return Err("expected regular file".into());
    }
    let mut bytes = Vec::new();
    file.take(max as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| format!("read {path}: {e}"))?;
    if bytes.len() > max {
        return Err(format!("{kind} exceeds {max} bytes"));
    }
    Ok(bytes)
}

fn read_input(path: &str, max: usize) -> Result<Vec<u8>, String> {
    let mut bytes = Vec::new();
    if path == "-" {
        io::stdin()
            .lock()
            .take((max as u64).saturating_add(1))
            .read_to_end(&mut bytes)
            .map_err(|e| format!("read stdin: {e}"))?;
    } else {
        let file = File::open(path).map_err(|e| format!("open {path}: {e}"))?;
        if !file
            .metadata()
            .map_err(|e| format!("metadata {path}: {e}"))?
            .is_file()
        {
            return Err("expected regular file".into());
        }
        file.take((max as u64).saturating_add(1))
            .read_to_end(&mut bytes)
            .map_err(|e| format!("read {path}: {e}"))?;
    }
    if bytes.len() > max {
        return Err("resource_limit/input_budget: input exceeds plan or host byte limit".into());
    }
    Ok(bytes)
}
