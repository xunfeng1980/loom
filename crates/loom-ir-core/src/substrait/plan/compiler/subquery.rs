use super::*;
use expression::{
    field_reference::{outer_reference::OuterReferenceType, RootType},
    subquery::{
        set_comparison::{ComparisonOp, ReductionOp},
        set_predicate::PredicateOp,
        SubqueryType,
    },
};

pub(super) fn bool_type(nullable: bool) -> Type {
    Type {
        kind: Some(ty::Kind::Bool(ty::Boolean {
            nullability: crate::substrait::nullability(nullable),
            ..Default::default()
        })),
    }
}

impl Planner<'_> {
    pub(super) fn eval(
        &mut self,
        e: &Expression,
        cols: &[Expr],
        c: &Option<RelCommon>,
    ) -> Result<Expr> {
        self.prepare(e, cols, c)?;
        self.functions.expr(e, cols)
    }

    // Bind subqueries to the exact expression in the original Plan. Two
    // identical serialized expressions can see different correlation scopes.
    #[allow(deprecated)] // StepsOut remains a valid 0.110.0 encoding.
    pub(super) fn prepare(
        &mut self,
        e: &Expression,
        cols: &[Expr],
        c: &Option<RelCommon>,
    ) -> Result<()> {
        let mut children: Vec<&Expression> = vec![];
        match e.rex_type.as_ref().ok_or("missing expression")? {
            RexType::Subquery(s) => {
                let value =
                    self.subquery(s.subquery_type.as_ref().ok_or("missing subquery")?, cols, c)?;
                check_len(value.sql.len())?;
                self.functions.bind(e, value)
            }
            RexType::Selection(field) => match &field.root_type {
                Some(RootType::OuterReference(a)) => {
                    let frame = match a.outer_reference_type {
                        Some(OuterReferenceType::RelReference(id)) => self
                            .outer
                            .iter()
                            .rev()
                            .find(|(anchor, _)| *anchor == Some(id)),
                        Some(OuterReferenceType::StepsOut(n)) if n > 0 => {
                            self.outer.iter().rev().nth(n as usize - 1)
                        }
                        _ => None,
                    }
                    .ok_or("unresolved outer field reference")?;
                    let mut field = field.clone();
                    field.root_type = Some(RootType::RootReference(Default::default()));
                    let selection = Expression {
                        rex_type: Some(RexType::Selection(field)),
                    };
                    let value = self.functions.expr(&selection, &frame.1)?;
                    self.functions.bind(e, value);
                }
                Some(RootType::Expression(v)) => children.push(v),
                _ => (),
            },
            RexType::ScalarFunction(f) => add_args(&mut children, &f.arguments),
            RexType::WindowFunction(f) => {
                add_args(&mut children, &f.arguments);
                children.extend(&f.partitions);
                children.extend(f.sorts.iter().filter_map(|s| s.expr.as_ref()));
            }
            RexType::Nested(n) => {
                use expression::nested::NestedType;
                match &n.nested_type {
                    Some(NestedType::Struct(s)) => children.extend(&s.fields),
                    Some(NestedType::List(l)) => children.extend(&l.values),
                    Some(NestedType::Map(m)) => {
                        for kv in &m.key_values {
                            children.extend(&kv.key);
                            children.extend(&kv.value);
                        }
                    }
                    None => return Err("missing nested expression".into()),
                }
            }
            RexType::LambdaInvocation(x) => {
                if let Some(args) = &x.arguments {
                    children.extend(&args.fields);
                }
                if let Some(expression::lambda_invocation::LambdaType::Lambda(f)) = &x.lambda_type {
                    children.extend(f.body.as_deref());
                }
            }
            RexType::Lambda(f) => children.extend(f.body.as_deref()),
            RexType::Cast(x) => children.extend(x.input.as_deref()),
            RexType::SingularOrList(x) => {
                children.extend(x.value.as_deref());
                children.extend(&x.options)
            }
            RexType::MultiOrList(x) => {
                children.extend(&x.value);
                for row in &x.options {
                    children.extend(&row.fields)
                }
            }
            RexType::IfThen(x) => {
                for item in &x.ifs {
                    children.extend(&item.r#if);
                    children.extend(&item.then)
                }
                children.extend(x.r#else.as_deref());
            }
            RexType::SwitchExpression(x) => {
                children.extend(x.r#match.as_deref());
                for item in &x.ifs {
                    children.extend(&item.then)
                }
                children.extend(x.r#else.as_deref());
            }
            _ => (),
        }
        for sub in children {
            self.prepare(sub, cols, c)?
        }
        Ok(())
    }

    fn subquery(&mut self, s: &SubqueryType, cols: &[Expr], c: &Option<RelCommon>) -> Result<Expr> {
        let rel = match s {
            SubqueryType::Scalar(s) => &s.input,
            SubqueryType::SetPredicate(s) => &s.tuples,
            SubqueryType::InPredicate(s) => &s.haystack,
            SubqueryType::SetComparison(s) => &s.right,
        };
        self.outer
            .push((c.as_ref().and_then(|c| c.rel_anchor), cols.to_vec()));
        let q = self.rel(rel.as_deref())?;
        self.outer.pop();
        let mut nullable = false;
        let sql = match s {
            SubqueryType::Scalar(_) => {
                let [ty] = q.types.as_slice() else {
                    return Err("scalar subquery requires one column".into());
                };
                return Ok(Expr {
                    sql: format!("({})", q.sql),
                    ty: expr::make_nullable(ty)?,
                });
            }
            SubqueryType::SetPredicate(s) => match s.predicate_op() {
                PredicateOp::Exists => format!("EXISTS ({})", q.sql),
                PredicateOp::Unique => {
                    if q.types.is_empty() {
                        return Err("empty UNIQUE subquery".into());
                    }
                    let fields = (0..q.types.len())
                        .map(|i| format!("c{i} IS NOT NULL"))
                        .collect::<Vec<_>>()
                        .join(" AND ");
                    format!("NOT EXISTS (SELECT * FROM ({}) u WHERE {fields} GROUP BY ALL HAVING count(*)>1)",q.sql)
                }
                _ => return Err("missing predicate operation".into()),
            },
            SubqueryType::InPredicate(x) => {
                if x.needles.is_empty() || x.needles.len() != q.types.len() {
                    return Err("IN subquery field count mismatch".into());
                }
                let mut fields = vec![];
                for (n, t) in x.needles.iter().zip(&q.types) {
                    let e = self.eval(n, cols, c)?;
                    same_type(&e.ty, t)?;
                    nullable |= expr::nullable(t)? || expr::nullable(&e.ty)?;
                    fields.push(e.sql);
                }
                format!("(({}) IN ({}))", fields.join(","), q.sql)
            }
            SubqueryType::SetComparison(x) => {
                let [t] = q.types.as_slice() else {
                    return Err("set comparison requires one output field".into());
                };
                let left = self.eval(
                    x.left.as_deref().ok_or("missing set comparison input")?,
                    cols,
                    c,
                )?;
                same_type(&left.ty, t)?;
                nullable = expr::nullable(t)? || expr::nullable(&left.ty)?;
                let op = match x.comparison_op() {
                    ComparisonOp::Eq => "=",
                    ComparisonOp::Ne => "<>",
                    ComparisonOp::Lt => "<",
                    ComparisonOp::Gt => ">",
                    ComparisonOp::Le => "<=",
                    ComparisonOp::Ge => ">=",
                    _ => return Err("unknown comparison".into()),
                };
                let reduce = match x.reduction_op() {
                    ReductionOp::Any => "ANY",
                    ReductionOp::All => "ALL",
                    _ => return Err("missing reduction".into()),
                };
                format!("({} {op} {reduce} ({}))", left.sql, q.sql)
            }
        };
        Ok(Expr {
            sql,
            ty: bool_type(nullable),
        })
    }
}
fn add_args<'a>(out: &mut Vec<&'a Expression>, args: &'a [FunctionArgument]) {
    for arg in args {
        if let Some(function_argument::ArgType::Value(e)) = &arg.arg_type {
            out.push(e)
        }
    }
}
