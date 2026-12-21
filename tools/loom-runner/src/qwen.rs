//! Host binding for the two files pinned by scripts/qwen35/prepare.py.
mod tokenizer;
use loom_runtime::{HostPolicy, QwenProgram, RunLimits};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{collections::BTreeMap, fs::File, io::Read, path::Path};

const MODEL_BYTES: usize = 1_746_942_600;
const TOKENIZER_BYTES: usize = 12_807_982;
const MODEL_SHA: &str = "04b1c301231dd422b8860db31311ab2721511346a32cb1e079c4c4e5f1fe4696";
const TOKENIZER_SHA: &str = "5f9e4d4901a92b997e463c1f46055088b6cca5ca61a6522d1b9f64c4bb81cb42";

fn pinned(path: &Path, size: usize, digest: &str) -> Result<Vec<u8>, String> {
    let file = File::open(path).map_err(|e| format!("open {}: {e}", path.display()))?;
    let meta = file.metadata().map_err(|e| e.to_string())?;
    if !meta.is_file() || meta.len() != size as u64 {
        return Err(format!("wrong size for {}", path.display()));
    }
    let mut bytes = Vec::new();
    bytes
        .try_reserve_exact(size + 1)
        .map_err(|e| e.to_string())?;
    file.take(size as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| e.to_string())?;
    if bytes.len() != size || format!("{:x}", Sha256::digest(&bytes)) != digest {
        return Err(format!("SHA256 mismatch for {}", path.display()));
    }
    Ok(bytes)
}

fn tensors(bytes: &[u8]) -> Result<BTreeMap<String, &[u8]>, String> {
    let len = u64::from_le_bytes(bytes.get(..8).ok_or("short header")?.try_into().unwrap());
    if len > 16 << 20 {
        return Err("oversized SafeTensors header".into());
    }
    let end = 8 + len as usize;
    let header: Value = serde_json::from_slice(bytes.get(8..end).ok_or("invalid header")?)
        .map_err(|e| e.to_string())?;
    let mut result = BTreeMap::new();
    for (key, v) in header.as_object().ok_or("missing tensor directory")? {
        let Some(name) = key.strip_prefix("model.language_model.") else {
            continue;
        };
        let expected = if name.ends_with(".A_log") || name.ends_with(".linear_attn.norm.weight") {
            "F32"
        } else {
            "BF16"
        };
        if v["dtype"] != expected {
            return Err(format!("unexpected dtype for {name}"));
        }
        let offset = |i: usize| {
            v["data_offsets"][i]
                .as_u64()
                .and_then(|n| usize::try_from(n).ok())
                .ok_or("invalid offset")
        };
        let data = bytes[end..]
            .get(offset(0)?..offset(1)?)
            .ok_or("tensor out of bounds")?;
        result.insert(name.to_string(), data);
    }
    Ok(result)
}

// Cumulative logical operand bytes can exceed physical file size because
// the same weights are reused for each token. The graph caps context at 64.
pub fn limits() -> RunLimits {
    let cap = |v: u64| usize::try_from(v).unwrap_or(usize::MAX);
    RunLimits {
        max_steps: cap(256 << 30),
        max_input_bytes: cap(512 << 30),
        max_output_cells: 64 << 20,
        max_output_bytes: 512 << 20,
        max_scratch_bytes: cap(12 << 30),
    }
}

pub fn run(
    program: QwenProgram,
    dir: &Path,
    text: &str,
    raw: bool,
    count: usize,
    mut limits: RunLimits,
) -> Result<Value, String> {
    if text.is_empty() || text.len() > 256 || !(1..64).contains(&count) {
        return Err("expected 1..256 prompt bytes and 1..63 new tokens".into());
    }
    limits.max_input_bytes = limits
        .max_input_bytes
        .checked_sub(MODEL_BYTES + TOKENIZER_BYTES + text.len())
        .ok_or("resource_limit/input_budget")?;
    let tok = tokenizer::Tokenizer::load(&pinned(
        &dir.join("tokenizer.json"),
        TOKENIZER_BYTES,
        TOKENIZER_SHA,
    )?)?;
    let prompt = tok.encode(text, !raw)?;
    if prompt.len() + count > 64 {
        return Err("token_budget: at most 64 tokens total".into());
    }
    let weights = pinned(&dir.join("model.safetensors"), MODEL_BYTES, MODEL_SHA)?;
    let steps = program
        .generate(&tensors(&weights)?, &prompt, count, limits)
        .map_err(|e| e.to_string())?;
    let (completion, invalid_utf8) = tok.decode(&steps)?;
    Ok(
        json!({"model":"Qwen3.5-0.8B","prompt_ids":prompt,"completion":completion,"invalid_utf8":invalid_utf8,
        "tokens":steps.iter().map(|p|p.0).collect::<Vec<_>>(),"logits":steps.iter().map(|p|p.1).collect::<Vec<_>>()}),
    )
}

pub fn inspect(plan: &[u8], policy: &HostPolicy) -> Result<Value, String> {
    QwenProgram::load_authorized(plan, policy).map_err(|e| e.to_string())?;
    Ok(
        json!({"profile":"substrait-l2core/1","extension":"extension:loom:functions_qwen35_08b_v1",
        "model":"Qwen3.5-0.8B","layers":24,"max_tokens":64,"model_sha256":MODEL_SHA,"tokenizer_sha256":TOKENIZER_SHA}),
    )
}
