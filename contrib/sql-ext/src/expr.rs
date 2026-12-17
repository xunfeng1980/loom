//! Bind expressions by column ordinal. Never pass SQL names to an executor.
use anyhow::{bail, ensure, Context, Result};
use sqlparser::ast::{
    BinaryOperator as Op, Expr, Function, FunctionArg, FunctionArgExpr, FunctionArguments, Ident,
    ObjectName, ObjectNamePart, UnaryOperator, Value,
};
use substrait_prost::{
    expression::{self as e, literal::LiteralType, RexType},
    extensions::{
        simple_extension_declaration::{ExtensionFunction, MappingType},
        SimpleExtensionDeclaration, SimpleExtensionUrn,
    },
    function_argument::ArgType,
    r#type::{self as t, Kind, Nullability},
    Expression, FunctionArgument, FunctionOption, Plan, Type,
};

pub(crate) fn ident(id: &Ident) -> Result<String> {
    ensure!(id.quote_style.is_none(), "expected an unquoted identifier");
    Ok(id.value.to_ascii_lowercase())
}

pub(crate) fn name(n: &ObjectName) -> Result<String> {
    let [ObjectNamePart::Identifier(id)] = n.0.as_slice() else {
        bail!("expected a single identifier")
    };
    ident(id)
}

pub(crate) fn call(f: &Function) -> Result<(String, Vec<&Expr>)> {
    let FunctionArguments::List(a) = &f.args else {
        bail!("expected function arguments")
    };
    ensure!(
        !f.uses_odbc_syntax
            && matches!(f.parameters, FunctionArguments::None)
            && f.filter.is_none()
            && f.null_treatment.is_none()
            && f.over.is_none()
            && f.within_group.is_empty()
            && a.duplicate_treatment.is_none()
            && a.clauses.is_empty(),
        "unsupported function modifiers"
    );
    let args = a
        .args
        .iter()
        .map(|arg| match arg {
            FunctionArg::Unnamed(FunctionArgExpr::Expr(x)) => Ok(x),
            _ => bail!("expected a positional argument"),
        })
        .collect::<Result<_>>()?;
    Ok((name(&f.name)?, args))
}

pub(crate) fn integer(x: &Expr) -> Result<Option<i32>> {
    let (x, neg) = match x {
        Expr::UnaryOp {
            op: UnaryOperator::Minus,
            expr,
        } => (&**expr, true),
        _ => (x, false),
    };
    let Expr::Value(v) = x else {
        bail!("expected an INTEGER literal")
    };
    match &v.value {
        Value::Null if !neg => Ok(None),
        Value::Number(digits, false) if digits.bytes().all(|b| b.is_ascii_digit()) => {
            let n = digits.parse::<i64>()?;
            Ok(Some(
                i32::try_from(if neg { -n } else { n }).context("INTEGER out of range")?,
            ))
        }
        _ => bail!("expected an INTEGER literal or NULL"),
    }
}

pub(crate) fn int_type(nullable: bool) -> Type {
    let n = if nullable {
        Nullability::Nullable
    } else {
        Nullability::Required
    };
    Type {
        kind: Some(Kind::I32(t::I32 {
            nullability: n as i32,
            ..Default::default()
        })),
    }
}

pub(crate) fn literal(v: Option<i32>) -> Expression {
    expression(RexType::Literal(e::Literal {
        literal_type: Some(
            v.map(LiteralType::I32)
                .unwrap_or_else(|| LiteralType::Null(int_type(true))),
        ),
        ..Default::default()
    }))
}

fn expression(value: RexType) -> Expression {
    Expression {
        rex_type: Some(value),
    }
}

pub(crate) fn argument(x: Expression) -> FunctionArgument {
    FunctionArgument {
        arg_type: Some(ArgType::Value(x)),
    }
}

pub(crate) fn declare(plan: &mut Plan, library: &str, signature: &str) -> u32 {
    let urn = format!("extension:io.substrait:functions_{library}");
    let libs = &mut plan.extension_urns;
    let anchor = libs.iter().position(|u| u.urn == urn).unwrap_or_else(|| {
        let i = libs.len();
        libs.push(SimpleExtensionUrn {
            extension_urn_anchor: i as u32,
            urn,
        });
        i
    }) as u32;
    for decl in &plan.extensions {
        if let Some(MappingType::ExtensionFunction(f)) = &decl.mapping_type {
            if f.extension_urn_reference == anchor && f.name == signature {
                return f.function_anchor;
            }
        }
    }
    let id = plan.extensions.len() as u32;
    plan.extensions.push(SimpleExtensionDeclaration {
        mapping_type: Some(MappingType::ExtensionFunction(ExtensionFunction {
            extension_urn_reference: anchor,
            function_anchor: id,
            name: signature.into(),
        })),
    });
    id
}

pub(crate) type Columns = Vec<(String, bool)>;

pub(crate) struct Binder<'a> {
    pub plan: &'a mut Plan,
    pub columns: &'a [(String, bool)],
}

