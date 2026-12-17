//! Project in SELECT order, preserving the original column identities
//! for qualified ORDER BY references after grouping or renaming.

use super::{
    unnest,
    wire::{col, lit, rel},
    Builder, Result, MAX_COLUMNS,
};
use sqlparser::ast::{
    Expr, GroupByExpr, LimitClause, OrderBy, OrderByKind, Select, SelectItem,
    SelectItemQualifiedWildcardKind, Value,
};
use substrait_prost::{
    aggregate_rel::{Grouping, Measure},
    expression::literal::LiteralType,
    rel::RelType,
    rel_common::{Emit, EmitKind},
    sort_field::{SortDirection, SortKind},
    AggregateRel, FetchRel, ProjectRel, Rel, RelCommon, SortField, SortRel,
};

pub(super) struct Output {
    pub name: String,
    source: Option<usize>,
    index: usize,
}

impl Builder {
    pub(super) fn project(
        &mut self,
        mut input: Rel,
        select: &Select,
    ) -> Result<(Rel, Vec<Output>)> {
        let GroupByExpr::Expressions(keys, modifiers) = &select.group_by else {
            return Err("unsupported GROUP BY ALL".into());
        };
        if !modifiers.is_empty() {
            return Err("unsupported GROUP BY modifier".into());
        }
        let keys = keys
            .iter()
            .map(|e| self.resolve(e))
            .collect::<Result<Vec<_>>>()?;
        let aggregate = |e: &Expr| matches!(unnest(e), Expr::Function(_) | Expr::Cast { .. });
        let grouped = !keys.is_empty()
            || select.projection.iter().any(|item| match item {
                SelectItem::UnnamedExpr(e) | SelectItem::ExprWithAlias { expr: e, .. } => {
                    aggregate(e)
                }
                _ => false,
            });
        let mut measures = vec![];
        let mut expressions = vec![];
        let mut outputs = vec![];
        for item in &select.projection {
            let (expr, alias) = match item {
                SelectItem::UnnamedExpr(e) => (e, None),
                SelectItem::ExprWithAlias { expr, alias } => (expr, Some(alias.value.clone())),
                SelectItem::Wildcard(options) | SelectItem::QualifiedWildcard(_, options) => {
                    if grouped || *options != Default::default() {
                        return Err("unsupported grouped or modified wildcard".into());
                    }
                    let qualifier = match item {
                        SelectItem::Wildcard(_) => None,
                        SelectItem::QualifiedWildcard(
                            SelectItemQualifiedWildcardKind::ObjectName(t),
                            _,
                        ) if t.0.len() == 1 => {
                            Some(&t.0[0].as_ident().ok_or("expected table alias")?.value)
                        }
                        _ => return Err("expected table.*".into()),
                    };
                    let start = outputs.len();
                    for (index, c) in self.columns.iter().enumerate() {
                        if qualifier.is_none_or(|name| name.eq_ignore_ascii_case(&c.qualifier)) {
                            if outputs.len() >= MAX_COLUMNS {
                                return Err("too many SELECT columns".into());
                            }
                            outputs.push(Output {
                                name: c.name.clone(),
                                source: Some(index),
                                index,
                            });
                        }
                    }
                    if outputs.len() == start {
                        return Err("unknown wildcard qualifier".into());
                    }
                    continue;
                }
            };
            let output = if aggregate(expr) {
                let (measure, name) = self.aggregate(expr, alias)?;
                let index = keys.len() + measures.len();
                measures.push(Measure {
                    measure: Some(measure),
                    filter: None,
                });
                Output {
                    name,
                    source: None,
                    index,
                }
            } else if matches!(
                unnest(expr),
                Expr::Identifier(_) | Expr::CompoundIdentifier(_)
            ) {
                let source = self.resolve(expr)?;
                let index = if grouped {
                    keys.iter()
                        .position(|&k| k == source)
                        .ok_or("column missing from GROUP BY")?
                } else {
                    source
                };
                let name = alias.unwrap_or_else(|| self.columns[source].name.clone());
                Output {
                    name,
                    source: Some(source),
                    index,
                }
            } else {
                if grouped {
                    return Err("expected a grouping column or aggregate".into());
                }
                let name = alias.ok_or("computed expressions require an AS alias")?;
                let index = self.columns.len() + expressions.len();
                expressions.push(self.scalar(expr, 0)?.node);
                Output {
                    name,
                    source: None,
                    index,
                }
            };
            outputs.push(output);
        }
        let mut names = std::collections::HashSet::new();
        if outputs.len() > MAX_COLUMNS
            || outputs
                .iter()
                .any(|o| o.name.is_empty() || !names.insert(o.name.to_ascii_lowercase()))
        {
            return Err("expected at most 1024 distinct, nonempty output names".into());
        }
        let width = if grouped {
            let width = keys.len() + measures.len();
            input = rel(RelType::Aggregate(Box::new(AggregateRel {
                input: Some(Box::new(input)),
                groupings: vec![Grouping {
                    expression_references: (0..keys.len() as u32).collect(),
                }],
                grouping_expressions: keys.into_iter().map(col).collect(),
                measures,
                ..Default::default()
            })));
            width
        } else {
            self.columns.len()
        };
        // Substrait appends expressions to the input. Emit selects only the
        // requested columns, in SQL order. Skip an identity projection.
        if !expressions.is_empty()
            || outputs.len() != width
            || outputs.iter().enumerate().any(|(i, o)| i != o.index)
        {
            let output_mapping = outputs.iter().map(|o| o.index as i32).collect();
            input = rel(RelType::Project(Box::new(ProjectRel {
                input: Some(Box::new(input)),
                common: Some(RelCommon {
                    emit_kind: Some(EmitKind::Emit(Emit { output_mapping })),
                    ..Default::default()
                }),
                expressions,
                ..Default::default()
            })));
        }
        Ok((input, outputs))
    }

