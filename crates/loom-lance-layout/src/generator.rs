//! Optional offline producer for versioned datasets and complex layouts.
use loom_ir_core::sidecar::SidecarOverlay;
use std::{env, fs, path::Path};

const INDEX_PRODUCER: &str = include_str!("indexed.py");

/// Ask the trusted Lance SDK helper for the layout and bind it to a local
/// snapshot. Check each source again before returning the final overlay.
pub fn generate_index(root: &Path, version: Option<u64>) -> Result<SidecarOverlay, String> {
    use loom_ir_core::indexed::Plan;
    use loom_ir_core::sidecar::compute_chunk_hash;
    use sha2::{Digest, Sha256};
    let python = env::var_os("LOOM_PYTHON").unwrap_or_else(|| "python3".into());
    let output = std::process::Command::new(python)
        .args(["-I", "-c", INDEX_PRODUCER])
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
