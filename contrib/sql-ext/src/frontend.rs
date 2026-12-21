//! Produce a read-only SELECT pipeline in the canonical L2S1 representation.
use crate::{decode, expr::*};
use anyhow::{bail, ensure, Context, Result};
use sqlparser::{ast::*, dialect::AnsiDialect, parser::Parser, tokenizer::Tokenizer};
use std::collections::{HashMap, HashSet};
use substrait_prost::{self as pb, expression::nested, r#type as ty, rel::RelType as R, Plan, Rel};

struct Scope {
    tables: HashMap<String, Table>,
    schema: bool,
}

pub(crate) struct Table {
    pub rel: Rel,
    pub columns: Columns,
}

fn aliases(a: &TableAlias) -> Result<Vec<String>> {
    a.columns
        .iter()
        .map(|c| {
            ensure!(c.data_type.is_none(), "typed column alias");
            ident(&c.name)
        })
        .collect()
}

pub(crate) fn check_columns(cols: &Columns, limit: usize) -> Result<()> {
    ensure!(
        (1..=limit).contains(&cols.len()),
        "expected 1..{limit} columns"
    );
    let mut names = HashSet::new();
    ensure!(
        cols.iter().all(|c| names.insert(&c.name)),
        "duplicate column"
    );
    Ok(())
}

pub(crate) fn modifiers(q: &Query, allow_order: bool) -> Result<()> {
    ensure!(
        (allow_order || (q.order_by.is_none() && q.limit_clause.is_none()))
            && q.fetch.is_none()
            && q.locks.is_empty()
            && q.for_clause.is_none()
            && q.settings.is_none()
            && q.format_clause.is_none()
            && q.pipe_operators.is_empty(),
        "unsupported query modifier"
    );
    Ok(())
}

pub(crate) fn select(body: &SetExpr, grouping: bool) -> Result<&Select> {
    let SetExpr::Select(s) = body else {
        bail!("expected SELECT")
    };
    ensure!(
        s.flavor == SelectFlavor::Standard
            && s.optimizer_hint.is_none()
            && s.distinct.is_none()
            && s.select_modifiers.is_none()
            && s.top.is_none()
            && s.exclude.is_none()
            && s.into.is_none()
            && s.lateral_views.is_empty()
            && s.prewhere.is_none()
            && s.connect_by.is_empty()
            && matches!(&s.group_by, GroupByExpr::Expressions(e, m) if (grouping || e.is_empty()) && m.is_empty())
            && s.cluster_by.is_empty()
            && s.distribute_by.is_empty()
            && s.sort_by.is_empty()
            && s.having.is_none()
            && s.named_window.is_empty()
            && s.qualify.is_none()
            && s.value_table_mode.is_none(),
        "unsupported SELECT clause"
    );
    Ok(s)
}

pub(crate) fn table_name(f: &TableFactor) -> Result<String> {
    let (n, alias) = table_ref(f)?;
    ensure!(alias.is_none(), "unexpected alias");
    Ok(n)
}
fn table_ref(f: &TableFactor) -> Result<(String, Option<&TableAlias>)> {
    match f {
        TableFactor::Table {
            name: n,
            alias,
            args: None,
            with_hints,
            version: None,
            with_ordinality: false,
            partitions,
            json_path: None,
            sample: None,
            index_hints,
        } if with_hints.is_empty() && partitions.is_empty() && index_hints.is_empty() => {
            Ok((name(n)?, alias.as_ref()))
        }
        _ => bail!("expected an unqualified relation without modifiers"),
    }
}

fn values(names: Vec<String>, v: &Values) -> Result<Table> {
    ensure!(
        !names.is_empty() && !v.explicit_row,
        "expected named VALUES columns"
    );
    let rows = v
        .rows
        .iter()
        .map(|row| row.iter().map(constant).collect())
        .collect::<Result<_>>()?;
    virtual_table(names, rows)
}
fn virtual_table(names: Vec<String>, rows: Vec<Vec<Bound>>) -> Result<Table> {
    bounded_values(names, rows, 16)
}
pub(crate) fn bounded_values(
    names: Vec<String>,
    rows: Vec<Vec<Bound>>,
    limit: usize,
) -> Result<Table> {
    let mut columns: Columns = names
        .into_iter()
        .map(|n| Column::new(n, K::Unknown.ty(false)))
        .collect();
    if !columns.is_empty() {
        check_columns(&columns, limit)?
    }
    ensure!(!rows.is_empty(), "empty VALUES");
    for row in &rows {
        ensure!(row.len() == columns.len(), "VALUES width mismatch");
        for ((_, t), c) in row.iter().zip(&mut columns) {
            c.ty.kind = c.ty.kind.merge(t.kind)?;
            c.ty.nullable |= t.nullable;
        }
    }
    for c in &mut columns {
        c.ty.kind = c.ty.kind.concrete()
    }
    let expressions = rows
        .into_iter()
        .map(|row| nested::Struct {
            fields: row
                .into_iter()
                .zip(&columns)
                .map(|(v, c)| {
                    let ty = c.ty.kind.ty(v.1.nullable);
                    cast(v, ty)
                })
                .collect(),
        })
        .collect();
    let read = pb::ReadRel {
        base_schema: Some(pb::NamedStruct {
            names: columns.iter().map(|c| c.name.clone()).collect(),
            r#struct: Some(ty::Struct {
                types: columns.iter().map(|c| c.ty.proto()).collect(),
                nullability: ty::Nullability::Required as i32,
                ..Default::default()
            }),
        }),
        read_type: Some(pb::read_rel::ReadType::VirtualTable(
            pb::read_rel::VirtualTable { expressions },
        )),
        ..Default::default()
    };
    Ok(Table {
        rel: Rel {
            rel_type: Some(R::Read(Box::new(read))),
        },
        columns,
    })
}

