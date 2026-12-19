//! An optional single-loop backend. Lower only the validated local profile.
//! The SQL parser never accepts native code, LLVM text or symbol names.
mod emit;
mod engine;
mod record;
mod stream;
mod variable;
pub(crate) use stream::Stream;
#[cfg(feature = "duckdb-native")]
mod vectors;
use crate::{
    distribution::Decoder,
    value::{argument, index},
    Backend, Cell, Execution, Limits, Query,
};
use anyhow::{bail, ensure, Context, Result};
use emit::{Emitter, Slot, SlotType};
use loom_substrait_scan::{
    program::{self, Op},
    record::FixedLayout,
};
use substrait_prost::{
    r#type::Kind, read_rel::ReadType, rel::RelType as R, AggregateRel, Expression, Rel, Type,
};
#[cfg(feature = "duckdb-native")]
pub(crate) use vectors::VectorKernel;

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

fn narrow_type(t: &Type) -> Result<SlotType> {
    match t.kind {
        Some(Kind::Bool(_)) => Ok(SlotType::Boolean),
        Some(Kind::I32(_)) => Ok(SlotType::Integer),
        _ => Err(Unsupported.into()),
    }
}
enum Source<'a> {
    Bytes(&'a [u8]),
    Words(&'a [u8]),
    Values(Vec<i64>),
}

// A portable kernel owns only the layout. A local DecodeScan also
// carries its pinned size and digest, checked anew on every invocation.
enum Layout {
    Values(usize),
    Records(FixedLayout),
    Variable(variable::Cursor),
    Words(usize, Option<program::Program>),
    Delta(Option<program::Program>),
}

fn scan(q: &Query, rel: &Rel, e: &mut Emitter) -> Result<(Layout, Vec<Slot>)> {
    let Some(R::Read(r)) = &rel.rel_type else {
        return Err(Unsupported.into());
    };
    match &r.read_type {
        Some(ReadType::VirtualTable(t)) => {
            // The emitted loop enters unconditionally and needs at least one row.
            if t.expressions.is_empty() {
                return Err(Unsupported.into());
            }
            let types = &r
                .base_schema
                .as_ref()
                .and_then(|s| s.r#struct.as_ref())
                .context("missing schema")?
                .types;
            let n = types.len();
            let mut fields = vec![];
            let base = e.temp(format!("mul i64 %i, {n}"));
            for (i, ty) in types.iter().enumerate() {
                let idx = e.temp(format!("add i64 {base}, {i}"));
                let p = e.temp(format!("getelementptr i64, ptr %data, i64 {idx}"));
                fields.push(Slot {
                    value: e.temp(format!("load i64, ptr {p}, align 8")),
                    ty: narrow_type(ty)?,
                });
            }
            Ok((Layout::Values(n), fields))
        }
        Some(ReadType::ExtensionTable(_)) => {
            if let Some(Decoder::Record(input)) = q.decoder {
                let Some(layout) = input.fixed_layout() else {
                    return variable::scan(input, e);
                };
                let fields = record::scan(&layout, e)?;
                return Ok((Layout::Records(layout), fields));
            }
            let pinned = match q.decoder {
                Some(_) => None,
                None => Some(program::verify(&q.leaf(rel)).map_err(anyhow::Error::msg)?),
            };
            let (first, next) = match (q.decoder, &pinned) {
                (Some(Decoder::Fold(input)), _) => input.instructions(),
                (None, Some(p)) => (p.first.as_slice(), p.next.as_slice()),
                _ => return Err(Unsupported.into()),
            };
            if cfg!(target_endian = "big") {
                return Err(Unsupported.into());
            }
            if first == next {
                let (width, ty, extend) = match first {
                    [Op::ReadI8] => (1, "i8", "sext"),
                    [Op::ReadU8] => (1, "i8", "zext"),
                    [Op::ReadI16Le] => (2, "i16", "sext"),
                    [Op::ReadI32Le] => (4, "i32", "sext"),
                    _ => return Err(Unsupported.into()),
                };
                // Constant element width, exactly one verified load per row.
                let addr = e.temp(format!("getelementptr {ty}, ptr %data, i64 %i"));
                let word = e.temp(format!("load {ty}, ptr {addr}, align 1"));
                let value = e.temp(format!("{extend} {ty} {word} to i64"));
                return Ok((Layout::Words(width, pinned), vec![Slot::int(value)]));
            }
            // Row zero uses the seed. Its load at offset 3 is the last
            // header byte and is ignored. All later offsets are in [4,len).
            if first != [Op::ReadI32Le] || next.iter().filter(|&&op| op == Op::ReadI8).count() != 1
            {
                return Err(Unsupported.into());
            }
            let first = e.test("eq", "%i", "0");
            let offset = e.temp("add i64 %i, 3".into());
            let addr = e.temp(format!("getelementptr i8, ptr %data, i64 {offset}"));
            let byte = e.temp(format!("load i8, ptr {addr}, align 1"));
            let delta = e.temp(format!("sext i8 {byte} to i64"));
            let active = e.test("ne", "%i", "0");
            let mut stack: Vec<String> = vec![];
            for op in next {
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
            Ok((Layout::Delta(pinned), vec![Slot::int(v)]))
        }
        _ => Err(Unsupported.into()),
    }
}

fn input<'a>(q: &'a Query, pinned: Option<&program::Program>) -> Result<(&'a [u8], usize)> {
    let data = q.input.context("missing input")?;
    let rows = match (q.decoder, pinned) {
        (Some(Decoder::Fold(input)), None) => {
            input.rows_for_len(data.len()).map_err(anyhow::Error::msg)?
        }
        (None, Some(p)) => {
            q.check_pinned(p)?;
            p.rows as usize
        }
        _ => bail!("decoder layout mismatch"),
    };
    Ok((data, rows))
}

fn bind<'a>(
    q: &'a Query,
    layout: &Layout,
    limits: &Limits,
    allow_empty: bool,
) -> Result<(Source<'a>, usize)> {
    match layout {
        Layout::Values(n) => {
            let n = *n;
            // Borrow VALUES from the checked tree without cloning the table
            // or evaluating expressions during preflight.
            let (_, rel) = pipeline(q, |_| {})?;
            let Some(R::Read(r)) = &rel.rel_type else {
                bail!("missing VALUES input")
            };
            let Some(ReadType::VirtualTable(t)) = &r.read_type else {
                bail!("missing VALUES table")
            };
            let rows = t.expressions.len();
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
            Ok((Source::Values(data), rows))
        }
        Layout::Records(layout) => {
            let data = q.input.context("missing record input")?;
            let rows = if data.is_empty() && allow_empty {
                0
            } else {
                layout
                    .rows(data.len(), limits.max_steps)
                    .map_err(anyhow::Error::msg)?
            };
            Ok((Source::Bytes(data), rows))
        }
        Layout::Variable(layout) => {
            let data = q.input.context("missing record input")?;
            ensure!(!data.is_empty(), "incomplete input row");
            ensure!(
                data.len() <= layout.max_bytes,
                "record input exceeds byte budget"
            );
            let capacity = (data.len() / layout.min_stride)
                .min(limits.max_steps / layout.row_steps)
                .min(program::MAX_ROWS as usize);
            Ok((Source::Bytes(data), capacity))
        }
        Layout::Words(width, pinned) => {
            let (data, rows) = input(q, pinned.as_ref())?;
            ensure!(
                rows.checked_mul(*width) == Some(data.len()),
                "invalid word input size"
            );
            Ok((Source::Words(data), rows))
        }
        Layout::Delta(pinned) => {
            let (data, rows) = input(q, pinned.as_ref())?;
            ensure!(
                rows > 0 && data.len() == rows + 3,
                "invalid delta input size"
            );
            Ok((Source::Bytes(data), rows))
        }
    }
}

fn cell(v: i64, ty: SlotType) -> Cell {
    match ty {
        SlotType::RequiredBigInt => Cell::Int(v),
        _ if v == i64::MIN => Cell::Null,
        SlotType::Boolean => Cell::Bool(v != 0),
        SlotType::Integer => Cell::Int(v),
        SlotType::SkippedBytes => unreachable!("preflight rejects bytes outputs"),
    }
}

pub(crate) struct Kernel {
    layout: Layout,
    ir: String,
    width: usize,
    types: Vec<SlotType>,
    aggregate: bool,
    averages: Vec<usize>,
    initial: Vec<i64>,
}

fn pipeline<'a>(
    q: &'a Query,
    mut stage: impl FnMut(&'a R),
) -> Result<(Option<&'a AggregateRel>, &'a Rel)> {
    let mut rel = q
        .checked
        .root()
        .input
        .as_ref()
        .context("missing relation")?;
    let aggregate = if let Some(R::Aggregate(a)) = &rel.rel_type {
        rel = a.input.as_deref().context("missing aggregate input")?;
        Some(a.as_ref())
    } else {
        None
    };
    loop {
        let node = rel.rel_type.as_ref().context("missing node")?;
        rel = match node {
            R::Read(_) => return Ok((aggregate, rel)),
            R::Filter(f) => f.input.as_deref(),
            R::Project(p) => p.input.as_deref(),
            _ => return Err(Unsupported.into()),
        }
        .context("missing pipeline input")?;
        stage(node);
    }
}

/// Run the emitter once, without binding a buffer or entering LLVM.
pub(crate) fn preflight(q: &Query) -> Result<Kernel> {
    let mut stages = vec![];
    let (aggregate, rel) = pipeline(q, |stage| stages.push(stage))?;
    let mut measures = vec![];
    if let Some(a) = aggregate {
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
    }

    let mut e = Emitter::default();
    let (layout, mut fields) = scan(q, rel, &mut e)?;
    let mut start = String::new();
    let mut phis = String::new();
    if matches!(layout, Layout::Delta(_)) {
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
                    .map(|x| e.project(q, x, &fields, &live))
                    .collect::<Result<_>>()?;
            }
            _ => unreachable!(),
        }
    }
    let width = q.columns()?.len();
    let mut end = String::new();
    let aggregate = !measures.is_empty();
    let mut averages = Vec::new();
    let mut initial = Vec::new();
    let cursor = matches!(layout, Layout::Variable(_));
    if aggregate {
        ensure!(measures.len() == width, "aggregate width mismatch");
        for (i, (op, arg)) in measures.into_iter().enumerate() {
            initial.push(if matches!(op, "count" | "avg") {
                0
            } else {
                i64::MIN
            });
            let v = if let Some(x) = arg {
                let field = e.project(q, x, &fields, &live)?;
                match (op, field.ty) {
                    ("count", SlotType::RequiredBigInt) => "1".into(),
                    (_, SlotType::RequiredBigInt) | ("avg", SlotType::Boolean) => {
                        return Err(Unsupported.into());
                    }
                    _ => field.value,
                }
            } else {
                "1".into()
            };
            let valid = e.test("ne", &v, NULL);
            let include = e.both(&live, &valid);
            if op == "avg" {
                // Count only active non-null operands, independently per AVG.
                let index = width + averages.len();
                averages.push(i);
                let n = e.temp(format!("zext i1 {include} to i64"));
                let count = e.temp(format!("add i64 %count{i}, {n}"));
                accumulator(
                    &mut start,
                    &mut phis,
                    &mut end,
                    &format!("count{i}"),
                    &count,
                    index,
                    cursor,
                );
            }
            let acc = format!("%acc{i}");
            let update = if op == "count" {
                e.temp(format!("add i64 {acc}, 1"))
            } else if op == "avg" {
                // Preserve the checked execution order of binary64 additions
                // across chunks, even after the running sum exceeds 2^53.
                // Keep the existing ABI by storing the accumulator's bit pattern.
                let sum = e.temp(format!("bitcast i64 {acc} to double"));
                let operand = e.temp(format!("sitofp i64 {v} to double"));
                let next = e.temp(format!("fadd double {sum}, {operand}"));
                e.temp(format!("bitcast double {next} to i64"))
            } else {
                // The verified row ceiling times any INTEGER fits in i64.
                let empty = e.test("eq", &acc, NULL);
                let next = if op == "sum" {
                    e.temp(format!("add i64 {acc}, {v}"))
                } else {
                    let take = e.test(if op == "min" { "slt" } else { "sgt" }, &v, &acc);
                    e.choose(&take, &v, &acc)
                };
                e.choose(&empty, &v, &next)
            };
            let result = e.choose(&include, &update, &acc);
            accumulator(
                &mut start,
                &mut phis,
                &mut end,
                &format!("acc{i}"),
                &result,
                i,
                cursor,
            );
        }
        initial.resize(width + averages.len(), 0);
    } else {
        if fields.iter().any(|f| f.ty == SlotType::SkippedBytes) {
            return Err(Unsupported.into());
        }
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
    }
    let body = e.body;
    let intrinsics = if matches!(layout, Layout::Records(_)) {
        record::INTRINSICS
    } else {
        ""
    };
    let ir = if cursor {
        variable::loop_ir(&start, &phis, &body, &end)
    } else {
        loop_ir(intrinsics, &start, &phis, &body, &end)
    };
    Ok(Kernel {
        layout,
        ir,
        width,
        types: fields.into_iter().map(|f| f.ty).collect(),
        aggregate,
        averages,
        initial,
    })
}

