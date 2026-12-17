//! In-process vector path for a closed aggregate profile. All column names,
//! functions and operators are generated here. No source SQL or path crosses
//! into DuckDB. The host separately selects the trusted C API library.
mod bridge;

use crate::{
    distribution::Decoder,
    value::{argument, index},
    Backend, Execution, Limits, Query,
};
use anyhow::{bail, ensure, Context, Result};
pub(crate) use bridge::Vector;
use loom_substrait_scan::{program::Op, record::FixedLayout};
use substrait_prost::{
    expression::{literal::LiteralType as L, RexType as X},
    r#type::Kind,
    read_rel::ReadType,
    rel::RelType as R,
    rel_common::EmitKind,
    Expression, Rel,
};

#[derive(Debug)]
pub(crate) struct Unsupported;
impl std::fmt::Display for Unsupported {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(
            "DuckDB native requires a fixed integer stream and a supported global aggregate",
        )
    }
}
impl std::error::Error for Unsupported {}

enum Input {
    Words(Op),
    Records(FixedLayout),
}

pub(crate) struct Plan {
    input: Input,
    sql: String,
    wide: Vec<bool>,
    // Physical field index and optional destination in the DuckDB chunk.
    // A checked field can require validation even if SQL never refers to it.
    #[cfg(not(feature = "jit"))]
    reads: Vec<(usize, Option<usize>)>,
    #[cfg(feature = "jit")]
    kernel: Option<crate::jit::VectorKernel>,
    output_float: Vec<bool>,
}

struct Columns {
    wide: Vec<bool>,
    used: Vec<usize>,
    predicates: Vec<String>,
}

impl Columns {
    fn bind(&mut self, physical: usize) -> String {
        let position = self
            .used
            .iter()
            .position(|i| *i == physical)
            .unwrap_or_else(|| {
                self.used.push(physical);
                self.used.len() - 1
            });
        format!("c{position}")
    }

    fn operand(&mut self, x: &Expression, fields: &[usize]) -> Result<String> {
        match &x.rex_type {
            Some(X::Selection(_)) => Ok(self.bind(field(x, fields)?)),
            Some(X::Literal(l)) => match l.literal_type {
                Some(L::I32(i)) => Ok(format!("({i})")),
                Some(L::I64(i)) => Ok(format!("({i})")),
                _ => Err(Unsupported.into()),
            },
            Some(X::Cast(c))
                if matches!(
                    c.r#type.as_ref().and_then(|t| t.kind.as_ref()),
                    Some(Kind::I64(_))
                ) =>
            {
                self.operand(c.input.as_deref().context(Unsupported)?, fields)
            }
            _ => Err(Unsupported.into()),
        }
    }

    // The portable validator already checked function signatures and project
    // mappings. Restrict the native path to total expressions so predicate
    // reordering cannot change failure semantics.
    fn pipeline(&mut self, q: &Query, rel: &Rel) -> Result<Vec<usize>> {
        match &rel.rel_type {
            Some(R::Read(r)) if matches!(r.read_type, Some(ReadType::ExtensionTable(_))) => {
                Ok((0..self.wide.len()).collect())
            }
            Some(R::Project(p)) => {
                let fields = self.pipeline(q, p.input.as_deref().context(Unsupported)?)?;
                p.expressions.iter().map(|e| field(e, &fields)).collect()
            }
            Some(R::Filter(f)) => {
                let fields = self.pipeline(q, f.input.as_deref().context(Unsupported)?)?;
                let Some(X::ScalarFunction(fun)) =
                    f.condition.as_deref().and_then(|e| e.rex_type.as_ref())
                else {
                    bail!(Unsupported);
                };
                let op = match q.op(fun.function_reference)? {
                    "gt" => ">",
                    "gte" => ">=",
                    "lt" => "<",
                    "lte" => "<=",
                    "equal" => "=",
                    "not_equal" => "<>",
                    _ => bail!(Unsupported),
                };
                let [a, b] = fun.arguments.as_slice() else {
                    bail!(Unsupported);
                };
                let a = self.operand(argument(a)?, &fields)?;
                let b = self.operand(argument(b)?, &fields)?;
                self.predicates.push(format!("({a} {op} {b})"));
                Ok(fields)
            }
            _ => Err(Unsupported.into()),
        }
    }
}

