use loom_ffi::plan::DuckDbPlan;
mod compile;
use loom_runtime as execute;
mod report;
mod submit;

use std::env;
use std::fs;
use std::io::Read;
use std::path::Path;

use loom_ir_core::sidecar::SidecarOverlay;

fn main() {
    if let Err(err) = run() {
        eprintln!("loom: {err}");
        std::process::exit(1);
    }
}

fn run() -> Result<(), String> {
    let mut args = env::args().skip(1).peekable();
    let command = args.next().ok_or_else(usage)?;

    match command.as_str() {
        "verify" if !matches!(args.peek().map(String::as_str), Some("--plan" | "--policy")) => {
            execute::verify(args.collect())
        }
        "verify" | "execute" => report::run(&command, args),
        "inspect" => execute::inspect(args.collect()),
        "compile" => compile::run(args),
        "run" => execute::run(args.collect()),
        "submit" => submit::run(args),
        "sidecar" => {
            let mode = args.next().ok_or_else(sidecar_usage)?;
            sidecar(&mode, args.collect())
        }
        "verify-plan" => verify_plan(args),
        "-h" | "--help" | "help" => {
            println!("{}", usage());
            Ok(())
        }
        cmd => Err(format!("unknown command: {cmd}. Run `loom help`.")),
    }
}

fn usage() -> String {
    let mut s = String::new();
    s.push_str("loom — verify and execute Substrait plans\n\n");
    s.push_str("USAGE:\n");
    s.push_str("  ");
    s.push_str(compile::USAGE);
    s.push_str("\n  ");
    s.push_str(execute::INSPECT_USAGE);
    s.push_str("\n  ");
    s.push_str(execute::USAGE);
    s.push_str("\n  ");
    s.push_str(submit::USAGE);
    s.push('\n');
    s.push_str("  ");
    s.push_str(execute::VERIFY_USAGE);
    s.push_str("\n  ");
    s.push_str(report::USAGE);
    s.push_str("\n      Verify or execute the two-reading sensor report with a local monitor.\n");
    s.push_str("  loom sidecar generate <file.parquet|file.lance|dataset.lance> [--version N]\n");
    s.push_str("  loom sidecar generate <file.safetensors> [--tensor NAME] [--format indexed|fixed-width]\n");
    s.push_str("  loom verify-plan <plan.substrait> [--stage validate|capabilities|authorize|all] [--table NAME]... [--input FILE] [--root N]\n      Check the DuckDB relational adapter. Use loom verify for the L2S1 JIT.\n");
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
    "USAGE: loom sidecar generate <file.parquet|file.lance|dataset.lance> [--version N]\n       loom sidecar generate <file.safetensors> [--tensor NAME] [--format indexed|fixed-width]".to_string()
}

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
