//! A single host-owned byte prefix, verified L2Core, and one JSON object per row.
use std::collections::{HashMap, HashSet};
use std::io;
use std::ops::Range;

use arrow::{array::make_array, json, record_batch::RecordBatch};
use loom_interp::l2core_interp::{interpret_l2core, schema_from_columns};
use loom_ir_core::l2_core::{Capability, L2CoreProgram};

mod operation;
use operation::Operation;

pub const USAGE: &str = "loom run [--ir] PROGRAM --allow-bytes N [--op OPERATION] [--dry-run]
      PROGRAM: a .ron or .l2ir file, or - to read RON from stdin
      OPERATION: stdin (default) | file PATH | text STRING | hex HEX
                 http-status URL (HEAD status prefix) | http-get URL (response body)
      --input FILE|- remains available in place of --op.
      --dry-run validates the program and grant without performing the operation.";

pub fn run(args: impl Iterator<Item = String>) -> Result<(), String> {
    let mut args = args.peekable();
    let mut path = args.next_if(|s| !s.starts_with('-') || s == "-");
    let mut operation = None;
    let mut grant = None;
    let mut dry_run = false;
    while let Some(flag) = args.next() {
        match flag.as_str() {
            "--help" | "-h" => {
                println!("{USAGE}");
                return Ok(());
            }
            "--ir" if path.is_none() => path = Some(args.next().ok_or(USAGE)?),
            "--op" if operation.is_none() => operation = Some(Operation::parse(&mut args)?),
            "--input" if operation.is_none() => {
                operation = Some(match args.next().ok_or(USAGE)? {
                    name if name == "-" => Operation::Stdin,
                    name => Operation::File(name),
                });
            }
            "--allow-bytes" if grant.is_none() => {
                let value = args.next().ok_or(USAGE)?;
                grant = Some(value.parse::<usize>().map_err(|_| USAGE)?);
            }
            "--dry-run" if !dry_run => dry_run = true,
            _ => return Err(USAGE.into()),
        }
    }
    let limit = grant.ok_or(USAGE)?;
    let operation = operation.unwrap_or(Operation::Stdin);
    let program = match path.as_deref().ok_or(USAGE)? {
        "-" if matches!(operation, Operation::Stdin) => {
            return Err("IR and input cannot both use stdin".into());
        }
        "-" => ron::de::from_reader(io::stdin().lock())
            .map_err(|e| format!("RON parse error in stdin: {e}"))?,
        path => super::read_program(path)?,
    };
    super::verify_program(&program)?;
    let windows = authorize(&program, limit)?;
    let needed = windows.values().map(|r| r.end).max().unwrap_or(0);
    operation.check_length(needed)?;
    if dry_run {
        println!(
            "{}",
            serde_json::json!({
                "verified": true,
                "operation": operation.name(),
                "required_bytes": needed,
                "allow_bytes": limit,
                "ir_hash": program.content_hash(),
            })
        );
        return Ok(());
    }
    let bytes = operation.read_prefix(needed)?;
    let inputs = windows.into_iter().map(|(id, r)| (id, &bytes[r])).collect();
    let columns = interpret_l2core(&program, &inputs).map_err(|e| format!("execution: {e}"))?;

    let schema = schema_from_columns(&columns);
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
pub(crate) fn authorize(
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
    let mut names = HashSet::new();
    for cap in &program.capabilities {
        if let Capability::OutputBuilder(b) = cap {
            // Mirror schema_from_columns before performing any input operation.
            let key = b.id.strip_prefix("output_").unwrap_or(&b.id);
            if !names.insert(key) {
                return Err(format!("duplicate output name: {key}"));
            }
        }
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
    if names.is_empty() {
        return Err("program declares no output builders".into());
    }
    Ok(windows)
}
