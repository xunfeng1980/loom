#![allow(deprecated)]
mod execute;
mod report;

use std::env;
use std::fs;
use std::path::Path;

use loom_ir_core::full_verifier::verify_l2_core;
use loom_ir_core::l2_core::L2CoreProgram;
use loom_ir_core::l2core_codec::{decode_l2core_program, encode_l2core_program, l2core_program_hash};
use loom_ir_core::sidecar::SidecarOverlay;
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
        "run" => execute::run(args),
        "sidecar" => {
            let mode = args.next().ok_or_else(sidecar_usage)?;
            sidecar(&mode, args.collect())
        }
        "gen-ir" => {
            let path = args.next().ok_or_else(|| "USAGE: loom gen-ir <output.l2ir|output.ron>".to_string())?;
            gen_ir(&path)
        }
        "convert" => {
            let input = args.next().ok_or_else(convert_usage)?;
            let output = args.next().ok_or_else(convert_usage)?;
            convert(&input, &output)
        }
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
    s.push_str("loom — L2Core and sidecar CLI\n\n");
    s.push_str("USAGE:\n");
    s.push_str("  ");
    s.push_str(report::USAGE);
    s.push_str("\n      Verify or execute the two-reading sensor report with a local monitor.\n");
    s.push_str("  ");
    s.push_str(execute::USAGE);
    s.push_str("\n      Grant the first N input bytes and emit JSON lines.\n");
    s.push_str("  loom sidecar generate <file.parquet|file.lance|dataset.lance> [--version N]\n");
    s.push_str("  loom sidecar generate <file.safetensors> [--tensor NAME] [--format substrait]\n");
    s.push_str("  loom sidecar embed <parquet_file> [ir_file]          Embed sidecar inline (dev only)\n");
    s.push_str("  loom sidecar embed-external <parquet_file> [ir_file] Write external .loomsidecar file\n");
    s.push_str("  loom gen-ir <output.l2ir|output.ron>                 Generate L2Core IR file (binary or RON)\n");
    s.push_str("  loom convert <input> <output>                         Convert between .l2ir and .ron\n");
    s.push_str("  loom verify-l2core <program.ron|program.l2ir|--sample>  Verify an L2Core IR program\n");
    s.push_str("  loom help                                            Print this message\n");
    s
}

fn sidecar_usage() -> String {
    "USAGE: loom sidecar generate <file.parquet|file.lance|dataset.lance> [--version N]\n       loom sidecar generate <file.safetensors> [--tensor NAME] [--format substrait]\n       loom sidecar <embed|embed-external> <parquet_file> [ir_file]".to_string()
}

// ── sidecar ───────────────────────────────────────────────────────────────

fn sidecar(mode: &str, args: Vec<String>) -> Result<(), String> {
    match mode {
        "generate" => match args.as_slice() {
            [path] => sidecar_generate(path, None, None),
            [path, flag, format] if flag == "--format" && format == "substrait" => {
                generate_substrait(path, None)
            }
            [path, t, tensor, f, format] if t == "--tensor" && !tensor.is_empty()
                && f == "--format" && format == "substrait" => {
                generate_substrait(path, Some(tensor))
            }
            [path, f, format, t, tensor] if t == "--tensor" && !tensor.is_empty()
                && f == "--format" && format == "substrait" => {
                generate_substrait(path, Some(tensor))
            }
            [path, flag, tensor] if flag == "--tensor" && !tensor.is_empty() => {
                sidecar_generate(path, None, Some(tensor))
            }
            [path, flag, version] if flag == "--version" => {
                let n = version.parse::<u64>().ok().filter(|n| *n > 0).ok_or_else(sidecar_usage)?;
                sidecar_generate(path, Some(n), None)
            }
            _ => Err(sidecar_usage()),
        },
        "embed" => sidecar_embed(args),
        "embed-external" => sidecar_embed_external(args),
        _ => Err(sidecar_usage()),
    }
}

