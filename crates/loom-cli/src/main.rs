#![allow(deprecated)]
mod execute;
mod report;

use std::env;
use std::fs;
use std::io::{self, Read};
use std::path::Path;

use loom_ir_core::full_verifier::verify_l2_core;
use loom_ir_core::l2_core::L2CoreProgram;
use loom_ir_core::sidecar::SidecarOverlay;
use loom_ir_core::substrait::{decode_l2core_program, encode_l2core_program, l2core_program_hash};
use loom_parquet_ingress::sidecar_parquet::{
    chunk_bindings_from_parquet, embed_sidecar_into_parquet_file,
};

fn main() {
    if let Err(err) = run() {
        eprintln!("loom: {err}");
        std::process::exit(1);
    }
}

fn run() -> Result<(), String> {
    let mut args = env::args().skip(1);
    let command = args.next().ok_or_else(usage)?;

    match command.as_str() {
        "verify" | "execute" => report::run(&command, args),
        "inspect" => loom_sql::distribution::inspect_cli(args).map_err(|e| format!("{e:#}")),
        "compile" => loom_sql::distribution::compile_cli(args).map_err(|e| format!("{e:#}")),
        "run" => {
            let args: Vec<_> = args.collect();
            if matches!(args.first().map(String::as_str), Some("-h" | "--help")) {
                println!("{}\n{}", loom_sql::distribution::USAGE, execute::USAGE);
                return Ok(());
            }
            // Existing Kernel operations always require an explicit byte grant.
            if args
                .first()
                .is_some_and(|p| !p.starts_with('-') && !p.ends_with(".ron"))
                && !args
                    .iter()
                    .any(|a| matches!(a.as_str(), "--allow-bytes" | "--ir" | "--op" | "--dry-run"))
            {
                loom_sql::distribution::run_cli(args.into_iter()).map_err(|e| format!("{e:#}"))
            } else {
                execute::run(args.into_iter())
            }
        }
        "sidecar" => {
            let mode = args.next().ok_or_else(sidecar_usage)?;
            sidecar(&mode, args.collect())
        }
        "gen-ir" => {
            let path = args
                .next()
                .ok_or_else(|| "USAGE: loom gen-ir <output.substrait|output.ron>".to_string())?;
            gen_ir(&path)
        }
        "convert" => {
            let input = args.next().ok_or_else(convert_usage)?;
            let output = args.next().ok_or_else(convert_usage)?;
            convert(&input, &output)
        }
        "verify-plan" => verify_plan(args),
        "verify-l2core" => {
            let mode = args.next().ok_or_else(usage)?;
            if args.next().is_some() {
                return Err(usage());
            }
            verify_l2core_cmd(&mode)
        }
        "-h" | "--help" | "help" => {
            println!("{}", usage());
            Ok(())
        }
        cmd => Err(format!("unknown command: {cmd}. Run `loom help`.")),
    }
}

fn usage() -> String {
    let mut s = String::new();
    s.push_str("loom — verify and execute Substrait decode plans\n\n");
    s.push_str("USAGE:\n");
    s.push_str("  ");
    s.push_str(loom_sql::distribution::COMPILE_USAGE);
    s.push_str("\n  ");
    s.push_str(loom_sql::distribution::INSPECT_USAGE);
    s.push_str("\n  ");
    s.push_str(loom_sql::distribution::USAGE);
    s.push_str("\n      Execute a portable program with a host-supplied byte buffer.\n  ");
    s.push_str(report::USAGE);
    s.push_str("\n      Verify or execute the two-reading sensor report with a local monitor.\n");
    s.push_str("  ");
    s.push_str(execute::USAGE);
    s.push_str("\n      Grant the first N input bytes and emit JSON lines.\n");
    s.push_str("  loom sidecar generate <file.parquet|file.lance|dataset.lance> [--version N]\n");
    s.push_str("  loom sidecar generate <file.safetensors> [--tensor NAME] [--format indexed|fixed-width]\n");
    s.push_str("  loom sidecar embed <parquet_file> [program.substrait]          Embed sidecar inline (dev only)\n");
    s.push_str("  loom sidecar embed-external <parquet_file> [program.substrait] Write external .substrait file\n");
    s.push_str("  loom gen-ir <output.substrait|output.ron>                 Generate a Substrait Kernel or its RON source\n");
    s.push_str("  loom convert <input> <output>                         Convert between a Substrait Kernel and RON source\n");
    s.push_str("  loom verify-plan <plan.substrait> [--stage validate|capabilities|authorize|all] [--table NAME]... [--input FILE] [--root N]\n");
    s.push_str("  loom verify-l2core <program.ron|program.substrait|--sample>  Verify a Substrait Kernel or RON source\n");
    s.push_str("  loom help                                            Print this message\n");
    s
}

