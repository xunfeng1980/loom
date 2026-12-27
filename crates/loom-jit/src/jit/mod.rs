//! An optional single-loop backend. Lower only the validated local profile.
//! Only this emitter supplies LLVM text and symbol names.
mod decode;
mod emit;
mod engine;
mod group;
mod indexed;
mod record;
mod sort;
mod stream;
mod tensor;
mod transition;
pub use tensor::TensorKernel;
pub use transition::TransitionKernel;
mod variable;
pub use decode::DecodeKernel;
pub(crate) use engine::preflight_fixed_sum;
#[doc(hidden)]
pub use stream::DirectStream;
#[cfg(test)]
mod vectors;
use crate::{
    value::{argument, index},
    Cell, Execution, Limits, Query,
};
use anyhow::{bail, ensure, Context, Result};
use emit::{Emitter, Slot, SlotType};
use loom_decode::PortableInput as Decoder;
use loom_decode::{
    program::{self, Op},
    record::FixedLayout,
};
use substrait_prost::{
    r#type::{Kind, Nullability},
    read_rel::ReadType,
    rel::RelType as R,
    sort_field::{SortDirection, SortKind},
    AggregateRel, Expression, FetchRel, ProjectRel, Rel, SortRel, Type,
};

const NULL: &str = "-9223372036854775808";
#[derive(Debug)]
pub(crate) struct Unsupported;
impl std::fmt::Display for Unsupported {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(
            "JIT supports INTEGER/BOOLEAN scans, filters, projections, global or required-key grouped SUM/COUNT/MIN/MAX/AVG, stable sorts and fetch windows",
        )
    }
}
impl std::error::Error for Unsupported {}

