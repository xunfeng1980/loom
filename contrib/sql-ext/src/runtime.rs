//! Stream the closed subset checked by the frontend or the portable loader. Materializing operators
//! share a cumulative budget, including both inputs and all output rows.
pub(crate) mod streaming;

use crate::{
    distribution::Decoder,
    value::{argument, expression_steps, index},
    Cell, Limits, Query,
};
use anyhow::{bail, ensure, Context, Result};
use loom_substrait_scan::program::{self, Op};
use prost::Message;
use std::{
    cell::Cell as Counter,
    cmp::Ordering,
    collections::{BinaryHeap, HashMap},
};
use substrait_prost::{
    self as pb,
    expression::RexType,
    plan_rel,
    read_rel::ReadType,
    rel::RelType as R,
    rel_common::EmitKind,
    sort_field::{SortDirection as D, SortKind},
    Expression, Plan, PlanRel, Rel, RelRoot,
};
use Cell::*;

type Sink<'a> = dyn FnMut(&[Cell]) -> Result<()> + 'a;
struct Budget<'a> {
    limits: &'a Limits,
    steps: Counter<usize>,
    bytes: Counter<usize>,
    build: Counter<usize>,
    groups: Counter<usize>,
    sort: Counter<usize>,
}
fn charge(counter: &Counter<usize>, amount: usize, max: usize, label: &str) -> Result<()> {
    let next = counter
        .get()
        .checked_add(amount)
        .context("budget overflow")?;
    ensure!(next <= max, "{label} budget exceeded");
    counter.set(next);
    Ok(())
}
impl Budget<'_> {
    fn steps(&self, n: usize) -> Result<()> {
        charge(&self.steps, n, self.limits.max_steps, "step")
    }
    fn store(&self, row: &[Cell], extra: usize) -> Result<()> {
        charge(
            &self.bytes,
            row_cost(row) + extra,
            self.limits.max_bytes,
            "materialization byte",
        )
    }
}
fn row_cost(row: &[Cell]) -> usize {
    let text: usize = row
        .iter()
        .map(|c| if let Text(t) = c { t.len() } else { 0 })
        .sum();
    64 + std::mem::size_of_val(row) + text
}

struct SortKey {
    index: usize,
    descending: bool,
    nulls_first: bool,
}
fn compare(keys: &[SortKey], a: &[Cell], b: &[Cell]) -> Ordering {
    for k in keys {
        let (l, r) = (&a[k.index], &b[k.index]);
        let reverse = if *l == Null || *r == Null {
            !k.nulls_first
        } else {
            k.descending
        };
        let order = if reverse { r.cmp(l) } else { l.cmp(r) };
        if order != Ordering::Equal {
            return order;
        }
    }
    Ordering::Equal
}

// A full heap exposes the worst retained row. Break ties by input
// position so a limited sort agrees with truncating the stable full sort.
struct Ranked<'a> {
    keys: &'a [SortKey],
    row: Vec<Cell>,
    position: usize,
    reserved: usize,
}
impl Ord for Ranked<'_> {
    fn cmp(&self, other: &Self) -> Ordering {
        compare(self.keys, &self.row, &other.row).then(self.position.cmp(&other.position))
    }
}
impl PartialOrd for Ranked<'_> {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}
impl PartialEq for Ranked<'_> {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other) == Ordering::Equal
    }
}
impl Eq for Ranked<'_> {}