fn verify_plan(mut args: impl Iterator<Item = String>) -> Result<(), String> {
    let path = args.next().ok_or_else(usage)?;
    let mut tables = Vec::new();
    let mut input = None;
    let mut root = None;
    let mut stage = None;
    while let Some(flag) = args.next() {
        let value = args.next().ok_or_else(usage)?;
        match flag.as_str() {
            "--input" if input.is_none() => input = Some(value),
            "--table" => tables.push(value),
            "--stage" if stage.is_none() => stage = Some(value),
            "--root" if root.is_none() => {
                root = Some(
                    value
                        .parse::<usize>()
                        .map_err(|_| "expected nonnegative root index")?,
                )
            }
            _ => return Err(usage()),
        }
    }
    let file = fs::File::open(path).map_err(|e| e.to_string())?;
    if !file.metadata().map_err(|e| e.to_string())?.is_file() {
        return Err("expected a regular plan file".into());
    }
    let mut bytes = Vec::new();
    file.take(loom_ffi::plan::LOOM_PLAN_MAX_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| e.to_string())?;
    let root = root.unwrap_or(0);
    let plan = loom_ffi::plan::validate_plan(&bytes, root)?;
    match stage.as_deref().unwrap_or("all") {
        "validate" => {
            if plan.has_opaque_extensions() {
                println!("Validated Substrait structure (root {root}). Opaque extension semantics remain unchecked.");
            } else {
                println!("Validated Substrait Plan (root {root}). Capabilities and authorization not checked.");
            }
        }
        "capabilities" => {
            plan.check_capabilities()?;
            println!(
                "DuckDB operator capabilities satisfied (root {root}). Authorization not checked."
            );
        }
        "authorize" => {
            plan.authorize(&tables, input.as_deref())?;
            println!("Read-only grants satisfied (root {root}). Capabilities not checked.");
        }
        "all" => {
            plan.bind(&tables, input.as_deref())?;
            println!("Validated Substrait Plan (root {root}). Catalog, file access and content checks occur in DuckDB.");
        }
        _ => return Err("expected --stage validate, capabilities, authorize or all".into()),
    }
    Ok(())
}

fn sidecar_usage() -> String {
    "USAGE: loom sidecar generate <file.parquet|file.lance|dataset.lance> [--version N]\n       loom sidecar generate <file.safetensors> [--tensor NAME] [--format indexed|fixed-width]\n       loom sidecar <embed|embed-external> <parquet_file> [program.substrait]".to_string()
}

// ── sidecar ───────────────────────────────────────────────────────────────

fn sidecar(mode: &str, args: Vec<String>) -> Result<(), String> {
    match mode {
        "generate" => match args.as_slice() {
            [path] => sidecar_generate(path, None, None),
            [path, flag, format] if flag == "--format" => generate_safetensors(path, None, format),
            [path, t, tensor, f, format]
                if t == "--tensor" && !tensor.is_empty() && f == "--format" =>
            {
                generate_safetensors(path, Some(tensor), format)
            }
            [path, f, format, t, tensor]
                if t == "--tensor" && !tensor.is_empty() && f == "--format" =>
            {
                generate_safetensors(path, Some(tensor), format)
            }
            [path, flag, tensor] if flag == "--tensor" && !tensor.is_empty() => {
                sidecar_generate(path, None, Some(tensor))
            }
            [path, flag, version] if flag == "--version" => {
                let n = version
                    .parse::<u64>()
                    .ok()
                    .filter(|n| *n > 0)
                    .ok_or_else(sidecar_usage)?;
                sidecar_generate(path, Some(n), None)
            }
            _ => Err(sidecar_usage()),
        },
        "embed" => sidecar_embed(args),
        "embed-external" => sidecar_embed_external(args),
        _ => Err(sidecar_usage()),
    }
}

fn generate_safetensors(path: &str, tensor: Option<&str>, format: &str) -> Result<(), String> {
    let root = Path::new(path);
    if !root.is_file()
        || !root
            .extension()
            .is_some_and(|s| s.eq_ignore_ascii_case("safetensors"))
    {
        return Err("--format requires a SafeTensors file".into());
    }
    match format {
        "indexed" => return sidecar_generate(path, None, tensor),
        "fixed-width" => {}
        _ => return Err(sidecar_usage()),
    }
    let plan = loom_safetensors_layout::generate_substrait(root, tensor)?;
    let out = format!("{path}.fixed-width.substrait");
    fs::write(&out, plan).map_err(|e| format!("cannot write {out}: {e}"))?;
    println!("Generated Substrait plan: {out}");
    Ok(())
}

