//! Test-only reference for checked L2S1 plans. Send only a generated read-only
//! query with bounded integer values to the host's DuckDB CLI. No file names,
//! source SQL, extension loading, or catalog grants cross this boundary.
use anyhow::{bail, ensure, Context, Result};
use loom_duckdb_plan as duckdb;
use loom_jit::{Cell, Limits};
use loom_substrait_scan::{
    program::{self, Op},
    ValidatedPlan,
};
#[path = "decoder.rs"]
mod decoder;
use substrait_prost::{
    extensions::simple_extension_declaration::MappingType, function_argument::ArgType,
    FunctionArgument,
};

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

// Resolve only declarations from the checked plan, independently of LLVM.
struct Query<'a> {
    checked: ValidatedPlan,
    input: Option<&'a [u8]>,
}

type Sink<'a> = dyn FnMut(&[Cell]) -> Result<()> + 'a;

fn argument(a: &FunctionArgument) -> Result<&Expression> {
    let Some(ArgType::Value(x)) = &a.arg_type else {
        bail!("expected value argument")
    };
    Ok(x)
}

impl Query<'_> {
    fn columns(&self) -> &[String] {
        &self.checked.root().names
    }

    fn program(&self, rel: &Rel) -> Result<program::Program> {
        let decoder = decoder::read(self.checked.plan(), rel)?;
        decoder
            .bind(self.input.context("missing input")?)
            .map_err(anyhow::Error::msg)
    }

    fn signature(&self, anchor: u32) -> Result<&str> {
        let Some(MappingType::ExtensionFunction(f)) = self
            .checked
            .plan()
            .extensions
            .get(anchor as usize)
            .and_then(|d| d.mapping_type.as_ref())
        else {
            bail!("unknown function")
        };
        ensure!(f.function_anchor == anchor, "unknown anchor");
        Ok(&f.name)
    }
    fn op(&self, anchor: u32) -> Result<&str> {
        Ok(self
            .signature(anchor)?
            .split_once(':')
            .context("invalid function")?
            .0)
    }
}

fn decode(p: &program::Program, mut input: &[u8], emit: &mut Sink<'_>) -> Result<()> {
    let mut prev = 0;
    let mut stack = Vec::with_capacity(program::MAX_OPS);
    for i in 0..p.rows {
        stack.clear();
        prev = decode_value(
            if i == 0 { &p.first } else { &p.next },
            &mut input,
            prev,
            &mut stack,
        )?;
        emit(&[Cell::Int(i64::from(prev))])?;
    }
    ensure!(input.is_empty(), "trailing input bytes");
    Ok(())
}

fn decode_value(ops: &[Op], input: &mut &[u8], prev: i32, stack: &mut Vec<i32>) -> Result<i32> {
    for op in ops {
        let value = match op {
            Op::Previous => prev,
            Op::ReadI32Le => {
                i32::from_le_bytes(input.split_off(..4).context("truncated seed")?.try_into()?)
            }
            Op::ReadU8 => i32::from(*input.split_off_first().context("missing byte")?),
            Op::ReadI16Le => i32::from(i16::from_le_bytes(
                input.split_off(..2).context("truncated word")?.try_into()?,
            )),
            Op::ReadI8 => i32::from(*input.split_off_first().context("missing byte")? as i8),
            Op::Add | Op::Sub | Op::Xor => {
                let rhs = stack.pop().context("missing right operand")?;
                let lhs: i32 = stack.pop().context("missing left operand")?;
                if *op == Op::Add {
                    lhs.checked_add(rhs)
                } else if *op == Op::Sub {
                    lhs.checked_sub(rhs)
                } else {
                    Some(lhs ^ rhs)
                }
                .context("decoder INTEGER overflow")?
            }
            _ => bail!("unsupported decoder instruction"),
        };
        stack.push(value);
    }
    stack.pop().context("missing decoded value")
}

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
            q.input.is_some() && matches!(r.read_type, Some(ReadType::ExtensionTable(_))),
            Unsupported
        );
        let [name] = q.columns() else {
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
                    Some(ReadType::ExtensionTable(_)) if q.input.is_some() => {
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

fn lower(q: &Query, limits: &Limits) -> Result<(String, usize)> {
    let source = source(q)?;
    let width = q.columns().len();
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
            Ok((
                duckdb::bind(&q.checked, &[], None).map_err(anyhow::Error::msg)?,
                1,
            ))
        }
    }
}

pub(super) fn run(sql: &str, input: Option<&[u8]>, limits: &Limits) -> Result<Vec<Vec<Cell>>> {
    let bytes = loom_sql::distribution::compile(sql)?;
    let checked = loom_substrait_scan::validate_plan(&bytes, 0).map_err(anyhow::Error::msg)?;
    ensure!(!checked.has_opaque_extensions(), "unverified extension");
    checked
        .authorize_buffer(input.is_some())
        .map_err(anyhow::Error::msg)?;
    let q = &Query { checked, input };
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
            record.len() == types.len() && types.len() == q.columns().len(),
            "DuckDB schema mismatch"
        );
        let mut row = Vec::new();
        for (name, ty) in q.columns().iter().zip(types) {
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
            ensure!(cell.matches(ty), "DuckDB value outside verified schema");
            row.push(cell);
        }
        rows.push(row);
    }
    Ok(rows)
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
}
