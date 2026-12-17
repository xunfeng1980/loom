//! Each relation returns exactly the fields visible to its parent. In
//! particular DuckDB projections replace their input, while Substrait
//! projections append expressions before applying an emit mapping.
use super::{
    expr::{Expr, ExprOp},
    Field, Kind, Object, Result,
};
use crate::sql::{
    wire::{col, lit, rel},
    MAX_COLUMNS,
};
use serde::Deserialize;
use substrait_prost::{
    aggregate_rel::Grouping,
    expression::literal::LiteralType,
    join_rel::JoinType,
    plan_rel,
    r#type::{Nullability, Struct},
    read_rel::{NamedTable, ReadType},
    rel::RelType,
    rel_common::{Emit, EmitKind},
    sort_field::{SortDirection, SortKind},
    AggregateRel, CrossRel, FetchRel, FilterRel, NamedStruct, Plan, PlanRel, ProjectRel, ReadRel,
    ReferenceRel, Rel, RelCommon, SortField, SortRel,
};

mod joins;
use joins::{DependentJoin, Join};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Column {
    name: String,
    ty: String,
    nullable: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Key {
    expr: Expr,
    asc: bool,
    nulls_first: bool,
}

pub(super) type Node = Object<RelOp>;

#[derive(Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
pub(super) enum RelOp {
    Read {
        table: Vec<String>,
        columns: Vec<Object<Column>>,
    },
    Project {
        input: Box<Node>,
        exprs: Vec<Expr>,
    },
    Filter {
        input: Box<Node>,
        condition: Expr,
    },
    Join(Join),
    LeftJoin(Join),
    RightJoin(Join),
    FullJoin(Join),
    SemiJoin(Join),
    AntiJoin(Join),
    RightSemiJoin(Join),
    RightAntiJoin(Join),
    MarkJoin(Join),
    SingleJoin(Join),
    ExistsJoin(DependentJoin),
    ScalarJoin(DependentJoin),
    Distinct {
        input: Box<Node>,
    },
    Cte {
        index: u64,
        input: Box<Node>,
        body: Box<Node>,
    },
    CteRef {
        index: u64,
        types: Vec<String>,
    },
    Cross {
        left: Box<Node>,
        right: Box<Node>,
    },
    Aggregate {
        input: Box<Node>,
        groups: Vec<Expr>,
        measures: Vec<Expr>,
    },
    Sort {
        input: Box<Node>,
        keys: Vec<Object<Key>>,
    },
    Fetch {
        input: Box<Node>,
        count: i64,
        offset: i64,
    },
}

fn width(n: usize) -> Result<()> {
    if n > MAX_COLUMNS {
        return Err(c"bound column limit exceeded");
    }
    Ok(())
}

struct CteBinding {
    index: u64,
    ordinal: i32,
    fields: Vec<Field>,
}

#[derive(Default)]
struct Scope {
    ctes: Vec<CteBinding>,
    outers: Vec<Vec<Field>>,
    last_anchor: u32,
}

fn aggregate(input: Rel, keys: usize) -> AggregateRel {
    AggregateRel {
        input: Some(Box::new(input)),
        groupings: vec![Grouping {
            expression_references: (0..keys as u32).collect(),
        }],
        ..Default::default()
    }
}

fn project(
    input: Rel,
    output_mapping: Vec<i32>,
    expressions: Vec<substrait_prost::Expression>,
) -> RelType {
    RelType::Project(Box::new(ProjectRel {
        input: Some(Box::new(input)),
        common: Some(RelCommon {
            emit_kind: Some(EmitKind::Emit(Emit { output_mapping })),
            ..Default::default()
        }),
        expressions,
        ..Default::default()
    }))
}

impl Node {
    pub(super) fn lower(self, plan: &mut Plan, depth: usize) -> Result<(Rel, Vec<Field>)> {
        self.lower_in(plan, depth, &mut Scope::default())
    }

    fn lower_in(
        self,
        plan: &mut Plan,
        depth: usize,
        scope: &mut Scope,
    ) -> Result<(Rel, Vec<Field>)> {
        if depth >= 20 {
            return Err(c"bound relation nesting limit exceeded");
        }
        let (node, fields) = match self.0 {
            RelOp::Read { table, columns } => {
                // Portable exports use the original spelling. Bound inline
                // reads and audit use the full catalog, schema and table.
                if !(1..=3).contains(&table.len())
                    || table.iter().any(|s| s.is_empty() || s.contains('.'))
                {
                    return Err(c"invalid bound table name");
                }
                width(columns.len())?;
                let mut fields = Vec::new();
                let mut names = Vec::new();
                for Object(c) in columns {
                    fields.push(Field::new(&c.ty, c.nullable)?);
                    names.push(c.name);
                }
                let read = ReadRel {
                    base_schema: Some(NamedStruct {
                        names,
                        r#struct: Some(Struct {
                            types: fields.iter().map(|f| f.ty()).collect(),
                            nullability: Nullability::Required as i32,
                            ..Default::default()
                        }),
                    }),
                    read_type: Some(ReadType::NamedTable(NamedTable {
                        names: table,
                        ..Default::default()
                    })),
                    ..Default::default()
                };
                (RelType::Read(Box::new(read)), fields)
            }
            RelOp::Project { input, exprs } => {
                width(exprs.len())?;
                let (input, fields) = input.lower_in(plan, depth + 1, scope)?;
                let mut output_mapping = vec![];
                let mut expressions = vec![];
                let mut output = vec![];
                for expr in exprs {
                    if let Object(ExprOp::Col { index }) = expr {
                        output.push(Field::at(&fields, index)?);
                        output_mapping.push(index as i32);
                    } else {
                        let (node, field) = expr.scalar(plan, &fields, 0, &scope.outers)?;
                        output_mapping.push((fields.len() + expressions.len()) as i32);
                        expressions.push(node);
                        output.push(field);
                    }
                }
                width(fields.len() + expressions.len())?;
                (project(input, output_mapping, expressions), output)
            }
            RelOp::Filter { input, condition } => {
                let (input, fields) = input.lower_in(plan, depth + 1, scope)?;
                let filter = FilterRel {
                    input: Some(Box::new(input)),
                    condition: Some(Box::new(
                        condition.scalar(plan, &fields, 0, &scope.outers)?.0,
                    )),
                    ..Default::default()
                };
                (RelType::Filter(Box::new(filter)), fields)
            }
            RelOp::Join(j) => return j.lower(plan, depth, scope, JoinType::Inner),
            RelOp::LeftJoin(j) => return j.lower(plan, depth, scope, JoinType::Left),
            RelOp::RightJoin(j) => return j.lower(plan, depth, scope, JoinType::Right),
            RelOp::FullJoin(j) => return j.lower(plan, depth, scope, JoinType::Outer),
            RelOp::SemiJoin(j) => return j.lower(plan, depth, scope, JoinType::LeftSemi),
            RelOp::AntiJoin(j) => return j.lower(plan, depth, scope, JoinType::LeftAnti),
            RelOp::RightSemiJoin(j) => return j.lower(plan, depth, scope, JoinType::RightSemi),
            RelOp::RightAntiJoin(j) => return j.lower(plan, depth, scope, JoinType::RightAnti),
            RelOp::MarkJoin(j) => return j.lower(plan, depth, scope, JoinType::LeftMark),
            RelOp::SingleJoin(j) => return j.lower(plan, depth, scope, JoinType::LeftSingle),
            RelOp::ExistsJoin(j) => return j.lower(plan, depth, scope, JoinType::LeftMark),
            RelOp::ScalarJoin(j) => return j.lower(plan, depth, scope, JoinType::LeftSingle),
            RelOp::Cross { left, right } => {
                let (left, mut fields) = left.lower_in(plan, depth + 1, scope)?;
                let (right, right_fields) = right.lower_in(plan, depth + 1, scope)?;
                width(fields.len() + right_fields.len())?;
                fields.extend(right_fields);
                let cross = CrossRel {
                    left: Some(Box::new(left)),
                    right: Some(Box::new(right)),
                    ..Default::default()
                };
                (RelType::Cross(Box::new(cross)), fields)
            }
            RelOp::Distinct { input } => {
                let (input, fields) = input.lower_in(plan, depth + 1, scope)?;
                // GROUP BY () would manufacture a row even for an empty input.
                if fields.is_empty() {
                    return Err(c"empty bound DISTINCT schema");
                }
                let mut aggregate = aggregate(input, fields.len());
                aggregate.grouping_expressions = (0..fields.len()).map(col).collect();
                (RelType::Aggregate(Box::new(aggregate)), fields)
            }
            RelOp::Cte { index, input, body } => {
                if scope.ctes.iter().any(|b| b.index == index) {
                    return Err(c"duplicate bound CTE index");
                }
                // A shared PlanRel can see earlier CTEs but has its own outer-row scope.
                let outers = std::mem::take(&mut scope.outers);
                let (input, fields) = input.lower_in(plan, depth + 1, scope)?;
                scope.outers = outers;
                let ordinal = plan.relations.len() as i32;
                plan.relations.push(PlanRel {
                    rel_type: Some(plan_rel::RelType::Rel(input)),
                    ..Default::default()
                });
                scope.ctes.push(CteBinding {
                    index,
                    ordinal,
                    fields,
                });
                let result = body.lower_in(plan, depth + 1, scope);
                scope.ctes.pop();
                return result;
            }
            RelOp::CteRef { index, types } => {
                let binding = scope
                    .ctes
                    .iter()
                    .find(|b| b.index == index)
                    .ok_or(c"unresolved bound CTE reference")?;
                if types.len() != binding.fields.len()
                    || types
                        .iter()
                        .zip(&binding.fields)
                        .any(|(ty, f)| Kind::from_catalog(ty).ok() != Some(f.kind))
                {
                    return Err(c"bound CTE schema mismatch");
                }
                let reference = ReferenceRel {
                    subtree_ordinal: binding.ordinal,
                    ..Default::default()
                };
                (RelType::Reference(reference), binding.fields.clone())
            }
            RelOp::Aggregate {
                input,
                groups,
                measures,
            } => {
                width(groups.len() + measures.len())?;
                let (input, fields) = input.lower_in(plan, depth + 1, scope)?;
                let mut output = vec![];
                let mut aggregate = aggregate(input, groups.len());
                for group in groups {
                    let (node, field) = group.scalar(plan, &fields, 0, &scope.outers)?;
                    aggregate.grouping_expressions.push(node);
                    output.push(field);
                }
                // A decimal AVG expands to two physical measures and one
                // projection. Restore the original group and measure positions.
                let keys = output.len();
                let mut mapping: Vec<i32> = (0..keys as i32).collect();
                let mut computed = vec![];
                for measure in measures {
                    let index = keys + aggregate.measures.len();
                    let (field, expression) = measure.measure(
                        plan,
                        &fields,
                        &scope.outers,
                        index,
                        &mut aggregate.measures,
                    )?;
                    if let Some(expr) = expression {
                        computed.push((mapping.len(), expr));
                    }
                    mapping.push(index as i32);
                    output.push(field);
                }
                let n = keys + aggregate.measures.len();
                width(n + computed.len())?;
                let node = RelType::Aggregate(Box::new(aggregate));
                if computed.is_empty() {
                    (node, output)
                } else {
                    let mut expressions = vec![];
                    for (position, expr) in computed {
                        mapping[position] = (n + expressions.len()) as i32;
                        expressions.push(expr);
                    }
                    (project(rel(node), mapping, expressions), output)
                }
            }
            RelOp::Sort { input, keys } => {
                width(keys.len())?;
                let (input, fields) = input.lower_in(plan, depth + 1, scope)?;
                let mut sorts = vec![];
                for Object(key) in keys {
                    let direction = match (key.asc, key.nulls_first) {
                        (true, true) => SortDirection::AscNullsFirst,
                        (true, false) => SortDirection::AscNullsLast,
                        (false, true) => SortDirection::DescNullsFirst,
                        (false, false) => SortDirection::DescNullsLast,
                    };
                    sorts.push(SortField {
                        expr: Some(key.expr.scalar(plan, &fields, 0, &scope.outers)?.0),
                        sort_kind: Some(SortKind::Direction(direction as i32)),
                    });
                }
                let sort = SortRel {
                    input: Some(Box::new(input)),
                    sorts,
                    ..Default::default()
                };
                (RelType::Sort(Box::new(sort)), fields)
            }
            RelOp::Fetch {
                input,
                count,
                offset,
            } => {
                if count < 0 || offset < 0 {
                    return Err(c"negative bound fetch or offset");
                }
                let (input, fields) = input.lower_in(plan, depth + 1, scope)?;
                let fetch = FetchRel {
                    input: Some(Box::new(input)),
                    count_expr: Some(Box::new(lit(LiteralType::I64(count)))),
                    offset_expr: Some(Box::new(lit(LiteralType::I64(offset)))),
                    ..Default::default()
                };
                (RelType::Fetch(Box::new(fetch)), fields)
            }
        };
        Ok((rel(node), fields))
    }
}

#[cfg(test)]
#[path = "join_tests.rs"]
mod join_tests;