fn sidecar_generate(path: &str, version: Option<u64>, tensor: Option<&str>) -> Result<(), String> {
    let path = path.trim_end_matches('/');
    let root = Path::new(path);
    let safetensors = root
        .extension()
        .is_some_and(|s| s.eq_ignore_ascii_case("safetensors"));
    if tensor.is_some() && (!safetensors || root.is_dir()) {
        return Err("--tensor requires a SafeTensors file".into());
    }
    let overlay = if root.is_dir() {
        if !root.join("_versions").is_dir() {
            return Err("expected a local Lance dataset".into());
        }
        lance_index(root, version)?
    } else if safetensors && version.is_none() {
        loom_safetensors_layout::generate(root, tensor).map_err(|e| format!("{path}: {e}"))?
    } else {
        if version.is_some() {
            return Err("--version requires a Lance dataset directory".into());
        }
        let file = fs::read(root).map_err(|e| format!("cannot read {path}: {e}"))?;
        if file.ends_with(b"LANC") {
            match loom_lance_layout::generate(&file) {
                Ok(overlay) => overlay,
                Err(e) if e.contains("unsupported Lance trailer") => return Err(e),
                Err(_) => lance_index(root, None)?,
            }
        } else {
            match loom_parquet_ingress::generate_physical_sidecar(&file) {
                Ok(overlay) => overlay,
                Err(e) if e.0.starts_with("unsupported Parquet") => {
                    loom_parquet_ingress::generate_indexed_sidecar(file)?
                }
                Err(e) => return Err(format!("{path}: {e}")),
            }
        }
    };
    let suffix = version.map(|n| format!(".v{n}")).unwrap_or_default();
    let out = format!("{path}{suffix}.substrait");
    let plan = overlay.encode().map_err(|e| e.to_string())?;
    fs::write(&out, plan).map_err(|e| format!("cannot write {out}: {e}"))?;
    println!("Generated bound Substrait plan: {out}");
    Ok(())
}