// Only the first column controls progress. All other state is updated
// simultaneously from the previous row, with checked integer arithmetic.
fn update(x: &Expr, names: &[String], row: Option<&[i32]>, depth: usize) -> Result<i32> {
    ensure!(depth < 16, "recursive expression too deep");
    match x {
        Expr::Identifier(id) => {
            let n = ident(id)?;
            let i = names
                .iter()
                .position(|v| *v == n)
                .context("unknown state column")?;
            Ok(row.map_or(0, |r| r[i]))
        }
        Expr::Nested(inner) => update(inner, names, row, depth + 1),
        Expr::BinaryOp { left, op, right } => {
            let a = update(left, names, row, depth + 1)?;
            let b = update(right, names, row, depth + 1)?;
            if row.is_none() {
                ensure!(
                    matches!(
                        op,
                        BinaryOperator::Plus | BinaryOperator::Minus | BinaryOperator::Multiply
                    ),
                    "unsupported recursive operation"
                );
                return Ok(0);
            }
            match op {
                BinaryOperator::Plus => a.checked_add(b),
                BinaryOperator::Minus => a.checked_sub(b),
                BinaryOperator::Multiply => a.checked_mul(b),
                _ => bail!("unsupported recursive operation"),
            }
            .context("recursive INTEGER overflow")
        }
        _ => integer(x)?.context("NULL state"),
    }
}
fn sequence(alias: &str, names: Vec<String>, base: &Values, next: &Select) -> Result<Table> {
    use BinaryOperator as Op;
    let [seed] = base.rows.as_slice() else {
        bail!("expected one seed row")
    };
    ensure!(
        !base.explicit_row
            && (1..=16).contains(&names.len())
            && names.len() == seed.len()
            && names.len() == next.projection.len(),
        "invalid state width"
    );
    let [src] = next.from.as_slice() else {
        bail!("expected one recursive source")
    };
    ensure!(
        src.joins.is_empty() && table_name(&src.relation)? == alias,
        "invalid recursive reference"
    );
    let updates = next
        .projection
        .iter()
        .map(|p| match p {
            SelectItem::UnnamedExpr(e) => Ok(e),
            _ => bail!("expected state expression"),
        })
        .collect::<Result<Vec<_>>>()?;
    let Expr::BinaryOp { left, op, right } = updates[0] else {
        bail!("expected literal stride")
    };
    ensure!(
        matches!(&**left,Expr::Identifier(id) if ident(id)?==names[0]),
        "invalid cursor"
    );
    let step = integer(right)?.context("NULL stride")?;
    let delta = match op {
        Op::Plus => step,
        Op::Minus => step.checked_neg().context("stride overflow")?,
        _ => bail!("invalid stride"),
    };
    let Some(Expr::BinaryOp { left, op, right }) = &next.selection else {
        bail!("missing recursive bound")
    };
    ensure!(
        matches!(&**left,Expr::Identifier(id) if ident(id)?==names[0]),
        "invalid bound column"
    );
    ensure!(
        (delta > 0 && matches!(op, Op::Lt | Op::LtEq))
            || (delta < 0 && matches!(op, Op::Gt | Op::GtEq)),
        "stride must make progress toward the bound"
    );
    let limit = integer(right)?.context("NULL bound")?;
    let mut row = seed
        .iter()
        .map(|x| integer(x)?.context("NULL seed"))
        .collect::<Result<Vec<_>>>()?;
    // Validate even unreachable expressions without evaluating their arithmetic.
    for x in &updates {
        update(x, &names, None, 0)?;
    }
    let mut rows = vec![];
    loop {
        ensure!(rows.len() < 1024, "recursive VALUES exceeds 1024 rows");
        rows.push(
            row.iter()
                .map(|v| {
                    (
                        lit(pb::expression::literal::LiteralType::I32(*v)),
                        K::I32.ty(false),
                    )
                })
                .collect(),
        );
        let n = row[0];
        if !match op {
            Op::Lt => n < limit,
            Op::LtEq => n <= limit,
            Op::Gt => n > limit,
            Op::GtEq => n >= limit,
            _ => unreachable!(),
        } {
            break;
        }
        row = updates
            .iter()
            .map(|x| update(x, &names, Some(&row), 0))
            .collect::<Result<_>>()?;
    }
    virtual_table(names, rows)
}

