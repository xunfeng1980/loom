//! An optional single-loop backend. Lower only the validated local profile.
//! The SQL parser never accepts native code, LLVM text or symbol names.
mod emit;
mod engine;
use crate::{
    value::{argument, index},
    Backend, Cell, Execution, Limits, Query,
};
use anyhow::{bail, ensure, Context, Result};
use emit::{Emitter, Slot};
use loom_substrait_scan::program::Op;
use substrait_prost::{r#type::Kind, read_rel::ReadType, rel::RelType as R, Expression, Rel, Type};

const NULL: &str = "-9223372036854775808";
#[derive(Debug)]
pub(crate) struct Unsupported;
impl std::fmt::Display for Unsupported {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(
            "JIT supports INTEGER/BOOLEAN scans, filters, projections and global SUM/COUNT/MIN/MAX/AVG",
        )
    }
}
impl std::error::Error for Unsupported {}

fn boolean(t: &Type) -> Result<bool> {
    match t.kind {
        Some(Kind::Bool(_)) => Ok(true),
        Some(Kind::I32(_)) => Ok(false),
        _ => Err(Unsupported.into()),
    }
}
enum Source<'a> {
    Bytes(&'a [u8]),
    Words(&'a [u8]),
    Values(Vec<i64>),
}
struct Scan<'a> {
    source: Source<'a>,
    rows: usize,
    fields: Vec<Slot>,
}

fn scan<'a>(q: &'a Query, rel: &Rel, e: &mut Emitter, limits: &Limits) -> Result<Scan<'a>> {
    let Some(R::Read(r)) = &rel.rel_type else {
        return Err(Unsupported.into());
    };
    match &r.read_type {
        Some(ReadType::VirtualTable(t)) => {
            let types = &r
                .base_schema
                .as_ref()
                .and_then(|s| s.r#struct.as_ref())
                .context("missing schema")?
                .types;
            let rows = t.expressions.len();
            let n = types.len();
            let mut fields = vec![];
            let base = e.temp(format!("mul i64 %i, {n}"));
            for (i, ty) in types.iter().enumerate() {
                let idx = e.temp(format!("add i64 {base}, {i}"));
                let p = e.temp(format!("getelementptr i64, ptr %data, i64 {idx}"));
                fields.push(Slot {
                    value: e.temp(format!("load i64, ptr {p}, align 8")),
                    boolean: boolean(ty)?,
                });
            }
            ensure!(
                rows * n * 8 <= limits.max_bytes,
                "materialization byte budget exceeded"
            );
            let mut data = Vec::with_capacity(rows * n);
            for row in &t.expressions {
                ensure!(row.fields.len() == n, "VALUES width mismatch");
                for expr in &row.fields {
                    data.push(match q.eval(expr, &[])? {
                        Cell::Null => i64::MIN,
                        Cell::Int(i) => i32::try_from(i)? as i64,
                        Cell::Bool(b) => i64::from(b),
                        _ => return Err(Unsupported.into()),
                    });
                }
            }
            Ok(Scan {
                source: Source::Values(data),
                rows,
                fields,
            })
        }
        Some(ReadType::ExtensionTable(_)) => {
            let p = q.program(rel)?;
            let data = q.input.context("missing input")?;
            let rows = p.rows as usize;
            if cfg!(target_endian = "big") {
                return Err(Unsupported.into());
            }
            if p.first == p.next {
                let (width, ty, extend) = match p.first.as_slice() {
                    [Op::ReadI8] => (1, "i8", "sext"),
                    [Op::ReadU8] => (1, "i8", "zext"),
                    [Op::ReadI16Le] => (2, "i16", "sext"),
                    [Op::ReadI32Le] => (4, "i32", "sext"),
                    _ => return Err(Unsupported.into()),
                };
                ensure!(
                    rows.checked_mul(width) == Some(data.len()),
                    "invalid word input size"
                );
                // Constant element width, exactly one verified load per row.
                let addr = e.temp(format!("getelementptr {ty}, ptr %data, i64 %i"));
                let word = e.temp(format!("load {ty}, ptr {addr}, align 1"));
                let value = e.temp(format!("{extend} {ty} {word} to i64"));
                return Ok(Scan {
                    source: Source::Words(data),
                    rows,
                    fields: vec![Slot::int(value)],
                });
            }
            // Row zero uses the seed. Its load at offset 3 is the last
            // header byte and is ignored. All later offsets are in [4,len).
            if p.first != [Op::ReadI32Le] || rows == 0 || data.len() != rows + 3 {
                return Err(Unsupported.into());
            }
            let first = e.test("eq", "%i", "0");
            let offset = e.temp("add i64 %i, 3".into());
            let addr = e.temp(format!("getelementptr i8, ptr %data, i64 {offset}"));
            let byte = e.temp(format!("load i8, ptr {addr}, align 1"));
            let delta = e.temp(format!("sext i8 {byte} to i64"));
            let active = e.test("ne", "%i", "0");
            let mut stack: Vec<String> = vec![];
            for op in &p.next {
                let v = match op {
                    Op::Previous => "%prev".into(),
                    Op::ReadI8 => delta.clone(),
                    Op::Add | Op::Sub => {
                        let b = stack.pop().context("missing right operand")?;
                        let a = stack.pop().context("missing left operand")?;
                        e.math(if *op == Op::Add { "add" } else { "sub" }, &a, &b, &active)
                    }
                    _ => return Err(Unsupported.into()),
                };
                stack.push(v)
            }
            let [next] = stack.as_slice() else {
                bail!("invalid decoder stack")
            };
            let v = e.choose(&first, "%seed", next);
            Ok(Scan {
                source: Source::Bytes(data),
                rows,
                fields: vec![Slot::int(v)],
            })
        }
        _ => Err(Unsupported.into()),
    }
}

