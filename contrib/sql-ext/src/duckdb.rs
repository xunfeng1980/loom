//! Opt-in host adapter for portable plans. Send only a generated read-only
//! query with bounded integer values to the host's DuckDB CLI. No file names,
//! source SQL, extension loading, or catalog grants cross this boundary.
use crate::{runtime::decode, value::argument, Backend, Cell, Execution, Limits, Query};
use anyhow::{bail, ensure, Context, Result};
use loom_substrait_scan::duckdb;
use std::{
    io::Write,
    process::{Command, Stdio},
};
use substrait_prost::{
    expression::{literal::LiteralType as L, RexType as X},
    r#type::Kind,
    read_rel::ReadType,
    rel::RelType as R,
    Expression, Rel,
};

const UNSUPPORTED: &str = "unsupported DuckDB portable profile";

// A single global aggregate is independent of input order and has exactly
// one output row. Admit only total predicates and field projections so that
// optimizer rewrites cannot hide a checked overflow or change NULL handling.
fn field(e: &Expression) -> bool {
    matches!(e.rex_type, Some(X::Selection(_)))
}
fn literal(e: &Expression) -> bool {
    let Some(X::Literal(l)) = &e.rex_type else {
        return false;
    };
    match &l.literal_type {
        Some(L::I32(_)) => true,
        Some(L::Null(t)) => matches!(t.kind, Some(Kind::I32(_))),
        _ => false,
    }
}
fn source<'a>(q: &'a Query<'_>) -> Result<&'a Rel> {
    let root = q.checked.root();
    // Avoid shell metacommands, multi-line SQL and ambiguous JSON keys.
    ensure!(
        root.names
            .iter()
            .all(|name| name.len() <= 64
                && name.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_')),
        UNSUPPORTED
    );
    let input = root.input.as_ref().context(UNSUPPORTED)?;
    if q.decoder.is_some() && matches!(input.rel_type, Some(R::Read(_))) {
        // The portable profile rejects Read filters, projections and mappings.
        return Ok(input);
    }
    let Some(R::Aggregate(a)) = &input.rel_type else {
        bail!(UNSUPPORTED)
    };
    ensure!(
        a.grouping_expressions.is_empty() && !a.measures.is_empty(),
        UNSUPPORTED
    );
    for m in &a.measures {
        let f = m.measure.as_ref().context(UNSUPPORTED)?;
        let x = f.arguments.first().map(argument).transpose()?;
        match (q.signature(f.function_reference)?, x) {
            ("count:", None) => (),
            ("count:any" | "sum:i32" | "min:i32" | "max:i32", Some(e)) if field(e) => (),
            ("avg:fp64", Some(e)) if matches!(&e.rex_type,Some(X::Cast(c)) if c.input.as_deref().is_some_and(field)) =>
                {}
            _ => bail!(UNSUPPORTED),
        }
    }
    let mut rel = a.input.as_deref().context(UNSUPPORTED)?;
    loop {
        rel = match &rel.rel_type {
            Some(R::Project(p)) if p.expressions.iter().all(field) => p.input.as_deref(),
            Some(R::Filter(f)) => {
                let Some(X::ScalarFunction(c)) =
                    f.condition.as_deref().and_then(|v| v.rex_type.as_ref())
                else {
                    bail!(UNSUPPORTED)
                };
                ensure!(
                    matches!(
                        q.op(c.function_reference)?,
                        "gt" | "gte"
                            | "lt"
                            | "lte"
                            | "equal"
                            | "not_equal"
                            | "is_null"
                            | "is_not_null"
                    ),
                    UNSUPPORTED
                );
                for a in &c.arguments {
                    let x = argument(a)?;
                    ensure!(field(x) || literal(x), UNSUPPORTED);
                }
                f.input.as_deref()
            }
            Some(R::Read(_)) => return Ok(rel),
            _ => bail!(UNSUPPORTED),
        }
        .context(UNSUPPORTED)?;
    }
}

fn lower(q: &Query, limits: &Limits) -> Result<(String, usize)> {
    let rel = source(q)?;
    let Some(R::Read(read)) = &rel.rel_type else {
        bail!(UNSUPPORTED)
    };
    let width = q.columns()?.len();
    limits.check_output(1, width, 0)?;
    match &read.read_type {
        Some(ReadType::ExtensionTable(_)) if q.decoder.is_some() => {
            let p = q.program(rel)?;
            let rows = usize::try_from(p.rows)?;
            ensure!(rows <= limits.max_steps, "step budget exceeded");
            ensure!(
                rows <= duckdb::MAX_BUFFER_ROWS,
                "DuckDB decoded input row limit exceeded"
            );
            let direct = matches!(
                q.checked
                    .root()
                    .input
                    .as_ref()
                    .and_then(|r| r.rel_type.as_ref()),
                Some(R::Read(_))
            );
            let count = if direct { rows } else { 1 };
            limits.check_output(count, width, rows * std::mem::size_of::<i32>())?;
            let mut words = Vec::with_capacity(rows);
            decode(&p, q.input.context("missing input")?, &mut |row| {
                let [Cell::Int(v)] = row else {
                    bail!(UNSUPPORTED)
                };
                words.push(i32::try_from(*v)?);
                Ok(())
            })?;
            let sql = if direct {
                // Preserve input order explicitly, even for duplicate values.
                // source() accepts only simple ASCII column names.
                let [name] = q.columns()? else {
                    bail!(UNSUPPORTED)
                };
                let values = words
                    .iter()
                    .enumerate()
                    .map(|(i, word)| format!("({i},CAST({word} AS INTEGER))"))
                    .collect::<Vec<_>>()
                    .join(",");
                format!(r#"SELECT v AS "{name}" FROM (VALUES {values}) src(pos,v) ORDER BY pos"#)
            } else {
                duckdb::bind_decoded(&q.checked, &words).map_err(anyhow::Error::msg)?
            };
            Ok((sql, count))
        }
        Some(ReadType::VirtualTable(v)) => {
            ensure!(
                v.expressions.len() <= limits.max_steps,
                "step budget exceeded"
            );
            ensure!(
                v.expressions.len() <= duckdb::MAX_BUFFER_ROWS
                    && v.expressions.iter().all(|r| r.fields.iter().all(literal)),
                UNSUPPORTED
            );
            Ok((q.checked.bind(&[], None).map_err(anyhow::Error::msg)?, 1))
        }
        _ => bail!(UNSUPPORTED),
    }
}

pub(super) fn run(q: &Query, limits: &Limits) -> Result<Execution> {
    if matches!(q.decoder, Some(crate::distribution::Decoder::Record(_))) {
        bail!(UNSUPPORTED)
    }
    let (sql, expected) = lower(q, limits)?;
    // Only the host selects the executable. A plan cannot opt into this backend.
    let bin = std::env::var_os("DUCKDB_CLI").unwrap_or_else(|| "duckdb".into());
    let mut child = Command::new(bin)
        .args(["-no-init", "-safe", "-batch", "-bail", "-json", ":memory:"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("start DuckDB (set DUCKDB_CLI to a trusted executable)")?;
    let written = writeln!(
        child.stdin.take().context("missing DuckDB stdin")?,
        "{sql};"
    );
    let output = child.wait_with_output()?;
    ensure!(
        output.status.success(),
        "DuckDB rejected the verified query"
    );
    written?;
    let records: Vec<serde_json::Map<String, serde_json::Value>> =
        serde_json::from_slice(&output.stdout)?;
    ensure!(records.len() == expected, "unexpected DuckDB row count");
    let types = q.checked.output_types();
    let mut rows = Vec::with_capacity(expected);
    for record in records {
        ensure!(
            record.len() == types.len() && types.len() == q.columns()?.len(),
            "DuckDB schema mismatch"
        );
        let mut row = Vec::new();
        for (name, ty) in q.columns()?.iter().zip(types) {
            let value = record.get(name).context("missing DuckDB column")?;
            let cell = match &ty.kind {
                _ if value.is_null() => Cell::Null, // the common result gate checks nullability
                Some(Kind::I32(_)) => {
                    Cell::Int(i32::try_from(value.as_i64().context("expected INTEGER")?)?.into())
                }
                Some(Kind::I64(_)) => Cell::Int(value.as_i64().context("expected BIGINT")?),
                Some(Kind::Fp64(_)) => Cell::double(value.as_f64().context("expected DOUBLE")?)?,
                _ => bail!(UNSUPPORTED),
            };
            row.push(cell);
        }
        rows.push(row);
    }
    Ok(Execution {
        rows,
        backend: Backend::DuckDb,
        cache_hit: None,
    })
}
