//! Keep bound overloads and casts. Adapt expression types only where
//! Substrait requires a different decimal intermediate or nullability.
use super::{decimal::Decimal, Field, Kind, Object, Result};
use crate::sql::{
    wire::{arg, col, declare, declare_i128, lit},
    MAX_COLUMNS,
};
use loom_ffi::plan::NUMERIC_URN;
use serde::Deserialize;
use substrait_prost::{
    aggregate_function::AggregationInvocation,
    aggregate_rel::Measure,
    expression::{
        cast::FailureBehavior,
        field_reference::{outer_reference::OuterReferenceType, OuterReference, RootType},
        if_then::IfClause,
        literal::LiteralType as L,
        Cast, IfThen, RexType, ScalarFunction, SingularOrList,
    },
    function_argument::ArgType,
    AggregateFunction, AggregationPhase, Expression, FunctionArgument, Plan,
};

mod average;

pub(super) type Expr = Object<ExprOp>;

#[derive(Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
pub(super) enum ExprOp {
    Col {
        index: usize,
    },
    OuterCol {
        index: usize,
        depth: usize,
    },
    Null {
        ty: String,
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

fn cast(node: Expression, field: Field, safe: bool) -> Expression {
    let cast = Cast {
        input: Some(Box::new(node)),
        r#type: Some(field.ty()),
        failure_behavior: if safe {
            FailureBehavior::ReturnNull
        } else {
            FailureBehavior::ThrowException
        } as i32,
    };
    Expression {
        rex_type: Some(RexType::Cast(Box::new(cast))),
    }
}

fn function(
    plan: &mut Plan,
    library: &str,
    signature: &str,
    arguments: Vec<FunctionArgument>,
    field: Field,
) -> Expression {
    Expression {
        rex_type: Some(RexType::ScalarFunction(ScalarFunction {
            function_reference: declare(plan, library, signature),
            arguments,
            output_type: Some(field.ty()),
            ..Default::default()
        })),
    }
}

// DuckDB uses BIGINT offsets, but Substrait substring takes i32. Preserve
// the bound expression and narrow only offsets proven to fit.
fn substring_offset(node: Expression, field: Field) -> Result<Expression> {
    if field.kind == Kind::I32 {
        return Ok(node);
    }
    let source = match &node.rex_type {
        Some(RexType::Cast(c)) => c.input.as_deref(),
        _ => Some(&node),
    };
    if field.kind == Kind::I64 {
        if let Some(RexType::Literal(l)) = source.and_then(|e| e.rex_type.as_ref()) {
            if matches!(l.literal_type, Some(L::I32(_)))
                || matches!(l.literal_type, Some(L::I64(v)) if i32::try_from(v).is_ok())
            {
                return Ok(cast(
                    node,
                    Field {
                        kind: Kind::I32,
                        ..field
                    },
                    false,
                ));
            }
        }
    }
    Err(c"unsupported substring offset")
}

#[allow(deprecated)] // StepsOut references a surrounding lateral input in this tree.
fn outer_col(index: usize, depth: usize, outers: &[Vec<Field>]) -> Result<(Expression, Field)> {
    let scope = outers
        .len()
        .checked_sub(depth)
        .and_then(|n| outers.get(n))
        .ok_or(c"unresolved outer scope")?;
    let field = Field::at(scope, index)?;
    let mut node = col(index);
    let Some(RexType::Selection(reference)) = &mut node.rex_type else {
        return Err(c"invalid outer column reference");
    };
    reference.root_type = Some(RootType::OuterReference(OuterReference {
        outer_reference_type: Some(OuterReferenceType::StepsOut(depth as u32)),
    }));
    Ok((node, field))
}

// SingularOrList and IfThen require identical types including nullability.
// Never weaken a nullable value or change its data type to make it fit.
fn align(node: Expression, field: Field, nullable: bool) -> Expression {
    if nullable && !field.nullable {
        cast(
            node,
            Field {
                nullable: true,
                ..field
            },
            false,
        )
    } else {
        node
    }
}

fn if_then(mut args: Vec<(Expression, Field)>, ty: &str) -> Result<(Expression, Field)> {
    if args.len() < 3 || args.len().is_multiple_of(2) {
        return Err(c"invalid bound CASE arity");
    }
    let (fallback, otherwise) = args.pop().ok_or(c"missing bound CASE fallback")?;
    let nullable = otherwise.nullable || args.iter().skip(1).step_by(2).any(|(_, f)| f.nullable);
    let field = Field::new(ty, nullable)?;
    if otherwise.kind != field.kind {
        return Err(c"bound CASE fallback type mismatch");
    }
    let mut branches = args.into_iter();
    let mut ifs = Vec::new();
    while let Some((condition, predicate)) = branches.next() {
        let (value, result) = branches.next().ok_or(c"missing bound CASE branch")?;
        if predicate.kind != Kind::Bool || result.kind != field.kind {
            return Err(c"bound CASE branch type mismatch");
        }
        ifs.push(IfClause {
            r#if: Some(condition),
            then: Some(align(value, result, nullable)),
        });
    }
    let case = IfThen {
        ifs,
        r#else: Some(Box::new(align(fallback, otherwise, nullable))),
    };
    Ok((
        Expression {
            rex_type: Some(RexType::IfThen(Box::new(case))),
        },
        field,
    ))
}

impl Expr {
    pub(super) fn scalar(
        self,
        plan: &mut Plan,
        fields: &[Field],
        depth: usize,
        outers: &[Vec<Field>],
    ) -> Result<(Expression, Field)> {
        if depth >= 12 {
            return Err(c"bound expression nesting limit exceeded");
        }
        let (name, ty, args) = match self.0 {
            ExprOp::Col { index } => return Ok((col(index), Field::at(fields, index)?)),
            ExprOp::OuterCol { index, depth } => return outer_col(index, depth, outers),
            ExprOp::Null { ty } => {
                let field = Field::new(&ty, true)?;
                return Ok((lit(L::Null(field.ty())), field));
            }
            ExprOp::Lit { ty, value } => {
                let field = Field::new(&ty, false)?;
                return Ok((lit(field.kind.literal(value)?), field));
            }
            ExprOp::Cast { ty, safe, input } => {
                let (node, source) = input.scalar(plan, fields, depth + 1, outers)?;
                let field = Field::new(&ty, safe || source.nullable)?;
                return Ok((cast(node, field, safe), field));
            }
            ExprOp::Measure { .. } => return Err(c"expected bound scalar expression"),
            ExprOp::Call { name, ty, args } => (name, ty, args),
        };
        if args.is_empty() || args.len() > MAX_COLUMNS {
            return Err(c"invalid bound function arity");
        }
        // Only the original bound casts can explain a widened operand.
        // A cast we insert to restore a nested call's output cannot.
        let bound_casts = match args.as_slice() {
            [x, y] => [x, y].map(|e| matches!(e.0, ExprOp::Cast { safe: false, .. })),
            _ => [false; 2],
        };
        let args = args
            .into_iter()
            .map(|e| e.scalar(plan, fields, depth + 1, outers))
            .collect::<Result<Vec<_>>>()?;
        if name == "if_then" {
            return if_then(args, &ty);
        }
        let kind = args[0].1.kind;
        let nullable = args.iter().any(|(_, f)| f.nullable);
        let mut field = Field::new(&ty, nullable)?;
        if name == "substring"
            && (2..=3).contains(&args.len())
            && kind == Kind::String
            && field.kind == kind
        {
            let signature = if args.len() == 2 {
                "substring:str_i32"
            } else {
                "substring:str_i32_i32"
            };
            let mut args = args.into_iter();
            let mut arguments = vec![arg(args.next().ok_or(c"missing substring input")?.0)];
            for (node, offset) in args {
                arguments.push(arg(substring_offset(node, offset)?));
            }
            return Ok((function(plan, "string", signature, arguments, field), field));
        }
        if args.len() == 2 && matches!(name.as_str(), "add" | "subtract" | "multiply") {
            if let (Kind::Decimal(x), Kind::Decimal(y), Kind::Decimal(bound)) =
                (kind, args[1].1.kind, field.kind)
            {
                let (intermediate, library) =
                    x.intermediate(y, name == "multiply", bound, bound_casts)?;
                let output = Field {
                    kind: Kind::Decimal(intermediate),
                    nullable,
                };
                let arguments = args.into_iter().map(|(e, _)| arg(e)).collect();
                let call = function(plan, library, &format!("{name}:dec_dec"), arguments, output);
                // Restore DuckDB's checked width without changing scale.
                return Ok((
                    if intermediate == bound {
                        call
                    } else {
                        cast(call, field, false)
                    },
                    field,
                ));
            }
        }
        if args.iter().any(|(_, f)| f.kind != kind) {
            return Err(c"mixed bound argument types");
        }
        if name == "in" && args.len() >= 2 && field.kind == Kind::Bool {
            let mut operands = args.into_iter().map(|(e, f)| align(e, f, nullable));
            let list = SingularOrList {
                value: operands.next().map(Box::new),
                options: operands.collect(),
            };
            return Ok((
                Expression {
                    rex_type: Some(RexType::SingularOrList(Box::new(list))),
                },
                field,
            ));
        }
        let mut arguments = args.into_iter().map(|(e, _)| arg(e)).collect::<Vec<_>>();
        let (library, signature, output) = match (name.as_str(), arguments.len()) {
            ("equal" | "not_equal" | "lt" | "lte" | "gt" | "gte", 2) => {
                ("comparison", format!("{name}:any_any"), Kind::Bool)
            }
            ("is_null" | "is_not_null", 1) => {
                field.nullable = false;
                ("comparison", format!("{name}:any"), Kind::Bool)
            }
            ("is_distinct_from" | "is_not_distinct_from", 2) => {
                field.nullable = false;
                ("comparison", format!("{name}:any_any"), Kind::Bool)
            }
            ("between", 3) => ("comparison", "between:any_any_any".into(), Kind::Bool),
            ("year", 1) if kind == Kind::Date => {
                arguments.insert(
                    0,
                    FunctionArgument {
                        arg_type: Some(ArgType::Enum("YEAR".into())),
                    },
                );
                ("datetime", "extract:req_date".into(), Kind::I64)
            }
            ("starts_with" | "ends_with" | "contains", 2) if kind == Kind::String => {
                ("string", format!("{name}:str_str"), Kind::Bool)
            }
            ("like" | "not_like", 2) if kind == Kind::String => {
                ("string", "like:str_str".into(), Kind::Bool)
            }
            ("and" | "or", 2..) | ("not", 1) if kind == Kind::Bool => {
                ("boolean", format!("{name}:bool"), Kind::Bool)
            }
            ("divide", 2) if kind == Kind::F64 => {
                ("arithmetic", "divide:fp64_fp64".into(), Kind::F64)
            }
            ("add" | "subtract" | "multiply", 2) => {
                let sig = kind.numeric()?;
                ("arithmetic", format!("{name}:{sig}_{sig}"), kind)
            }
            _ => return Err(c"unsupported bound scalar overload"),
        };
        if field.kind != output {
            return Err(c"bound scalar result type mismatch");
        }
        let mut expr = function(plan, library, &signature, arguments, field);
        if name == "not_like" {
            expr = function(plan, "boolean", "not:bool", vec![arg(expr)], field);
        }
        Ok((expr, field))
    }

    pub(super) fn measure(
        self,
        plan: &mut Plan,
        fields: &[Field],
        outers: &[Vec<Field>],
        index: usize,
        measures: &mut Vec<Measure>,
    ) -> Result<(Field, Option<Expression>)> {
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
            .map(|e| e.scalar(plan, fields, 0, outers))
            .transpose()?;
        if name == "avg_decimal_fp64" {
            let field = Field::new(&ty, true)?;
            if field.kind != Kind::F64 {
                return Err(c"expected double AVG result");
            }
            let input = input.ok_or(c"missing decimal AVG input")?;
            let expr = average::lower(plan, input, distinct, index, measures)?;
            return Ok((field, Some(expr)));
        }
        let kind = input.as_ref().map(|(_, f)| f.kind);
        let (library, signature, output, nullable) = match (name.as_str(), kind) {
            ("count_star", None) if !distinct => {
                ("aggregate_generic", "count:".into(), Kind::I64, false)
            }
            ("count", Some(_)) => ("aggregate_generic", "count:any".into(), Kind::I64, false),
            ("min" | "max", Some(Kind::Date)) => {
                ("datetime", format!("{name}:date"), Kind::Date, true)
            }
            ("min" | "max", Some(k @ Kind::Decimal(_))) => {
                ("arithmetic_decimal", format!("{name}:dec"), k, true)
            }
            ("sum", Some(Kind::Decimal(d))) => {
                let result = Decimal {
                    precision: 38,
                    scale: d.scale,
                };
                (
                    "arithmetic_decimal",
                    "sum:dec".into(),
                    Kind::Decimal(result),
                    true,
                )
            }
            ("avg_decimal_native", Some(Kind::Decimal(d)))
                if (5..=18).contains(&d.precision) && d.scale <= 17 =>
            {
                (NUMERIC_URN, "avg:dec".into(), Kind::F64, true)
            }
            ("min" | "max", Some(k)) => {
                let sig = k.numeric().map_err(|_| c"expected numeric aggregate")?;
                ("arithmetic", format!("{name}:{sig}"), k, true)
            }
            ("sum" | "avg", Some(Kind::F64)) => {
                ("arithmetic", format!("{name}:fp64"), Kind::F64, true)
            }
            // A standard sum:i32 or sum:i64 would narrow the result to i64.
            ("sum", Some(k @ (Kind::I32 | Kind::I64))) => {
                declare_i128(plan);
                (
                    NUMERIC_URN,
                    format!("sum:{}", k.numeric()?),
                    Kind::I128,
                    true,
                )
            }
            _ => return Err(c"unsupported bound aggregate overload"),
        };
        if Kind::from_catalog(&ty)? != output {
            return Err(c"bound aggregate result type mismatch");
        }
        let field = Field {
            kind: output,
            nullable,
        };
        measures.push(measure(
            plan,
            library,
            &signature,
            input.map(|(node, _)| node),
            field,
            distinct,
        ));
        Ok((field, None))
    }
}

fn measure(
    plan: &mut Plan,
    library: &str,
    signature: &str,
    input: Option<Expression>,
    field: Field,
    distinct: bool,
) -> Measure {
    let function = AggregateFunction {
        function_reference: declare(plan, library, signature),
        arguments: input.into_iter().map(arg).collect(),
        output_type: Some(field.ty()),
        phase: AggregationPhase::InitialToResult as i32,
        invocation: if distinct {
            AggregationInvocation::Distinct
        } else {
            AggregationInvocation::All
        } as i32,
        ..Default::default()
    };
    Measure {
        measure: Some(function),
        filter: None,
    }
}
