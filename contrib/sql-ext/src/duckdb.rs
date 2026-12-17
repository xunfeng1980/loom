//! Opt-in host adapter for portable plans. Send only a generated read-only
//! query with bounded integer values to the host's DuckDB CLI. No file names,
//! source SQL, extension loading, or catalog grants cross this boundary.
use crate::{
    distribution::Decoder, runtime::decode, value::argument, Backend, Cell, Execution, Limits,
    Query,
};
use anyhow::{bail, ensure, Context, Result};
use loom_substrait_scan::duckdb;
use std::{
    io::Write,
    process::{Command, Stdio},
};
use substrait_prost::{
    expression::{literal::LiteralType as L, RexType as X},
    r#type::Kind,
    read_rel::{ReadType, VirtualTable},
    rel::RelType as R,
    Expression, Rel,
};

#[derive(Debug)]
pub(crate) struct Unsupported;

impl std::fmt::Display for Unsupported {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("unsupported DuckDB portable profile")
    }
}

impl std::error::Error for Unsupported {}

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
fn values(v: &VirtualTable) -> Result<usize> {
    ensure!(
        v.expressions.len() <= duckdb::MAX_BUFFER_ROWS
            && v.expressions.iter().all(|r| r.fields.iter().all(literal)),
        Unsupported
    );
    Ok(v.expressions.len())
}

enum Source<'a> {
    Decoded {
        rel: &'a Rel,
        direct: Option<&'a str>,
    },
    Values(usize),
}

fn source<'a>(q: &'a Query<'_>) -> Result<Source<'a>> {
    if matches!(q.decoder, Some(Decoder::Record(_))) {
        bail!(Unsupported)
    }
    let root = q.checked.root();
    // Avoid shell metacommands, multi-line SQL and ambiguous JSON keys.
    ensure!(
        root.names
            .iter()
            .all(|name| name.len() <= 64
                && name.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_')),
        Unsupported
    );
    let input = root.input.as_ref().context(Unsupported)?;
    if let Some(R::Read(r)) = &input.rel_type {
        // The portable profile rejects Read filters, projections and mappings.
        ensure!(
            q.decoder.is_some() && matches!(r.read_type, Some(ReadType::ExtensionTable(_))),
            Unsupported
        );
        let [name] = q.columns()? else {
            bail!(Unsupported)
        };
        return Ok(Source::Decoded {
            rel: input,
            direct: Some(name),
        });
    }
    let Some(R::Aggregate(a)) = &input.rel_type else {
        bail!(Unsupported)
    };
    ensure!(
        a.grouping_expressions.is_empty() && !a.measures.is_empty(),
        Unsupported
    );
    for m in &a.measures {
        let f = m.measure.as_ref().context(Unsupported)?;
        let x = f.arguments.first().map(argument).transpose()?;
        match (q.signature(f.function_reference)?, x) {
            ("count:", None) => (),
            ("count:any" | "sum:i32" | "min:i32" | "max:i32", Some(e)) if field(e) => (),
            ("avg:fp64", Some(e)) if matches!(&e.rex_type,Some(X::Cast(c)) if c.input.as_deref().is_some_and(field)) =>
                {}
            _ => bail!(Unsupported),
        }
    }
    let mut rel = a.input.as_deref().context(Unsupported)?;
    loop {
        rel = match &rel.rel_type {
            Some(R::Project(p)) if p.expressions.iter().all(field) => p.input.as_deref(),
            Some(R::Filter(f)) => {
                let Some(X::ScalarFunction(c)) =
                    f.condition.as_deref().and_then(|v| v.rex_type.as_ref())
                else {
                    bail!(Unsupported)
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
                    Unsupported
                );
                for a in &c.arguments {
                    let x = argument(a)?;
                    ensure!(field(x) || literal(x), Unsupported);
                }
                f.input.as_deref()
            }
            Some(R::Read(r)) => {
                return match &r.read_type {
                    Some(ReadType::ExtensionTable(_)) if q.decoder.is_some() => {
                        Ok(Source::Decoded { rel, direct: None })
                    }
                    Some(ReadType::VirtualTable(v)) => Ok(Source::Values(values(v)?)),
                    _ => bail!(Unsupported),
                }
            }
            _ => bail!(Unsupported),
        }
        .context(Unsupported)?;
    }
}

/// Check only the verified plan. Binding, row budgets and the host CLI
/// remain per-execution decisions.
pub(crate) fn preflight(q: &Query) -> Result<()> {
    source(q).map(drop)
}

fn lower(q: &Query, limits: &Limits) -> Result<(String, usize)> {
    let source = source(q)?;
    let width = q.columns()?.len();
    limits.check_output(1, width, 0)?;
    match source {
        Source::Decoded { rel, direct } => {
            let p = q.program(rel)?;
            let rows = usize::try_from(p.rows)?;
            ensure!(rows <= limits.max_steps, "step budget exceeded");
            ensure!(
                rows <= duckdb::MAX_BUFFER_ROWS,
                "DuckDB decoded input row limit exceeded"
            );
            let count = if direct.is_some() { rows } else { 1 };
            limits.check_output(count, width, rows * std::mem::size_of::<i32>())?;
            let mut words = Vec::with_capacity(rows);
            decode(&p, q.input.context("missing input")?, &mut |row| {
                let [Cell::Int(v)] = row else {
                    bail!(Unsupported)
                };
                words.push(i32::try_from(*v)?);
                Ok(())
            })?;
            let sql = if let Some(name) = direct {
                // Preserve input order explicitly, even for duplicate values.
                // source() accepts only simple ASCII column names.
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
        Source::Values(rows) => {
            ensure!(rows <= limits.max_steps, "step budget exceeded");
            Ok((q.checked.bind(&[], None).map_err(anyhow::Error::msg)?, 1))
        }
    }
}

pub(super) fn run(q: &Query, limits: &Limits) -> Result<Execution> {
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
                _ => bail!(Unsupported),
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fixed_row_limit_is_known_before_binding() {
        let mut table = VirtualTable {
            expressions: vec![Default::default(); duckdb::MAX_BUFFER_ROWS],
        };
        assert_eq!(values(&table).unwrap(), duckdb::MAX_BUFFER_ROWS);
        table.expressions.push(Default::default());
        assert!(values(&table).unwrap_err().is::<Unsupported>());
    }

    #[cfg(feature = "frontend")]
    #[test]
    fn aggregate_shape_alone_does_not_prove_leaf_support() -> Result<()> {
        for literal in ["2147483648", "1.5", "TRUE", "'x'"] {
            let sql = format!("SELECT count(*) FROM (VALUES ({literal})) AS t(x)");
            let q = crate::compile(&sql, None)?;
            assert!(preflight(&q).unwrap_err().is::<Unsupported>());
            assert!(lower(&q, &Limits::default())
                .unwrap_err()
                .is::<Unsupported>());
        }
        Ok(())
    }
}