fn lance_index(root: &Path, version: Option<u64>) -> Result<SidecarOverlay, String> {
    use loom_ir_core::indexed::Plan;
    use loom_ir_core::sidecar::compute_chunk_hash;
    use sha2::{Digest, Sha256};
    let python = env::var_os("LOOM_PYTHON").unwrap_or_else(|| "python3".into());
    let output = std::process::Command::new(python)
        .args(["-I", "-c", loom_lance_layout::INDEX_PRODUCER])
        .arg(root)
        .arg(version.unwrap_or(0).to_string())
        .output()
        .map_err(|e| format!("Lance generation needs LOOM_PYTHON with pylance and pyarrow: {e}"))?;
    if !output.status.success() {
        return Err(format!(
            "{} (check LOOM_PYTHON with pylance and pyarrow)",
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    let (plan, hashes): (Plan, Vec<String>) =
        serde_json::from_slice(&output.stdout).map_err(|e| e.to_string())?;
    if hashes.len() != plan.sources.len() || version.is_some() && version != plan.version {
        return Err("invalid snapshot metadata".into());
    }
    let mut inputs = Vec::new();
    for (name, hash) in plan.sources.iter().zip(hashes) {
        let path = if name.is_empty() {
            root.to_owned()
        } else {
            root.join(name)
        };
        let bytes = fs::read(path).map_err(|e| e.to_string())?;
        if format!("{:x}", Sha256::digest(&bytes)) != hash {
            return Err("source changed while generating sidecar".into());
        }
        inputs.push((bytes.len() as u64, compute_chunk_hash(&bytes)));
    }
    plan.overlay(inputs)
}

// Both storage modes use the same typed Plan and binding identity.
fn bound_program(args: &[String]) -> Result<(&str, SidecarOverlay, String), String> {
    let (parquet_path, program) = match args {
        [path] => (path, default_sidecar_program()),
        [path, file] if file.ends_with(".substrait") => (path, read_program(file)?),
        _ => return Err(sidecar_usage()),
    };
    verify_program(&program)?;
    let ir_bytes = encode_l2core_program(&program);
    let identity = loom_ir_core::sidecar::compute_chunk_hash(&ir_bytes);
    let bindings = chunk_bindings_from_parquet(Path::new(parquet_path), &identity)
        .map_err(|e| format!("failed to compute chunk bindings: {e}"))?;
    Ok((
        parquet_path,
        SidecarOverlay { ir_bytes, bindings },
        identity,
    ))
}

fn sidecar_embed(args: Vec<String>) -> Result<(), String> {
    let (path, overlay, hash) = bound_program(&args)?;
    embed_sidecar_into_parquet_file(Path::new(path), &overlay)
        .map_err(|e| format!("failed to embed sidecar: {e}"))?;
    eprintln!("WARNING: embed rewrites data pages via ArrowWriter (non-production).");
    eprintln!("  For production, use metadata-only embed or the external sidecar model.");
    println!("Embedded sidecar in {path}");
    println!("Program content hash: {hash}");
    Ok(())
}

/// Keep the Parquet file intact and write the bound plan next to it.
fn sidecar_embed_external(args: Vec<String>) -> Result<(), String> {
    let (path, overlay, hash) = bound_program(&args)?;
    let plan = overlay.encode().map_err(|e| e.to_string())?;
    let out = format!("{path}.substrait");
    fs::write(&out, plan).map_err(|e| format!("failed to write {out}: {e}"))?;
    println!("Wrote external Substrait plan: {out}");
    println!("  original: {path} (unchanged)");
    println!("Program content hash: {hash}");
    Ok(())
}

fn gen_ir(path: &str) -> Result<(), String> {
    let program = default_sidecar_program();
    write_program(path, &program)?;
    println!("Content hash: {}", program.content_hash());
    Ok(())
}

fn convert_usage() -> String {
    "USAGE: loom convert <input> <output>\n  input/output extensions: .substrait (Kernel plan) or .ron (source)".to_string()
}

fn read_program(input: &str) -> Result<L2CoreProgram, String> {
    const LIMIT: u64 = 128 << 20;
    let reader: Box<dyn Read> = match input {
        "-" => Box::new(io::stdin()),
        path if path.ends_with(".ron") || path.ends_with(".substrait") => {
            Box::new(fs::File::open(path).map_err(|e| format!("open {input}: {e}"))?)
        }
        _ => return Err("expected .substrait or .ron source".into()),
    };
    let mut bytes = Vec::new();
    reader
        .take(LIMIT + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| format!("read {input}: {e}"))?;
    if bytes.len() as u64 > LIMIT {
        return Err(format!("program exceeds 128 MiB: {input}"));
    }
    // Local RON authoring uses the same Substrait lowering as distributed plans.
    // A .substrait file is never retried as source text.
    let source = input.ends_with(".ron")
        || (input == "-"
            && bytes
                .iter()
                .find(|b| !b.is_ascii_whitespace())
                .is_some_and(|b| matches!(*b, b'(' | b'/' | b'#')));
    if source {
        let program =
            ron::de::from_bytes(&bytes).map_err(|e| format!("RON parse error in {input}: {e}"))?;
        bytes = encode_l2core_program(&program);
    }
    decode_l2core_program(&bytes)
        .map_err(|e| format!("Substrait Kernel decode error in {input}: {e}"))
}

fn write_program(output: &str, program: &L2CoreProgram) -> Result<(), String> {
    let bytes = if output.ends_with(".ron") {
        ron::ser::to_string_pretty(program, ron::ser::PrettyConfig::default())
            .map_err(|e| format!("RON serialization: {e}"))?
            .into_bytes()
    } else if output.ends_with(".substrait") {
        encode_l2core_program(program)
    } else {
        return Err("expected .substrait or .ron output".into());
    };
    fs::write(output, bytes).map_err(|e| format!("write {output}: {e}"))?;
    println!("Wrote {output}");
    Ok(())
}

fn convert(input: &str, output: &str) -> Result<(), String> {
    write_program(output, &read_program(input)?)
}

// Keep the constant-output demo separate from physical generation.
fn default_sidecar_program() -> L2CoreProgram {
    decode_l2core_program(include_bytes!("../../../assets/quickstart.substrait"))
        .expect("the bundled quickstart Kernel must decode")
}

// ── verify-l2core ────────────────────────────────────────────────────────

fn verify_l2core_cmd(mode: &str) -> Result<(), String> {
    let program = match mode {
        "--sample" => default_sidecar_program(),
        path => {
            let program = read_program(path)?;
            println!("Substrait Kernel hash: {}", l2core_program_hash(&program));
            program
        }
    };
    verify_program(&program)?;
    println!("Verification: passed");
    Ok(())
}

fn verify_program(program: &L2CoreProgram) -> Result<(), String> {
    let result = verify_l2_core(program);
    if !result.is_ok() {
        let mut error = String::from("Verification: failed");
        for diag in result.diagnostics() {
            error.push_str(&format!(
                "\n  [{:?}] {}: {}",
                diag.code, diag.path, diag.message
            ));
        }
        return Err(error);
    }
    Ok(())
}
