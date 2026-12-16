//! A single host-owned byte prefix, verified L2Core, and one JSON object per row.
use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::{self, Read};
use std::ops::Range;

use arrow::{array::make_array, json, record_batch::RecordBatch};
use loom_interp::l2core_interp::{interpret_l2core, schema_from_columns};
use loom_ir_core::l2_core::{Capability, L2CoreProgram};

pub const USAGE: &str = "loom run <program.ron|program.l2ir> --allow-bytes N [--input FILE|-]";

pub fn run(mut args: impl Iterator<Item = String>) -> Result<(), String> {
    let path = args.next().ok_or(USAGE)?;
    let mut input = None;
    let mut grant = None;
    while let Some(flag) = args.next() {
        let value = args.next().ok_or(USAGE)?;
        match flag.as_str() {
            "--input" if input.is_none() => input = Some(value),
            "--allow-bytes" if grant.is_none() => {
                grant = Some(value.parse::<usize>().map_err(|_| USAGE)?);
            }
            _ => return Err(USAGE.into()),
        }
    }
    let limit = grant.ok_or(USAGE)?;
    let program = super::read_program(&path)?;
    super::verify_program(&program)?;
    let windows = authorize(&program, limit)?;
    let needed = windows.values().map(|r| r.end).max().unwrap_or(0);
    let bytes = read_prefix(input.as_deref().unwrap_or("-"), needed)?;
    let inputs = windows.into_iter().map(|(id, r)| (id, &bytes[r])).collect();
    let columns = interpret_l2core(&program, &inputs).map_err(|e| format!("execution: {e}"))?;

    let schema = schema_from_columns(&columns);
    // Two different builder IDs may normalize to the same JSON key.
    let mut names = HashSet::new();
    for field in schema.fields() {
        if !names.insert(field.name()) {
            return Err(format!("duplicate output name: {}", field.name()));
        }
    }
    let arrays = columns.into_iter().map(|c| make_array(c.data)).collect();
    let batch = RecordBatch::try_new(schema.into(), arrays).map_err(|e| e.to_string())?;
    let mut writer = json::WriterBuilder::new()
        .with_explicit_nulls(true)
        .build::<_, json::writer::LineDelimited>(io::stdout().lock());
    writer
        .write(&batch)
        .and_then(|_| writer.finish())
        .map_err(|e| e.to_string())
}

// ReadInput is slice-relative. The host separately checks absolute endpoints
// for every declared input before opening the data source.
fn authorize(
    program: &L2CoreProgram,
    limit: usize,
) -> Result<HashMap<String, Range<usize>>, String> {
    if program.artifact_version != 1 {
        return Err(format!(
            "unsupported artifact version {}",
            program.artifact_version
        ));
    }
    for feature in &program.required_features {
        if feature != "l2core.copy.v0" {
            return Err(format!("unsupported required feature: {feature}"));
        }
    }
    let mut windows = HashMap::new();
    for cap in &program.capabilities {
        if let Capability::InputSlice(s) = cap {
            let end = s.offset.checked_add(s.length)
                .filter(|&n| n <= limit as u64)
                .ok_or_else(|| {
                    format!(
                        "host denied input '{}': offset {} + length {} exceeds --allow-bytes {limit}",
                        s.id, s.offset, s.length
                    )
                })?;
            let range = s.offset as usize..end as usize;
            if windows.insert(s.id.clone(), range).is_some() {
                return Err(format!("duplicate input capability: {}", s.id));
            }
        }
    }
    Ok(windows)
}

fn read_prefix(path: &str, needed: usize) -> Result<Vec<u8>, String> {
    let source: Box<dyn Read> = match path {
        "-" => Box::new(io::stdin().lock()),
        _ => Box::new(File::open(path).map_err(|e| format!("open {path}: {e}"))?),
    };
    let mut bytes = Vec::new();
    source
        .take(needed as u64)
        .read_to_end(&mut bytes)
        .map_err(|e| format!("read {path}: {e}"))?;
    if bytes.len() != needed {
        return Err(format!(
            "short input: need {needed} bytes, got {}",
            bytes.len()
        ));
    }
    Ok(bytes)
}