pub(crate) fn mapping(a: &pb::AggregateRel) -> Result<&[i32]> {
    let Some(EmitKind::Emit(e)) = a.common.as_ref().and_then(|c| c.emit_kind.as_ref()) else {
        bail!("missing aggregate mapping")
    };
    Ok(&e.output_mapping)
}
fn child(r: Option<&Rel>) -> Result<&Rel> {
    r.context("missing input")
}
fn width(r: &Rel) -> Result<usize> {
    Ok(match r.rel_type.as_ref().context("missing relation")? {
        R::Read(x) => x
            .base_schema
            .as_ref()
            .context("missing schema")?
            .names
            .len(),
        R::Filter(x) => width(child(x.input.as_deref())?)?,
        R::Fetch(x) => width(child(x.input.as_deref())?)?,
        R::Sort(x) => width(child(x.input.as_deref())?)?,
        R::Project(x) => x.expressions.len(),
        R::Aggregate(x) => mapping(x)?.len(),
        R::Join(x) => width(child(x.left.as_deref())?)? + width(child(x.right.as_deref())?)?,
        _ => bail!("unsupported relation"),
    })
}
#[derive(Clone)]
struct State {
    value: Cell,
    count: i64,
}
struct Measure<'a> {
    op: &'a str,
    expr: Option<&'a Expression>,
}
impl State {
    fn add(&mut self, m: &Measure, v: Cell) -> Result<()> {
        if v == Null {
            return Ok(());
        }
        self.count = self
            .count
            .checked_add(1)
            .context("aggregate count overflow")?;
        self.value = match (m.op, &self.value, v) {
            ("count", _, _) => return Ok(()),
            (_, Null, v) => v,
            ("min", old, v) => old.clone().min(v),
            ("max", old, v) => old.clone().max(v),
            ("sum", Int(a), Int(b)) => Int(a.checked_add(b).context("BIGINT overflow")?),
            ("sum" | "avg", Float(a), Float(b)) => Cell::float(a.get() + b.get())?,
            ("sum" | "avg", Double(a), Double(b)) => Cell::double(a.get() + b.get())?,
            _ => bail!("unsupported aggregate type"),
        };
        Ok(())
    }
    fn finish(self, m: &Measure) -> Result<Cell> {
        match (m.op, self.value) {
            ("count", _) => Ok(Int(self.count)),
            ("avg", Float(v)) => Cell::float(v.get() / self.count as f32),
            ("avg", Double(v)) => Cell::double(v.get() / self.count as f64),
            (_, v) => Ok(v),
        }
    }
}