fn rename(t: &mut Table, labels: Vec<String>) -> Result<()> {
    if !labels.is_empty() {
        ensure!(labels.len() == t.columns.len(), "alias count mismatch");
        for (c, n) in t.columns.iter_mut().zip(labels) {
            c.name = n
        }
        check_columns(&t.columns, 32)?;
    }
    Ok(())
}
fn source(plan: &mut Plan, f: &TableFactor, scope: &mut Scope) -> Result<Table> {
    let (mut table, q) = if let TableFactor::Derived {
        lateral: false,
        subquery,
        alias: Some(a),
        sample: None,
    } = f
    {
        modifiers(subquery, false)?;
        ensure!(subquery.with.is_none(), "nested CTE");
        let SetExpr::Values(v) = &*subquery.body else {
            bail!("only VALUES subqueries are supported")
        };
        (values(aliases(a)?, v)?, ident(&a.name)?)
    } else {
        let (n, a) = table_ref(f)?;
        let mut t = if n == "input_i32le" {
            decode::table(plan, "value", &[loom_decode::program::Op::ReadI32Le])?
        } else {
            scope.tables.remove(&n).with_context(|| {
                if scope.schema {
                    format!("unknown or reused table {n}, check the schema meta.id")
                } else {
                    format!("unknown or reused CTE {n}")
                }
            })?
        };
        let q = if let Some(a) = a {
            rename(&mut t, aliases(a)?)?;
            ident(&a.name)?
        } else {
            n
        };
        (t, q)
    };
    for c in &mut table.columns {
        c.source = q.clone()
    }
    Ok(table)
}
fn equi(x: &Expr, cols: &[Column], split: usize, depth: usize) -> Result<()> {
    ensure!(depth < 16, "too many join conditions");
    match x {
        Expr::Nested(e) => equi(e, cols, split, depth + 1),
        Expr::BinaryOp {
            left,
            op: BinaryOperator::And,
            right,
        } => {
            equi(left, cols, split, depth + 1)?;
            equi(right, cols, split, depth + 1)
        }
        Expr::BinaryOp {
            left,
            op: BinaryOperator::Eq,
            right,
        } => {
            let (a, b) = (resolve(cols, left)?, resolve(cols, right)?);
            ensure!(
                (a < split) != (b < split) && cols[a].ty.kind == cols[b].ty.kind,
                "JOIN requires equal key types from opposite sides"
            );
            Ok(())
        }
        _ => bail!("only equal column keys joined with AND are supported"),
    }
}
fn input_table(plan: &mut Plan, s: &Select, scope: &mut Scope) -> Result<Table> {
    use pb::join_rel::JoinType;
    if s.from.is_empty() {
        return virtual_table(vec![], vec![vec![]]);
    }
    let [from] = s.from.as_slice() else {
        bail!("expected a single FROM with optional JOIN")
    };
    let mut t = source(plan, &from.relation, scope)?;
    for j in &from.joins {
        ensure!(!j.global, "GLOBAL JOIN unsupported");
        let (kind, on) = match &j.join_operator {
            JoinOperator::Join(JoinConstraint::On(x))
            | JoinOperator::Inner(JoinConstraint::On(x)) => (JoinType::Inner, x),
            JoinOperator::Left(JoinConstraint::On(x))
            | JoinOperator::LeftOuter(JoinConstraint::On(x)) => (JoinType::Left, x),
            _ => bail!("expected INNER or LEFT JOIN ON"),
        };
        let right = source(plan, &j.relation, scope)?;
        let split = t.columns.len();
        ensure!(
            split + right.columns.len() <= 32
                && t.columns
                    .iter()
                    .all(|c| c.source != right.columns[0].source),
            "too many join columns or duplicate source alias"
        );
        t.columns.extend(right.columns);
        equi(on, &t.columns, split, 0)?;
        let cond = Binder {
            plan,
            columns: &t.columns,
            transition: None,
        }
        .predicate(on, 0)?;
        if kind == JoinType::Left {
            for c in &mut t.columns[split..] {
                c.ty.nullable = true
            }
        }
        t.rel = Rel {
            rel_type: Some(R::Join(Box::new(pb::JoinRel {
                left: Some(Box::new(t.rel)),
                right: Some(Box::new(right.rel)),
                expression: Some(Box::new(cond)),
                r#type: kind as i32,
                ..Default::default()
            }))),
        };
    }
    Ok(t)
}
pub(crate) fn emit(output_mapping: Vec<i32>) -> Option<pb::RelCommon> {
    Some(pb::RelCommon {
        emit_kind: Some(pb::rel_common::EmitKind::Emit(pb::rel_common::Emit {
            output_mapping,
        })),
        ..Default::default()
    })
}
fn measure(b: &mut Binder, f: &Function) -> Result<(pb::aggregate_rel::Measure, Ty)> {
    let (lib, sig, args, ty) = if count_star(f)? {
        (
            "aggregate_generic",
            "count:".to_string(),
            vec![],
            K::I64.ty(false),
        )
    } else {
        let (n, args) = call(f)?;
        let [arg] = args[..] else {
            bail!("expected one aggregate argument")
        };
        let (mut x, t) = b.scalar(arg, 0)?;
        let mut k = t.kind.concrete();
        if n == "sum" && k == K::Float {
            x = cast((x, t), K::Double.ty(t.nullable));
            k = K::Double;
        }
        let (lib, sig, out) = match n.as_str() {
            "count" => (
                "aggregate_generic",
                "count:any".to_string(),
                K::I64.ty(false),
            ),
            "min" | "max" | "sum" => (
                "arithmetic",
                format!("{n}:{}", k.numeric()?),
                if n == "sum" && matches!(k, K::I32 | K::I64) {
                    K::I64
                } else {
                    k
                }
                .ty(true),
            ),
            "avg" => {
                k.numeric()?;
                x = cast((x, t), K::Double.ty(t.nullable));
                ("arithmetic", "avg:fp64".into(), K::Double.ty(true))
            }
            _ => bail!("unsupported aggregate"),
        };
        (lib, sig, vec![argument(x)], out)
    };
    let m = pb::AggregateFunction {
        function_reference: declare(b.plan, lib, &sig),
        arguments: args,
        phase: pb::AggregationPhase::InitialToResult as i32,
        output_type: Some(ty.proto()),
        ..Default::default()
    };
    Ok((
        pb::aggregate_rel::Measure {
            measure: Some(m),
            filter: None,
        },
        ty,
    ))
}
fn project(plan: &mut Plan, s: &Select, scope: &mut Scope) -> Result<Table> {
    let Table { mut rel, columns } = input_table(plan, s, scope)?;
    let mut b = Binder {
        plan,
        columns: &columns,
        transition: None,
    };
    if let Some(condition) = &s.selection {
        rel = Rel {
            rel_type: Some(R::Filter(Box::new(pb::FilterRel {
                input: Some(Box::new(rel)),
                condition: Some(Box::new(b.predicate(condition, 0)?)),
                ..Default::default()
            }))),
        };
    }
    let GroupByExpr::Expressions(group, _) = &s.group_by else {
        bail!("unsupported GROUP BY")
    };
    if let [SelectItem::Wildcard(opts)] = s.projection.as_slice() {
        ensure!(
            group.is_empty()
                && !columns.is_empty()
                && (scope.schema || b.plan.expected_type_urls.is_empty())
                && opts == &WildcardAdditionalOptions::default(),
            "unsupported wildcard"
        );
        check_columns(&columns, if scope.schema { 32 } else { 16 })?;
        return Ok(Table { rel, columns });
    }
    ensure!(
        group.len() <= 16 && s.projection.len() <= 16,
        "too many keys or projections"
    );
    let mut keys = vec![];
    for e in group {
        ensure!(
            !matches!(e, Expr::Value(_)),
            "GROUP BY requires named inputs or expressions"
        );
        let (key, _) = b.scalar(e, 0)?;
        ensure!(!keys.contains(&key), "duplicate grouping key");
        keys.push(key)
    }
    let mut out = vec![];
    let mut expressions = vec![];
    let mut measures = vec![];
    let mut mapping = vec![];
    for (i, item) in s.projection.iter().enumerate() {
        let (x, label) = match item {
            SelectItem::ExprWithAlias { expr, alias } => (expr, ident(alias)?),
            SelectItem::UnnamedExpr(x @ Expr::Identifier(id)) => (x, ident(id)?),
            SelectItem::UnnamedExpr(x @ Expr::CompoundIdentifier(ids)) if ids.len() == 2 => {
                (x, ident(&ids[1])?)
            }
            SelectItem::UnnamedExpr(x) => (x, format!("column_{}", i + 1)),
            _ => bail!("unsupported projection"),
        };
        if let Expr::Function(f) = x {
            if matches!(
                name(&f.name)?.as_str(),
                "count" | "min" | "max" | "sum" | "avg"
            ) {
                let (m, ty) = measure(&mut b, f)?;
                mapping.push((keys.len() + measures.len()) as i32);
                measures.push(m);
                out.push(Column::new(label, ty));
                continue;
            }
        }
        let (v, ty) = b.scalar(x, 0)?;
        if keys.is_empty() {
            expressions.push(v)
        } else {
            mapping.push(
                keys.iter()
                    .position(|k| *k == v)
                    .context("column must occur in GROUP BY")? as i32,
            );
        }
        let mut c = Column::new(label, ty.kind.concrete().ty(ty.nullable));
        if matches!(
            item,
            SelectItem::UnnamedExpr(Expr::Identifier(_) | Expr::CompoundIdentifier(_))
        ) {
            c.source = columns[resolve(&columns, x)?].source.clone();
        }
        out.push(c);
    }
    check_columns(&out, 16)?;
    let node = if !keys.is_empty() || !measures.is_empty() {
        ensure!(
            expressions.is_empty(),
            "ungrouped column alongside aggregate"
        );
        let groupings = if keys.is_empty() {
            vec![]
        } else {
            vec![pb::aggregate_rel::Grouping {
                expression_references: (0..keys.len() as u32).collect(),
            }]
        };
        R::Aggregate(Box::new(pb::AggregateRel {
            common: emit(mapping),
            input: Some(Box::new(rel)),
            grouping_expressions: keys,
            groupings,
            measures,
            ..Default::default()
        }))
    } else {
        let offset = columns.len() as i32;
        R::Project(Box::new(pb::ProjectRel {
            common: emit((offset..offset + out.len() as i32).collect()),
            input: Some(Box::new(rel)),
            expressions,
            ..Default::default()
        }))
    };
    Ok(Table {
        rel: Rel {
            rel_type: Some(node),
        },
        columns: out,
    })
}
fn finish(mut t: Table, q: &Query) -> Result<Table> {
    use pb::sort_field::{SortDirection as D, SortKind};
    if let Some(order) = &q.order_by {
        let OrderByKind::Expressions(items) = &order.kind else {
            bail!("expected ORDER BY columns")
        };
        ensure!(
            order.interpolate.is_none() && items.len() <= 16,
            "invalid ORDER BY"
        );
        let mut sorts = vec![];
        for item in items {
            ensure!(item.with_fill.is_none(), "unsupported WITH FILL");
            let i = if matches!(item.expr, Expr::Value(_)) {
                let n = integer(&item.expr)?.context("NULL ordinal")?;
                ensure!(
                    n > 0 && n as usize <= t.columns.len(),
                    "invalid ORDER BY ordinal"
                );
                n as usize - 1
            } else {
                resolve(&t.columns, &item.expr)?
            };
            let d = match (
                item.options.asc.unwrap_or(true),
                item.options.nulls_first.unwrap_or(false),
            ) {
                (true, true) => D::AscNullsFirst,
                (true, false) => D::AscNullsLast,
                (false, true) => D::DescNullsFirst,
                (false, false) => D::DescNullsLast,
            };
            sorts.push(pb::SortField {
                expr: Some(field(i)),
                sort_kind: Some(SortKind::Direction(d as i32)),
            });
        }
        t.rel = Rel {
            rel_type: Some(R::Sort(Box::new(pb::SortRel {
                input: Some(Box::new(t.rel)),
                sorts,
                ..Default::default()
            }))),
        };
    }
    if let Some(clause) = &q.limit_clause {
        let LimitClause::LimitOffset {
            limit: Some(x),
            offset: None,
            limit_by,
        } = clause
        else {
            bail!("expected LIMIT n")
        };
        let n = integer(x)?.context("NULL LIMIT")?;
        ensure!(n >= 0 && limit_by.is_empty(), "invalid LIMIT");
        t.rel = Rel {
            rel_type: Some(R::Fetch(Box::new(pb::FetchRel {
                input: Some(Box::new(t.rel)),
                count_expr: Some(Box::new(lit(pb::expression::literal::LiteralType::I64(
                    n.into(),
                )))),
                ..Default::default()
            }))),
        };
    }
    Ok(t)
}

