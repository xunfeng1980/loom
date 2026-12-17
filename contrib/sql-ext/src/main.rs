use anyhow::{bail, ensure, Context, Result};
use loom_sql::{compile, Limits, MAX_INPUT, MAX_SQL};
use serde_json::json;
use std::{
    env,
    fs::File,
    io::{self, Read, Write},
};

const USAGE: &str =
    "loom-sql QUERY.sql|- [--input FILE] [--emit PLAN.substrait] [--explain] [--verify-only]\n    [--max-steps N] [--max-groups N] [--max-build-rows N] [--max-sort-rows N] [--max-cells N] [--max-bytes N]";

fn read(path: &str, limit: usize) -> Result<Vec<u8>> {
    let source: Box<dyn Read> = if path == "-" {
        Box::new(io::stdin())
    } else {
        let file = File::open(path).with_context(|| format!("opening {path}"))?;
        ensure!(file.metadata()?.is_file(), "expected a regular file");
        Box::new(file)
    };
    let mut data = Vec::new();
    source.take(limit as u64 + 1).read_to_end(&mut data)?;
    ensure!(data.len() <= limit, "{path} exceeds {limit} bytes");
    Ok(data)
}

fn main() -> Result<()> {
    let mut args = env::args().skip(1);
    let path = args.next().context(USAGE)?;
    if path == "--help" || path == "-h" {
        println!("{USAGE}");
        return Ok(());
    }
    let (mut input, mut emit, mut explain, mut verify_only) = (None, None, false, false);
    let mut limits = Limits::default();
    while let Some(flag) = args.next() {
        match flag.as_str() {
            "--input" if input.is_none() => {
                input = Some(args.next().context("missing input path")?)
            }
            "--emit" if emit.is_none() => emit = Some(args.next().context("missing plan path")?),
            "--max-steps" => limits.max_steps = args.next().context("missing steps")?.parse()?,
            "--max-groups" => limits.max_groups = args.next().context("missing groups")?.parse()?,
            "--max-build-rows" => {
                limits.max_build_rows = args.next().context("missing build rows")?.parse()?
            }
            "--max-sort-rows" => {
                limits.max_sort_rows = args.next().context("missing sort rows")?.parse()?
            }
            "--max-cells" => limits.max_cells = args.next().context("missing cells")?.parse()?,
            "--max-bytes" => limits.max_bytes = args.next().context("missing bytes")?.parse()?,
            "--explain" => explain = true,
            "--verify-only" => verify_only = true,
            _ => bail!("{USAGE}"),
        }
    }
    ensure!(
        path != "-" || input.as_deref() != Some("-"),
        "stdin can only be used once"
    );
    let sql = String::from_utf8(read(&path, MAX_SQL)?)?;
    let data = input.as_deref().map(|p| read(p, MAX_INPUT)).transpose()?;
    let q = compile(&sql, data.as_deref())?;
    if explain || verify_only {
        eprintln!(
            "verified Substrait 0.110.0 ({} bytes), {}",
            q.to_substrait().len(),
            q.explain()?
        );
    }
    let result = if verify_only {
        None
    } else {
        Some(q.execute_with(&limits)?)
    };
    if let Some(file) = emit {
        File::create_new(&file)
            .with_context(|| format!("creating {file}"))?
            .write_all(&q.to_substrait())?;
    }
    if let Some(rows) = result {
        println!("{}", json!({"columns":q.columns()?,"rows":rows}));
    }
    Ok(())
}