fn cell(v: i64, boolean: bool) -> Cell {
    if v == i64::MIN {
        Cell::Null
    } else if boolean {
        Cell::Bool(v != 0)
    } else {
        Cell::Int(v)
    }
}
pub(super) fn run(q: &Query, limits: &Limits) -> Result<Execution> {
    if matches!(q.decoder, Some(crate::distribution::Decoder::Record(_))) {
        return Err(Unsupported.into());
    }
    let mut rel = q
        .checked
        .root()
        .input
        .as_ref()
        .context("missing relation")?;
    let mut measures = vec![];
    if let Some(R::Aggregate(a)) = &rel.rel_type {
        // Native output slots are in measure order. A foreign Emit can
        // reorder, omit or repeat measures even at the same result width.
        if !a.grouping_expressions.is_empty()
            || !crate::runtime::mapping(a)?
                .iter()
                .copied()
                .eq(0..a.measures.len() as i32)
        {
            return Err(Unsupported.into());
        }
        for m in &a.measures {
            let f = m.measure.as_ref().context("missing measure")?;
            let sig = q.signature(f.function_reference)?;
            if !matches!(
                sig,
                "sum:i32" | "min:i32" | "max:i32" | "avg:fp64" | "count:" | "count:any"
            ) {
                return Err(Unsupported.into());
            }
            let mut arg = f.arguments.first().map(argument).transpose()?;
            if sig == "avg:fp64" {
                // Only lift an exact INTEGER -> DOUBLE conversion. The emitter
                // rejects non-i32 numeric operands, including BIGINT and FP64.
                let Some(substrait_prost::expression::RexType::Cast(c)) =
                    arg.and_then(|x| x.rex_type.as_ref())
                else {
                    return Err(Unsupported.into());
                };
                arg = Some(c.input.as_deref().context("missing AVG operand")?);
            }
            measures.push((q.op(f.function_reference)?, arg))
        }
        rel = a.input.as_deref().context("missing aggregate input")?;
    }
    let mut stages = vec![];
    loop {
        let node = rel.rel_type.as_ref().context("missing node")?;
        rel = match node {
            R::Read(_) => break,
            R::Filter(f) => f.input.as_deref(),
            R::Project(p) => p.input.as_deref(),
            _ => return Err(Unsupported.into()),
        }
        .context("missing pipeline input")?;
        stages.push(node);
    }

    let mut e = Emitter::default();
    let Scan {
        source,
        rows,
        mut fields,
    } = scan(q, rel, &mut e, limits)?;
    ensure!(rows > 0 && rows <= limits.max_steps, "step budget exceeded");
    let mut start = String::new();
    let mut phis = String::new();
    if matches!(source, Source::Bytes(_)) {
        start.push_str("  %head = load i32, ptr %data, align 1\n  %seed = sext i32 %head to i64\n");
        phis.push_str(&format!(
            "  %prev = phi i64 [ %seed, %entry ], [ {}, %latch ]\n",
            fields[0].value
        ));
    }
    let mut live = "true".to_string();
    for node in stages.into_iter().rev() {
        match node {
            R::Filter(f) => {
                let test = e.expr(
                    q,
                    f.condition.as_deref().context("missing condition")?,
                    &fields,
                    &live,
                )?;
                let passed = e.test("eq", &test.value, "1");
                live = e.both(&live, &passed);
            }
            R::Project(p) => {
                fields = p
                    .expressions
                    .iter()
                    .map(|x| e.expr(q, x, &fields, &live))
                    .collect::<Result<_>>()?;
            }
            _ => unreachable!(),
        }
    }
    let width = q.columns()?.len();
    let mut end = String::new();
    let aggregate = !measures.is_empty();
    let mut averages = Vec::new();
    let size = if aggregate {
        ensure!(measures.len() == width, "aggregate width mismatch");
        for (i, (op, arg)) in measures.into_iter().enumerate() {
            let init = if op == "count" { "0" } else { NULL };
            let v = if let Some(x) = arg {
                let field = e.expr(q, x, &fields, &live)?;
                if op == "avg" && field.boolean {
                    return Err(Unsupported.into());
                }
                field.value
            } else {
                "1".into()
            };
            let valid = e.test("ne", &v, NULL);
            let include = e.both(&live, &valid);
            if op == "avg" {
                // At most 2^22 rows times |i32::MIN| fits exactly in f64.
                // Count only active non-null operands, independently per AVG.
                let index = width + averages.len();
                averages.push(i);
                let n = e.temp(format!("zext i1 {include} to i64"));
                let count = e.temp(format!("add i64 %count{i}, {n}"));
                phis.push_str(&format!(
                    "  %count{i} = phi i64 [ 0, %entry ], [ {count}, %latch ]\n"
                ));
                end.push_str(&format!("  %n{i} = getelementptr i64, ptr %out, i64 {index}\n  store i64 {count}, ptr %n{i}, align 8\n"));
            }
            let acc = format!("%acc{i}");
            let update = if op == "count" {
                e.temp(format!("add i64 {acc}, 1"))
            } else {
                // The verified row ceiling times any INTEGER fits in i64.
                let empty = e.test("eq", &acc, NULL);
                let next = if matches!(op, "sum" | "avg") {
                    e.temp(format!("add i64 {acc}, {v}"))
                } else {
                    let take = e.test(if op == "min" { "slt" } else { "sgt" }, &v, &acc);
                    e.choose(&take, &v, &acc)
                };
                e.choose(&empty, &v, &next)
            };
            let result = e.choose(&include, &update, &acc);
            phis.push_str(&format!(
                "  {acc} = phi i64 [ {init}, %entry ], [ {result}, %latch ]\n"
            ));
            end.push_str(&format!("  %out{i} = getelementptr i64, ptr %out, i64 {i}\n  store i64 {result}, ptr %out{i}, align 8\n"));
        }
        width + averages.len()
    } else {
        ensure!(fields.len() == width, "output width mismatch");
        // One live bit (stored as a word) followed by the projected fields.
        let stride = width + 1;
        let base = e.temp(format!("mul i64 %i, {stride}"));
        let keep = e.temp(format!("zext i1 {live} to i64"));
        for (i, v) in std::iter::once(&keep)
            .chain(fields.iter().map(|f| &f.value))
            .enumerate()
        {
            let idx = e.temp(format!("add i64 {base}, {i}"));
            let p = e.temp(format!("getelementptr i64, ptr %out, i64 {idx}"));
            e.body
                .push_str(&format!("  store i64 {v}, ptr {p}, align 8\n"));
        }
        rows.checked_mul(stride).context("output size overflow")?
    };
    let scratch = size * 8
        + match &source {
            Source::Values(v) => v.len() * 8,
            _ => 0,
        };
    ensure!(
        scratch <= limits.max_bytes,
        "materialization byte budget exceeded"
    );
    let body = e.body;
    let ir = format!(
        r#"define i32 @loom_sql_loop(ptr %data, i64 %n, ptr %out) {{
entry:
{start}  br label %loop
loop:
  %i = phi i64 [ 0, %entry ], [ %next, %latch ]
{phis}{body}  br label %latch
latch:
  %next = add i64 %i, 1
  %done = icmp eq i64 %next, %n
  br i1 %done, label %exit, label %loop
exit:
{end}  ret i32 0
overflow:
  ret i32 1
}}
"#
    );
    let mut out = vec![0_i64; size];
    let hit = engine::invoke(ir, &source, rows, &mut out)?;
    let accepted = if aggregate {
        1
    } else {
        out.chunks_exact(width + 1).filter(|r| r[0] != 0).count()
    };
    limits.check_output(accepted, width, scratch)?;
    let rows = if aggregate {
        let mut row = out[..width]
            .iter()
            .map(|&v| cell(v, false))
            .collect::<Vec<_>>();
        for (j, i) in averages.into_iter().enumerate() {
            let count = out[width + j];
            row[i] = if count == 0 {
                Cell::Null
            } else {
                Cell::double(out[i] as f64 / count as f64)?
            };
        }
        vec![row]
    } else {
        out.chunks_exact(width + 1)
            .filter(|r| r[0] != 0)
            .map(|r| {
                r[1..]
                    .iter()
                    .zip(&fields)
                    .map(|(&v, f)| cell(v, f.boolean))
                    .collect()
            })
            .collect()
    };
    Ok(Execution {
        rows,
        backend: Backend::Jit,
        cache_hit: Some(hit),
    })
}
