//! Bind scalar expressions and aggregate measures to typed function anchors.

use super::{
    unnest,
    wire::{arg, col, declare, lit},
    Builder, Kind, Result,
};
use sqlparser::ast::{
    BinaryOperator as Op, CastKind, DataType, DuplicateTreatment, Expr, Function, FunctionArg,
    FunctionArgExpr, FunctionArgumentList, FunctionArguments, UnaryOperator, Value,
};
use substrait_prost::{
    aggregate_function::AggregationInvocation,
    expression::{literal::LiteralType as L, RexType, ScalarFunction},
    AggregateFunction, AggregationPhase, Expression,
};

impl Kind {
    pub(crate) fn numeric(self) -> Result<&'static str> {
        match self {
            Self::I32 => Ok("i32"),
            Self::I64 => Ok("i64"),
            Self::F64 => Ok("fp64"),
            _ => Err("expected a numeric expression".into()),
        }
    }
}

pub(super) struct Scalar {
    pub node: Expression,
    pub kind: Kind,
    nullable: bool,
}

impl Scalar {
    fn integer(n: i64) -> Self {
        let (kind, value) = match i32::try_from(n) {
            Ok(v) => (Kind::I32, L::I32(v)),
            Err(_) => (Kind::I64, L::I64(n)),
        };
        Self {
            node: lit(value),
            kind,
            nullable: false,
        }
    }

    // Only widen integer literals that can be represented exactly. Never
    // cast a source column or a computed result to make overloads fit.
    fn widen_literal(&mut self, other: Kind) {
        let Some(RexType::Literal(value)) = &self.node.rex_type else {
            return;
        };
        let Some(L::I32(n)) = value.literal_type else {
            return;
        };
        let literal = match other {
            Kind::I64 => L::I64(n.into()),
            Kind::F64 => L::Fp64(n.into()),
            _ => return,
        };
        self.kind = other;
        self.node = lit(literal);
    }
}

impl Builder {
    pub(super) fn scalar(&mut self, expr: &Expr, depth: usize) -> Result<Scalar> {
        if depth >= 12 {
            return Err("SQL expression nesting limit exceeded".into());
        }
        let call =
            |this: &mut Self, library, name: &str, args: Vec<Expression>, kind: Kind, nullable| {
                let f = ScalarFunction {
                    function_reference: declare(&mut this.plan, library, name),
                    output_type: Some(kind.ty(nullable)),
                    arguments: args.into_iter().map(arg).collect(),
                    ..Default::default()
                };
                Ok(Scalar {
                    kind,
                    nullable,
                    node: Expression {
                        rex_type: Some(RexType::ScalarFunction(f)),
                    },
                })
            };
        match unnest(expr) {
            Expr::Identifier(_) | Expr::CompoundIdentifier(_) => {
                let index = self.resolve(expr)?;
                let c = &self.columns[index];
                Ok(Scalar {
                    node: col(index),
                    kind: c.kind,
                    nullable: c.nullable,
                })
            }
            Expr::Value(v) => {
                let (kind, literal) = match &v.value {
                    Value::Number(s, false) => {
                        return Ok(Scalar::integer(
                            s.parse().map_err(|_| "expected 64-bit integer literal")?,
                        ))
                    }
                    Value::Boolean(value) => (Kind::Bool, L::Boolean(*value)),
                    Value::SingleQuotedString(value) => (Kind::String, L::String(value.clone())),
                    _ => return Err("unsupported SQL literal".into()),
                };
                Ok(Scalar {
                    node: lit(literal),
                    kind,
                    nullable: false,
                })
            }
            Expr::UnaryOp {
                op: UnaryOperator::Minus,
                expr,
            } => {
                let Expr::Value(v) = expr.as_ref() else {
                    return Err("expected a negative integer literal".into());
                };
                let Value::Number(s, false) = &v.value else {
                    return Err("expected a negative integer literal".into());
                };
                Ok(Scalar::integer(
                    format!("-{s}")
                        .parse()
                        .map_err(|_| "expected 64-bit integer literal")?,
                ))
            }
            Expr::UnaryOp {
                op: UnaryOperator::Not,
                expr,
            } => {
                let a = self.scalar(expr, depth + 1)?;
                if a.kind != Kind::Bool {
                    return Err("NOT requires a boolean".into());
                }
                call(
                    self,
                    "boolean",
                    "not:bool",
                    vec![a.node],
                    Kind::Bool,
                    a.nullable,
                )
            }
            Expr::IsNull(inner) | Expr::IsNotNull(inner) => {
                let a = self.scalar(inner, depth + 1)?;
                let name = if matches!(unnest(expr), Expr::IsNull(_)) {
                    "is_null:any"
                } else {
                    "is_not_null:any"
                };
                call(self, "comparison", name, vec![a.node], Kind::Bool, false)
            }
            Expr::BinaryOp { left, op, right } => {
                let mut a = self.scalar(left, depth + 1)?;
                let mut b = self.scalar(right, depth + 1)?;
                a.widen_literal(b.kind);
                b.widen_literal(a.kind);
                if a.kind != b.kind {
                    return Err("unsupported implicit SQL type conversion".into());
                }
                let nullable = a.nullable || b.nullable;
                let args = vec![a.node, b.node];
                let comparison = match op {
                    Op::Eq => "equal:any_any",
                    Op::NotEq => "not_equal:any_any",
                    Op::Gt => "gt:any_any",
                    Op::GtEq => "gte:any_any",
                    Op::Lt => "lt:any_any",
                    Op::LtEq => "lte:any_any",
                    Op::And | Op::Or if a.kind == Kind::Bool => {
                        let name = if *op == Op::And {
                            "and:bool"
                        } else {
                            "or:bool"
                        };
                        return call(self, "boolean", name, args, Kind::Bool, nullable);
                    }
                    Op::Plus | Op::Minus | Op::Multiply => {
                        let sig = a.kind.numeric()?;
                        let name = match op {
                            Op::Plus => "add",
                            Op::Minus => "subtract",
                            _ => "multiply",
                        };
                        return call(
                            self,
                            "arithmetic",
                            &format!("{name}:{sig}_{sig}"),
                            args,
                            a.kind,
                            nullable,
                        );
                    }
                    _ => return Err(format!("unsupported SQL operator {op} for these types")),
                };
                call(self, "comparison", comparison, args, Kind::Bool, nullable)
            }
            _ => Err("unsupported SQL expression".into()),
        }
    }

