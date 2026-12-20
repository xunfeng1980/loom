use std::collections::HashSet;
use std::fs::File;
use std::io::{Read, Write};

use substrait_l2core::{Program, MAX_PLAN_BYTES};

pub const USAGE: &str =
    "loom compile (QUERY.sql [--schema FORMAT.ksy] | FORMAT.ksy) -o PROGRAM.substrait";

fn read(path: &str) -> Result<Vec<u8>, String> {
    let file = File::open(path).map_err(|e| format!("open {path}: {e}"))?;
    if !file
        .metadata()
        .map_err(|e| format!("metadata {path}: {e}"))?
        .is_file()
    {
        return Err("expected regular file".into());
    }
    let mut bytes = Vec::new();
    file.take(loom_sql::MAX_SQL as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| format!("read {path}: {e}"))?;
    if bytes.len() > loom_sql::MAX_SQL {
        return Err("file exceeds byte budget".into());
    }
    Ok(bytes)
}

pub fn run(mut args: impl Iterator<Item = String>) -> Result<(), String> {
    let path = args.next().ok_or(USAGE)?;
    if matches!(path.as_str(), "-h" | "--help") {
        println!("{USAGE}");
        return Ok(());
    }
    let mut output = None;
    let mut schema = None;
    let mut seen = HashSet::new();
    while let Some(flag) = args.next() {
        if !seen.insert(flag.clone()) {
            return Err(format!("duplicate option {flag}"));
        }
        let value = args.next().ok_or(USAGE)?;
        match flag.as_str() {
            "-o" | "--output" if output.is_none() => output = Some(value),
            "--schema" if schema.is_none() => schema = Some(value),
            _ => return Err(USAGE.into()),
        }
    }
    let output = output.ok_or(USAGE)?;
    let source = read(&path)?;
    let text = std::str::from_utf8(&source).map_err(|e| e.to_string())?;
    let bytes = if let Some(name) = schema {
        if path.ends_with(".ksy") {
            return Err("--schema needs a SQL query".into());
        }
        let spec = read(&name)?;
        let spec = std::str::from_utf8(&spec).map_err(|e| e.to_string())?;
        loom_sql::distribution::compile_with_schema(text, spec)
    } else if path.ends_with(".ksy") {
        loom_sql::distribution::kaitai::compile(text)
    } else {
        loom_sql::distribution::compile(text)
    }
    .map_err(|e| format!("{e:#}"))?;
    if bytes.len() > MAX_PLAN_BYTES {
        return Err(format!("plan exceeds {MAX_PLAN_BYTES} bytes"));
    }
    Program::load(&bytes).map_err(|e| e.to_string())?;
    File::create_new(&output)
        .map_err(|e| format!("create {output}: {e}"))?
        .write_all(&bytes)
        .map_err(|e| format!("write {output}: {e}"))
}