enum Source<'a> {
    Tensor(&'a [*const (); 7]),
    Bytes(&'a [u8]),
    Words(&'a [u8]),
    Values(Vec<i64>),
}

// A portable kernel owns only the layout. A local DecodeScan also
// carries its pinned size and digest, checked anew on every invocation.
enum Layout {
    Values { columns: usize, stride: usize },
    Words(usize),
    Indexed(usize),
    Records(FixedLayout),
    TypedRecords(record::TypedLayout),
    Variable(variable::Cursor),
    Decode(decode::Layout, Option<program::Program>),
}

fn scan(q: &Query, rel: &Rel, e: &mut Emitter) -> Result<(Layout, Vec<Slot>)> {
    let Some(R::Read(r)) = &rel.rel_type else {
        return Err(Unsupported.into());
    };
    match &r.read_type {
        Some(ReadType::VirtualTable(table)) => {
            let types = &r
                .base_schema
                .as_ref()
                .and_then(|s| s.r#struct.as_ref())
                .context("missing schema")?
                .types;
            let n = types.len();
            if e.word_values {
                let mut fields = vec![];
                let base = e.temp(format!("mul i64 %i, {n}"));
                for (i, ty) in types.iter().enumerate() {
                    let idx = e.temp(format!("add i64 {base}, {i}"));
                    let p = e.temp(format!("getelementptr i64, ptr %data, i64 {idx}"));
                    fields.push(Slot {
                        value: e.temp(format!("load i64, ptr {p}, align 8")),
                        ty: e.narrow_type(ty)?,
                        required: e.required_type(ty),
                    });
                }
                return Ok((Layout::Words(n), fields));
            }
            let stride = types.iter().try_fold(0usize, |total, ty| {
                total
                    .checked_add(if matches!(ty.kind, Some(Kind::String(_))) {
                        3
                    } else {
                        2
                    })
                    .context("VALUES stride overflow")
            })?;
            let mut text_costs = Vec::with_capacity(n);
            for (column, ty) in types.iter().enumerate() {
                let mut cost = 0usize;
                for row in &table.expressions {
                    let expression = row.fields.get(column).context("VALUES width mismatch")?;
                    let Some(substrait_prost::expression::RexType::Literal(literal)) =
                        expression.rex_type.as_ref()
                    else {
                        return Err(Unsupported.into());
                    };
                    let len = match &literal.literal_type {
                        Some(substrait_prost::expression::literal::LiteralType::String(text)) => {
                            text.len()
                        }
                        Some(substrait_prost::expression::literal::LiteralType::Null(_)) => 0,
                        _ if !matches!(ty.kind, Some(Kind::String(_))) => 0,
                        _ => return Err(Unsupported.into()),
                    };
                    cost = cost.max(len);
                }
                text_costs.push(cost);
            }
            let mut fields = vec![];
            let row_base = e.temp(format!("mul i64 %i, {stride}"));
            let base = e.temp(format!("add i64 {row_base}, 1"));
            let source_bytes = e.temp("load i64, ptr %data, align 8".into());
            let mut column_offset = 0usize;
            for (i, ty) in types.iter().enumerate() {
                let idx = e.temp(format!("add i64 {base}, {column_offset}"));
                let p = e.temp(format!("getelementptr i64, ptr %data, i64 {idx}"));
                let value = e.temp(format!("load i64, ptr {p}, align 8"));
                let valid_index = e.temp(format!("add i64 {idx}, 1"));
                let valid_ptr = e.temp(format!("getelementptr i64, ptr %data, i64 {valid_index}"));
                let valid_word = e.temp(format!("load i64, ptr {valid_ptr}, align 8"));
                let valid = e.test("ne", &valid_word, "0");
                let required = e.required_type(ty);
                let slot_ty = e.narrow_type(ty)?;
                let mut slot = if slot_ty == SlotType::Text {
                    let len_index = e.temp(format!("add i64 {idx}, 2"));
                    let len_ptr = e.temp(format!("getelementptr i64, ptr %data, i64 {len_index}"));
                    let len = e.temp(format!("load i64, ptr {len_ptr}, align 8"));
                    let left = e.temp(format!("sub i64 {source_bytes}, {value}"));
                    let bad_offset = e.test("ugt", &value, &source_bytes);
                    record::guard(e, &bad_offset, record::TEXT_INVALID);
                    let bad_len = e.test("ugt", &len, &left);
                    record::guard(e, &bad_len, record::TEXT_INVALID);
                    let address = e.temp(format!("getelementptr i8, ptr %data, i64 {value}"));
                    e.text(
                        address,
                        len,
                        emit::TextEncoding::Utf8,
                        text_costs[i],
                        slot_ty,
                    )
                } else {
                    Slot {
                        value,
                        ty: slot_ty,
                        required,
                    }
                };
                slot.required = required;
                e.set_valid(&mut slot, valid);
                fields.push(slot);
                column_offset += if slot_ty == SlotType::Text { 3 } else { 2 };
            }
            Ok((Layout::Values { columns: n, stride }, fields))
        }
        Some(ReadType::ExtensionTable(_)) => {
            if let Some(indexed) = q.indexed {
                let columns = crate::indexed_columns(&q.checked)?;
                let (stride, fields) = indexed::scan(indexed, &columns, r, e)?;
                return Ok((Layout::Indexed(stride), fields));
            }
            if let Some(Decoder::Record(input)) = q.decoder {
                if let Some(layout) = input.fixed_layout() {
                    let fields = record::scan(&layout, e)?;
                    return Ok((Layout::Records(layout), fields));
                }
                if let Some(layout) = record::typed_layout(input) {
                    let fields = record::scan_typed(&layout, e)?;
                    return Ok((Layout::TypedRecords(layout), fields));
                }
                return variable::scan(input, e);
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
            let (layout, field) = decode::scan(first, next, e, None)?;
            Ok((Layout::Decode(layout, pinned), vec![field]))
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
        Layout::Values { columns, stride } => {
            let (n, stride) = (*columns, *stride);
            // Borrow VALUES from the checked tree without cloning the table
            // or evaluating expressions during preflight.
            let (_, _, _, _, rel) = pipeline(q, |_| {})?;
            let Some(R::Read(r)) = &rel.rel_type else {
                bail!("missing VALUES input")
            };
            let Some(ReadType::VirtualTable(t)) = &r.read_type else {
                bail!("missing VALUES table")
            };
            let rows = t.expressions.len();
            let types = &r
                .base_schema
                .as_ref()
                .and_then(|s| s.r#struct.as_ref())
                .context("missing schema")?
                .types;
            ensure!(types.len() == n, "VALUES schema width mismatch");
            let descriptor_words = rows
                .checked_mul(stride)
                .and_then(|words| words.checked_add(1))
                .context("VALUES size overflow")?;
            let text_base = descriptor_words
                .checked_mul(8)
                .context("VALUES text offset overflow")?;
            let mut data = vec![0_i64; descriptor_words];
            let mut text = Vec::new();
            let mut position = 1usize;
            for row in &t.expressions {
                ensure!(row.fields.len() == n, "VALUES width mismatch");
                for (expr, ty) in row.fields.iter().zip(types) {
                    let string = matches!(ty.kind, Some(Kind::String(_)));
                    let (payload, valid, len) = match q.eval(expr, &[])? {
                        Cell::Null => (0, 0, 0),
                        Cell::Int(i) if matches!(ty.kind, Some(Kind::I64(_))) => (i, 1, 0),
                        Cell::Int(i) if matches!(ty.kind, Some(Kind::I32(_))) => {
                            (i32::try_from(i)? as i64, 1, 0)
                        }
                        Cell::Bool(b) if matches!(ty.kind, Some(Kind::Bool(_))) => {
                            (i64::from(b), 1, 0)
                        }
                        Cell::Float(v) if matches!(ty.kind, Some(Kind::Fp32(_))) => {
                            (i64::from(v.get().to_bits()), 1, 0)
                        }
                        Cell::Double(v) if matches!(ty.kind, Some(Kind::Fp64(_))) => {
                            (v.get().to_bits() as i64, 1, 0)
                        }
                        Cell::Text(value) if string => {
                            let offset = text_base
                                .checked_add(text.len())
                                .context("VALUES text offset overflow")?;
                            let len = value.len();
                            text.extend_from_slice(value.as_bytes());
                            (i64::try_from(offset)?, 1, i64::try_from(len)?)
                        }
                        _ => return Err(Unsupported.into()),
                    };
                    data[position] = payload;
                    data[position + 1] = valid;
                    if string {
                        data[position + 2] = len;
                        position += 3;
                    } else {
                        position += 2;
                    }
                }
            }
            ensure!(position == descriptor_words, "VALUES layout mismatch");
            let padding = text.len().checked_add(7).context("VALUES size overflow")? / 8;
            let old_words = data.len();
            data.resize(old_words + padding, 0);
            if !text.is_empty() {
                // SAFETY: the trailing allocation has ceil(text.len()/8) words.
                // Only those newly allocated bytes are initialized here.
                unsafe {
                    std::ptr::copy_nonoverlapping(
                        text.as_ptr(),
                        data.as_mut_ptr().add(old_words).cast::<u8>(),
                        text.len(),
                    );
                }
            }
            data[0] = i64::try_from(data.len().checked_mul(8).context("VALUES size overflow")?)?;
            ensure!(
                data.len() * 8 <= limits.max_bytes,
                "materialization byte budget exceeded"
            );
            Ok((Source::Values(data), rows))
        }
        Layout::Words(n) => {
            let n = *n;
            let (_, _, _, _, rel) = pipeline(q, |_| {})?;
            let Some(R::Read(r)) = &rel.rel_type else {
                bail!("missing VALUES input")
            };
            let Some(ReadType::VirtualTable(t)) = &r.read_type else {
                bail!("missing VALUES table")
            };
            let rows = t.expressions.len();
            let types = &r
                .base_schema
                .as_ref()
                .and_then(|s| s.r#struct.as_ref())
                .context("missing schema")?
                .types;
            let words = rows.checked_mul(n).context("VALUES size overflow")?;
            ensure!(
                words * 8 <= limits.max_bytes,
                "materialization byte budget exceeded"
            );
            let mut data = Vec::with_capacity(words);
            for row in &t.expressions {
                ensure!(row.fields.len() == n, "VALUES width mismatch");
                for (expr, ty) in row.fields.iter().zip(types) {
                    data.push(match q.eval(expr, &[])? {
                        Cell::Null => i64::MIN,
                        Cell::Int(i) if matches!(ty.kind, Some(Kind::I64(_))) => i,
                        Cell::Int(i) => i32::try_from(i)? as i64,
                        Cell::Bool(b) => i64::from(b),
                        _ => return Err(Unsupported.into()),
                    });
                }
            }
            Ok((Source::Values(data), rows))
        }
        Layout::Indexed(stride) => {
            let data = q.input.context("missing Indexed input")?;
            ensure!(
                *stride != 0 && data.len() % stride == 0,
                "invalid Indexed input size"
            );
            Ok((Source::Bytes(data), data.len() / stride))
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
        Layout::TypedRecords(layout) => {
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
                .checked_add(1)
                .context("record row capacity overflow")?
                .min(program::MAX_ROWS as usize);
            Ok((Source::Bytes(data), capacity))
        }
        Layout::Decode(layout, pinned) => {
            let (data, rows) = input(q, pinned.as_ref())?;
            ensure!(
                rows > 0 && layout.head.checked_add((rows - 1) * layout.stride) == Some(data.len()),
                "invalid decoder input size"
            );
            Ok((Source::Bytes(data), rows))
        }
    }
}

#[derive(Clone, Copy)]
struct FieldLayout {
    value: usize,
    valid: Option<usize>,
    len: Option<usize>,
}

fn cell(v: i64, valid: bool, ty: SlotType) -> Result<Cell> {
    if !valid {
        return Ok(Cell::Null);
    }
    Ok(match ty {
        SlotType::BigInt | SlotType::RequiredBigInt | SlotType::Integer => Cell::Int(v),
        SlotType::Boolean => Cell::Bool(v != 0),
        SlotType::Float32 => Cell::float(f32::from_bits(v as u32))?,
        SlotType::Float64 => Cell::double(f64::from_bits(v as u64))?,
        SlotType::Text | SlotType::Bytes | SlotType::SkippedBytes => {
            bail!("invalid scalar result type")
        }
    })
}

fn legacy_cell(v: i64, ty: SlotType) -> Cell {
    match ty {
        SlotType::BigInt | SlotType::RequiredBigInt => Cell::Int(v),
        _ if v == i64::MIN => Cell::Null,
        SlotType::Boolean => Cell::Bool(v != 0),
        SlotType::Integer => Cell::Int(v),
        _ => unreachable!("extended values use explicit validity"),
    }
}

fn text_cell(bytes: &[u8], row: &[i64], field: FieldLayout) -> Result<Cell> {
    let valid = field.valid.is_none_or(|index| row[index] != 0);
    if !valid {
        return Ok(Cell::Null);
    }
    let offset = usize::try_from(row[field.value]).context("invalid text result offset")?;
    let len = usize::try_from(row[field.len.context("missing text result length")?])
        .context("invalid text result length")?;
    let end = offset
        .checked_add(len)
        .context("text result extent overflow")?;
    let value = bytes
        .get(offset..end)
        .context("text result exceeds native arena")?;
    let value = std::str::from_utf8(value).context("native result is not UTF-8")?;
    Ok(Cell::Text(value.into()))
}

pub struct DirectKernel {
    pub(crate) inner: Kernel,
}

impl DirectKernel {
    #[doc(hidden)]
    pub fn supports_streaming(&self) -> bool {
        self.inner.supports_streaming()
    }
}

pub(crate) struct Kernel {
    layout: Layout,
    ir: String,
    width: usize,
    types: Vec<SlotType>,
    aggregate: bool,
    post: bool,
    sorted: bool,
    fetch: Option<sort::Fetch>,
    group_keys: usize,
    key_types: Vec<SlotType>,
    averages: Vec<usize>,
    initial: Vec<i64>,
    output_mapping: Option<Vec<usize>>,
    field_layout: Vec<FieldLayout>,
    row_stride: usize,
    text_per_row: usize,
    row_text_factor: usize,
    prefix_text_factor: usize,
    present: Vec<Option<usize>>,
}

/// One output over 1..=16 homogeneous, required numeric columns. Each row
/// occupies one native i64 word per argument, including float bit patterns.
pub struct ScalarKernel {
    kernel: Kernel,
}

impl ScalarKernel {
    // One selection flag, one value and one validity word per input row.
    const WORDS: usize = 3;
    pub const SCRATCH_PER_ROW: usize = Self::WORDS * size_of::<i64>();

    pub fn lower(plan: &[u8]) -> Result<Self> {
        let checked = loom_decode::validate_plan(plan, 0).map_err(anyhow::Error::msg)?;
        let query = Query {
            checked: std::sync::Arc::new(checked),
            decoder: None,
            indexed: None,
            kernel: None,
            input: None,
        };
        let [output] = query.checked.output_types() else {
            bail!("expected one scalar output");
        };
        let slot = match &output.kind {
            Some(Kind::I64(t)) if t.nullability == Nullability::Required as i32 => SlotType::BigInt,
            Some(Kind::Fp32(t)) if t.nullability == Nullability::Required as i32 => {
                SlotType::Float32
            }
            Some(Kind::Fp64(t)) if t.nullability == Nullability::Required as i32 => {
                SlotType::Float64
            }
            _ => bail!("expected a required numeric scalar output"),
        };
        let Some(R::Project(project)) = query
            .checked
            .root()
            .input
            .as_ref()
            .and_then(|r| r.rel_type.as_ref())
        else {
            bail!("expected a scalar projection")
        };
        let Some(R::Read(read)) = project.input.as_ref().and_then(|r| r.rel_type.as_ref()) else {
            bail!("expected a direct scalar input")
        };
        let types = &read
            .base_schema
            .as_ref()
            .and_then(|s| s.r#struct.as_ref())
            .context("missing scalar schema")?
            .types;
        ensure!(
            matches!(&read.read_type, Some(ReadType::VirtualTable(_)))
                && (1..=16).contains(&types.len())
                && types.iter().all(|ty| ty == output),
            "expected homogeneous required numeric VALUES columns"
        );
        let kernel = preflight_with(&query, true, true)?;
        ensure!(
            matches!(kernel.layout, Layout::Words(n) if n == types.len())
                && !kernel.aggregate
                && !kernel.post
                && kernel.width == 1
                && kernel.types == [slot]
                && kernel.row_stride == Self::WORDS,
            "expected one direct numeric projection"
        );
        Ok(Self { kernel })
    }

    pub fn arity(&self) -> usize {
        match self.kernel.layout {
            Layout::Words(n) => n,
            _ => unreachable!("validated scalar layout"),
        }
    }

    /// FP32 occupies the low 32 bits, FP64 occupies the whole word.
    pub fn run(&self, input: &[i64], output: &mut [i64]) -> Result<bool> {
        let rows = output.len();
        ensure!(
            rows != 0 && rows.checked_mul(self.arity()) == Some(input.len()),
            "invalid packed scalar input length"
        );
        match self.kernel.types[0] {
            SlotType::Float32 => ensure!(
                input
                    .iter()
                    .all(|&x| u32::try_from(x).is_ok_and(|bits| f32::from_bits(bits).is_finite())),
                "invalid or non-finite FLOAT input"
            ),
            SlotType::Float64 => ensure!(
                input.iter().all(|&x| f64::from_bits(x as u64).is_finite()),
                "non-finite DOUBLE input"
            ),
            _ => {}
        }
        let size = rows
            .checked_mul(Self::WORDS)
            .context("scalar output size overflow")?;
        let byte_len = size_of_val(input);
        // SAFETY: the checked layout reads exactly rows * arity aligned
        // native words, with no pointers retained by the kernel.
        let bytes = unsafe { std::slice::from_raw_parts(input.as_ptr().cast::<u8>(), byte_len) };
        let mut scratch = vec![0_i64; size];
        let hit = engine::invoke(&self.kernel, &Source::Words(bytes), rows, &mut scratch, 0)?;
        ensure!(
            scratch
                .chunks_exact(Self::WORDS)
                .all(|row| row[0] == 1 && row[2] != 0),
            "scalar projection filtered an input row"
        );
        for (row, out) in scratch.chunks_exact(Self::WORDS).zip(output) {
            *out = row[1];
        }
        Ok(hit)
    }
}

type Pipeline<'a> = (
    Option<&'a ProjectRel>,
    Option<&'a AggregateRel>,
    Option<&'a SortRel>,
    Option<&'a FetchRel>,
    &'a Rel,
);

fn pipeline<'a>(q: &'a Query, mut stage: impl FnMut(&'a R)) -> Result<Pipeline<'a>> {
    let mut rel = q
        .checked
        .root()
        .input
        .as_ref()
        .context("missing relation")?;
    let mut post_project = None;
    if let Some(R::Project(p)) = &rel.rel_type {
        if matches!(
            p.input.as_deref().and_then(|input| input.rel_type.as_ref()),
            Some(R::Sort(_) | R::Fetch(_))
        ) {
            post_project = Some(p.as_ref());
            rel = p.input.as_deref().context("missing projection input")?;
        }
    }
    let fetch = if let Some(R::Fetch(f)) = &rel.rel_type {
        rel = f.input.as_deref().context("missing fetch input")?;
        Some(f.as_ref())
    } else {
        None
    };
    if let Some(R::Project(p)) = &rel.rel_type {
        if matches!(
            p.input.as_deref().and_then(|input| input.rel_type.as_ref()),
            Some(R::Sort(_))
        ) {
            post_project = Some(p.as_ref());
            rel = p.input.as_deref().context("missing projection input")?;
        }
    }
    let sort = if let Some(R::Sort(s)) = &rel.rel_type {
        rel = s.input.as_deref().context("missing sort input")?;
        Some(s.as_ref())
    } else {
        None
    };
    let aggregate = if let Some(R::Aggregate(a)) = &rel.rel_type {
        rel = a.input.as_deref().context("missing aggregate input")?;
        Some(a.as_ref())
    } else {
        None
    };
    loop {
        let node = rel.rel_type.as_ref().context("missing node")?;
        rel = match node {
            R::Read(_) => return Ok((post_project, aggregate, sort, fetch, rel)),
            R::Filter(f) => f.input.as_deref(),
            R::Project(p) => p.input.as_deref(),
            _ => return Err(Unsupported.into()),
        }
        .context("missing pipeline input")?;
        stage(node);
    }
}

fn sort_keys(rel: Option<&SortRel>) -> Result<Vec<sort::Key>> {
    let Some(rel) = rel else {
        return Ok(vec![]);
    };
    if rel.sorts.is_empty() {
        return Err(Unsupported.into());
    }
    rel.sorts
        .iter()
        .map(|field| {
            let column = index(field.expr.as_ref().context("missing sort expression")?)?;
            let Some(SortKind::Direction(direction)) = field.sort_kind else {
                return Err(Unsupported.into());
            };
            let direction = SortDirection::try_from(direction).map_err(|_| Unsupported)?;
            if !matches!(
                direction,
                SortDirection::AscNullsFirst
                    | SortDirection::AscNullsLast
                    | SortDirection::DescNullsFirst
                    | SortDirection::DescNullsLast
            ) {
                return Err(Unsupported.into());
            }
            Ok(sort::Key { column, direction })
        })
        .collect()
}

fn fetch_bound(expression: Option<&Expression>) -> Result<u64> {
    use substrait_prost::expression::{literal::LiteralType, RexType};
    let Some(RexType::Literal(literal)) =
        expression.and_then(|expression| expression.rex_type.as_ref())
    else {
        return Err(Unsupported.into());
    };
    let Some(LiteralType::I64(value)) = literal.literal_type.as_ref() else {
        return Err(Unsupported.into());
    };
    u64::try_from(*value).map_err(|_| Unsupported.into())
}

fn fetch_window(rel: Option<&FetchRel>) -> Result<Option<sort::Fetch>> {
    rel.map(|rel| {
        Ok(sort::Fetch {
            count: fetch_bound(rel.count_expr.as_deref())?,
            offset: rel
                .offset_expr
                .as_deref()
                .map(|expression| fetch_bound(Some(expression)))
                .transpose()?
                .unwrap_or(0),
        })
    })
    .transpose()
}

fn post_mapping(
    rel: Option<&ProjectRel>,
    width: usize,
    output_width: usize,
) -> Result<Option<Vec<usize>>> {
    let Some(rel) = rel else {
        return Ok(None);
    };
    ensure!(
        rel.expressions.len() == output_width,
        "post projection width mismatch"
    );
    let mapping = rel
        .expressions
        .iter()
        .map(|expression| {
            let column = index(expression)?;
            ensure!(column < width, "post projection column is out of range");
            Ok(column)
        })
        .collect::<Result<Vec<_>>>()?;
    Ok(Some(mapping))
}

/// Run the emitter once, without binding a buffer or entering LLVM.
pub(crate) fn preflight(q: &Query) -> Result<Kernel> {
    preflight_with(q, true, false)
}

fn preflight_with(q: &Query, allow_bigint: bool, word_values: bool) -> Result<Kernel> {
    let mut stages = vec![];
    let (post_project, aggregate, sort, fetch, rel) = pipeline(q, |stage| stages.push(stage))?;
    if q.indexed.is_some()
        && (post_project.is_some() || aggregate.is_some() || sort.is_some() || fetch.is_some())
    {
        return Err(Unsupported.into());
    }
    let sort_keys = sort_keys(sort)?;
    let fetch = fetch_window(fetch)?;
    let post = sort.is_some() || fetch.is_some();
    let mut measures = vec![];
    if let Some(a) = aggregate {
        // Native output slots are in measure order. A foreign Emit can
        // reorder, omit or repeat measures even at the same result width.
        if a.measures.is_empty()
            || !crate::runtime::mapping(a)?
                .iter()
                .copied()
                .eq(0..(a.grouping_expressions.len() + a.measures.len()) as i32)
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
    e.allow_bigint = allow_bigint;
    e.word_values = word_values || post;
    let (layout, mut fields) = scan(q, rel, &mut e)?;
    e.float_arithmetic = matches!(
        layout,
        Layout::Words(_)
            | Layout::Values { .. }
            | Layout::Records(_)
            | Layout::TypedRecords(_)
            | Layout::Variable(_)
    );
    let mut start = String::new();
    let mut phis = String::new();
    if let Layout::Decode(decode, _) = &layout {
        phis.push_str(&decode.phis);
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
                let valid = e.valid(&test);
                let passed = e.test("eq", &test.value, "1");
                let passed = e.both(&valid, &passed);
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
    let output_width = q.columns()?.len();
    if post_project.is_some() && aggregate.is_some() {
        return Err(Unsupported.into());
    }
    let width = if post_project.is_some() {
        fields.len()
    } else {
        output_width
    };
    let output_mapping = post_mapping(post_project, width, output_width)?;
    let mut end = String::new();
    let grouping = aggregate.map_or(&[][..], |a| a.grouping_expressions.as_slice());
    let aggregate = !measures.is_empty();
    let mut averages = Vec::new();
    let mut present = Vec::new();
    let mut initial = Vec::new();
    let mut key_types = Vec::new();
    let mut field_layout = Vec::new();
    let mut row_stride = 0usize;
    let mut text_per_row = 0usize;
    let mut row_text_factor = 0usize;
    let mut prefix_text_factor = 0usize;
    let cursor = matches!(layout, Layout::Variable(_));
    if (post && cursor) || sort_keys.iter().any(|key| key.column >= width) {
        return Err(Unsupported.into());
    }
    let measure_ops = measures.iter().map(|(op, _)| *op).collect::<Vec<_>>();
    let mut cursor_arena_used = "%arena_used".to_owned();
    if !grouping.is_empty() {
        if cursor {
            return Err(Unsupported.into());
        }
        let keys = grouping
            .iter()
            .map(|key| {
                let key = e.expr(q, key, &fields, &live)?;
                if !key.required || !matches!(key.ty, SlotType::Integer | SlotType::Boolean) {
                    return Err(Unsupported.into());
                }
                Ok(key)
            })
            .collect::<Result<Vec<_>>>()?;
        ensure!(
            keys.len() + measures.len() == width,
            "aggregate width mismatch"
        );
        key_types = keys.iter().map(|key| key.ty).collect();
        let emitted = group::emit(&mut e, q, measures, keys, &fields, &live)?;
        start.push_str(&emitted.start);
        averages = emitted.averages;
    } else if aggregate {
        ensure!(measures.len() == width, "aggregate width mismatch");
        present.resize(width, None);
        let mut auxiliary = width;
        for (i, (op, arg)) in measures.into_iter().enumerate() {
            initial.push(if matches!(op, "count" | "avg") {
                0
            } else {
                i64::MIN
            });
            let (v, valid) = if let Some(x) = arg {
                let field = e.project(q, x, &fields, &live)?;
                if op != "count" && field.ty != SlotType::Integer {
                    return Err(Unsupported.into());
                }
                let valid = e.valid(&field);
                (field.value, valid)
            } else {
                ensure!(op == "count", "aggregate operand required");
                ("1".into(), "true".into())
            };
            let include = e.both(&live, &valid);
            if op == "avg" {
                // Count only active non-null operands, independently per AVG.
                let index = auxiliary;
                auxiliary += 1;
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
                let sum = e.temp(format!("bitcast i64 {acc} to double"));
                let operand = e.temp(format!("sitofp i64 {v} to double"));
                let next = e.temp(format!("fadd double {sum}, {operand}"));
                e.temp(format!("bitcast double {next} to i64"))
            } else {
                let seen_index = auxiliary;
                auxiliary += 1;
                present[i] = Some(seen_index);
                let seen = format!("%present{i}");
                let next_seen = e.choose(&include, "1", seen.as_str());
                accumulator(
                    &mut start,
                    &mut phis,
                    &mut end,
                    &format!("present{i}"),
                    &next_seen,
                    seen_index,
                    cursor,
                );
                let empty = e.test("eq", seen.as_str(), "0");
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
        initial.resize(auxiliary, 0);
    } else {
        if fields.iter().any(|f| f.ty == SlotType::SkippedBytes) {
            return Err(Unsupported.into());
        }
        ensure!(fields.len() == width, "output width mismatch");
        let legacy_rows = !matches!(layout, Layout::Words(_))
            && fields.iter().all(|field| {
                matches!(
                    field.ty,
                    SlotType::Integer
                        | SlotType::Boolean
                        | SlotType::RequiredBigInt
                        | SlotType::BigInt
                ) && (field.ty != SlotType::BigInt || field.required)
            });
        if post || legacy_rows {
            for field in &fields {
                if !matches!(
                    field.ty,
                    SlotType::Integer
                        | SlotType::Boolean
                        | SlotType::RequiredBigInt
                        | SlotType::BigInt
                ) || (field.ty == SlotType::BigInt && !field.required)
                {
                    return Err(Unsupported.into());
                }
            }
            row_stride = width + 1;
            let base = e.temp(format!("mul i64 %i, {row_stride}"));
            let keep = e.temp(format!("zext i1 {live} to i64"));
            let keep_ptr = e.temp(format!("getelementptr i64, ptr %out, i64 {base}"));
            e.body
                .push_str(&format!("  store i64 {keep}, ptr {keep_ptr}, align 8\n"));
            for (i, field) in fields.iter().enumerate() {
                let value = if field.required {
                    field.value.clone()
                } else {
                    let valid = e.valid(field);
                    e.choose(&valid, &field.value, NULL)
                };
                let index = e.temp(format!("add i64 {base}, {}", i + 1));
                let pointer = e.temp(format!("getelementptr i64, ptr %out, i64 {index}"));
                e.body
                    .push_str(&format!("  store i64 {value}, ptr {pointer}, align 8\n"));
            }
        } else {
            row_stride = fields.iter().try_fold(1usize, |stride, field| {
                stride
                    .checked_add(if matches!(field.ty, SlotType::Text | SlotType::Bytes) {
                        3
                    } else {
                        2
                    })
                    .context("output stride overflow")
            })?;
            for field in &fields {
                if matches!(field.ty, SlotType::Text | SlotType::Bytes) {
                    let text = e.text_of(field)?;
                    match text.cost {
                        variable::DYNAMIC_ROW_TEXT if cursor => {
                            row_text_factor = row_text_factor
                                .checked_add(
                                    text.encoding.cost(1).context("text encoding overflow")?,
                                )
                                .context("text output size overflow")?;
                        }
                        variable::DYNAMIC_PREFIX_TEXT if cursor => {
                            prefix_text_factor = prefix_text_factor
                                .checked_add(
                                    text.encoding.cost(1).context("text encoding overflow")?,
                                )
                                .context("text output size overflow")?;
                        }
                        cost => {
                            text_per_row = text_per_row
                                .checked_add(cost)
                                .context("text output size overflow")?;
                        }
                    }
                }
            }
            let base = e.temp(format!("mul i64 %i, {row_stride}"));
            let keep = e.temp(format!("zext i1 {live} to i64"));
            let keep_ptr = e.temp(format!("getelementptr i64, ptr %out, i64 {base}"));
            e.body
                .push_str(&format!("  store i64 {keep}, ptr {keep_ptr}, align 8\n"));
            let has_text =
                text_per_row != 0 || (cursor && (row_text_factor != 0 || prefix_text_factor != 0));
            let heap_base = if !has_text {
                "0".to_owned()
            } else if cursor {
                let words = e.temp(format!("mul i64 %rowlimit, {row_stride}"));
                e.temp(format!("mul i64 {words}, 8"))
            } else {
                let words = e.temp(format!("mul i64 %n, {row_stride}"));
                e.temp(format!("mul i64 {words}, 8"))
            };
            let row_text = if cursor {
                "%arena_used".to_owned()
            } else if has_text {
                e.temp(format!("mul i64 %i, {text_per_row}"))
            } else {
                "0".to_owned()
            };
            let text_capacity = if cursor {
                "%arena".to_owned()
            } else if has_text {
                e.temp(format!("mul i64 %n, {text_per_row}"))
            } else {
                "0".to_owned()
            };
            let mut field_offset = 1usize;
            let mut text_offset = 0usize;
            for field in &fields {
                let valid = e.valid(field);
                let valid_word = e.temp(format!("zext i1 {valid} to i64"));
                if matches!(field.ty, SlotType::Text | SlotType::Bytes) {
                    let text = e.text_of(field)?;
                    let relative = if cursor {
                        e.temp(format!("add i64 {cursor_arena_used}, 0"))
                    } else {
                        e.temp(format!("add i64 {row_text}, {text_offset}"))
                    };
                    let offset = e.temp(format!("add i64 {heap_base}, {relative}"));
                    let end = if cursor {
                        relative.clone()
                    } else {
                        e.temp(format!("add i64 {relative}, {}", text.cost))
                    };
                    let beyond = e.test("ugt", &end, &text_capacity);
                    record::guard(&mut e, &beyond, record::TEXT_LIMIT);
                    let destination_capacity = if cursor {
                        e.temp(format!("sub i64 {text_capacity}, {relative}"))
                    } else {
                        text.cost.to_string()
                    };
                    let destination = e.temp(format!("getelementptr i8, ptr %out, i64 {offset}"));
                    let copied = e.temp(format!(
                        "call i64 @loom_jit_text_copy(ptr {destination}, i64 {destination_capacity}, ptr {}, i64 {}, i64 {})",
                        text.address, text.len, text.encoding.code()
                    ));
                    let invalid = e.temp(format!("icmp eq i64 {copied}, -1"));
                    record::guard(&mut e, &invalid, record::TEXT_INVALID);
                    let limited = e.temp(format!("icmp slt i64 {copied}, 0"));
                    record::guard(&mut e, &limited, record::TEXT_LIMIT);
                    for (column, value) in [
                        (field_offset, offset.clone()),
                        (field_offset + 1, copied.clone()),
                        (field_offset + 2, valid_word.clone()),
                    ] {
                        let index = e.temp(format!("add i64 {base}, {column}"));
                        let pointer = e.temp(format!("getelementptr i64, ptr %out, i64 {index}"));
                        e.body
                            .push_str(&format!("  store i64 {value}, ptr {pointer}, align 8\n"));
                    }
                    field_layout.push(FieldLayout {
                        value: field_offset,
                        valid: Some(field_offset + 2),
                        len: Some(field_offset + 1),
                    });
                    field_offset += 3;
                    if cursor {
                        cursor_arena_used = e.temp(format!("add i64 {relative}, {copied}"));
                    } else {
                        text_offset = text_offset
                            .checked_add(text.cost)
                            .context("text output size overflow")?;
                    }
                } else {
                    for (column, value) in [
                        (field_offset, field.value.clone()),
                        (field_offset + 1, valid_word.clone()),
                    ] {
                        let index = e.temp(format!("add i64 {base}, {column}"));
                        let pointer = e.temp(format!("getelementptr i64, ptr %out, i64 {index}"));
                        e.body
                            .push_str(&format!("  store i64 {value}, ptr {pointer}, align 8\n"));
                    }
                    field_layout.push(FieldLayout {
                        value: field_offset,
                        valid: Some(field_offset + 1),
                        len: None,
                    });
                    field_offset += 2;
                }
            }
            ensure!(
                field_offset == row_stride && (cursor || text_offset == text_per_row),
                "output layout mismatch"
            );
        }
    }
    if cursor {
        e.body.push_str(&format!(
            "  %arena_used_next = add i64 {cursor_arena_used}, 0\n"
        ));
    }
    let types = if aggregate {
        key_types
            .iter()
            .copied()
            .chain(measure_ops.into_iter().map(|_| SlotType::Integer))
            .collect::<Vec<_>>()
    } else {
        fields.iter().map(|field| field.ty).collect::<Vec<_>>()
    };
    if post && (!aggregate || !grouping.is_empty()) {
        let output_averages = averages
            .iter()
            .map(|index| grouping.len() + index)
            .collect::<Vec<_>>();
        end.push_str(&sort::emit(
            &types,
            &output_averages,
            !grouping.is_empty(),
            &sort_keys,
            fetch,
        ));
    }
    let body = e.body;
    let globals = e.globals;
    let ir = if cursor {
        variable::loop_ir(&start, &phis, &body, &end)
    } else {
        loop_ir(record::INTRINSICS, &start, &phis, &body, &end)
    };
    let ir = format!("{globals}{ir}");
    Ok(Kernel {
        layout,
        ir,
        width,
        types,
        aggregate,
        post,
        sorted: sort.is_some(),
        fetch,
        group_keys: grouping.len(),
        key_types,
        averages,
        initial,
        output_mapping,
        field_layout,
        row_stride,
        text_per_row,
        row_text_factor,
        prefix_text_factor,
        present,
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
        r#"; loom-jit-loop ABI 2: independent validity bits and owned text arena
{intrinsics}define i32 @loom_jit_loop(ptr %data, i64 %n, ptr %out) {{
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

fn variable_arena(kernel: &Kernel, data: &[u8], rows: usize, limits: &Limits) -> Result<usize> {
    let row = data
        .len()
        .checked_mul(kernel.row_text_factor)
        .context("variable text output size overflow")?;
    let prefix = rows
        .checked_mul(data.len())
        .and_then(|size| size.checked_mul(kernel.prefix_text_factor))
        .context("prefix text output size overflow")?;
    let literals = rows
        .checked_mul(kernel.text_per_row)
        .context("literal text output size overflow")?;
    let upper = row
        .checked_add(prefix)
        .and_then(|size| size.checked_add(literals))
        .context("variable text output size overflow")?;
    Ok(upper.min(limits.max_bytes))
}

pub(super) fn run(q: &Query, limits: &Limits) -> Result<Execution> {
    let local;
    let kernel = match q.kernel {
        Some(kernel) => kernel,
        None => match preflight(q) {
            Ok(kernel) => {
                local = kernel;
                &local
            }
            Err(error) if error.is::<Unsupported>() => {
                let Some(input) = q.input else {
                    return Err(error);
                };
                if let Err(fixed_error) = engine::preflight_fixed_sum(q) {
                    return Err(if fixed_error.is::<Unsupported>() {
                        error
                    } else {
                        fixed_error
                    });
                }
                return engine::run_fixed_sum(q, input, limits);
            }
            Err(error) => return Err(error),
        },
    };
    let (source, rows) = bind(q, &kernel.layout, limits, true)?;
    if !matches!(kernel.layout, Layout::Variable(_)) {
        ensure!(
            (rows > 0
                || kernel.aggregate
                || matches!(
                    kernel.layout,
                    Layout::Records(_)
                        | Layout::TypedRecords(_)
                        | Layout::Values { .. }
                        | Layout::Words(_)
                        | Layout::Indexed(_)
                ))
                && rows <= limits.max_steps,
            "step budget exceeded"
        );
    }
    ensure!(
        !kernel.sorted
            || (kernel.aggregate && kernel.group_keys == 0)
            || rows <= limits.max_sort_rows,
        "sort row budget exceeded"
    );
    let width = kernel.width;
    let aggregate = kernel.aggregate;
    let grouped = kernel.group_keys != 0;
    let source_bytes = match &source {
        Source::Values(v) => v.len().checked_mul(8).context("input size overflow")?,
        _ => 0,
    };
    let mut capacity = rows.min(limits.max_groups);
    if grouped {
        let stride = width
            .checked_add(kernel.averages.len())
            .context("group stride overflow")?;
        let words_per_group = stride
            .checked_add(group::INDEX_WORDS_PER_GROUP)
            .and_then(|words| words.checked_add(if kernel.sorted { stride } else { 0 }))
            .context("group stride overflow")?;
        let bytes_per_group = words_per_group
            .checked_mul(8)
            .context("group size overflow")?;
        let available = limits
            .max_bytes
            .saturating_sub(source_bytes)
            .saturating_sub(group::METADATA * 8);
        capacity = capacity.min(available / bytes_per_group);
        let auxiliary_words = group::INDEX_WORDS_PER_GROUP + if kernel.sorted { stride } else { 0 };
        let scratch_capacity = limits.max_scratch_bytes / 8 / auxiliary_words;
        ensure!(
            rows == 0 || scratch_capacity != 0,
            "scratch byte budget exceeded"
        );
        capacity = capacity.min(scratch_capacity);
    }
    let variable_arena =
        if let (Layout::Variable(_), Source::Bytes(data)) = (&kernel.layout, &source) {
            variable_arena(kernel, data, rows, limits)?
        } else {
            0
        };
    let size = if grouped {
        let stride = width + kernel.averages.len();
        group::scratch_words(capacity, stride)
            .and_then(|size| {
                size.checked_add(if kernel.sorted {
                    sort::auxiliary_words(capacity, stride)?
                } else {
                    0
                })
            })
            .context("output size overflow")?
    } else if aggregate {
        kernel.initial.len()
    } else {
        let stride = if kernel.post {
            width + 1
        } else {
            kernel.row_stride
        };
        let size = rows.checked_mul(stride).context("output size overflow")?;
        let size = if kernel.sorted {
            let auxiliary = sort::auxiliary_words(rows, stride).context("output size overflow")?;
            size.checked_add(auxiliary)
                .context("output size overflow")?
        } else {
            size
        };

        if kernel.post {
            size.checked_add(sort::ROW_METADATA)
                .context("output size overflow")?
        } else {
            let text_bytes = if matches!(kernel.layout, Layout::Variable(_)) {
                variable_arena
            } else {
                rows.checked_mul(kernel.text_per_row)
                    .context("text output size overflow")?
            };
            let text_words = text_bytes
                .checked_add(7)
                .context("text output size overflow")?
                / 8;
            size.checked_add(text_words)
                .context("output size overflow")?
                .max(1)
        }
    };
    let scratch = size
        .checked_mul(8)
        .and_then(|size| size.checked_add(source_bytes))
        .context("materialization size overflow")?;
    ensure!(
        scratch <= limits.max_bytes,
        "materialization byte budget exceeded"
    );
    let retained_words = if grouped {
        group::index_words(capacity)
            .and_then(|words| {
                words.checked_add(if kernel.sorted {
                    sort::auxiliary_words(capacity, width + kernel.averages.len())?
                } else {
                    0
                })
            })
            .context("scratch size overflow")?
    } else if !aggregate && kernel.sorted {
        sort::auxiliary_words(rows, width + 1).context("scratch size overflow")?
    } else {
        0
    };
    let retained_scratch = retained_words
        .checked_mul(8)
        .context("scratch size overflow")?;
    ensure!(
        retained_scratch <= limits.max_scratch_bytes,
        "scratch byte budget exceeded"
    );
    let mut out = if grouped {
        let mut out = vec![0_i64; size];
        out[0] = if rows == 0 { 0 } else { capacity as i64 };
        out[1] = (limits.max_steps - rows).min(i64::MAX as usize) as i64;
        out
    } else if aggregate {
        kernel.initial.clone()
    } else {
        vec![0_i64; size]
    };
    if kernel.post && !aggregate {
        let metadata = sort::metadata_offset(rows, width + 1, kernel.sorted)
            .context("output metadata offset overflow")?;
        out[metadata] = (limits.max_steps - rows).min(i64::MAX as usize) as i64;
    }
    let mut native_rows = None;
    let hit = if let (Layout::Variable(layout), Source::Bytes(data)) = (&kernel.layout, &source) {
        let mut budget = variable::Budget {
            steps: limits.max_steps,
            cap: layout.max_bytes,
            text: layout.max_bytes.min(limits.max_bytes),
        };
        let progress =
            kernel.consume_buffered(data, &mut out, &mut budget, rows, variable_arena)?;
        if progress.need != 0 {
            return Err(layout.truncated(progress.rows, progress.field));
        }
        ensure!(
            progress.used == data.len(),
            "trailing bytes after last record"
        );
        native_rows = Some(progress.rows);
        progress.hit
    } else if rows == 0
        && matches!(
            kernel.layout,
            Layout::Records(_)
                | Layout::TypedRecords(_)
                | Layout::Values { .. }
                | Layout::Words(_)
                | Layout::Indexed(_)
        )
    {
        false
    } else {
        engine::invoke(kernel, &source, rows, &mut out, 0)?
    };
    finish_with_rows(kernel, limits, scratch, &out, hit, native_rows)
}

fn finish_with_rows(
    kernel: &Kernel,
    limits: &Limits,
    scratch: usize,
    out: &[i64],
    hit: bool,
    native_rows: Option<usize>,
) -> Result<Execution> {
    let width = kernel.width;
    let aggregate = kernel.aggregate;
    let grouped = kernel.group_keys != 0;
    let group_stride = width + kernel.averages.len();
    let groups = if grouped {
        let groups = usize::try_from(out[2]).context("invalid native group count")?;
        let capacity = usize::try_from(out[0]).context("invalid native group capacity")?;
        let data_end =
            group::index_offset(capacity, group_stride).context("invalid native group layout")?;
        ensure!(
            groups <= capacity && data_end <= out.len(),
            "invalid native group count"
        );
        groups
    } else {
        0
    };
    let global_count = if aggregate && !grouped {
        fetched_rows(1, kernel.fetch)
    } else {
        0
    };
    let row_count = if kernel.post && !aggregate {
        let count = usize::try_from(*out.last().context("missing native row count")?)
            .context("invalid native row count")?;
        let storage_words = out.len() - sort::ROW_METADATA;
        let storage_rows = storage_words / (width + 1) / if kernel.sorted { 2 } else { 1 };
        ensure!(count <= storage_rows, "invalid native row count");
        count
    } else {
        native_rows.unwrap_or(usize::MAX)
    };
    let legacy_rows = kernel.post || kernel.field_layout.is_empty();
    let row_stride = if legacy_rows {
        width + 1
    } else {
        kernel.row_stride
    };
    let accepted = if grouped {
        groups
    } else if aggregate {
        global_count
    } else {
        out.chunks_exact(row_stride)
            .take(row_count)
            .filter(|r| r[0] != 0)
            .count()
    };
    let output_width = kernel.output_mapping.as_ref().map_or(width, Vec::len);
    limits.check_output(accepted, output_width, scratch)?;
    let rows = if grouped {
        (0..groups)
            .map(|group| {
                let base = group::METADATA + group * group_stride;
                let mut row = out[base..base + kernel.group_keys]
                    .iter()
                    .zip(&kernel.key_types)
                    .map(|(&v, &ty)| legacy_cell(v, ty))
                    .chain(
                        out[base + kernel.group_keys..base + width]
                            .iter()
                            .map(|&v| legacy_cell(v, SlotType::Integer)),
                    )
                    .collect::<Vec<_>>();
                for (j, &i) in kernel.averages.iter().enumerate() {
                    let count = out[base + width + j];
                    row[kernel.group_keys + i] = if count == 0 {
                        Cell::Null
                    } else {
                        Cell::double(
                            f64::from_bits(out[base + kernel.group_keys + i] as u64) / count as f64,
                        )?
                    };
                }
                Ok(row)
            })
            .collect::<Result<Vec<_>>>()?
    } else if aggregate {
        let mut row = out[..width]
            .iter()
            .enumerate()
            .map(|(i, &v)| {
                let valid = kernel.present[i].is_none_or(|slot| out[slot] != 0);
                cell(v, valid, SlotType::Integer)
            })
            .collect::<Result<Vec<_>>>()?;
        for (j, &i) in kernel.averages.iter().enumerate() {
            let count_slot = width + j + kernel.present[..i].iter().flatten().count();
            let count = out[count_slot];
            row[i] = if count == 0 {
                Cell::Null
            } else {
                Cell::double(f64::from_bits(out[i] as u64) / count as f64)?
            };
        }
        if global_count == 0 {
            vec![]
        } else {
            vec![row]
        }
    } else {
        let byte_len = out
            .len()
            .checked_mul(8)
            .context("native result size overflow")?;
        // SAFETY: `out` is contiguous initialized i64 storage. The byte view is
        // immutable and cloned into owned Cells before this function returns.
        let bytes = unsafe { std::slice::from_raw_parts(out.as_ptr().cast::<u8>(), byte_len) };
        out.chunks_exact(row_stride)
            .take(row_count)
            .filter(|r| r[0] != 0)
            .map(|r| {
                if let Some(mapping) = &kernel.output_mapping {
                    Ok(mapping
                        .iter()
                        .map(|&index| legacy_cell(r[index + 1], kernel.types[index]))
                        .collect::<Vec<_>>())
                } else if legacy_rows {
                    Ok(r[1..]
                        .iter()
                        .zip(&kernel.types)
                        .map(|(&v, &ty)| legacy_cell(v, ty))
                        .collect::<Vec<_>>())
                } else {
                    kernel
                        .types
                        .iter()
                        .zip(&kernel.field_layout)
                        .map(|(&ty, &layout)| {
                            if matches!(ty, SlotType::Text | SlotType::Bytes) {
                                text_cell(bytes, r, layout)
                            } else {
                                cell(
                                    r[layout.value],
                                    layout.valid.is_none_or(|index| r[index] != 0),
                                    ty,
                                )
                            }
                        })
                        .collect()
                }
            })
            .collect::<Result<Vec<_>>>()?
    };
    Ok(Execution {
        rows,
        cache_hit: Some(hit),
    })
}

fn fetched_rows(rows: usize, fetch: Option<sort::Fetch>) -> usize {
    let Some(fetch) = fetch else {
        return rows;
    };
    let offset = usize::try_from(fetch.offset).unwrap_or(usize::MAX);
    let count = usize::try_from(fetch.count).unwrap_or(usize::MAX);
    rows.saturating_sub(offset).min(count)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn verified_fold_steps_are_supported_even_for_seed_only_input() -> Result<()> {
        use Op::*;
        for next in [
            [ReadI8, ReadI8, Add],
            [Previous, ReadI8, Xor],
            [Previous, ReadI16Le, Add],
        ] {
            let bytes = program::encode_input(&[ReadI32Le], &next).map_err(anyhow::Error::msg)?;
            let checked = loom_decode::validate_plan(&bytes, 0).map_err(anyhow::Error::msg)?;
            let decoder = Decoder::Fold(program::verify_input(&bytes).map_err(anyhow::Error::msg)?);
            let query = Query::from_checked(checked.into(), Some(&decoder), None);
            query.prepare_jit()?;
            query.prepare_jit()?;
            let stride: usize = next
                .iter()
                .map(|op| match op {
                    ReadI16Le => 2,
                    ReadI8 | ReadU8 => 1,
                    _ => 0,
                })
                .sum();
            let data = [7i32.to_le_bytes().as_slice(), &vec![1; stride * 2]].concat();
            let query = Query::from_checked(query.checked.clone(), Some(&decoder), Some(&data));
            assert_eq!(query.run(&Limits::default())?.rows.len(), 3);
        }
        Ok(())
    }
}