fn field(x: &Expression, fields: &[usize]) -> Result<usize> {
    ensure!(matches!(x.rex_type, Some(X::Selection(_))), Unsupported);
    fields.get(index(x)?).copied().context(Unsupported)
}

pub(crate) fn preflight(q: &Query) -> Result<Plan> {
    let (input, wide) = match q.decoder {
        Some(Decoder::Record(d)) => {
            let layout = d.fixed_layout().context(Unsupported)?;
            let mut wide = Vec::new();
            for f in &layout.fields {
                if let Some(column) = f.output {
                    ensure!(column == wide.len(), "unexpected fixed column order");
                    wide.push(f.wide);
                }
            }
            ensure!(
                wide.len() == d.columns().len() && !wide.is_empty(),
                Unsupported
            );
            (Input::Records(layout), wide)
        }
        Some(Decoder::Fold(d)) => {
            let (first, next) = d.instructions();
            let [op @ (Op::ReadI8 | Op::ReadU8 | Op::ReadI16Le | Op::ReadI32Le)] = first else {
                bail!(Unsupported);
            };
            ensure!(first == next, Unsupported);
            (Input::Words(*op), vec![false])
        }
        None => bail!(Unsupported),
    };
    let Some(R::Aggregate(a)) = q
        .checked
        .root()
        .input
        .as_ref()
        .and_then(|r| r.rel_type.as_ref())
    else {
        bail!(Unsupported);
    };
    ensure!(
        a.grouping_expressions.is_empty() && !a.measures.is_empty(),
        Unsupported
    );
    let mut cols = Columns {
        wide,
        used: vec![],
        predicates: vec![],
    };
    let fields = cols.pipeline(q, a.input.as_deref().context(Unsupported)?)?;
    let mut measures = Vec::new();
    for m in &a.measures {
        let fun = m.measure.as_ref().context(Unsupported)?;
        let arg = fun.arguments.first().map(argument).transpose()?;
        let (expr, float) = match (q.signature(fun.function_reference)?, arg) {
            ("count:", None) => ("COUNT(*)".to_owned(), false),
            ("count:any", Some(e)) => (format!("COUNT({})", cols.bind(field(e, &fields)?)), false),
            ("sum:i32" | "min:i32" | "max:i32" | "min:i64" | "max:i64", Some(e)) => {
                let op = match q.op(fun.function_reference)? {
                    "sum" => "SUM",
                    "min" => "MIN",
                    "max" => "MAX",
                    _ => bail!(Unsupported),
                };
                (
                    format!("CAST({op}({}) AS BIGINT)", cols.bind(field(e, &fields)?)),
                    false,
                )
            }
            ("avg:fp64", Some(e)) => {
                let Some(X::Cast(c)) = &e.rex_type else {
                    bail!(Unsupported);
                };
                let i = field(c.input.as_deref().context(Unsupported)?, &fields)?;
                // At most 2^22 signed i32 values. All partial sums are exact
                // in binary64, independent of vector aggregation order.
                ensure!(!cols.wide[i], Unsupported);
                (format!("AVG(CAST({} AS DOUBLE))", cols.bind(i)), true)
            }
            _ => bail!(Unsupported),
        };
        measures.push((expr, float));
    }
    let Some(EmitKind::Emit(mapping)) = a.common.as_ref().and_then(|c| c.emit_kind.as_ref()) else {
        bail!(Unsupported);
    };
    let (exprs, output_float): (Vec<_>, Vec<_>) = mapping
        .output_mapping
        .iter()
        .map(|&i| measures.get(i as usize).cloned().context(Unsupported))
        .collect::<Result<Vec<_>>>()?
        .into_iter()
        .unzip();
    let mut sql = format!("SELECT {} FROM loom_input()", exprs.join(", "));
    if !cols.predicates.is_empty() {
        sql.push_str(" WHERE ");
        sql.push_str(&cols.predicates.join(" AND "));
    }
    if cols.used.is_empty() {
        cols.bind(0);
    }
    let wide = cols.used.iter().map(|&i| cols.wide[i]).collect();
    #[cfg(feature = "jit")]
    let kernel = match &input {
        Input::Records(layout) => Some(crate::jit::VectorKernel::lower(layout, &cols.used)?),
        Input::Words(_) => None,
    };
    #[cfg(not(feature = "jit"))]
    let mut reads = Vec::new();
    #[cfg(not(feature = "jit"))]
    if let Input::Records(layout) = &input {
        for (i, f) in layout.fields.iter().enumerate() {
            let dest = f
                .output
                .and_then(|col| cols.used.iter().position(|&v| col == v));
            if dest.is_some() || f.min.is_some() || f.max.is_some() || (!f.signed && f.width == 8) {
                reads.push((i, dest));
            }
        }
    }
    Ok(Plan {
        input,
        wide,
        #[cfg(not(feature = "jit"))]
        reads,
        #[cfg(feature = "jit")]
        kernel,
        output_float,
        sql,
    })
}

