//! A linear, read-only SELECT pipeline. No SQL is handed to a database.
use crate::{decode, expr::*};
use anyhow::{bail, ensure, Context, Result};
use sqlparser::{ast::*, dialect::AnsiDialect, parser::Parser, tokenizer::Tokenizer};
use std::collections::HashSet;
use substrait_prost::{self as pb, expression::nested, r#type as ty, rel::RelType as R, Plan, Rel};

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

fn check_columns(cols: &Columns) -> Result<()> {
    ensure!((1..=16).contains(&cols.len()), "expected 1..16 columns");
    let mut names = HashSet::new();
    ensure!(
        cols.iter().all(|(n, _)| names.insert(n)),
        "duplicate column"
    );
    Ok(())
}

fn plain(q: &Query) -> Result<()> {
    ensure!(
        q.order_by.is_none()
            && q.limit_clause.is_none()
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

pub(crate) fn select(body: &SetExpr) -> Result<&Select> {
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
            && matches!(&s.group_by, GroupByExpr::Expressions(e, m) if e.is_empty() && m.is_empty())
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
    match f {
        TableFactor::Table {
            name: n,
            alias: None,
            args: None,
            with_hints,
            version: None,
            with_ordinality: false,
            partitions,
            json_path: None,
            sample: None,
            index_hints,
        } if with_hints.is_empty() && partitions.is_empty() && index_hints.is_empty() => name(n),
        _ => bail!("expected an unqualified relation without modifiers"),
    }
}

fn values(names: Vec<String>, rows: &[Vec<Expr>]) -> Result<Table> {
    ensure!(!names.is_empty(), "VALUES needs named columns");
    let fields = rows
        .iter()
        .map(|row| row.iter().map(integer).collect())
        .collect::<Result<Vec<_>>>()?;
    virtual_table(names, fields)
}

fn virtual_table(names: Vec<String>, rows: Vec<Vec<Option<i32>>>) -> Result<Table> {
    let mut columns: Columns = names.into_iter().map(|n| (n, false)).collect();
    if !columns.is_empty() {
        check_columns(&columns)?;
    }
    ensure!(!rows.is_empty(), "empty VALUES");
    let mut expressions = Vec::new();
    for row in rows {
        ensure!(row.len() == columns.len(), "VALUES width mismatch");
        let mut fields = Vec::new();
        for (v, (_, nullable)) in row.into_iter().zip(&mut columns) {
            *nullable |= v.is_none();
            fields.push(literal(v));
        }
        expressions.push(nested::Struct { fields });
    }
    let read = pb::ReadRel {
        base_schema: Some(pb::NamedStruct {
            names: columns.iter().map(|(n, _)| n.clone()).collect(),
            r#struct: Some(ty::Struct {
                types: columns.iter().map(|(_, n)| int_type(*n)).collect(),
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

// A literal positive stride and upper bound let us replace the complete
// recursive relation with a small portable Substrait VirtualTable.
fn sequence(alias: &str, col: &str, base: &Values, next: &Select) -> Result<Table> {
    let [row] = base.rows.as_slice() else {
        bail!("expected one seed row")
    };
    let [seed] = row.as_slice() else {
        bail!("expected one seed column")
    };
    let [src] = next.from.as_slice() else {
        bail!("expected one recursive source")
    };
    ensure!(
        src.joins.is_empty() && table_name(&src.relation)? == alias,
        "invalid recursive reference"
    );
    let [SelectItem::UnnamedExpr(Expr::BinaryOp {
        left,
        op: BinaryOperator::Plus,
        right,
    })] = next.projection.as_slice()
    else {
        bail!("expected a positive integer step")
    };
    ensure!(
        matches!(&**left, Expr::Identifier(id) if ident(id)? == col),
        "invalid step column"
    );
    let delta = integer(right)?.context("NULL step")?;
    ensure!(delta > 0, "nonpositive step");
    let Some(Expr::BinaryOp {
        left,
        op: BinaryOperator::Lt,
        right,
    }) = &next.selection
    else {
        bail!("expected a strict upper bound")
    };
    ensure!(
        matches!(&**left, Expr::Identifier(id) if ident(id)? == col),
        "invalid bound column"
    );
    let limit = integer(right)?.context("NULL bound")?;
    let mut n = integer(seed)?.context("NULL seed")?;
    let mut rows = Vec::new();
    loop {
        ensure!(rows.len() < 1024, "recursive VALUES exceeds 1024 rows");
        rows.push(vec![Some(n)]);
        if n >= limit {
            break;
        }
        n = n.checked_add(delta).context("recursive INTEGER overflow")?;
    }
    virtual_table(vec![col.to_owned()], rows)
}

fn input_table(s: &Select, prior: Option<(String, Table)>) -> Result<Table> {
    if s.from.is_empty() && prior.is_none() {
        return virtual_table(vec![], vec![vec![]]);
    }
    let [source] = s.from.as_slice() else {
        bail!("expected one FROM relation")
    };
    ensure!(
        source.joins.is_empty(),
        "joins are only supported inside a byte decoder"
    );
    if let Some((previous, t)) = prior {
        ensure!(
            table_name(&source.relation)? == previous,
            "expected preceding CTE {previous}"
        );
        return Ok(t);
    }
    if let TableFactor::Derived {
        lateral: false,
        subquery,
        alias: Some(alias),
        sample: None,
    } = &source.relation
    {
        plain(subquery)?;
        ensure!(subquery.with.is_none(), "nested CTE");
        if let SetExpr::Values(v) = &*subquery.body {
            return values(aliases(alias)?, &v.rows);
        }
    }
    bail!("use a VALUES source or a bounded recursive decoder")
}

fn project(
    plan: &mut Plan,
    s: &Select,
    prior: Option<(String, Table)>,
    final_select: bool,
) -> Result<Table> {
    let Table { mut rel, columns } = input_table(s, prior)?;
    let mut b = Binder {
        plan,
        columns: &columns,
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
    if let [SelectItem::Wildcard(opts)] = s.projection.as_slice() {
        ensure!(!columns.is_empty(), "empty wildcard");
        ensure!(
            b.plan.expected_type_urls.is_empty(),
            "name the decoded value column explicitly"
        );
        ensure!(
            opts == &WildcardAdditionalOptions::default(),
            "unsupported wildcard modifiers"
        );
        return Ok(Table { rel, columns });
    }
    let mut output = Vec::new();
    let mut expressions = Vec::new();
    for (i, item) in s.projection.iter().enumerate() {
        let (expr, label) = match item {
            SelectItem::ExprWithAlias { expr, alias } => (expr, ident(alias)?),
            SelectItem::UnnamedExpr(x @ Expr::Identifier(id)) => (x, ident(id)?),
            SelectItem::UnnamedExpr(x) => (x, format!("column_{}", i + 1)),
            _ => bail!("unsupported projection"),
        };
        if let Expr::Function(f) = expr {
            let (fun, args) = call(f)?;
            if fun == "sum" {
                ensure!(
                    final_select && s.projection.len() == 1 && args.len() == 1,
                    "SUM must be the sole final projection"
                );
                let (value, _) = b.scalar(args[0], 0)?;
                let sum = pb::AggregateFunction {
                    function_reference: declare(b.plan, "arithmetic", "sum:i32"),
                    arguments: vec![argument(value)],
                    phase: pb::AggregationPhase::InitialToResult as i32,
                    output_type: Some(pb::Type {
                        kind: Some(ty::Kind::I64(ty::I64 {
                            nullability: ty::Nullability::Nullable as i32,
                            ..Default::default()
                        })),
                    }),
                    ..Default::default()
                };
                let agg = pb::AggregateRel {
                    input: Some(Box::new(rel)),
                    measures: vec![pb::aggregate_rel::Measure {
                        measure: Some(sum),
                        filter: None,
                    }],
                    ..Default::default()
                };
                return Ok(Table {
                    rel: Rel {
                        rel_type: Some(R::Aggregate(Box::new(agg))),
                    },
                    columns: vec![(label, true)],
                });
            }
        }
        let (value, nullable) = b.scalar(expr, 0)?;
        expressions.push(value);
        output.push((label, nullable));
    }
    check_columns(&output)?;
    let offset = columns.len() as i32;
    let emit = pb::rel_common::Emit {
        output_mapping: (offset..offset + output.len() as i32).collect(),
    };
    let proj = pb::ProjectRel {
        common: Some(pb::RelCommon {
            emit_kind: Some(pb::rel_common::EmitKind::Emit(emit)),
            ..Default::default()
        }),
        input: Some(Box::new(rel)),
        expressions,
        ..Default::default()
    };
    Ok(Table {
        rel: Rel {
            rel_type: Some(R::Project(Box::new(proj))),
        },
        columns: output,
    })
}

pub(crate) fn build(sql: &str, input: Option<&[u8]>) -> Result<Plan> {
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
    plain(&q)?;
    let mut plan = Plan {
        version: Some(pb::Version {
            minor_number: 110,
            producer: "loom-sql".into(),
            ..Default::default()
        }),
        execution_behavior: Some(pb::ExecutionBehavior {
            variable_eval_mode: pb::execution_behavior::VariableEvaluationMode::PerPlan as i32,
        }),
        ..Default::default()
    };
    let mut prior = None;
    let mut seen = HashSet::new();
    if let Some(w) = &q.with {
        ensure!(w.cte_tables.len() <= 12, "CTE depth budget exceeded");
        for cte in &w.cte_tables {
            let n = ident(&cte.alias.name)?;
            ensure!(
                n != "source_bytes" && seen.insert(n.clone()),
                "reserved or duplicate CTE name"
            );
            ensure!(
                cte.from.is_none() && cte.materialized.is_none() && cte.query.with.is_none(),
                "unsupported CTE modifier"
            );
            plain(&cte.query)?;
            let labels = aliases(&cte.alias)?;
            let t = match &*cte.query.body {
                SetExpr::Values(v) if prior.is_none() => values(labels, &v.rows)?,
                SetExpr::SetOperation {
                    op: SetOperator::Union,
                    set_quantifier: SetQuantifier::All,
                    left,
                    right,
                } if w.recursive && prior.is_none() => {
                    if let (SetExpr::Values(seed), [col]) = (&**left, labels.as_slice()) {
                        sequence(&n, col, seed, select(right)?)?
                    } else {
                        decode::lower(&mut plan, select(left)?, select(right)?, &n, &labels, input)?
                    }
                }
                body => {
                    let mut t = project(&mut plan, select(body)?, prior, false)?;
                    if !labels.is_empty() {
                        ensure!(labels.len() == t.columns.len(), "CTE alias count mismatch");
                        for (col, label) in t.columns.iter_mut().zip(labels) {
                            col.0 = label;
                        }
                        check_columns(&t.columns)?;
                    }
                    t
                }
            };
            prior = Some((n, t));
        }
    }
    let t = project(&mut plan, select(&q.body)?, prior, true)?;
    let root = pb::RelRoot {
        input: Some(t.rel),
        names: t.columns.into_iter().map(|(n, _)| n).collect(),
    };
    plan.relations.push(pb::PlanRel {
        rel_type: Some(pb::plan_rel::RelType::Root(root)),
        ..Default::default()
    });
    Ok(plan)
}
