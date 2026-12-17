use anyhow::{bail, ensure, Context, Result};
use loom_sql::{compile, Backend, Limits, MAX_INPUT, MAX_SQL};
use serde::Serialize;
use std::time::Instant;
use std::{
    env,
    fs::File,
    io::{self, Read, Write},
};

const USAGE: &str =
    "loom-sql QUERY.sql|- [--input FILE] [--emit PLAN.substrait] [--explain] [--verify-only] [--backend auto|interp|jit] [--repeat N]\n    [--max-steps N] [--max-groups N] [--max-build-rows N] [--max-sort-rows N] [--max-cells N] [--max-bytes N]";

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
    let mut backend = Backend::Auto;
    let mut repeat = 1_usize;
    let mut limits = Limits::default();
    while let Some(flag) = args.next() {
        match flag.as_str() {
            "--input" if input.is_none() => {
                input = Some(args.next().context("missing input path")?)
            }
            "--emit" if emit.is_none() => emit = Some(args.next().context("missing plan path")?),
            "--jit" => backend = Backend::Jit,
            "--backend" => {
                backend = match args.next().as_deref() {
                    Some("auto") => Backend::Auto,
                    Some("interp" | "interpreter") => Backend::Interpreter,
                    Some("jit") => Backend::Jit,
                    _ => bail!("expected auto, interp or jit"),
                }
            }
            "--repeat" => {
                repeat = args.next().context("missing repeat")?.parse()?;
                ensure!((1..=1000).contains(&repeat), "expected 1..1000 runs");
            }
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
    let read_start = Instant::now();
    let sql = String::from_utf8(read(&path, MAX_SQL)?)?;
    let data = input.as_deref().map(|p| read(p, MAX_INPUT)).transpose()?;
    let read_time = read_start.elapsed();
    let start = Instant::now();
    let q = compile(&sql, data.as_deref())?;
    let compile_time = start.elapsed();
    if explain || verify_only {
        eprintln!(
            "verified Substrait 0.110.0 ({} bytes), {}",
            q.to_substrait().len(),
            q.explain()?
        );
    }
    let mut result = None;
    if !verify_only {
        let mut times = vec![];
        let mut hits = 0;
        for i in 0..repeat {
            let start = Instant::now();
            let run = q.run(backend, &limits)?;
            times.push(start.elapsed().as_secs_f64() * 1000.0);
            hits += usize::from(run.cache_hit == Some(true));
            if i + 1 == repeat {
                if explain || repeat > 1 {
                    eprintln!(
                        "backend={:?} read_ms={:.3} plan_verify_ms={:.3} first_ms={:.3} runs={repeat} cache_hits={hits}",
                        run.backend, read_time.as_secs_f64()*1000.0, compile_time.as_secs_f64()*1000.0,times[0]
                    );
                    if repeat > 1 {
                        let warm = &mut times[1..];
                        warm.sort_by(f64::total_cmp);
                        eprintln!(
                            "warm_median_ms={:.3}",
                            (warm[(warm.len() - 1) / 2] + warm[warm.len() / 2]) / 2.0
                        );
                    }
                }
                result = Some(run.rows);
            }
        }
    }
    if let Some(file) = emit {
        File::create_new(&file)
            .with_context(|| format!("creating {file}"))?
            .write_all(&q.to_substrait())?;
    }
    if let Some(rows) = result {
        #[derive(Serialize)]
        struct Output<'a> {
            columns: &'a [String],
            rows: Vec<Vec<loom_sql::Cell>>,
        }
        let mut stdout = io::stdout().lock();
        serde_json::to_writer(
            &mut stdout,
            &Output {
                columns: q.columns()?,
                rows,
            },
        )?;
        writeln!(stdout)?;
    }
    Ok(())
}
