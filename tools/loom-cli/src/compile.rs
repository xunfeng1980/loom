use std::collections::{BTreeMap, HashSet};
use std::fs::File;
use std::io::{Read, Write};

use loom_runtime::{Program, MAX_PLAN_BYTES};
use loom_sql::distribution::kaitai;

pub const USAGE: &str =
    "loom compile (QUERY.sql [--schema FORMAT.ksy] | FORMAT.ksy) [--ksy-import NAME=FILE.ksy]... -o PROGRAM.substrait\n  loom compile STAGES.sql --transition STATE,EVENT,... [--functions RULES.sql] -o PLAN.substrait\n  loom compile --qwen35 -o qwen.substrait (JIT build)";

fn read(path: &str, limit: usize) -> Result<String, String> {
    let file = File::open(path).map_err(|e| format!("open {path}: {e}"))?;
    if !file
        .metadata()
        .map_err(|e| format!("metadata {path}: {e}"))?
        .is_file()
    {
        return Err("expected regular file".into());
    }
    let mut bytes = Vec::new();
    file.take(limit as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| format!("read {path}: {e}"))?;
    if bytes.len() > limit {
        return Err("file exceeds byte budget".into());
    }
    String::from_utf8(bytes).map_err(|e| e.to_string())
}

pub fn run(mut args: impl Iterator<Item = String>) -> Result<(), String> {
    let path = args.next().ok_or(USAGE)?;
    if matches!(path.as_str(), "-h" | "--help") {
        println!("{USAGE}");
        return Ok(());
    }
    #[cfg(feature = "jit")]
    if path == "--qwen35" {
        let args: Vec<_> = args.collect();
        let [flag, output] = args.as_slice() else {
            return Err(USAGE.into());
        };
        if !matches!(flag.as_str(), "-o" | "--output") {
            return Err(USAGE.into());
        }
        let bytes = loom_runtime::QwenProgram::encode();
        loom_runtime::QwenProgram::load_authorized(&bytes, &loom_runtime::HostPolicy::portable())
            .map_err(|e| e.to_string())?;
        return write(output, &bytes);
    }
    let mut output = None;
    let mut schema = None;
    let mut transition = None;
    let mut functions = None;
    let mut grants = BTreeMap::new();
    let mut seen = HashSet::new();
    while let Some(flag) = args.next() {
        if flag != "--ksy-import" && !seen.insert(flag.clone()) {
            return Err(format!("duplicate option {flag}"));
        }
        let value = args.next().ok_or(USAGE)?;
        match flag.as_str() {
            "-o" | "--output" if output.is_none() => output = Some(value),
            "--schema" if schema.is_none() => schema = Some(value),
            "--transition" => transition = Some(value),
            "--functions" => functions = Some(value),
            "--ksy-import" => {
                let (name, file) = value.split_once('=').ok_or(USAGE)?;
                if grants.len() >= kaitai::MAX_IMPORTS
                    || grants.insert(name.to_owned(), file.to_owned()).is_some()
                {
                    return Err("duplicate or excessive Kaitai import grants".into());
                }
            }
            _ => return Err(USAGE.into()),
        }
    }
    let output = output.ok_or(USAGE)?;
    if functions.is_some() && transition.is_none() {
        return Err("--functions requires --transition".into());
    }
    let sql = if path.ends_with(".ksy") {
        if schema.replace(path).is_some() {
            return Err("--schema needs a SQL query".into());
        }
        None
    } else {
        Some(read(&path, loom_sql::MAX_SQL)?)
    };
    let bytes = if let Some(fields) = transition {
        if schema.is_some() || !grants.is_empty() {
            return Err("--transition cannot use Kaitai schemas or imports".into());
        }
        let mut source = String::new();
        if let Some(path) = functions {
            source = read(&path, loom_sql::MAX_SQL)?;
            source.push('\n');
        }
        source.push_str(sql.as_deref().ok_or(USAGE)?);
        let inputs: Vec<_> = fields.split(',').map(str::trim).collect();
        loom_sql::transition::compile(&source, &inputs)
    } else if let Some(name) = schema {
        let spec = read(&name, kaitai::MAX_KSY)?;
        let mut remaining = kaitai::MAX_BUNDLE - spec.len();
        let mut imports = BTreeMap::new();
        for (key, file) in grants {
            let source = read(&file, remaining.min(kaitai::MAX_KSY))?;
            remaining -= source.len();
            imports.insert(key, source);
        }
        kaitai::compile_with_imports(&spec, &imports, sql.as_deref())
    } else {
        if !grants.is_empty() {
            return Err("--ksy-import needs a Kaitai schema".into());
        }
        loom_sql::distribution::compile(sql.as_deref().ok_or(USAGE)?)
    }
    .map_err(|e| format!("{e:#}"))?;
    if bytes.len() > MAX_PLAN_BYTES {
        return Err(format!("plan exceeds {MAX_PLAN_BYTES} bytes"));
    }
    Program::load(&bytes).map_err(|e| e.to_string())?;
    write(&output, &bytes)
}

fn write(output: &str, bytes: &[u8]) -> Result<(), String> {
    File::create_new(output)
        .map_err(|e| format!("create {output}: {e}"))?
        .write_all(bytes)
        .map_err(|e| format!("write {output}: {e}"))
}
