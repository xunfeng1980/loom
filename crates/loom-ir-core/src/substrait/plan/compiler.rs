//! Relational lowering uses ordinal columns throughout. User names enter SQL
//! only at the authorized catalog boundary and at the final projection.
use super::{
    expr::{self, Functions},
    ident, quote, wire, Expr, Result,
};
use std::collections::HashSet;
use substrait_prost::{expression::RexType, plan_rel, r#type as ty, rel::RelType as R, *};

mod grouping;
mod joins;
mod names;
mod reads;
mod subquery;

const MAX_COLS: usize = 1024;
const MAX_SQL: usize = 4 << 20;

struct Query {
    sql: String,
    types: Vec<Type>,
}

impl Query {
    fn cols(&self, alias: &str) -> Vec<Expr> {
        self.types
            .iter()
            .enumerate()
            .map(|(n, t)| Expr {
                sql: format!("{alias}.c{n}"),
                ty: t.clone(),
            })
            .collect()
    }

    fn select(cols: Vec<Expr>, rest: String) -> Result<Self> {
        if cols.len() > MAX_COLS {
            return Err("column budget exceeded".into());
        }
        let (parts, types): (Vec<_>, Vec<_>) = cols
            .into_iter()
            .enumerate()
            .map(|(i, e)| (format!("{} AS c{i}", e.sql), e.ty))
            .unzip();
        // Preserve the cardinality of a zero-field relation inside a plan.
        let projection = if parts.is_empty() {
            "1 AS __empty".into()
        } else {
            parts.join(", ")
        };
        let sql = format!("SELECT {projection} {rest}");
        check_len(sql.len())?;
        Ok(Self { sql, types })
    }

    fn emit(self, common: Option<&RelCommon>) -> Result<Self> {
        let Some(rel_common::EmitKind::Emit(emit)) = common.and_then(|c| c.emit_kind.as_ref())
        else {
            return Ok(self);
        };
        check_width(emit.output_mapping.len())?;
        let cols = self.cols("src");
        let projection = emit
            .output_mapping
            .iter()
            .map(|&i| {
                cols.get(i as usize)
                    .cloned()
                    .ok_or_else(|| format!("invalid emit field {i}"))
            })
            .collect::<Result<_>>()?;
        Self::select(projection, format!("FROM ({}) src", self.sql))
    }
}

fn check_len(n: usize) -> Result<()> {
    if n > MAX_SQL {
        Err("plan SQL budget exceeded".into())
    } else {
        Ok(())
    }
}
fn check_width(n: usize) -> Result<()> {
    if n > MAX_COLS {
        Err("column budget exceeded".into())
    } else {
        Ok(())
    }
}

fn boolean(e: Expr) -> Result<String> {
    if !matches!(e.ty.kind, Some(ty::Kind::Bool(_))) {
        return Err("expected boolean expression".into());
    }
    Ok(e.sql)
}

fn same_type(a: &Type, b: &Type) -> Result<()> {
    if expr::make_nullable(a)? != expr::make_nullable(b)? {
        return Err("incompatible column types".into());
    }
    Ok(())
}

struct Planner<'a> {
    plan: &'a Plan,
    functions: Functions,
    tables: &'a [String],
    input: Option<&'a str>,
    bound_reads: usize,
    verify_leaf: fn(&[u8]) -> Result<()>,
    visiting: HashSet<usize>,
    outputs: Vec<Option<Vec<Type>>>,
    ctes: Vec<String>,
    bytes: usize,
    next: usize,
    depth: usize,
    outer: Vec<(Option<u32>, Vec<Expr>)>,
}

pub(super) fn compile(
    bytes: &[u8],
    tables: &[String],
    input: Option<&str>,
    root: usize,
    verify_leaf: fn(&[u8]) -> Result<()>,
) -> Result<String> {
    let plan = wire::decode(bytes)?;
    let v = plan.version.as_ref().ok_or("missing Plan.version")?;
    if (v.major_number, v.minor_number, v.patch_number) != (0, 110, 0) || !v.git_hash.is_empty() {
        return Err("expected Substrait 0.110.0".into());
    }
    if plan.relations.is_empty() || plan.relations.len() > 128 {
        return Err("expected 1..128 PlanRel entries".into());
    }
    match &plan.execution_behavior {
        Some(e) if e.variable_eval_mode == 0 => {
            return Err("unspecified variable evaluation mode".into())
        }
        // Older Loom physical sidecars predate the explicit behavior field.
        None if !crate::substrait::read_table(&plan).is_some_and(|r| {
            matches!(r.read_type, Some(read_rel::ReadType::ExtensionTable(_)))
                && r.filter.is_none()
                && r.projection.is_none()
                && r.common.is_none()
        }) =>
        {
            return Err("missing Plan.execution_behavior".into())
        }
        _ => (),
    }
    if let Some(a) = plan
        .advanced_extensions
        .as_ref()
        .and_then(|a| a.enhancement.as_ref())
    {
        if a.type_url != super::super::BINDINGS {
            return Err("unsupported plan enhancement".into());
        }
    }
    let mut planner = Planner {
        plan: &plan,
        functions: Functions::new(&plan)?,
        tables,
        input,
        bound_reads: 0,
        verify_leaf,
        visiting: HashSet::new(),
        outputs: vec![None; plan.relations.len()],
        ctes: vec![],
        bytes: 0,
        next: 0,
        depth: 0,
        outer: vec![],
    };
    let mut selected = None;
    let mut root_count = 0;
    for (i, entry) in plan.relations.iter().enumerate() {
        let types = planner.entry(i)?;
        if let Some(plan_rel::RelType::Root(r)) = &entry.rel_type {
            let fields = names::output(&types, &r.names)
                .map_err(|e| format!("relations[{i}].root.names: {e}"))?;
            if root_count == root {
                selected = Some((i, fields));
            }
            root_count += 1;
        }
    }
    let bindings = plan
        .advanced_extensions
        .as_ref()
        .and_then(|e| e.enhancement.as_ref())
        .is_some();
    if bindings && planner.bound_reads != 1 {
        return Err("Bindings requires exactly one physical read".into());
    }
    planner.functions.clear_bindings();
    let (index, fields) = selected.ok_or("missing or out-of-range result root")?;
    if fields.is_empty() {
        return Err("DuckDB requires at least one result column".into());
    }
    let sql = format!(
        "WITH {} SELECT {} FROM __loom_rel_{index}",
        planner.ctes.join(", "),
        fields.join(", ")
    );
    check_len(sql.len())?;
    Ok(sql)
}

