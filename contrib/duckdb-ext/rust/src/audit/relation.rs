//! Each relation returns exactly the fields visible to its parent. In
//! particular DuckDB projections replace their input, while Substrait
//! projections append expressions before applying an emit mapping.
use super::{
    expr::{Expr, ExprOp},
    Field, Object, Result,
};
use crate::sql::{
    wire::{lit, rel},
    Kind, MAX_COLUMNS,
};
use serde::Deserialize;
use substrait_prost::{
    aggregate_rel::Grouping,
    expression::literal::LiteralType,
    join_rel::JoinType,
    r#type::{Nullability, Struct},
    read_rel::{NamedTable, ReadType},
    rel::RelType,
    rel_common::{Emit, EmitKind},
    sort_field::{SortDirection, SortKind},
    AggregateRel, CrossRel, FetchRel, FilterRel, JoinRel, NamedStruct, Plan, ProjectRel, ReadRel,
    Rel, RelCommon, SortField, SortRel,
};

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
        table: [String; 3],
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
    Join {
        left: Box<Node>,
        right: Box<Node>,
        condition: Expr,
    },
    LeftJoin {
        left: Box<Node>,
        right: Box<Node>,
        condition: Expr,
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

impl Node {
    pub(super) fn lower(self, plan: &mut Plan, depth: usize) -> Result<(Rel, Vec<Field>)> {
        if depth >= 20 {
            return Err(c"bound relation nesting limit exceeded");
        }
        let (node, fields) = match self.0 {
            RelOp::Read { table, columns } => {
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
                        names: Vec::from(table),
                        ..Default::default()
                    })),
                    ..Default::default()
                };
                (RelType::Read(Box::new(read)), fields)
            }
            RelOp::Project { input, exprs } => {
                width(exprs.len())?;
                let (input, fields) = input.lower(plan, depth + 1)?;
                let mut output_mapping = vec![];
                let mut expressions = vec![];
                let mut output = vec![];
                for expr in exprs {
                    if let Object(ExprOp::Col { index }) = expr {
                        output.push(Field::at(&fields, index)?);
                        output_mapping.push(index as i32);
                    } else {
                        let (node, field) = expr.scalar(plan, &fields, 0)?;
                        output_mapping.push((fields.len() + expressions.len()) as i32);
                        expressions.push(node);
                        output.push(field);
                    }
                }
                width(fields.len() + expressions.len())?;
                let project = ProjectRel {
                    input: Some(Box::new(input)),
                    common: Some(RelCommon {
                        emit_kind: Some(EmitKind::Emit(Emit { output_mapping })),
                        ..Default::default()
                    }),
                    expressions,
                    ..Default::default()
                };
                (RelType::Project(Box::new(project)), output)
            }
            RelOp::Filter { input, condition } => {
                let (input, fields) = input.lower(plan, depth + 1)?;
                let filter = FilterRel {
                    input: Some(Box::new(input)),
                    condition: Some(Box::new(condition.scalar(plan, &fields, 0)?.0)),
                    ..Default::default()
                };
                (RelType::Filter(Box::new(filter)), fields)
            }
            RelOp::Join {
                left,
                right,
                condition,
            } => {
                return join(
                    plan,
                    depth,
                    *left,
                    *right,
                    Some((JoinType::Inner, condition)),
                );
            }
            RelOp::LeftJoin {
                left,
                right,
                condition,
            } => {
                return join(
                    plan,
                    depth,
                    *left,
                    *right,
                    Some((JoinType::Left, condition)),
                );
            }
            RelOp::Cross { left, right } => {
                return join(plan, depth, *left, *right, None);
            }
            RelOp::Aggregate {
                input,
                groups,
                measures,
            } => {
                width(groups.len() + measures.len())?;
                let (input, fields) = input.lower(plan, depth + 1)?;
                let mut output = vec![];
                let mut aggregate = AggregateRel {
                    input: Some(Box::new(input)),
                    groupings: vec![Grouping {
                        expression_references: (0..groups.len() as u32).collect(),
                    }],
                    ..Default::default()
                };
                for group in groups {
                    let (node, field) = group.scalar(plan, &fields, 0)?;
                    aggregate.grouping_expressions.push(node);
                    output.push(field);
                }
                for measure in measures {
                    let (node, field) = measure.measure(plan, &fields)?;
                    aggregate.measures.push(node);
                    output.push(field);
                }
                (RelType::Aggregate(Box::new(aggregate)), output)
            }
            RelOp::Sort { input, keys } => {
                width(keys.len())?;
                let (input, fields) = input.lower(plan, depth + 1)?;
                let mut sorts = vec![];
                for Object(key) in keys {
                    let direction = match (key.asc, key.nulls_first) {
                        (true, true) => SortDirection::AscNullsFirst,
                        (true, false) => SortDirection::AscNullsLast,
                        (false, true) => SortDirection::DescNullsFirst,
                        (false, false) => SortDirection::DescNullsLast,
                    };
                    sorts.push(SortField {
                        expr: Some(key.expr.scalar(plan, &fields, 0)?.0),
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
                let (input, fields) = input.lower(plan, depth + 1)?;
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

fn join(
    plan: &mut Plan,
    depth: usize,
    left: Node,
    right: Node,
    condition: Option<(JoinType, Expr)>,
) -> Result<(Rel, Vec<Field>)> {
    let (left, mut fields) = left.lower(plan, depth + 1)?;
    let (right, right_fields) = right.lower(plan, depth + 1)?;
    let split = fields.len();
    width(split + right_fields.len())?;
    fields.extend(right_fields);
    let left = Some(Box::new(left));
    let right = Some(Box::new(right));
    let node = match condition {
        Some((kind, expr)) => {
            // The predicate sees the original schema. Only the result of a
            // left join can acquire NULLs for unmatched right rows.
            let (predicate, field) = expr.scalar(plan, &fields, 0)?;
            if field.kind != Kind::Bool {
                return Err(c"expected boolean join predicate");
            }
            if kind == JoinType::Left {
                for field in &mut fields[split..] {
                    field.nullable = true;
                }
            }
            RelType::Join(Box::new(JoinRel {
                left,
                right,
                r#type: kind as i32,
                expression: Some(Box::new(predicate)),
                ..Default::default()
            }))
        }
        None => RelType::Cross(Box::new(CrossRel {
            left,
            right,
            ..Default::default()
        })),
    };
    Ok((rel(node), fields))
}