// Carry the exact accumulator and any AVG count across calls. Variable
// kernels suspend at the loop header, fixed kernels exit from the latch.
fn accumulator(
    start: &mut String,
    phis: &mut String,
    end: &mut String,
    name: &str,
    update: &str,
    index: usize,
    cursor: bool,
) {
    start.push_str(&format!("  %slot{index} = getelementptr i64, ptr %out, i64 {index}\n  %init{index} = load i64, ptr %slot{index}, align 8\n"));
    phis.push_str(&format!(
        "  %{name} = phi i64 [ %init{index}, %entry ], [ {update}, %latch ]\n"
    ));
    let result = if cursor {
        format!("%{name}")
    } else {
        update.to_owned()
    };
    end.push_str(&format!(
        "  store i64 {result}, ptr %slot{index}, align 8\n"
    ));
}

fn loop_ir(intrinsics: &str, start: &str, phis: &str, body: &str, end: &str) -> String {
    format!(
        r#"{intrinsics}define i32 @loom_sql_loop(ptr %data, i64 %n, ptr %out) {{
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
    )
}

pub(super) fn run(q: &Query, limits: &Limits) -> Result<Execution> {
    let local;
    let kernel = match q.kernel {
        Some(kernel) => kernel,
        None => {
            local = preflight(q)?;
            &local
        }
    };
    let (source, rows) = bind(q, &kernel.layout, limits, !kernel.aggregate)?;
    if !matches!(kernel.layout, Layout::Variable(_)) {
        ensure!(
            (rows > 0 || matches!(kernel.layout, Layout::Records(_))) && rows <= limits.max_steps,
            "step budget exceeded"
        );
    }
    let width = kernel.width;
    let aggregate = kernel.aggregate;
    let size = if aggregate {
        width + kernel.averages.len()
    } else {
        rows.checked_mul(width + 1)
            .context("output size overflow")?
            .max(1)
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
    let mut out = if aggregate {
        kernel.initial.clone()
    } else {
        vec![0_i64; size]
    };
    let hit = if let (Layout::Variable(layout), Source::Bytes(data)) = (&kernel.layout, &source) {
        let mut budget = variable::Budget {
            rows: (program::MAX_ROWS as usize).min(limits.max_steps / layout.row_steps),
            cap: layout.max_bytes,
            text: layout.max_bytes.min(limits.max_bytes),
        };
        let progress = kernel.consume(data, &mut out, 0, &mut budget)?;
        if progress.need != 0 {
            return Err(layout.truncated(progress.rows, progress.field));
        }
        ensure!(
            progress.used == data.len(),
            "trailing bytes after last record"
        );
        if !aggregate {
            out.truncate(progress.rows * (width + 1));
        }
        progress.hit
    } else if rows == 0 && matches!(kernel.layout, Layout::Records(_)) {
        false
    } else {
        engine::invoke(kernel, &source, rows, &mut out, 0)?
    };
    finish(kernel, limits, scratch, &out, hit)
}

fn finish(
    kernel: &Kernel,
    limits: &Limits,
    scratch: usize,
    out: &[i64],
    hit: bool,
) -> Result<Execution> {
    let width = kernel.width;
    let aggregate = kernel.aggregate;
    let accepted = if aggregate {
        1
    } else {
        out.chunks_exact(width + 1).filter(|r| r[0] != 0).count()
    };
    limits.check_output(accepted, width, scratch)?;
    let rows = if aggregate {
        let mut row = out[..width]
            .iter()
            .map(|&v| cell(v, SlotType::Integer))
            .collect::<Vec<_>>();
        for (j, &i) in kernel.averages.iter().enumerate() {
            let count = out[width + j];
            row[i] = if count == 0 {
                Cell::Null
            } else {
                Cell::double(f64::from_bits(out[i] as u64) / count as f64)?
            };
        }
        vec![row]
    } else {
        out.chunks_exact(width + 1)
            .filter(|r| r[0] != 0)
            .map(|r| {
                r[1..]
                    .iter()
                    .zip(&kernel.types)
                    .map(|(&v, &ty)| cell(v, ty))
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::distribution::Program;
    use prost::Message;
    use substrait_prost::Plan;

    #[test]
    fn unsupported_fold_steps_are_rejected_even_for_seed_only_input() -> Result<()> {
        use Op::*;
        let template = Plan::decode(&include_bytes!("../../tests/fixtures/analyze.substrait")[..])?;
        for next in [
            [ReadI8, ReadI8, Add],
            [Previous, ReadI8, Xor],
            [Previous, ReadI16Le, Add],
        ] {
            let bytes = program::encode_input(&[ReadI32Le], &next).map_err(anyhow::Error::msg)?;
            let mut plan = Plan::decode(&*bytes)?;
            plan.version = template.version.clone();
            plan.execution_behavior = template.execution_behavior;
            let program = Program::load(&plan.encode_to_vec())?;
            assert!(program.prepare(Backend::Jit).is_err());
            let error = program.prepare(Backend::Auto).unwrap_err();
            assert!(error.to_string().contains("backend_unavailable"));
        }
        Ok(())
    }

    #[cfg(feature = "frontend")]
    #[test]
    fn preflight_neither_warms_llvm_nor_authorizes_a_pinned_input() -> Result<()> {
        let data = 7i32.to_le_bytes();
        let other = 8i32.to_le_bytes();
        let mut q = crate::compile("SELECT value + 123 FROM input_i32le", Some(&data))?;
        q.input = None;
        let kernel = preflight(&q)?;
        q.kernel = Some(&kernel);
        let limits = Limits::default();
        q.input = Some(&other);
        assert_eq!(
            q.run(Backend::Jit, &limits).unwrap_err().to_string(),
            "DecodeScan input digest mismatch"
        );
        q.input = Some(&data);
        let run = q.run(Backend::Jit, &limits)?;
        assert_eq!(run.cache_hit, Some(false));
        assert_eq!(run.rows, [[Cell::Int(130)]]);
        assert_eq!(q.run(Backend::Jit, &limits)?.cache_hit, Some(true));
        Ok(())
    }
}