impl Query<'_> {
    pub(crate) fn interpret(&self, limits: &Limits) -> Result<Vec<Vec<Cell>>> {
        let b = Budget {
            limits,
            steps: Counter::new(0),
            bytes: Counter::new(0),
            build: Counter::new(0),
            groups: Counter::new(0),
            sort: Counter::new(0),
        };
        let mut output = vec![];
        let width = self.columns()?.len();
        self.visit(child(self.checked.root().input.as_ref())?, &b, &mut |row| {
            ensure!(row.len() == width, "result schema mismatch");
            ensure!(
                output.len() < limits.max_cells / width,
                "result cell budget exceeded"
            );
            b.store(row, 0)?;
            output.push(row.to_vec());
            Ok(())
        })?;
        Ok(output)
    }

    // The native and interpreted paths both recheck the exact input leaf.
    pub(crate) fn leaf(&self, rel: &Rel) -> Vec<u8> {
        let root = RelRoot {
            input: Some(rel.clone()),
            names: match &rel.rel_type {
                Some(R::Read(r)) => r
                    .base_schema
                    .as_ref()
                    .map(|s| s.names.clone())
                    .unwrap_or_default(),
                _ => vec![],
            },
        };
        let leaf = Plan {
            version: self.checked.plan().version.clone(),
            expected_type_urls: self.checked.plan().expected_type_urls.clone(),
            relations: vec![PlanRel {
                rel_type: Some(plan_rel::RelType::Root(root)),
                ..Default::default()
            }],
            ..Default::default()
        };
        leaf.encode_to_vec()
    }

    fn eval_charged(&self, x: &Expression, row: &[Cell], b: &Budget) -> Result<Cell> {
        b.steps(expression_steps(x)?)?;
        self.eval(x, row)
    }

    pub(crate) fn program(&self, rel: &Rel) -> Result<program::Program> {
        let input = self.input.context("missing input")?;
        if let Some(Decoder::Fold(decoder)) = self.decoder {
            return decoder.bind(input).map_err(anyhow::Error::msg);
        }
        let p = program::verify(&self.leaf(rel)).map_err(anyhow::Error::msg)?;
        self.check_pinned(&p)?;
        Ok(p)
    }

    pub(crate) fn check_pinned(&self, p: &program::Program) -> Result<()> {
        let input = self.input.context("missing input")?;
        ensure!(
            input.len() as u64 == p.size && blake3::hash(input) == p.hash,
            "DecodeScan input digest mismatch"
        );
        Ok(())
    }

    fn records(
        &self,
        input: &loom_substrait_scan::record::Input,
        b: &Budget,
        emit: &mut Sink<'_>,
    ) -> Result<()> {
        let mut row = Vec::with_capacity(input.columns().len());
        let data = self.input.context("missing input")?;
        let text_limit = b.limits.max_bytes.saturating_sub(b.bytes.get());
        let (header_steps, row_steps) = input.step_cost();
        b.steps(header_steps)?;
        input
            .visit(data, b.limits.max_steps, text_limit, |values| {
                b.steps(row_steps).map_err(|e| e.to_string())?;
                record_cells(values, &mut row)?;
                emit(&row).map_err(|e| e.to_string())
            })
            .map_err(anyhow::Error::msg)
    }

    fn aggregate(&self, a: &pb::AggregateRel, b: &Budget, emit: &mut Sink<'_>) -> Result<()> {
        let measures = a
            .measures
            .iter()
            .map(|m| {
                let f = m.measure.as_ref().context("missing measure")?;
                Ok(Measure {
                    op: self.op(f.function_reference)?,
                    expr: f.arguments.first().map(argument).transpose()?,
                })
            })
            .collect::<Result<Vec<_>>>()?;
        let init = || {
            vec![
                State {
                    value: Null,
                    count: 0
                };
                measures.len()
            ]
        };
        let grouped = !a.grouping_expressions.is_empty();
        let mut groups = Vec::new();
        let mut lookup = HashMap::<Vec<Cell>, usize>::new();
        if !grouped {
            groups.push((vec![], init()))
        }
        let mut keys = Vec::with_capacity(a.grouping_expressions.len());
        self.visit(child(a.input.as_deref())?, b, &mut |row| {
            b.steps(1)?;
            let i = if grouped {
                keys.clear();
                for e in &a.grouping_expressions {
                    keys.push(self.eval_charged(e, row, b)?)
                }
                if let Some(&i) = lookup.get(&keys) {
                    i
                } else {
                    charge(&b.groups, 1, b.limits.max_groups, "group")?;
                    b.store(
                        &keys,
                        128 + std::mem::size_of_val(keys.as_slice())
                            + measures.len() * std::mem::size_of::<State>(),
                    )?;
                    let i = groups.len();
                    lookup.insert(keys.clone(), i);
                    groups.push((keys.clone(), init()));
                    i
                }
            } else {
                0
            };
            for (state, m) in groups[i].1.iter_mut().zip(&measures) {
                let v = match m.expr {
                    Some(x) => self.eval_charged(x, row, b)?,
                    None => Bool(true),
                };
                state.add(m, v)?;
            }
            Ok(())
        })?;
        let map = mapping(a)?;
        for (mut keys, states) in groups {
            b.steps(1)?;
            for (s, m) in states.into_iter().zip(&measures) {
                keys.push(s.finish(m)?)
            }
            let row = map
                .iter()
                .map(|&i| {
                    keys.get(i as usize)
                        .cloned()
                        .context("bad aggregate mapping")
                })
                .collect::<Result<Vec<_>>>()?;
            emit(&row)?
        }
        Ok(())
    }

    pub(crate) fn join_keys(
        &self,
        x: &Expression,
        split: usize,
        pairs: &mut Vec<(usize, usize)>,
    ) -> Result<()> {
        let Some(RexType::ScalarFunction(f)) = &x.rex_type else {
            bail!("missing key comparison")
        };
        let [a, b] = f.arguments.as_slice() else {
            bail!("expected binary join condition")
        };
        let (a, b) = (argument(a)?, argument(b)?);
        match self.op(f.function_reference)? {
            "and" => {
                self.join_keys(a, split, pairs)?;
                self.join_keys(b, split, pairs)?
            }
            "equal" => {
                let (i, j) = (index(a)?, index(b)?);
                let (l, r) = (i.min(j), i.max(j));
                ensure!(l < split && r >= split, "invalid join key");
                pairs.push((l, r - split))
            }
            _ => bail!("unsupported join condition"),
        }
        Ok(())
    }
    fn join(&self, j: &pb::JoinRel, b: &Budget, emit: &mut Sink<'_>) -> Result<()> {
        let (left, right) = (child(j.left.as_deref())?, child(j.right.as_deref())?);
        let (lw, rw) = (width(left)?, width(right)?);
        let mut keys = vec![];
        self.join_keys(
            j.expression.as_deref().context("missing join condition")?,
            lw,
            &mut keys,
        )?;
        let mut table = HashMap::<Vec<Cell>, Vec<Vec<Cell>>>::new();
        let mut key = Vec::with_capacity(keys.len());
        self.visit(right, b, &mut |row| {
            b.steps(1)?;
            charge(&b.build, 1, b.limits.max_build_rows, "join build row")?;
            key.clear();
            for &(_, r) in &keys {
                if row[r] == Null {
                    return Ok(());
                }
                key.push(row[r].clone())
            }
            b.store(row, 128 + std::mem::size_of_val(key.as_slice()))?;
            table.entry(key.clone()).or_default().push(row.to_vec());
            Ok(())
        })?;
        let mut out = Vec::with_capacity(lw + rw);
        self.visit(left, b, &mut |row| {
            b.steps(1)?;
            key.clear();
            for &(l, _) in &keys {
                key.push(row[l].clone())
            }
            out.clear();
            out.extend_from_slice(row);
            if let Some(matches) = table.get(&key) {
                b.steps(matches.len())?;
                for r in matches {
                    out.truncate(lw);
                    out.extend_from_slice(r);
                    emit(&out)?
                }
            } else if j.r#type() == pb::join_rel::JoinType::Left {
                b.steps(1)?;
                out.resize(lw + rw, Null);
                emit(&out)?
            }
            Ok(())
        })
    }

    fn sort(
        &self,
        s: &pb::SortRel,
        b: &Budget,
        limit: Option<usize>,
        emit: &mut Sink<'_>,
    ) -> Result<()> {
        let mut keys = vec![];
        for field in &s.sorts {
            let Some(SortKind::Direction(d)) = field.sort_kind else {
                bail!("missing direction")
            };
            let d = D::try_from(d)?;
            keys.push(SortKey {
                index: index(field.expr.as_ref().context("missing sort key")?)?,
                descending: matches!(d, D::DescNullsFirst | D::DescNullsLast),
                nulls_first: matches!(d, D::DescNullsFirst | D::AscNullsFirst),
            });
        }
        if let Some(n) = limit {
            let mut heap = BinaryHeap::new();
            let mut position = 0;
            self.visit(child(s.input.as_deref())?, b, &mut |row| {
                b.steps(2)?;
                position += 1;
                if heap.len() < n {
                    charge(&b.sort, 1, b.limits.max_sort_rows, "sort row")?;
                    b.store(row, 0)?;
                    heap.push(Ranked {
                        keys: &keys,
                        row: row.to_vec(),
                        position,
                        reserved: row_cost(row),
                    });
                } else if let Some(mut worst) = heap.peek_mut() {
                    if compare(&keys, row, &worst.row) == Ordering::Less {
                        let size = row_cost(row);
                        if size > worst.reserved {
                            charge(
                                &b.bytes,
                                size - worst.reserved,
                                b.limits.max_bytes,
                                "materialization byte",
                            )?;
                            worst.reserved = size;
                        }
                        worst.row.clone_from_slice(row);
                        worst.position = position;
                    }
                }
                Ok(())
            })?;
            for item in heap.into_sorted_vec() {
                emit(&item.row)?
            }
            return Ok(());
        }
        let mut rows = vec![];
        self.visit(child(s.input.as_deref())?, b, &mut |row| {
            b.steps(1)?;
            charge(&b.sort, 1, b.limits.max_sort_rows, "sort row")?;
            b.store(row, 0)?;
            rows.push(row.to_vec());
            Ok(())
        })?;
        rows.sort_by(|a, b| compare(&keys, a, b));
        for row in rows {
            emit(&row)?
        }
        Ok(())
    }

    fn visit(&self, rel: &Rel, b: &Budget, emit: &mut Sink<'_>) -> Result<()> {
        match rel.rel_type.as_ref().context("missing relation")? {
            R::Read(read) => match read.read_type.as_ref().context("missing source")? {
                ReadType::VirtualTable(data) => {
                    b.steps(data.expressions.len())?;
                    for v in &data.expressions {
                        let row = v
                            .fields
                            .iter()
                            .map(|e| self.eval_charged(e, &[], b))
                            .collect::<Result<Vec<_>>>()?;
                        emit(&row)?
                    }
                    Ok(())
                }
                ReadType::ExtensionTable(_) => {
                    if let Some(Decoder::Record(input)) = self.decoder {
                        return self.records(input, b, emit);
                    }
                    let p = self.program(rel)?;
                    b.steps(p.rows as usize)?;
                    decode(&p, self.input.context("missing input")?, emit)
                }
                _ => bail!("unsupported source"),
            },
            R::Filter(f) => {
                let test = f.condition.as_deref().context("missing condition")?;
                self.visit(child(f.input.as_deref())?, b, &mut |row| {
                    b.steps(1)?;
                    if self.eval_charged(test, row, b)? == Bool(true) {
                        emit(row)?
                    }
                    Ok(())
                })
            }
            R::Project(p) => {
                let mut out = Vec::with_capacity(p.expressions.len());
                self.visit(child(p.input.as_deref())?, b, &mut |row| {
                    b.steps(1)?;
                    out.clear();
                    for x in &p.expressions {
                        out.push(self.eval_charged(x, row, b)?)
                    }
                    emit(&out)
                })
            }
            R::Aggregate(a) => self.aggregate(a, b, emit),
            R::Sort(s) => self.sort(s, b, None, emit),
            R::Join(j) => self.join(j, b, emit),
            R::Fetch(f) => {
                let Int(mut n) =
                    self.eval_charged(f.count_expr.as_deref().context("missing limit")?, &[], b)?
                else {
                    bail!("invalid limit")
                };
                let input = child(f.input.as_deref())?;
                if let Some(R::Sort(s)) = &input.rel_type {
                    return self.sort(s, b, Some(usize::try_from(n)?), emit);
                }
                self.visit(input, b, &mut |row| {
                    b.steps(1)?;
                    if n > 0 {
                        n -= 1;
                        emit(row)?
                    }
                    Ok(())
                })
            }
            _ => bail!("unsupported relation"),
        }
    }
}

pub(crate) fn decode(p: &program::Program, mut input: &[u8], emit: &mut Sink<'_>) -> Result<()> {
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
        emit(&[Int(i64::from(prev))])?;
    }
    ensure!(input.is_empty(), "trailing input bytes");
    Ok(())
}

// Shared by whole-buffer and incremental decoding. Previous is scoped to
// the logical stream, including across read boundaries and SQL windows.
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

fn record_cells(
    values: &[loom_substrait_scan::record::Value],
    row: &mut Vec<Cell>,
) -> Result<(), String> {
    use loom_substrait_scan::record::Value;
    row.clear();
    for v in values {
        row.push(match v {
            Value::Null => Null,
            Value::Int(i) => Int(*i),
            Value::Bool(v) => Bool(*v),
            Value::Float(v) => Cell::float(*v).map_err(|e| e.to_string())?,
            Value::Double(v) => Cell::double(*v).map_err(|e| e.to_string())?,
            Value::Text(s) => Text(s.as_str().into()),
        });
    }
    Ok(())
}
