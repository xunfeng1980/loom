use super::{width, Expr, Field, Kind, Node, Result, Scope};
use crate::sql::wire::{lit, rel};
use serde::Deserialize;
use substrait_prost::{
    expression::literal::LiteralType, join_rel::JoinType, rel::RelType, JoinRel, LateralJoinRel,
    Plan, Rel, RelCommon,
};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(in crate::audit) struct Join {
    left: Box<Node>,
    right: Box<Node>,
    condition: Expr,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(in crate::audit) struct DependentJoin {
    left: Box<Node>,
    right: Box<Node>,
}

impl Join {
    pub(super) fn lower(
        self,
        plan: &mut Plan,
        depth: usize,
        scope: &mut Scope,
        kind: JoinType,
    ) -> Result<(Rel, Vec<Field>)> {
        let (left, mut fields) = self.left.lower_in(plan, depth + 1, scope)?;
        let (right, right_fields) = self.right.lower_in(plan, depth + 1, scope)?;
        let split = fields.len();
        width(split + right_fields.len())?;
        fields.extend(right_fields);
        // ON is bound against both original schemas, before null extension
        // or removing the unprojected side of a semi, anti or mark join.
        let (predicate, field) = self.condition.scalar(plan, &fields, 0, &scope.outers)?;
        if field.kind != Kind::Bool {
            return Err(c"expected boolean join predicate");
        }
        output(&mut fields, split, kind)?;
        let join = JoinRel {
            left: Some(Box::new(left)),
            right: Some(Box::new(right)),
            r#type: kind as i32,
            expression: Some(Box::new(predicate)),
            ..Default::default()
        };
        Ok((rel(RelType::Join(Box::new(join))), fields))
    }
}

impl DependentJoin {
    pub(super) fn lower(
        self,
        plan: &mut Plan,
        depth: usize,
        scope: &mut Scope,
        kind: JoinType,
    ) -> Result<(Rel, Vec<Field>)> {
        let (left, fields) = self.left.lower_in(plan, depth + 1, scope)?;
        scope.outers.push(fields);
        let (right, right_fields) = self.right.lower_in(plan, depth + 1, scope)?;
        let mut fields = scope.outers.pop().ok_or(c"unresolved lateral join frame")?;
        if kind == JoinType::LeftSingle && right_fields.len() != 1 {
            return Err(c"expected one scalar subquery column");
        }
        let split = fields.len();
        width(split + right_fields.len())?;
        fields.extend(right_fields);
        output(&mut fields, split, kind)?;
        // The entire correlated predicate lives inside the right subtree.
        // TRUE marks existence independently of any NULL values in its rows.
        scope.last_anchor += 1;
        let join = LateralJoinRel {
            common: Some(RelCommon {
                rel_anchor: Some(scope.last_anchor),
                ..Default::default()
            }),
            left: Some(Box::new(left)),
            right: Some(Box::new(right)),
            r#type: kind as i32,
            expression: Some(Box::new(lit(LiteralType::Boolean(true)))),
            ..Default::default()
        };
        Ok((rel(RelType::LateralJoin(Box::new(join))), fields))
    }
}

fn output(fields: &mut Vec<Field>, split: usize, kind: JoinType) -> Result<()> {
    use JoinType::*;
    let nullable = match kind {
        Inner => return Ok(()),
        Left | LeftSingle => &mut fields[split..],
        Right => &mut fields[..split],
        Outer => &mut fields[..],
        LeftSemi | LeftAnti | LeftMark => {
            fields.truncate(split);
            if kind == LeftMark {
                width(split + 1)?;
                fields.push(Field {
                    kind: Kind::Bool,
                    nullable: true,
                });
            }
            return Ok(());
        }
        RightSemi | RightAnti => {
            fields.drain(..split);
            return Ok(());
        }
        _ => return Err(c"unsupported bound join kind"),
    };
    for field in nullable {
        field.nullable = true;
    }
    Ok(())
}