pub(crate) fn build(sql: &str) -> Result<Plan> {
    build_inner(sql, None)
}

pub(crate) fn build_with_schema(sql: &str, schema: (String, Plan)) -> Result<Plan> {
    build_inner(sql, Some(schema))
}

// The physical read retains its original schema. Logical field names (e.g.
// temperature for a one-column DecodeInput) exist only in the SQL scope.
fn schema_table(mut reader: Plan, plan: &mut Plan) -> Result<Table> {
    let Some(pb::plan_rel::RelType::Root(root)) = reader.relations.pop().and_then(|r| r.rel_type)
    else {
        bail!("missing schema read")
    };
    let rel = root.input.context("missing schema relation")?;
    let Some(R::Read(read)) = &rel.rel_type else {
        bail!("expected schema read")
    };
    let types = &read
        .base_schema
        .as_ref()
        .and_then(|s| s.r#struct.as_ref())
        .context("missing schema types")?
        .types;
    ensure!(root.names.len() == types.len(), "schema width mismatch");
    let mut names = HashSet::new();
    let mut columns = Vec::new();
    for (label, t) in root.names.into_iter().zip(types) {
        let name = label.to_ascii_lowercase();
        ensure!(names.insert(name.clone()), "ambiguous schema field {name}");
        let (k, n) = match &t.kind {
            Some(ty::Kind::I32(x)) => (K::I32, x.nullability),
            Some(ty::Kind::I64(x)) => (K::I64, x.nullability),
            Some(ty::Kind::Fp32(x)) => (K::Float, x.nullability),
            Some(ty::Kind::Fp64(x)) => (K::Double, x.nullability),
            Some(ty::Kind::String(x)) => (K::Text, x.nullability),
            Some(ty::Kind::Bool(x)) => (K::Bool, x.nullability),
            _ => bail!("unsupported schema field {name}"),
        };
        columns.push(Column::new(
            name,
            k.ty(n == ty::Nullability::Nullable as i32),
        ));
    }
    plan.expected_type_urls = reader.expected_type_urls;
    Ok(Table { rel, columns })
}

pub(crate) fn new_plan() -> Plan {
    Plan {
        version: Some(pb::Version {
            minor_number: 110,
            producer: "substrait-l2core/1".into(),
            ..Default::default()
        }),
        execution_behavior: Some(pb::ExecutionBehavior {
            variable_eval_mode: pb::execution_behavior::VariableEvaluationMode::PerPlan as i32,
        }),
        ..Default::default()
    }
}

fn build_inner(sql: &str, schema: Option<(String, Plan)>) -> Result<Plan> {
    ensure!(
        sql.len() <= crate::MAX_SQL && !sql.contains('\0'),
        "invalid SQL size or NUL byte"
    );
    let dialect = AnsiDialect {};
    let tokens = Tokenizer::new(&dialect, sql).tokenize()?;
    ensure!(tokens.len() <= 1024, "SQL token budget exceeded");
    let mut statements = Parser::new(&dialect)
        .with_recursion_limit(32)
        .with_tokens(tokens)
        .parse_statements()?;
    ensure!(statements.len() == 1, "expected a single SELECT");
    let Some(Statement::Query(q)) = statements.pop() else {
        bail!("expected a read-only query")
    };
    modifiers(&q, true)?;
    let mut plan = new_plan();
    let mut scope = Scope {
        tables: HashMap::new(),
        schema: schema.is_some(),
    };
    let mut seen = HashSet::new();
    if let Some((name, reader)) = schema {
        let name = name.to_ascii_lowercase();
        ensure!(
            !matches!(name.as_str(), "source_bytes" | "input_i32le"),
            "reserved schema table {name}"
        );
        seen.insert(name.clone());
        scope.tables.insert(name, schema_table(reader, &mut plan)?);
    }
    if let Some(w) = &q.with {
        ensure!(w.cte_tables.len() <= 12, "CTE depth budget exceeded");
        for cte in &w.cte_tables {
            let n = ident(&cte.alias.name)?;
            ensure!(
                !matches!(n.as_str(), "source_bytes" | "input_i32le") && seen.insert(n.clone()),
                "reserved or duplicate CTE name"
            );
            ensure!(
                cte.from.is_none() && cte.materialized.is_none() && cte.query.with.is_none(),
                "unsupported CTE modifier"
            );
            let labels = aliases(&cte.alias)?;
            let mut t = match &*cte.query.body {
                SetExpr::Values(v) => {
                    modifiers(&cte.query, false)?;
                    values(labels, v)?
                }
                SetExpr::SetOperation {
                    op: SetOperator::Union,
                    set_quantifier: SetQuantifier::All,
                    left,
                    right,
                } if w.recursive => {
                    modifiers(&cte.query, false)?;
                    if let SetExpr::Values(seed) = &**left {
                        sequence(&n, labels, seed, select(right, false)?)?
                    } else {
                        decode::lower(
                            &mut plan,
                            select(left, false)?,
                            select(right, false)?,
                            &n,
                            &labels,
                        )?
                    }
                }
                body => {
                    modifiers(&cte.query, true)?;
                    let mut t = finish(
                        project(&mut plan, select(body, true)?, &mut scope)?,
                        &cte.query,
                    )?;
                    rename(&mut t, labels)?;
                    t
                }
            };
            for c in &mut t.columns {
                c.source = n.clone()
            }
            scope.tables.insert(n, t);
        }
    }
    let t = finish(project(&mut plan, select(&q.body, true)?, &mut scope)?, &q)?;
    ensure!(scope.tables.is_empty(), "unused CTE or schema table");
    Ok(root(plan, t))
}

pub(crate) fn root(mut plan: Plan, t: Table) -> Plan {
    let root = pb::RelRoot {
        input: Some(t.rel),
        names: t.columns.into_iter().map(|c| c.name).collect(),
    };
    plan.relations.push(pb::PlanRel {
        rel_type: Some(pb::plan_rel::RelType::Root(root)),
        ..Default::default()
    });
    plan
}