impl Planner<'_> {
    fn alias(&mut self) -> String {
        self.next += 1;
        format!("t{}", self.next)
    }
    fn entry(&mut self, i: usize) -> Result<Vec<Type>> {
        if let Some(Some(types)) = self.outputs.get(i) {
            return Ok(types.clone());
        }
        if !self.visiting.insert(i) {
            return Err("cyclic ReferenceRel".into());
        }
        let item = self
            .plan
            .relations
            .get(i)
            .ok_or("reference ordinal out of range")?;
        let input = match &item.rel_type {
            Some(plan_rel::RelType::Root(r)) => r.input.as_ref(),
            Some(plan_rel::RelType::Rel(r)) => Some(r),
            None => None,
        };
        // Shared trees have their own scope, never capture an unrelated outer row.
        let outer = std::mem::take(&mut self.outer);
        let q = self
            .rel(input)
            .map_err(|e| format!("relations[{i}]: {e}"))?;
        self.outer = outer;
        self.bytes += q.sql.len();
        check_len(self.bytes)?;
        self.ctes.push(format!("__loom_rel_{i} AS ({})", q.sql));
        self.outputs[i] = Some(q.types.clone());
        self.visiting.remove(&i);
        Ok(q.types)
    }
    fn rel(&mut self, rel: Option<&Rel>) -> Result<Query> {
        self.depth += 1;
        if self.depth > 48 || self.next > 2048 {
            return Err("relation depth or count budget exceeded".into());
        }
        let r = rel
            .and_then(|v| v.rel_type.as_ref())
            .ok_or("missing input relation")?;
        let (q, c) = self.lower(r)?;
        self.depth -= 1;
        let out = q.emit(c)?;
        check_len(out.sql.len())?;
        Ok(out)
    }
    fn lower<'r>(&mut self, r: &'r R) -> Result<(Query, Option<&'r RelCommon>)> {
        let alias = self.alias();
        let out = match r {
            R::Read(x) => (self.read(x, &alias)?, &x.common),
            R::Reference(x) => {
                let types = self.entry(x.subtree_ordinal as usize)?;
                (
                    Query {
                        sql: format!("SELECT * FROM __loom_rel_{}", x.subtree_ordinal),
                        types,
                    },
                    &x.common,
                )
            }
            R::Filter(x) => {
                let q = self.rel(x.input.as_deref())?;
                let cols = q.cols(&alias);
                let cond = self.eval(
                    x.condition
                        .as_deref()
                        .ok_or("missing FilterRel.condition")?,
                    &cols,
                    &x.common,
                )?;
                let sql = format!("SELECT * FROM ({}) {alias} WHERE {}", q.sql, boolean(cond)?);
                (
                    Query {
                        sql,
                        types: q.types,
                    },
                    &x.common,
                )
            }
            R::Project(x) => {
                let q = self.rel(x.input.as_deref())?;
                check_width(q.types.len() + x.expressions.len())?;
                let cols = q.cols(&alias);
                let mut output = cols.clone();
                for (i, e) in x.expressions.iter().enumerate() {
                    self.prepare(e, &cols, &x.common)?;
                    output.push(
                        self.functions
                            .project_expr(e, &cols)
                            .map_err(|e| format!("project[{i}]: {e}"))?,
                    );
                }
                (
                    Query::select(output, format!("FROM ({}) {alias}", q.sql))?,
                    &x.common,
                )
            }
            R::Window(x) => {
                let q = self.rel(x.input.as_deref())?;
                let cols = q.cols(&alias);
                let mut output = cols.clone();
                if x.window_functions.is_empty() {
                    return Err("missing window functions".into());
                }
                check_width(cols.len() + x.window_functions.len())?;
                for e in &x.partition_expressions {
                    self.prepare(e, &cols, &x.common)?;
                }
                for e in x.sorts.iter().filter_map(|s| s.expr.as_ref()) {
                    self.prepare(e, &cols, &x.common)?;
                }
                for w in &x.window_functions {
                    for arg in &w.arguments {
                        if let Some(function_argument::ArgType::Value(e)) = &arg.arg_type {
                            self.prepare(e, &cols, &x.common)?;
                        }
                    }
                    output.push(self.functions.window(
                        w,
                        &cols,
                        &x.partition_expressions,
                        &x.sorts,
                    )?);
                }
                (
                    Query::select(output, format!("FROM ({}) {alias}", q.sql))?,
                    &x.common,
                )
            }
            R::Sort(x) => {
                let mut q = self.rel(x.input.as_deref())?;
                let sorts = self.sorts(&x.sorts, &q.cols(&alias), &x.common)?;
                q.sql = format!("SELECT * FROM ({}) {alias} ORDER BY {sorts}", q.sql);
                (q, &x.common)
            }
            R::Fetch(x) => {
                let mut q = self.rel(x.input.as_deref())?;
                let (count, offset) =
                    self.bounds(x.count_expr.as_deref(), x.offset_expr.as_deref())?;
                q.sql = format!(
                    "SELECT * FROM ({}) {alias} LIMIT {count} OFFSET {offset}",
                    q.sql
                );
                (q, &x.common)
            }
            R::TopN(x) => {
                let mut q = self.rel(x.input.as_deref())?;
                let sorts = self.sorts(&x.sorts, &q.cols(&alias), &x.common)?;
                let (count, offset) = self.bounds(x.count.as_deref(), x.offset.as_deref())?;
                q.sql = match x.mode() {
                    FetchMode::RowsOnly => format!(
                        "SELECT * FROM ({}) {alias} ORDER BY {sorts} LIMIT {count} OFFSET {offset}",
                        q.sql
                    ),
                    FetchMode::WithTies => format!(
                        "SELECT * FROM ({}) {alias} QUALIFY {count} > 0 \
                         AND rank() OVER (ORDER BY {sorts}) <= ({offset})::HUGEINT + ({count}) \
                         ORDER BY {sorts} OFFSET {offset}",
                        q.sql
                    ),
                    _ => return Err("missing TopN mode".into()),
                };
                (q, &x.common)
            }
            R::Aggregate(x) => (self.group(x, &alias)?, &x.common),
            R::Expand(x) => (self.expand(x, &alias)?, &x.common),
            R::Set(x) => (self.set(x)?, &x.common),
            R::Cross(x) => {
                let a = self.rel(x.left.as_deref())?;
                let b = self.rel(x.right.as_deref())?;
                let right = self.alias();
                let mut cols = a.cols(&alias);
                cols.extend(b.cols(&right));
                (
                    Query::select(
                        cols,
                        format!("FROM ({}) {alias} CROSS JOIN ({}) {right}", a.sql, b.sql),
                    )?,
                    &x.common,
                )
            }
            R::Join(_)
            | R::HashJoin(_)
            | R::MergeJoin(_)
            | R::NestedLoopJoin(_)
            | R::LateralJoin(_) => return self.join(r),
            R::Write(_) | R::Ddl(_) | R::Update(_) => {
                return Err("denied: read-only Plan consumer forbids mutations".into())
            }
            R::ExtensionSingle(_) | R::ExtensionLeaf(_) | R::ExtensionMulti(_) => {
                return Err("unsupported relation extension".into())
            }
            R::Exchange(_) => return Err("unsupported distributed ExchangeRel".into()),
            R::TableFunction(x) => (self.series(x)?, &x.common),
            R::DetachedRelOrdinal(_) => return Err("unresolved detached relation".into()),
        };
        Ok((out.0, out.1.as_ref()))
    }

    fn sorts(
        &mut self,
        sorts: &[SortField],
        cols: &[Expr],
        common: &Option<RelCommon>,
    ) -> Result<String> {
        for e in sorts.iter().filter_map(|s| s.expr.as_ref()) {
            self.prepare(e, cols, common)?;
        }
        if sorts.is_empty() {
            return Err("empty sort order".into());
        }
        self.functions.order(sorts, cols)
    }
    fn bounds(
        &self,
        count: Option<&Expression>,
        offset: Option<&Expression>,
    ) -> Result<(String, String)> {
        let limit = |value: Option<&Expression>, fallback: &str| -> Result<String> {
            let Some(e) = value else {
                return Ok(fallback.to_string());
            };
            let val = self.functions.expr(e, &[])?;
            if !matches!(
                val.ty.kind,
                Some(ty::Kind::I8(_) | ty::Kind::I16(_) | ty::Kind::I32(_) | ty::Kind::I64(_))
            ) {
                return Err("fetch requires integer expressions".into());
            }
            Ok(format!("coalesce(({})::BIGINT,{fallback})", val.sql))
        };
        Ok((limit(count, "9223372036854775807")?, limit(offset, "0")?))
    }
}
