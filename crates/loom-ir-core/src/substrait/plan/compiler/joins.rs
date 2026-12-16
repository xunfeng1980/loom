use super::*;
use comparison_join_key::{comparison_type::InnerType, SimpleComparisonType};
use join_rel::JoinType as J;

impl Planner<'_> {
    pub(super) fn join<'r>(&mut self, r: &'r R) -> Result<(Query, Option<&'r RelCommon>)> {
        // The physical join enums do not have the same integer layout as
        // JoinRel. Map by the schema's enum name, never a numeric cast.
        let (kind, left, right, condition, post, common) = match r {
            R::Join(x) => (
                Some(x.r#type()),
                &x.left,
                &x.right,
                &x.expression,
                &x.post_join_filter,
                &x.common,
            ),
            R::LateralJoin(x) => (
                Some(x.r#type()),
                &x.left,
                &x.right,
                &x.expression,
                &x.post_join_filter,
                &x.common,
            ),
            R::NestedLoopJoin(x) => (
                J::from_str_name(x.r#type().as_str_name()),
                &x.left,
                &x.right,
                &x.expression,
                &None,
                &x.common,
            ),
            R::HashJoin(x) => (
                J::from_str_name(x.r#type().as_str_name()),
                &x.left,
                &x.right,
                &x.residual_expression,
                &x.post_join_filter,
                &x.common,
            ),
            R::MergeJoin(x) => (
                J::from_str_name(x.r#type().as_str_name()),
                &x.left,
                &x.right,
                &x.residual_expression,
                &x.post_join_filter,
                &x.common,
            ),
            _ => unreachable!(),
        };
        let kind = kind.ok_or("invalid join type")?;
        let lateral = matches!(r, R::LateralJoin(_));
        let a = self
            .rel(left.as_deref())
            .map_err(|e| format!("join.left: {e}"))?;
        let l = self.alias();
        let mut lc = a.cols(&l);
        if lateral {
            if !matches!(
                kind,
                J::Inner | J::Left | J::LeftSemi | J::LeftAnti | J::LeftSingle | J::LeftMark
            ) {
                return Err("invalid lateral join type".into());
            }
            let anchor = common
                .as_ref()
                .and_then(|c| c.rel_anchor)
                .ok_or("LateralJoinRel requires rel_anchor")?;
            self.outer.push((Some(anchor), lc.clone()));
        }
        let b = self
            .rel(right.as_deref())
            .map_err(|e| format!("join.right: {e}"))?;
        if lateral {
            self.outer.pop();
        }
        let rr = self.alias();
        let mut rc = b.cols(&rr);
        let mut conditions = match r {
            R::HashJoin(x) => self.keys(&x.keys, &lc, &rc)?,
            R::MergeJoin(x) => self.keys(&x.keys, &lc, &rc)?,
            R::NestedLoopJoin(_) if condition.is_none() => vec!["TRUE".into()],
            _ => vec![],
        };
        if let Some(e) = condition {
            let mut cols = lc.clone();
            cols.extend_from_slice(&rc);
            let s = boolean(self.eval(e, &cols, common)?)?;
            conditions.push(format!("({s})"));
        }
        if conditions.is_empty() {
            return Err("missing join predicate".into());
        }
        let on = conditions.join(" AND ");
        let mut a = format!("({}) {l}", a.sql);
        let mut b = format!("({}) {rr}", b.sql);
        let reverse = matches!(
            kind,
            J::RightSemi | J::RightAnti | J::RightMark | J::RightSingle
        );
        if reverse {
            std::mem::swap(&mut a, &mut b);
            std::mem::swap(&mut lc, &mut rc);
        }
        let mut output = match kind {
            J::LeftSemi | J::RightSemi | J::LeftAnti | J::RightAnti => {
                let not = if matches!(kind, J::LeftAnti | J::RightAnti) {
                    "NOT "
                } else {
                    ""
                };
                Query::select(
                    lc,
                    format!("FROM {a} WHERE {not}EXISTS (SELECT 1 FROM {b} WHERE {on})"),
                )?
            }
            J::LeftMark | J::RightMark => {
                lc.push(Expr {
                    sql: format!("(TRUE = ANY (SELECT ({on}) FROM {b}))"),
                    ty: subquery::bool_type(true),
                });
                Query::select(lc, format!("FROM {a}"))?
            }
            J::LeftSingle | J::RightSingle => {
                let alias = self.alias();
                if rc.is_empty() {
                    return Err("single join requires non-empty dependent input".into());
                }
                let mut singles = vec![];
                for (i, c) in rc.iter_mut().enumerate() {
                    singles.push(format!("first({}) AS c{i}", c.sql));
                    c.sql = format!("{alias}.c{i}");
                    c.ty = expr::make_nullable(&c.ty)?;
                }
                if reverse {
                    std::mem::swap(&mut lc, &mut rc)
                }
                lc.extend(rc);
                let from = format!(
                    "FROM {a} CROSS JOIN LATERAL (SELECT {}, count(*) AS n FROM {b} WHERE {on}) {alias} \
                     WHERE CASE WHEN {alias}.n>1 THEN error('single join matched multiple rows') ELSE TRUE END",
                    singles.join(",")
                );
                Query::select(lc, from)?
            }
            J::Inner | J::Left | J::Right | J::Outer => {
                if matches!(kind, J::Right | J::Outer) {
                    for c in &mut lc {
                        c.ty = expr::make_nullable(&c.ty)?
                    }
                }
                if matches!(kind, J::Left | J::Outer) {
                    for c in &mut rc {
                        c.ty = expr::make_nullable(&c.ty)?
                    }
                }
                lc.extend(rc);
                let op = match kind {
                    J::Left => "LEFT",
                    J::Right => "RIGHT",
                    J::Outer => "FULL OUTER",
                    _ => "INNER",
                };
                let lateral = if lateral { "LATERAL " } else { "" };
                Query::select(lc, format!("FROM {a} {op} JOIN {lateral}{b} ON {on}"))?
            }
            _ => return Err("unspecified join type".into()),
        };
        if let Some(e) = post {
            let alias = self.alias();
            let condition = boolean(self.eval(e, &output.cols(&alias), common)?)?;
            output.sql = format!("SELECT * FROM ({}) {alias} WHERE {condition}", output.sql);
        }
        Ok((output, common.as_ref()))
    }

    fn keys(
        &self,
        keys: &[ComparisonJoinKey],
        left: &[Expr],
        right: &[Expr],
    ) -> Result<Vec<String>> {
        if keys.is_empty() {
            return Err("missing physical join keys".into());
        }
        let select = |field: &Option<expression::FieldReference>, cols: &[Expr]| {
            let s = field.clone().ok_or("missing join key")?;
            self.functions.expr(
                &Expression {
                    rex_type: Some(RexType::Selection(Box::new(s))),
                },
                cols,
            )
        };
        keys.iter()
            .map(|k| {
                let a = select(&k.left, left)?;
                let b = select(&k.right, right)?;
                same_type(&a.ty, &b.ty)?;
                let Some(InnerType::Simple(op)) =
                    k.comparison.as_ref().and_then(|x| x.inner_type.as_ref())
                else {
                    return Err("unsupported custom join key comparator".into());
                };
                Ok(match SimpleComparisonType::try_from(*op) {
                    Ok(SimpleComparisonType::Eq) => format!("({} = {})", a.sql, b.sql),
                    Ok(SimpleComparisonType::IsNotDistinctFrom) => {
                        format!("({} IS NOT DISTINCT FROM {})", a.sql, b.sql)
                    }
                    Ok(SimpleComparisonType::MightEqual) => {
                        format!("(({} = {}) IS NOT FALSE)", a.sql, b.sql)
                    }
                    _ => return Err("invalid key comparison".into()),
                })
            })
            .collect()
    }
}
