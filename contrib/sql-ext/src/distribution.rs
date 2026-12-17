//! Portable, revalidated Substrait programs. A program can request a byte
//! buffer. It cannot choose a file name or open a data source.
mod profile;

use crate::{Backend, Cell, Execution, Limits, Query};
use anyhow::{ensure, Context, Result};
use prost::Message;
use std::{
    fs::File,
    io::{Read, Write},
};

const PRODUCER: &str = "loom-program/1";
pub const MAX_PROGRAM: usize = 64 * 1024;
pub const USAGE: &str = "loom run PROGRAM.substrait [--input FILE] [--backend interp|jit|duckdb] [--max-steps N] [--max-cells N] [--max-bytes N]";

#[cfg(feature = "frontend")]
pub fn compile(sql: &str) -> Result<Vec<u8>> {
    let mut plan = crate::frontend::build(sql, crate::decode::Input::Deferred)?;
    plan.version.as_mut().context("missing version")?.producer = PRODUCER.into();
    let bytes = plan.encode_to_vec();
    Program::load(&bytes)?;
    Ok(bytes)
}

/// The caller chooses the backend and grants a fresh buffer on every run.
/// Plans cannot request a backend, a larger budget or a host operation.
pub struct Program {
    query: Query<'static>,
    decoder: Option<loom_substrait_scan::program::Input>,
}

impl Program {
    pub fn load(bytes: &[u8]) -> Result<Self> {
        ensure!(
            !bytes.is_empty() && bytes.len() <= MAX_PROGRAM,
            "invalid program size"
        );
        let checked = loom_substrait_scan::validate_plan(bytes, 0)
            .map_err(anyhow::Error::msg)
            .context("invalid Substrait program")?;
        ensure!(
            checked.plan().encode_to_vec() == bytes,
            "noncanonical program"
        );
        ensure!(!checked.has_opaque_extensions(), "unverified extension");
        let query = Query {
            checked: checked.into(),
            decoder: None,
            input: None,
        };
        let decoder = profile::check(&query)?;
        Ok(Self { query, decoder })
    }
    pub fn columns(&self) -> Result<&[String]> {
        self.query.columns()
    }
    pub fn run(&self, input: Option<&[u8]>, limits: &Limits) -> Result<Vec<Vec<Cell>>> {
        Ok(self
            .run_with_backend(input, Backend::Interpreter, limits)?
            .rows)
    }

    pub fn run_with_backend(
        &self,
        input: Option<&[u8]>,
        backend: Backend,
        limits: &Limits,
    ) -> Result<Execution> {
        Query {
            checked: self.query.checked.clone(),
            decoder: self.decoder.as_ref(),
            input,
        }
        .run(backend, limits)
    }
    fn check_input(&self, supplied: bool) -> Result<()> {
        self.query
            .checked
            .authorize_buffer(supplied)
            .map_err(anyhow::Error::msg)
    }
}

fn read(path: &str, max: usize) -> Result<Vec<u8>> {
    let file = File::open(path).with_context(|| format!("open {path}"))?;
    let metadata = file.metadata()?;
    ensure!(metadata.is_file(), "expected regular file");
    ensure!(metadata.len() <= max as u64, "file exceeds byte budget");
    let mut bytes = Vec::new();
    file.take(max as u64 + 1).read_to_end(&mut bytes)?;
    ensure!(bytes.len() <= max, "file exceeds byte budget");
    Ok(bytes)
}

#[cfg(feature = "frontend")]
pub fn compile_cli(mut args: impl Iterator<Item = String>) -> Result<()> {
    const HELP: &str = "loom compile QUERY.sql -o PROGRAM.substrait";
    let path = args.next().context(HELP)?;
    if matches!(path.as_str(), "-h" | "--help") {
        println!("{HELP}");
        return Ok(());
    }
    ensure!(
        matches!(args.next().as_deref(), Some("-o" | "--output")),
        HELP
    );
    let output = args.next().context(HELP)?;
    ensure!(args.next().is_none(), HELP);
    let sql = read(&path, crate::MAX_SQL)?;
    let bytes = compile(std::str::from_utf8(&sql)?)?;
    File::create_new(&output)
        .with_context(|| format!("create {output}"))?
        .write_all(&bytes)?;
    Ok(())
}

pub fn run_cli(mut args: impl Iterator<Item = String>) -> Result<()> {
    let path = args.next().context(USAGE)?;
    if matches!(path.as_str(), "-h" | "--help") {
        println!("{USAGE}");
        return Ok(());
    }
    let (mut backend, mut input) = (Backend::Interpreter, None);
    let mut limits = Limits::default();
    let mut seen = std::collections::HashSet::new();
    while let Some(flag) = args.next() {
        ensure!(seen.insert(flag.clone()), "duplicate option {flag}");
        let value = args.next().context(USAGE)?;
        match flag.as_str() {
            "--input" => input = Some(value),
            "--backend" => {
                backend = match value.as_str() {
                    "interp" | "interpreter" => Backend::Interpreter,
                    "jit" => Backend::Jit,
                    "duckdb" => Backend::DuckDb,
                    _ => anyhow::bail!(USAGE),
                }
            }
            "--max-steps" => limits.max_steps = value.parse()?,
            "--max-cells" => limits.max_cells = value.parse()?,
            "--max-bytes" => limits.max_bytes = value.parse()?,
            _ => anyhow::bail!(USAGE),
        }
    }
    ensure!(
        backend != Backend::Jit || cfg!(feature = "jit"),
        "LLVM JIT not enabled"
    );
    ensure!(
        backend != Backend::DuckDb || cfg!(feature = "duckdb"),
        "DuckDB adapter not enabled"
    );
    let program = Program::load(&read(&path, MAX_PROGRAM)?)?;
    program.check_input(input.is_some())?;
    let bytes = input
        .zip(program.decoder.as_ref())
        .map(|(name, decoder)| read(&name, decoder.max_bytes()))
        .transpose()?;
    let rows = program
        .run_with_backend(bytes.as_deref(), backend, &limits)?
        .rows;
    #[derive(serde::Serialize)]
    struct Output<'a> {
        columns: &'a [String],
        rows: Vec<Vec<Cell>>,
    }
    let mut stdout = std::io::stdout().lock();
    serde_json::to_writer(
        &mut stdout,
        &Output {
            columns: program.columns()?,
            rows,
        },
    )?;
    writeln!(stdout)?;
    Ok(())
}