    /// DuckDB returns HUGEINT for integer SUM. The supported Substrait
    /// overload returns i64, so this path requires an explicit BIGINT cast.
    pub(super) fn aggregate(
        &mut self,
        expr: &Expr,
        alias: Option<String>,
    ) -> Result<(AggregateFunction, String)> {
        let (expr, cast) = match unnest(expr) {
            Expr::Cast {
                kind: CastKind::Cast | CastKind::DoubleColon,
                expr,
                data_type: DataType::BigInt(None),
                array: false,
                format: None,
            } => (unnest(expr), true),
            other => (other, false),
        };
        let Expr::Function(Function {
            name,
            uses_odbc_syntax: false,
            parameters: FunctionArguments::None,
            args:
                FunctionArguments::List(FunctionArgumentList {
                    duplicate_treatment,
                    args,
                    clauses,
                }),
            filter: None,
            null_treatment: None,
            over: None,
            within_group,
        }) = expr
        else {
            return Err("unsupported aggregate expression or cast".into());
        };
        if name.0.len() != 1 || !clauses.is_empty() || !within_group.is_empty() {
            return Err("unsupported aggregate modifiers or qualified function".into());
        }
        let name = name.0[0]
            .as_ident()
            .ok_or("expected aggregate name")?
            .value
            .to_ascii_lowercase();
        let distinct = *duplicate_treatment == Some(DuplicateTreatment::Distinct);
        let (input, label) = match (args.as_slice(), alias) {
            ([FunctionArg::Unnamed(FunctionArgExpr::Wildcard)], alias)
                if name == "count" && !distinct =>
            {
                (None, alias.unwrap_or_else(|| "count_star()".to_string()))
            }
            ([FunctionArg::Unnamed(FunctionArgExpr::Expr(e))], Some(alias)) => {
                (Some(self.scalar(e, 0)?), alias)
            }
            ([FunctionArg::Unnamed(FunctionArgExpr::Expr(e))], None) => {
                let value = self.scalar(e, 0)?;
                // DuckDB drops redundant parentheses and identifier quoting
                // from output names. More complex expressions need an alias.
                let label = match unnest(e) {
                    Expr::Identifier(id) => id.value.clone(),
                    Expr::CompoundIdentifier(ids) => ids
                        .iter()
                        .map(|id| id.value.as_str())
                        .collect::<Vec<_>>()
                        .join("."),
                    Expr::Value(sqlparser::ast::ValueWithSpan {
                        value: Value::Number(s, false),
                        ..
                    }) => s.parse::<i64>().map_err(|_| "invalid integer")?.to_string(),
                    _ => return Err("computed aggregate arguments require an AS alias".into()),
                };
                let prefix = if distinct { "DISTINCT " } else { "" };
                let label = format!("{name}({prefix}{label})");
                (
                    Some(value),
                    if cast {
                        format!("CAST({label} AS BIGINT)")
                    } else {
                        label
                    },
                )
            }
            _ => return Err("unsupported aggregate arguments".into()),
        };
        let kind = input.as_ref().map(|value| value.kind);
        let (group, signature, output) = match (name.as_str(), kind, cast) {
            ("count", _, false) => {
                let sig = if input.is_some() {
                    "count:any"
                } else {
                    "count:"
                };
                ("aggregate_generic", sig.into(), Kind::I64.ty(false))
            }
            ("min" | "max", Some(k), false) => {
                ("arithmetic", format!("{name}:{}", k.numeric()?), k.ty(true))
            }
            ("sum" | "avg", Some(Kind::F64), false) => {
                ("arithmetic", format!("{name}:fp64"), Kind::F64.ty(true))
            }
            ("sum", Some(k @ (Kind::I32 | Kind::I64)), true) => (
                "arithmetic",
                format!("sum:{}", k.numeric()?),
                Kind::I64.ty(true),
            ),
            ("sum", Some(Kind::I32 | Kind::I64), false) => {
                return Err("integer SUM requires an explicit cast to BIGINT".into())
            }
            _ => {
                return Err(format!(
                    "unsupported SQL function or aggregate type: {name}"
                ))
            }
        };
        let f = AggregateFunction {
            function_reference: declare(&mut self.plan, group, &signature),
            arguments: input.into_iter().map(|a| arg(a.node)).collect(),
            output_type: Some(output),
            phase: AggregationPhase::InitialToResult as i32,
            invocation: if distinct {
                AggregationInvocation::Distinct
            } else {
                AggregationInvocation::All
            } as i32,
            ..Default::default()
        };
        Ok((f, label))
    }
}