fn generate_substrait(path: &str, tensor: Option<&str>) -> Result<(), String> {
    let root = Path::new(path);
    if !root.is_file() || !root.extension().is_some_and(|s| s.eq_ignore_ascii_case("safetensors")) {
        return Err("--format substrait requires a SafeTensors file".into());
    }
    let plan = loom_safetensors_layout::generate_substrait(root, tensor)?;
    let out = format!("{path}.substrait");
    fs::write(&out, plan).map_err(|e| format!("cannot write {out}: {e}"))?;
    println!("Generated Substrait plan: {out}");
    Ok(())
}

fn sidecar_generate(path: &str, version: Option<u64>, tensor: Option<&str>) -> Result<(), String> {
    let path = path.trim_end_matches('/');
    let root = Path::new(path);
    let safetensors = root.extension().is_some_and(|s| s.eq_ignore_ascii_case("safetensors"));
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
    let out = format!("{path}{suffix}.loomsidecar");
    fs::write(&out, overlay.encode()).map_err(|e| format!("cannot write {out}: {e}"))?;
    println!("Generated physical sidecar: {out}");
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
        return Err(format!("{} (check LOOM_PYTHON with pylance and pyarrow)",
            String::from_utf8_lossy(&output.stderr).trim()));
    }
    let (plan, hashes): (Plan, Vec<String>) =
        serde_json::from_slice(&output.stdout).map_err(|e| e.to_string())?;
    if hashes.len() != plan.sources.len() || version.is_some() && version != plan.version {
        return Err("invalid snapshot metadata".into());
    }
    let mut inputs = Vec::new();
    for (name, hash) in plan.sources.iter().zip(hashes) {
        let path = if name.is_empty() { root.to_owned() } else { root.join(name) };
        let bytes = fs::read(path).map_err(|e| e.to_string())?;
        if format!("{:x}", Sha256::digest(&bytes)) != hash {
            return Err("source changed while generating sidecar".into());
        }
        inputs.push((bytes.len() as u64, compute_chunk_hash(&bytes)));
    }
    plan.overlay(inputs)
}

#[allow(deprecated)]
fn sidecar_embed(mut args: Vec<String>) -> Result<(), String> {
    if args.is_empty() {
        return Err(sidecar_usage());
    }
    let parquet_path = args.remove(0);

    let program = match args.first() {
        Some(ref path) => {
            let bytes = fs::read(path)
                .map_err(|e| format!("failed to read IR file {path}: {e}"))?;
            decode_l2core_program(&bytes)
                .map_err(|e| format!("failed to decode L2Core program: {e}"))?
        }
        None => default_sidecar_program(),
    };

    let ir_bytes = encode_l2core_program(&program);

    // Generate real ChunkBindings from the Parquet file's column data.
    let bindings = chunk_bindings_from_parquet(std::path::Path::new(&parquet_path))
        .map_err(|e| format!("failed to compute chunk bindings: {e}"))?;

    let overlay = SidecarOverlay {
        ir_bytes,
        bindings,
    };

    embed_sidecar_into_parquet_file(std::path::Path::new(&parquet_path), &overlay)
        .map_err(|e| format!("failed to embed sidecar: {e}"))?;

    let hash = program.content_hash();
    eprintln!("WARNING: embed rewrites data pages via ArrowWriter (non-production).");
    eprintln!("  For production, use metadata-only embed or the external sidecar model.");
    println!("Embedded sidecar in {}", parquet_path);
    println!("Sidecar content hash: {}", hash);
    Ok(())
}