impl Binder<'_> {
    fn binary(
        &mut self,
        signature: &str,
        a: &Expr,
        b: &Expr,
        predicate: bool,
        depth: usize,
    ) -> Result<(Expression, bool)> {
        let (left, l) = self.scalar(a, depth + 1)?;
        let (right, r) = self.scalar(b, depth + 1)?;
        let nullable = l || r;
        let arithmetic = signature.ends_with(":i32_i32");
        let library = if arithmetic {
            "arithmetic"
        } else {
            "comparison"
        };
        let output = if predicate {
            let n = if nullable {
                Nullability::Nullable
            } else {
                Nullability::Required
            };
            Type {
                kind: Some(Kind::Bool(t::Boolean {
                    nullability: n as i32,
                    ..Default::default()
                })),
            }
        } else {
            int_type(nullable)
        };
        let options = if arithmetic {
            vec![FunctionOption {
                name: "overflow".into(),
                preference: vec!["ERROR".into()],
            }]
        } else {
            vec![]
        };
        let call = e::ScalarFunction {
            function_reference: declare(self.plan, library, signature),
            arguments: vec![argument(left), argument(right)],
            options,
            output_type: Some(output),
        };
        Ok((expression(RexType::ScalarFunction(call)), nullable))
    }

    pub fn predicate(&mut self, x: &Expr, depth: usize) -> Result<Expression> {
        ensure!(depth < 24, "expression too deep");
        if let Expr::Nested(inner) = x {
            return self.predicate(inner, depth + 1);
        }
        let Expr::BinaryOp { left, op, right } = x else {
            bail!("expected an INTEGER comparison")
        };
        let sig = match op {
            Op::Gt => "gt:any_any",
            Op::GtEq => "gte:any_any",
            Op::Lt => "lt:any_any",
            Op::LtEq => "lte:any_any",
            Op::Eq => "equal:any_any",
            Op::NotEq => "not_equal:any_any",
            _ => bail!("unsupported predicate"),
        };
        Ok(self.binary(sig, left, right, true, depth)?.0)
    }

    pub fn scalar(&mut self, x: &Expr, depth: usize) -> Result<(Expression, bool)> {
        ensure!(depth < 24, "expression too deep");
        match x {
            Expr::Nested(inner) => self.scalar(inner, depth + 1),
            Expr::Value(_) | Expr::UnaryOp { .. } => {
                let v = integer(x)?;
                Ok((literal(v), v.is_none()))
            }
            Expr::Identifier(id) => {
                let key = ident(id)?;
                let i = self
                    .columns
                    .iter()
                    .position(|(n, _)| *n == key)
                    .with_context(|| format!("unknown column {key}"))?;
                let field = e::reference_segment::StructField {
                    field: i as i32,
                    child: None,
                };
                let segment = e::ReferenceSegment {
                    reference_type: Some(e::reference_segment::ReferenceType::StructField(
                        Box::new(field),
                    )),
                };
                let reference = e::FieldReference {
                    root_type: Some(e::field_reference::RootType::RootReference(
                        Default::default(),
                    )),
                    reference_type: Some(e::field_reference::ReferenceType::DirectReference(
                        segment,
                    )),
                };
                Ok((
                    expression(RexType::Selection(Box::new(reference))),
                    self.columns[i].1,
                ))
            }
            Expr::BinaryOp { left, op, right } => {
                let sig = match op {
                    Op::Plus => "add:i32_i32",
                    Op::Minus => "subtract:i32_i32",
                    Op::Multiply => "multiply:i32_i32",
                    _ => bail!("unsupported INTEGER operator {op}"),
                };
                self.binary(sig, left, right, false, depth)
            }
            Expr::Function(f) => {
                let (n, args) = call(f)?;
                let sig = match n.as_str() {
                    "least" => "least:any",
                    "greatest" => "greatest:any",
                    _ => bail!("unsupported scalar function {n}"),
                };
                let [a, b] = args.as_slice() else {
                    bail!("expected two arguments")
                };
                self.binary(sig, a, b, false, depth)
            }
            Expr::Case {
                operand: None,
                conditions,
                else_result,
                ..
            } => {
                let mut ifs = Vec::new();
                let (fallback, maybe_null) = match else_result {
                    Some(v) => self.scalar(v, depth + 1)?,
                    None => (literal(None), true),
                };
                // Substrait requires identical branch types, including nullability.
                let widen = |x, nullable| {
                    if nullable {
                        x
                    } else {
                        expression(RexType::Cast(Box::new(e::Cast {
                            r#type: Some(int_type(true)),
                            input: Some(Box::new(x)),
                            failure_behavior: e::cast::FailureBehavior::ThrowException as i32,
                        })))
                    }
                };
                for clause in conditions {
                    let condition = self.predicate(&clause.condition, depth + 1)?;
                    let (then, n) = self.scalar(&clause.result, depth + 1)?;
                    let then = widen(then, n);
                    ifs.push(e::if_then::IfClause {
                        r#if: Some(condition),
                        then: Some(then),
                    });
                }
                Ok((
                    expression(RexType::IfThen(Box::new(e::IfThen {
                        ifs,
                        r#else: Some(Box::new(widen(fallback, maybe_null))),
                    }))),
                    true,
                ))
            }
            _ => bail!("unsupported scalar expression"),
        }
    }
}