    pub(super) fn order(&self, input: Rel, order: &OrderBy, outputs: &[Output]) -> Result<Rel> {
        let OrderBy {
            kind: OrderByKind::Expressions(items),
            interpolate: None,
        } = order
        else {
            return Err("expected ORDER BY columns".into());
        };
        let mut sorts = vec![];
        for item in items {
            if item.with_fill.is_some() {
                return Err("unsupported ORDER BY modifier".into());
            }
            let alias = match unnest(&item.expr) {
                Expr::Identifier(id) => outputs
                    .iter()
                    .position(|o| id.value.eq_ignore_ascii_case(&o.name)),
                _ => None,
            };
            let index = if let Some(i) = alias {
                i
            } else {
                let source = self.resolve(&item.expr)?;
                outputs
                    .iter()
                    .position(|o| o.source == Some(source))
                    .ok_or("ORDER BY column must be selected")?
            };
            let direction = match (
                item.options.asc.unwrap_or(true),
                item.options.nulls_first.unwrap_or(false),
            ) {
                (true, true) => SortDirection::AscNullsFirst,
                (true, false) => SortDirection::AscNullsLast,
                (false, true) => SortDirection::DescNullsFirst,
                (false, false) => SortDirection::DescNullsLast,
            };
            sorts.push(SortField {
                expr: Some(col(index)),
                sort_kind: Some(SortKind::Direction(direction as i32)),
            });
        }
        Ok(rel(RelType::Sort(Box::new(SortRel {
            input: Some(Box::new(input)),
            sorts,
            ..Default::default()
        }))))
    }
}

pub(super) fn fetch(input: Rel, clause: &LimitClause) -> Result<Rel> {
    let LimitClause::LimitOffset {
        limit: Some(limit),
        offset,
        limit_by,
    } = clause
    else {
        return Err("expected LIMIT n [OFFSET m]".into());
    };
    if !limit_by.is_empty() {
        return Err("unsupported LIMIT BY".into());
    }
    let bound = |expr: &Expr| {
        if let Expr::Value(v) = expr {
            if let Value::Number(s, false) = &v.value {
                if let Ok(n @ 0..) = s.parse::<i64>() {
                    return Ok(Box::new(lit(LiteralType::I64(n))));
                }
            }
        }
        Err("expected a nonnegative integer LIMIT or OFFSET")
    };
    Ok(rel(RelType::Fetch(Box::new(FetchRel {
        input: Some(Box::new(input)),
        count_expr: Some(bound(limit)?),
        offset_expr: offset.as_ref().map(|v| bound(&v.value)).transpose()?,
        ..Default::default()
    }))))
}
