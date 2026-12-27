use loom_duckdb_plan::{DuckDbPlan, LOOM_PLAN_MAX_BYTES};
mod compile;
use loom_runner as execute;
#[cfg(feature = "formats")]
mod formats;
mod submit;

use std::env;
use std::fs;
use std::io::Read;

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
        "verify" => execute::verify(args.collect()),
        "inspect" => execute::inspect(args.collect()),
        "compile" => compile::run(args),
        "read" => execute::read(args.collect()),
        "pack" => execute::pack(args.collect()),
        "export" => execute::export(args.collect()),
        "run" => execute::run(args.collect()),
        "submit" => submit::run(args),
        #[cfg(feature = "formats")]
        "sidecar" => {
            let mode = args.next().ok_or_else(formats::usage)?;
            formats::run(&mode, args.collect())
        }
        #[cfg(not(feature = "formats"))]
        "sidecar" => Err("sidecar generation requires the formats feature".into()),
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
    s.push_str(execute::READ_USAGE);
    s.push_str("\n  ");
    s.push_str(execute::PACK_USAGE);
    s.push_str("\n  ");
    s.push_str(execute::EXPORT_USAGE);
    s.push_str("\n  ");
    s.push_str(submit::USAGE);
    s.push('\n');
    s.push_str("  ");
    s.push_str(execute::VERIFY_USAGE);
    s.push('\n');
    #[cfg(feature = "formats")]
    s.push_str("  loom sidecar generate <file.parquet|file.lance|dataset.lance> [--version N]\n");
    #[cfg(feature = "formats")]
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
    file.take(LOOM_PLAN_MAX_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| e.to_string())?;
    let root = root.unwrap_or(0);
    let plan = loom_decode::validate_plan(&bytes, root)?;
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