impl Plan {
    fn fill(&self, bytes: &[u8], start: usize, vectors: &mut [Vector<'_>]) -> Result<()> {
        let n = match vectors.first().context("empty native chunk")? {
            Vector::I32(v) => v.len(),
            Vector::I64(v) => v.len(),
        };
        match &self.input {
            Input::Words(op) => {
                let [Vector::I32(dst)] = vectors else {
                    bail!("unexpected integer vector")
                };
                match op {
                    Op::ReadI8 | Op::ReadU8 => {
                        for (v, &b) in dst.iter_mut().zip(&bytes[start..start + n]) {
                            *v = if *op == Op::ReadI8 {
                                i32::from(b as i8)
                            } else {
                                i32::from(b)
                            };
                        }
                    }
                    Op::ReadI16Le => {
                        for (v, b) in dst.iter_mut().zip(bytes[start * 2..].chunks_exact(2)) {
                            *v = i32::from(i16::from_le_bytes(b.try_into()?));
                        }
                    }
                    Op::ReadI32Le => {
                        for (v, b) in dst.iter_mut().zip(bytes[start * 4..].chunks_exact(4)) {
                            *v = i32::from_le_bytes(b.try_into()?);
                        }
                    }
                    _ => bail!(Unsupported),
                }
            }
            Input::Records(layout) => {
                let block = &bytes[start * layout.stride..(start + n) * layout.stride];
                #[cfg(feature = "jit")]
                self.kernel
                    .as_ref()
                    .context("missing record vector kernel")?
                    .fill(block, start, vectors)?;
                #[cfg(not(feature = "jit"))]
                for &(i, dest) in &self.reads {
                    let f = &layout.fields[i];
                    let rows = block.chunks_exact(layout.stride).enumerate();
                    let read = |(j, row): (usize, &[u8])| {
                        f.read(row).map_err(|e| {
                            anyhow::anyhow!("record {} field {}: {e}", start + j, f.name)
                        })
                    };
                    match dest.map(|col| &mut vectors[col]) {
                        Some(Vector::I32(out)) => {
                            for (v, row) in out.iter_mut().zip(rows) {
                                *v = i32::try_from(read(row)?)?;
                            }
                        }
                        Some(Vector::I64(out)) => {
                            for (v, row) in out.iter_mut().zip(rows) {
                                *v = read(row)?;
                            }
                        }
                        None => {
                            for row in rows {
                                read(row)?;
                            }
                        }
                    }
                }
            }
        }
        Ok(())
    }
}

pub(crate) fn run(q: &Query, limits: &Limits) -> Result<Execution> {
    let plan = q.native.context(Unsupported)?;
    let data = q.input.context("missing input")?;
    let rows = match (&plan.input, q.decoder) {
        (Input::Records(layout), _) => layout
            .rows(data.len(), limits.max_steps)
            .map_err(anyhow::Error::msg)?,
        (Input::Words(_), Some(Decoder::Fold(d))) => {
            d.rows_for_len(data.len()).map_err(anyhow::Error::msg)?
        }
        _ => bail!(Unsupported),
    };
    ensure!(rows <= limits.max_steps, "step budget exceeded");
    limits.check_output(1, plan.output_float.len(), 0)?;
    let vector_bytes = plan
        .wide
        .iter()
        .map(|wide| if *wide { 8 } else { 4 })
        .sum::<usize>();
    let scratch = bridge::vector_size()?
        .checked_mul(vector_bytes)
        .context("chunk byte overflow")?;
    limits.check_output(1, plan.output_float.len(), scratch)?;
    let rows = bridge::execute(
        &plan.sql,
        &plan.wide,
        rows,
        &plan.output_float,
        |start, vectors| plan.fill(data, start, vectors),
    )?;
    Ok(Execution {
        rows,
        backend: Backend::DuckDbNative,
        cache_hit: None,
    })
}
