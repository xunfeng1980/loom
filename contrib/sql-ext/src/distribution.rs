//! Portable, revalidated Substrait programs. A program can request a byte
//! buffer. It cannot choose a file name or open a data source.
mod profile;

use crate::{Cell, Limits, Query};
use anyhow::{ensure, Context, Result};
use prost::Message;
use std::{
    fs::File,
    io::{Read, Write},
};
use substrait_prost::Plan;

const PRODUCER: &str = "loom-program/1";
pub const MAX_PROGRAM: usize = 64 * 1024;
pub const USAGE: &str = "loom run PROGRAM.substrait [--input FILE]";

#[cfg(feature = "frontend")]
pub fn compile(sql: &str) -> Result<Vec<u8>> {
    let mut plan = crate::frontend::build(sql, crate::decode::Input::Deferred)?;
    plan.version.as_mut().context("missing version")?.producer = PRODUCER.into();
    let bytes = plan.encode_to_vec();
    Program::load(&bytes)?;
    Ok(bytes)
}

/// Only this module constructs programs. A loaded plan has no access to
/// the JIT or to host operations from the developer CLI.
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
        let plan = Plan::decode(bytes).context("invalid Substrait program")?;
        ensure!(plan.encode_to_vec() == bytes, "noncanonical program");
        let query = Query {
            plan: plan.into(),
            decoder: None,
            input: None,
        };
        let decoder = profile::check(&query)?;
        let checked = loom_substrait_scan::validate_plan(bytes, 0).map_err(anyhow::Error::msg)?;
        ensure!(!checked.has_opaque_extensions(), "unverified extension");
        // The profile permits at most one anonymous byte buffer. The
        // actual grant and exact input layout are checked on each run.
        checked
            .authorize(&[], decoder.as_ref().map(|_| "source_bytes"))
            .map_err(anyhow::Error::msg)?;
        Ok(Self { query, decoder })
    }
    pub fn columns(&self) -> Result<&[String]> {
        self.query.columns()
    }
    pub fn run(&self, input: Option<&[u8]>, limits: &Limits) -> Result<Vec<Vec<Cell>>> {
        self.check_input(input.is_some())?;
        Query {
            plan: self.query.plan.clone(),
            decoder: self.decoder.as_ref(),
            input,
        }
        .interpret(limits)
    }
    fn check_input(&self, supplied: bool) -> Result<()> {
        ensure!(
            supplied || self.decoder.is_none(),
            "program requires --input"
        );
        ensure!(!supplied || self.decoder.is_some(), "unused --input");
        Ok(())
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
    let input = match args.next().as_deref() {
        None => None,
        Some("--input") => Some(args.next().context(USAGE)?),
        _ => anyhow::bail!(USAGE),
    };
    ensure!(args.next().is_none(), USAGE);
    let program = Program::load(&read(&path, MAX_PROGRAM)?)?;
    program.check_input(input.is_some())?;
    let bytes = input
        .zip(program.decoder.as_ref())
        .map(|(name, decoder)| read(&name, decoder.max_bytes()))
        .transpose()?;
    let rows = program.run(bytes.as_deref(), &Limits::default())?;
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
