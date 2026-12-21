//! Optional offline format producers. No format SDK is needed to run a plan.
use std::{fs, path::Path};

pub fn usage() -> String {
    "USAGE: loom sidecar generate <file.parquet|file.lance|dataset.lance> [--version N]\n       loom sidecar generate <file.safetensors> [--tensor NAME] [--format indexed|fixed-width]".to_string()
}

pub fn run(mode: &str, args: Vec<String>) -> Result<(), String> {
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
                    .ok_or_else(usage)?;
                sidecar_generate(path, Some(n), None)
            }
            _ => Err(usage()),
        },
        _ => Err(usage()),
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
        _ => return Err(usage()),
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
        loom_lance_layout::generate_index(root, version)?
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
                Err(_) => loom_lance_layout::generate_index(root, None)?,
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