/// Write a sidecar overlay to a separate `.loomsidecar` file.
///
/// This is the production path: the original file is never touched.
/// The sidecar lives alongside the data file as `<path>.loomsidecar`.
fn sidecar_embed_external(mut args: Vec<String>) -> Result<(), String> {
    if args.is_empty() {
        return Err(sidecar_usage());
    }
    let parquet_path = args.remove(0);

    let program = match args.first() {
        Some(ref path) => {
            let bytes = fs::read(path)
                .map_err(|e| format!("failed to read IR file {path}: {e}"))?;
            decode_l2core_program(&bytes)
                .map_err(|e| format!("failed to decode L2Core program: {e}"))?
        }
        None => default_sidecar_program(),
    };

    let ir_bytes = encode_l2core_program(&program);
    let bindings = chunk_bindings_from_parquet(std::path::Path::new(&parquet_path))
        .map_err(|e| format!("failed to compute chunk bindings: {e}"))?;

    let overlay = SidecarOverlay { ir_bytes, bindings };
    let sidecar_bytes = overlay.encode();

    let sidecar_path = format!("{parquet_path}.loomsidecar");
    fs::write(&sidecar_path, &sidecar_bytes)
        .map_err(|e| format!("failed to write sidecar file {sidecar_path}: {e}"))?;

    let hash = program.content_hash();
    println!("Wrote external sidecar: {}", sidecar_path);
    println!("  original: {} (unchanged)", parquet_path);
    println!("Sidecar content hash: {}", hash);
    Ok(())
}

/// Generate a default L2Core IR program and write it to a file.
/// Auto-detects format by extension: .l2ir = binary, .ron = RON text.
fn gen_ir(path: &str) -> Result<(), String> {
    let program = default_sidecar_program();
    if path.ends_with(".ron") {
        let text = ron::ser::to_string_pretty(&program, ron::ser::PrettyConfig::default())
            .map_err(|e| format!("RON serialization failed: {e}"))?;
        fs::write(path, &text)
            .map_err(|e| format!("failed to write: {e}"))?;
        println!("Wrote L2Core IR (RON): {path}");
    } else {
        let bytes = encode_l2core_program(&program);
        fs::write(path, &bytes)
            .map_err(|e| format!("failed to write: {e}"))?;
        println!("Wrote L2Core IR (binary): {path}");
    }
    let hash = program.content_hash();
    println!("Content hash: {hash}");
    Ok(())
}

fn convert_usage() -> String {
    "USAGE: loom convert <input> <output>\n  input/output extensions: .l2ir (binary) or .ron (text)".to_string()
}

fn read_program(input: &str) -> Result<L2CoreProgram, String> {
    if input.ends_with(".ron") {
        let text = fs::read_to_string(input)
            .map_err(|e| format!("read {input}: {e}"))?;
        ron::from_str(&text)
            .map_err(|e| format!("RON parse error in {input}: {e}"))
    } else {
        let bytes = fs::read(input)
            .map_err(|e| format!("read {input}: {e}"))?;
        decode_l2core_program(&bytes)
            .map_err(|e| format!("L2Core decode error in {input}: {e}"))
    }
}

/// Convert between .l2ir and .ron formats.
fn convert(input: &str, output: &str) -> Result<(), String> {
    let program = read_program(input)?;
    if output.ends_with(".ron") {
        let text = ron::ser::to_string_pretty(&program, ron::ser::PrettyConfig::default())
            .map_err(|e| format!("RON serialization: {e}"))?;
        fs::write(output, &text)
            .map_err(|e| format!("write {output}: {e}"))?;
        println!("Converted: {input} → {output} (RON)");
    } else {
        let bytes = encode_l2core_program(&program);
        fs::write(output, &bytes)
            .map_err(|e| format!("write {output}: {e}"))?;
        println!("Converted: {input} → {output} (binary .l2ir)");
    }
    Ok(())
}

// Keep the legacy constant-output demo separate from physical generation.
fn default_sidecar_program() -> L2CoreProgram {
    ron::from_str(include_str!("../../../assets/quickstart.ron"))
        .expect("the bundled quickstart IR must parse")
}

// ── verify-l2core ────────────────────────────────────────────────────────

fn verify_l2core_cmd(mode: &str) -> Result<(), String> {
    let program = match mode {
        "--sample" => default_sidecar_program(),
        path => {
            let program = read_program(path)?;
            println!("L2Core program hash: {}", l2core_program_hash(&program));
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
            error.push_str(&format!("\n  [{:?}] {}: {}", diag.code, diag.path, diag.message));
        }
        return Err(error);
    }
    Ok(())
}
