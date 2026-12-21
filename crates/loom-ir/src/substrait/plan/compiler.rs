//! Relational lowering uses ordinal columns throughout. User names enter backend code
//! only at the authorized catalog boundary and at the final projection.
use super::{
    expr::{self, Functions},
    ident,
    policy::{Facts, Need, Requirement},
    Emit, Expr, Renderer, Result, RowOp, Step, ValidatedPlan,
};
use std::collections::HashSet;
use substrait_prost::{expression::RexType, plan_rel, r#type as ty, rel::RelType as R, *};

use distribution::any_url;

mod distribution;
mod grouping;
mod joins;
mod mutations;
mod names;
mod reads;
mod subquery;

const MAX_COLS: usize = 1024;
const MAX_FRAGMENT_BYTES: usize = 4 << 20;

#[derive(Clone, Copy, PartialEq)]
enum Shape {
    Known,
    Opaque,
    NoOutput,
}

#[derive(Clone)]
struct Query {
    shape: Shape,
    fragment: String,
    types: Vec<Type>,
}

impl Query {
    fn known(fragment: String, types: Vec<Type>) -> Self {
        Self {
            fragment,
            types,
            shape: Shape::Known,
        }
    }

    fn schema(types: Vec<Type>) -> Self {
        Self::known(String::new(), types)
    }

    fn unresolved() -> Self {
        Self {
            shape: Shape::Opaque,
            ..Self::schema(vec![])
        }
    }

    fn statement() -> Self {
        Self {
            shape: Shape::NoOutput,
            ..Self::schema(vec![])
        }
    }

    fn cols(&self, alias: &str, emit: Emit) -> Result<Vec<Expr>> {
        self.types
            .iter()
            .enumerate()
            .map(|(n, t)| {
                Ok(Expr {
                    fragment: emit(Step::Column(alias, n))?,
                    ty: t.clone(),
                })
            })
            .collect()
    }

    fn select(emit: Emit, cols: Vec<Expr>, rest: String) -> Result<Self> {
        if cols.len() > MAX_COLS {
            return Err("column budget exceeded".into());
        }
        let fragment = emit(Step::Project(&cols, &rest))?;
        let types = cols.into_iter().map(|e| e.ty).collect();
        check_len(fragment.len())?;
        Ok(Self::known(fragment, types))
    }

    fn emit(self, render: Emit, common: Option<&RelCommon>) -> Result<Self> {
        let Some(rel_common::EmitKind::Emit(emit)) = common.and_then(|c| c.emit_kind.as_ref())
        else {
            return Ok(self);
        };
        check_width(emit.output_mapping.len())?;
        if self.shape == Shape::NoOutput {
            if !emit.output_mapping.is_empty() {
                return Err("invalid emit field on a statement with no output".into());
            }
            return Ok(self);
        }
        if self.shape == Shape::Opaque {
            // Only the extension can determine the upper bound.
            if emit.output_mapping.iter().any(|i| *i < 0) {
                return Err("invalid negative emit field".into());
            }
            return Ok(self);
        }
        let cols = self.cols("src", render)?;
        let projection = emit
            .output_mapping
            .iter()
            .map(|&i| {
                cols.get(i as usize)
                    .cloned()
                    .ok_or_else(|| format!("invalid emit field {i}"))
            })
            .collect::<Result<_>>()?;
        Self::select(
            render,
            projection,
            render(Step::From(&self.fragment, "src"))?,
        )
    }
}

pub(super) fn check_len(n: usize) -> Result<()> {
    if n > MAX_FRAGMENT_BYTES {
        Err("plan fragment budget exceeded".into())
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
    Ok(e.fragment)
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
    current: usize,
    missing_schema: bool,
    incomplete: Option<String>,
    requirements: Vec<Requirement>,
    bound_reads: usize,
    pass: Pass<'a>,
    visiting: HashSet<usize>,
    outputs: Vec<Option<Query>>,
    next: usize,
    depth: usize,
    outer: Vec<(Option<u32>, Vec<Expr>)>,
}

// The type walk shares scalar validation with lowering, but only a
// backend request may assemble a query or supply a quoted path.
enum Pass<'a> {
    Check(&'a mut dyn FnMut(&[u8]) -> Result<()>),
    Render(&'a mut dyn Renderer),
}

pub(super) enum Analysis {
    Checked(Facts),
    Incomplete(String),
}

pub(super) fn analyze(
    plan: &Plan,
    root: usize,
    mut verify_leaf: impl FnMut(&[u8]) -> Result<()>,
) -> Result<Analysis> {
    walk(plan, root, Pass::Check(&mut verify_leaf))
}

pub fn lower(checked: &ValidatedPlan, renderer: &mut dyn Renderer) -> Result<()> {
    // The physical verifier already checked this exact immutable tree.
    // Reject any divergence between the two passes before exposing backend code.
    match walk(checked.plan(), checked.root, Pass::Render(renderer))? {
        Analysis::Checked(facts) if facts == checked.facts => Ok(()),
        _ => Err("backend lowering changed the validated plan requirements or result".into()),
    }
}

fn walk<'a>(plan: &'a Plan, root: usize, pass: Pass<'a>) -> Result<Analysis> {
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
        None if !crate::substrait::read_table(plan).is_some_and(|r| {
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
        plan,
        functions: Functions::with_emitter(
            plan,
            match &pass {
                Pass::Check(_) => super::fragments::discard,
                Pass::Render(r) => r.emitter(),
            },
        )?,
        current: 0,
        missing_schema: false,
        incomplete: None,
        requirements: vec![],
        bound_reads: 0,
        pass,
        visiting: HashSet::new(),
        outputs: vec![None; plan.relations.len()],
        next: 0,
        depth: 0,
        outer: vec![],
    };
    let mut selected = None;
    let mut root_count = 0;
    for (i, entry) in plan.relations.iter().enumerate() {
        let query = planner.entry(i)?;
        if let Some(plan_rel::RelType::Root(r)) = &entry.rel_type {
            if query.shape == Shape::Opaque {
                // Names cannot establish the semantics or width of a custom
                // operator. Check only what is known about the envelope.
                for name in &r.names {
                    ident(name)?;
                }
            } else {
                names::validate(&query.types, &r.names)
                    .map_err(|e| format!("relations[{i}].root.names: {e}"))?
            };
            if root_count == root {
                if let Pass::Render(renderer) = &mut planner.pass {
                    let fields = renderer.project(&query.types, &r.names, None)?;
                    renderer.fields(fields);
                }
                selected = Some((i, query.types));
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
    let (entry, output_types) = selected.ok_or("missing or out-of-range result root")?;
    if let Some(reason) = planner.incomplete {
        return Ok(Analysis::Incomplete(reason));
    }
    Ok(Analysis::Checked(Facts {
        entry,
        output_types,
        requirements: planner.requirements,
    }))
}

impl Planner<'_> {
    fn require(&mut self, need: Need) {
        self.requirements.push(Requirement {
            entry: self.current,
            need,
        });
    }

    fn opaque(&mut self, url: &str) -> Result<Query> {
        self.require(Need::Extension(url.to_owned()));
        Ok(Query::unresolved())
    }

    fn alias(&mut self) -> String {
        self.next += 1;
        format!("t{}", self.next)
    }
    fn entry(&mut self, i: usize) -> Result<Query> {
        if let Some(Some(query)) = self.outputs.get(i) {
            return Ok(query.clone());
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
        let previous = std::mem::replace(&mut self.current, i);
        let depth = self.depth;
        let mut q = match self.node(input) {
            Ok(q) => q,
            // A parent that needs the unknown output cannot be checked.
            // Continue independent PlanRel entries so a later malformed
            // branch still produces its own error. Never bind this plan.
            Err(e) if self.missing_schema => {
                self.missing_schema = false;
                self.depth = depth;
                self.incomplete
                    .get_or_insert_with(|| format!("relations[{i}]: {e}"));
                Query::unresolved()
            }
            Err(e) => return Err(format!("relations[{i}]: {e}")),
        };
        self.current = previous;
        self.outer = outer;
        if let Pass::Render(renderer) = &mut self.pass {
            q.fragment = renderer.entry(i, &q.fragment)?;
        }
        self.outputs[i] = Some(q.clone());
        self.visiting.remove(&i);
        Ok(q)
    }
    fn rel(&mut self, rel: Option<&Rel>) -> Result<Query> {
        let q = self.envelope(rel)?;
        if q.shape == Shape::Opaque {
            self.missing_schema = true;
            return Err("unsupported: input schema requires an extension validator".into());
        }
        Ok(q)
    }

    fn envelope(&mut self, rel: Option<&Rel>) -> Result<Query> {
        let q = self.node(rel)?;
        if q.shape == Shape::NoOutput {
            return Err("a statement with no output cannot be a relational input".into());
        }
        Ok(q)
    }

    fn node(&mut self, rel: Option<&Rel>) -> Result<Query> {
        self.depth += 1;
        if self.depth > 48 || self.next >= 2048 {
            return Err("relation depth or count budget exceeded".into());
        }
        let r = rel
            .and_then(|v| v.rel_type.as_ref())
            .ok_or("missing input relation")?;
        let (q, c) = self.lower(r)?;
        self.depth -= 1;
        let mut out = q.emit(self.functions.emit, c)?;
        if matches!(self.pass, Pass::Check(_)) {
            // Do not accumulate subquery text during semantic analysis.
            out.fragment = String::new();
        }
        check_len(out.fragment.len())?;
        Ok(out)
    }
    fn lower<'r>(&mut self, r: &'r R) -> Result<(Query, Option<&'r RelCommon>)> {
        let alias = self.alias();
        let out = match r {
            R::Read(x) => (self.read(x, &alias)?, &x.common),
            R::Reference(x) => (self.entry(x.subtree_ordinal as usize)?, &x.common),
            R::Filter(x) => {
                let q = self.rel(x.input.as_deref())?;
                let cols = q.cols(&alias, self.functions.emit)?;
                let cond = self.eval(
                    x.condition
                        .as_deref()
                        .ok_or("missing FilterRel.condition")?,
                    &cols,
                    &x.common,
                )?;
                let fragment = self.rows(&q, &alias, RowOp::Filter(boolean(cond)?));
                (Query::known(fragment, q.types), &x.common)
            }
            R::Project(x) => {
                let q = self.rel(x.input.as_deref())?;
                check_width(q.types.len() + x.expressions.len())?;
                let cols = q.cols(&alias, self.functions.emit)?;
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
                    Query::select(
                        self.functions.emit,
                        output,
                        (self.functions.emit)(Step::From(&q.fragment, &alias))?,
                    )?,
                    &x.common,
                )
            }
            R::Window(x) => {
                let q = self.rel(x.input.as_deref())?;
                let cols = q.cols(&alias, self.functions.emit)?;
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
                    Query::select(
                        self.functions.emit,
                        output,
                        (self.functions.emit)(Step::From(&q.fragment, &alias))?,
                    )?,
                    &x.common,
                )
            }
            R::Sort(x) => {
                let mut q = self.rel(x.input.as_deref())?;
                let sorts =
                    self.sorts(&x.sorts, &q.cols(&alias, self.functions.emit)?, &x.common)?;
                q.fragment = self.rows(&q, &alias, RowOp::Sort(sorts));
                (q, &x.common)
            }
            R::Fetch(x) => {
                let mut q = self.rel(x.input.as_deref())?;
                let (count, offset) =
                    self.bounds(x.count_expr.as_deref(), x.offset_expr.as_deref())?;
                q.fragment = self.rows(&q, &alias, RowOp::Fetch { count, offset });
                (q, &x.common)
            }
            R::TopN(x) => {
                let mut q = self.rel(x.input.as_deref())?;
                let sorts =
                    self.sorts(&x.sorts, &q.cols(&alias, self.functions.emit)?, &x.common)?;
                let (count, offset) = self.bounds(x.count.as_deref(), x.offset.as_deref())?;
                let with_ties = match x.mode() {
                    FetchMode::RowsOnly => false,
                    FetchMode::WithTies => true,
                    _ => return Err("missing TopN mode".into()),
                };
                q.fragment = self.rows(
                    &q,
                    &alias,
                    RowOp::TopN {
                        sorts,
                        count,
                        offset,
                        with_ties,
                    },
                );
                (q, &x.common)
            }
            R::Aggregate(x) => (self.group(x, &alias)?, &x.common),
            R::Expand(x) => (self.expand(x, &alias)?, &x.common),
            R::Set(x) => (self.set(x)?, &x.common),
            R::Cross(x) => {
                let a = self.rel(x.left.as_deref())?;
                let b = self.rel(x.right.as_deref())?;
                let right = self.alias();
                let mut cols = a.cols(&alias, self.functions.emit)?;
                cols.extend(b.cols(&right, self.functions.emit)?);
                (
                    Query::select(
                        self.functions.emit,
                        cols,
                        (self.functions.emit)(Step::Cross(
                            &a.fragment,
                            &alias,
                            &b.fragment,
                            &right,
                        ))?,
                    )?,
                    &x.common,
                )
            }
            R::Join(_)
            | R::HashJoin(_)
            | R::MergeJoin(_)
            | R::NestedLoopJoin(_)
            | R::LateralJoin(_) => return self.join(r),
            R::Write(x) => {
                self.require(Need::Mutation("WriteRel"));
                (self.write(x)?, &x.common)
            }
            R::Update(x) => {
                self.require(Need::Mutation("UpdateRel"));
                (self.update(x)?, &x.common)
            }
            R::Ddl(x) => {
                self.require(Need::Mutation("DdlRel"));
                (self.ddl(x)?, &x.common)
            }
            R::Exchange(x) => {
                self.require(Need::Exchange);
                (self.exchange(x)?, &x.common)
            }
            R::ExtensionSingle(x) => (self.extension(r)?, &x.common),
            R::ExtensionLeaf(x) => (self.extension(r)?, &x.common),
            R::ExtensionMulti(x) => (self.extension(r)?, &x.common),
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
    fn rows(&self, q: &Query, alias: &str, op: RowOp) -> String {
        match &self.pass {
            Pass::Check(_) => String::new(),
            Pass::Render(renderer) => renderer.rows(&q.fragment, alias, op),
        }
    }

    fn bounds(
        &self,
        count: Option<&Expression>,
        offset: Option<&Expression>,
    ) -> Result<(Option<String>, Option<String>)> {
        let limit = |e: &Expression| -> Result<String> {
            let val = self.functions.expr(e, &[])?;
            if !matches!(
                val.ty.kind,
                Some(ty::Kind::I8(_) | ty::Kind::I16(_) | ty::Kind::I32(_) | ty::Kind::I64(_))
            ) {
                return Err("fetch requires integer expressions".into());
            }
            Ok(val.fragment)
        };
        Ok((
            count.map(limit).transpose()?,
            offset.map(limit).transpose()?,
        ))
    }
}
