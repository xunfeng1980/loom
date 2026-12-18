use std::collections::HashSet;
use std::fs::File;
use std::io::{self, Read, Write};

use substrait_l2core::{HostCatalog, Program, RunLimits, MAX_PLAN_BYTES};

pub const USAGE: &str = "loom run PROGRAM.substrait [--input FILE|-] [--max-input-bytes N] [--max-steps N] [--max-cells N] [--max-bytes N]";

pub fn run(args: Vec<String>) -> Result<(), String> {
    let Some(path) = args.first() else {
        return Err(USAGE.into());
    };
    if matches!(path.as_str(), "-h" | "--help") {
        println!("{USAGE}");
        return Ok(());
    }
    let bytes = read_plan(path)?;
    let program = match Program::load(&bytes) {
        Ok(program) => program,
        Err(error) if error.code() == "unsupported_version" => {
            return loom_sql::distribution::run_cli(args.into_iter()).map_err(|e| format!("{e:#}"));
        }
        Err(error) => return Err(error.to_string()),
    };
    run_l2core(program, &args[1..])
}

pub fn inspect(args: Vec<String>) -> Result<(), String> {
    let Some(path) = args.first() else {
        return Err(loom_sql::distribution::INSPECT_USAGE.into());
    };
    if matches!(path.as_str(), "-h" | "--help") {
        println!("{}", loom_sql::distribution::INSPECT_USAGE);
        return Ok(());
    }
    if args.len() != 1 {
        return Err(loom_sql::distribution::INSPECT_USAGE.into());
    }
    let bytes = read_plan(path)?;
    let program = match Program::load(&bytes) {
        Ok(program) => program,
        Err(error) if error.code() == "unsupported_version" => {
            return loom_sql::distribution::inspect_cli(args.into_iter())
                .map_err(|e| format!("{e:#}"));
        }
        Err(error) => return Err(error.to_string()),
    };
    let bounds = program.static_bounds();
    println!(
        "{}",
        serde_json::to_string_pretty(&serde_json::json!({
            "profile": "substrait-l2core/1",
            "hash": program.hash().to_string(),
            "columns": program.schema().names,
            "requirements": program.requirements(),
            "fallibility": program.fallibility(),
            "static_bounds": {
                "max_steps": bounds.max_steps,
                "max_input_bytes": bounds.max_input_bytes,
                "max_output_cells": bounds.max_output_cells,
                "max_output_bytes": bounds.max_output_bytes,
                "max_scratch_bytes": bounds.max_scratch_bytes,
            },
        }))
        .map_err(|e| e.to_string())?
    );
    Ok(())
}

fn run_l2core(program: Program, args: &[String]) -> Result<(), String> {
    let mut input = None;
    let mut limits = RunLimits::default();
    let mut seen = HashSet::new();
    let mut args = args.iter();
    while let Some(flag) = args.next() {
        if !seen.insert(flag) {
            return Err(format!("duplicate option {flag}"));
        }
        let value = args.next().ok_or(USAGE)?;
        match flag.as_str() {
            "--input" => input = Some(value),
            "--max-input-bytes" => limits.max_input_bytes = value.parse().map_err(|_| USAGE)?,
            "--max-steps" => limits.max_steps = value.parse().map_err(|_| USAGE)?,
            "--max-cells" => limits.max_output_cells = value.parse().map_err(|_| USAGE)?,
            "--max-bytes" => limits.max_output_bytes = value.parse().map_err(|_| USAGE)?,
            _ => return Err(USAGE.into()),
        }
    }

    if input.is_some() {
        program
            .bind(&HostCatalog::new().with_input(Vec::new()))
            .map_err(|e| e.to_string())?;
    }
    let catalog = match input {
        Some(path) => HostCatalog::new().with_input(read_input(path, limits.max_input_bytes)?),
        None => HostCatalog::new(),
    };
    let rows = program.run(&catalog, &limits).map_err(|e| e.to_string())?;
    let mut output = io::stdout().lock();
    serde_json::to_writer(
        &mut output,
        &serde_json::json!({"columns": program.schema().names, "rows": rows}),
    )
    .map_err(|e| e.to_string())?;
    writeln!(output).map_err(|e| e.to_string())
}

fn read_plan(path: &str) -> Result<Vec<u8>, String> {
    let file = File::open(path).map_err(|e| format!("open {path}: {e}"))?;
    if !file
        .metadata()
        .map_err(|e| format!("metadata {path}: {e}"))?
        .is_file()
    {
        return Err("expected regular file".into());
    }
    let mut bytes = Vec::new();
    file.take(MAX_PLAN_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| format!("read {path}: {e}"))?;
    if bytes.len() > MAX_PLAN_BYTES {
        return Err(format!("plan exceeds {MAX_PLAN_BYTES} bytes"));
    }
    Ok(bytes)
}

fn read_input(path: &str, max: usize) -> Result<Vec<u8>, String> {
    let mut bytes = Vec::new();
    if path == "-" {
        io::stdin()
            .lock()
            .take(max as u64 + 1)
            .read_to_end(&mut bytes)
            .map_err(|e| format!("read stdin: {e}"))?;
    } else {
        let file = File::open(path).map_err(|e| format!("open {path}: {e}"))?;
        if !file
            .metadata()
            .map_err(|e| format!("metadata {path}: {e}"))?
            .is_file()
        {
            return Err("expected regular file".into());
        }
        file.take(max as u64 + 1)
            .read_to_end(&mut bytes)
            .map_err(|e| format!("read {path}: {e}"))?;
    }
    if bytes.len() > max {
        return Err("resource_limit/input_budget: input exceeds RunLimits.max_input_bytes".into());
    }
    Ok(bytes)
}
