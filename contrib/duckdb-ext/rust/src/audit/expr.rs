//! Bound overloads are exact. Preserve only casts present in the bound tree.
use super::{Field, Object, Result};
use crate::sql::{
    wire::{arg, col, declare, lit},
    Kind, MAX_COLUMNS,
};
use serde::Deserialize;
use substrait_prost::{
    aggregate_function::AggregationInvocation,
    aggregate_rel::Measure,
    expression::{cast::FailureBehavior, literal::LiteralType as L, Cast, RexType, ScalarFunction},
    AggregateFunction, AggregationPhase, Expression, Plan,
};

pub(super) type Expr = Object<ExprOp>;

#[derive(Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
pub(super) enum ExprOp {
    Col {
        index: usize,
    },
    Lit {
        ty: String,
        value: String,
    },
    Cast {
        ty: String,
        safe: bool,
        input: Box<Expr>,
    },
    Call {
        name: String,
        ty: String,
        args: Vec<Expr>,
    },
    Measure {
        name: String,
        ty: String,
        distinct: bool,
        args: Vec<Expr>,
    },
}

impl Expr {
    pub(super) fn scalar(
        self,
        plan: &mut Plan,
        fields: &[Field],
        depth: usize,
    ) -> Result<(Expression, Field)> {
        if depth >= 12 {
            return Err(c"bound expression nesting limit exceeded");
        }
        let (name, ty, args) = match self.0 {
            ExprOp::Col { index } => return Ok((col(index), Field::at(fields, index)?)),
            ExprOp::Lit { ty, value } => {
                let field = Field::new(&ty, false)?;
                let invalid = c"unsupported bound literal";
                let literal = match field.kind {
                    Kind::Bool => L::Boolean(value.parse().map_err(|_| invalid)?),
                    Kind::I32 => L::I32(value.parse().map_err(|_| invalid)?),
                    Kind::I64 => L::I64(value.parse().map_err(|_| invalid)?),
                    Kind::F64 => {
                        let v: f64 = value.parse().map_err(|_| invalid)?;
                        if !v.is_finite() {
                            return Err(invalid);
                        }
                        L::Fp64(v)
                    }
                    Kind::String => L::String(value),
                };
                return Ok((lit(literal), field));
            }
            ExprOp::Cast { ty, safe, input } => {
                let (node, source) = input.scalar(plan, fields, depth + 1)?;
                let field = Field::new(&ty, safe || source.nullable)?;
                let cast = Cast {
                    input: Some(Box::new(node)),
                    r#type: Some(field.ty()),
                    failure_behavior: if safe {
                        FailureBehavior::ReturnNull
                    } else {
                        FailureBehavior::ThrowException
                    } as i32,
                };
                return Ok((
                    Expression {
                        rex_type: Some(RexType::Cast(Box::new(cast))),
                    },
                    field,
                ));
            }
            ExprOp::Measure { .. } => return Err(c"expected bound scalar expression"),
            ExprOp::Call { name, ty, args } => (name, ty, args),
        };
        if args.is_empty() || args.len() > MAX_COLUMNS {
            return Err(c"invalid bound function arity");
        }
        let mut arguments = Vec::with_capacity(args.len());
        let mut input = None;
        let mut nullable = false;
        for expr in args {
            let (node, field) = expr.scalar(plan, fields, depth + 1)?;
            if input.replace(field.kind).is_some_and(|k| k != field.kind) {
                return Err(c"mixed bound argument types");
            }
            nullable |= field.nullable;
            arguments.push(arg(node));
        }
        let kind = input.ok_or(c"missing bound argument")?;
        let (library, signature, output) = match (name.as_str(), arguments.len()) {
            ("equal" | "not_equal" | "lt" | "lte" | "gt" | "gte", 2) => {
                ("comparison", format!("{name}:any_any"), Kind::Bool)
            }
            ("is_null" | "is_not_null", 1) => {
                nullable = false;
                ("comparison", format!("{name}:any"), Kind::Bool)
            }
            ("like" | "not_like", 2) if kind == Kind::String => {
                ("string", "like:str_str".into(), Kind::Bool)
            }
            ("and" | "or", 2..) | ("not", 1) if kind == Kind::Bool => {
                ("boolean", format!("{name}:bool"), Kind::Bool)
            }
            ("add" | "subtract" | "multiply", 2) => {
                let sig = kind.numeric().map_err(|_| c"expected numeric arguments")?;
                ("arithmetic", format!("{name}:{sig}_{sig}"), kind)
            }
            _ => return Err(c"unsupported bound scalar overload"),
        };
        let field = Field::new(&ty, nullable)?;
        if field.kind != output {
            return Err(c"bound scalar result type mismatch");
        }
        let mut call = |library: &str, signature: &str, arguments| Expression {
            rex_type: Some(RexType::ScalarFunction(ScalarFunction {
                function_reference: declare(plan, library, signature),
                arguments,
                output_type: Some(field.ty()),
                ..Default::default()
            })),
        };
        let mut expr = call(library, &signature, arguments);
        if name == "not_like" {
            expr = call("boolean", "not:bool", vec![arg(expr)]);
        }
        Ok((expr, field))
    }

    pub(super) fn measure(self, plan: &mut Plan, fields: &[Field]) -> Result<(Measure, Field)> {
        let ExprOp::Measure {
            name,
            ty,
            distinct,
            args,
        } = self.0
        else {
            return Err(c"expected bound aggregate measure");
        };
        if args.len() > 1 {
            return Err(c"unsupported aggregate arity");
        }
        let input = args
            .into_iter()
            .next()
            .map(|e| e.scalar(plan, fields, 0))
            .transpose()?;
        let kind = input.as_ref().map(|(_, f)| f.kind);
        let (library, signature, output, nullable) = match (name.as_str(), kind) {
            ("count_star", None) if !distinct => {
                ("aggregate_generic", "count:".into(), Kind::I64, false)
            }
            ("count", Some(_)) => ("aggregate_generic", "count:any".into(), Kind::I64, false),
            ("min" | "max", Some(k)) => {
                let sig = k.numeric().map_err(|_| c"expected numeric aggregate")?;
                ("arithmetic", format!("{name}:{sig}"), k, true)
            }
            ("sum" | "avg", Some(Kind::F64)) => {
                ("arithmetic", format!("{name}:fp64"), Kind::F64, true)
            }
            // DuckDB's integer SUM produces HUGEINT. Integer AVG in the
            // Substrait profile truncates to integer, unlike DuckDB's AVG.
            ("sum" | "avg", Some(Kind::I32 | Kind::I64)) => {
                return Err(c"unsupported integer SUM or AVG")
            }
            _ => return Err(c"unsupported bound aggregate overload"),
        };
        let field = Field::new(&ty, nullable)?;
        if field.kind != output {
            return Err(c"bound aggregate result type mismatch");
        }
        let function = AggregateFunction {
            function_reference: declare(plan, library, &signature),
            arguments: input.into_iter().map(|(e, _)| arg(e)).collect(),
            output_type: Some(field.ty()),
            phase: AggregationPhase::InitialToResult as i32,
            invocation: if distinct {
                AggregationInvocation::Distinct
            } else {
                AggregationInvocation::All
            } as i32,
            ..Default::default()
        };
        Ok((
            Measure {
                measure: Some(function),
                filter: None,
            },
            field,
        ))
    }
}
