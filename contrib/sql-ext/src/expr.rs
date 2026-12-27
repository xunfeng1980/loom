//! Bind producer expressions by column ordinal, never by SQL name.
use anyhow::{bail, ensure, Context, Result};
use sqlparser::ast::{
    BinaryOperator as Op, CastKind, DataType, ExactNumberInfo, Expr, Function, FunctionArg,
    FunctionArgExpr, FunctionArguments, Ident, ObjectName, ObjectNamePart, UnaryOperator, Value,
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

fn arguments(f: &Function) -> Result<&[FunctionArg]> {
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
    Ok(&a.args)
}

pub(crate) fn count_star(f: &Function) -> Result<bool> {
    Ok(name(&f.name)? == "count"
        && matches!(
            arguments(f)?,
            [FunctionArg::Unnamed(FunctionArgExpr::Wildcard)]
        ))
}

pub(crate) fn call(f: &Function) -> Result<(String, Vec<&Expr>)> {
    let args = arguments(f)?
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum K {
    Unknown,
    I32,
    I64,
    Float,
    Double,
    Bool,
    Text,
}

impl K {
    pub fn ty(self, nullable: bool) -> Ty {
        Ty {
            kind: self,
            nullable,
        }
    }
    pub fn numeric(self) -> Result<&'static str> {
        match self {
            Self::I32 => Ok("i32"),
            Self::I64 => Ok("i64"),
            Self::Float => Ok("fp32"),
            Self::Double => Ok("fp64"),
            _ => bail!("expected numeric value"),
        }
    }
    pub fn merge(self, other: Self) -> Result<Self> {
        use K::*;
        Ok(match (self, other) {
            (Unknown, x) | (x, Unknown) => x,
            (x, y) if x == y => x,
            (I32, I64) | (I64, I32) => I64,
            (I32 | I64, Float) | (Float, I32 | I64) => Float,
            (I32 | I64 | Float, Double) | (Double, I32 | I64 | Float) => Double,
            _ => bail!("incompatible types {self:?} and {other:?}"),
        })
    }
    pub fn concrete(self) -> Self {
        if self == Self::Unknown {
            Self::I32
        } else {
            self
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct Ty {
    pub kind: K,
    pub nullable: bool,
}
impl Ty {
    pub fn proto(self) -> Type {
        let nullability = if self.nullable {
            Nullability::Nullable
        } else {
            Nullability::Required
        } as i32;
        macro_rules! kind {
            ($v:ident,$t:ident) => {
                Kind::$v(t::$t {
                    nullability,
                    ..Default::default()
                })
            };
        }
        Type {
            kind: Some(match self.kind {
                K::I32 | K::Unknown => kind!(I32, I32),
                K::I64 => kind!(I64, I64),
                K::Float => kind!(Fp32, Fp32),
                K::Double => kind!(Fp64, Fp64),
                K::Bool => kind!(Bool, Boolean),
                K::Text => kind!(String, String),
            }),
        }
    }
}

pub(crate) struct Column {
    pub name: String,
    pub source: String,
    pub ty: Ty,
}
impl Column {
    pub fn new(name: String, ty: Ty) -> Self {
        Self {
            name,
            source: String::new(),
            ty,
        }
    }
}
pub(crate) type Columns = Vec<Column>;
pub(crate) type Bound = (Expression, Ty);

pub(crate) fn lit(value: LiteralType) -> Expression {
    expression(RexType::Literal(e::Literal {
        literal_type: Some(value),
        ..Default::default()
    }))
}
fn explicit_cast(bound: Bound, data_type: &DataType) -> Result<Bound> {
    let k = match data_type {
        DataType::BigInt(None) => K::I64,
        DataType::Integer(None) | DataType::Int(None) => K::I32,
        DataType::Real | DataType::Float(ExactNumberInfo::None) => K::Float,
        DataType::Double(ExactNumberInfo::None) | DataType::DoublePrecision => K::Double,
        DataType::Boolean => K::Bool,
        DataType::Varchar(None) => K::Text,
        _ => bail!("unsupported CAST target"),
    };
    ensure!(
        bound.1.kind.merge(k)? == k || (bound.1.kind, k) == (K::Double, K::Float),
        "only widening casts and explicit DOUBLE to REAL are supported"
    );
    let ty = k.ty(bound.1.nullable);
    Ok((cast(bound, ty), ty))
}

pub(crate) fn constant(x: &Expr) -> Result<Bound> {
    if let Expr::Cast {
        kind: CastKind::Cast,
        expr,
        data_type,
        array: false,
        format: None,
    } = x
    {
        return explicit_cast(constant(expr)?, data_type);
    }
    use LiteralType as L;
    let (v, negative) = match x {
        Expr::UnaryOp {
            op: UnaryOperator::Minus,
            expr,
        } => (&**expr, true),
        _ => (x, false),
    };
    let Expr::Value(v) = v else {
        bail!("expected a literal")
    };
    let (v, k) = match &v.value {
        Value::Null if !negative => {
            return Ok((lit(L::Null(K::I32.ty(true).proto())), K::Unknown.ty(true)))
        }
        Value::Boolean(v) if !negative => (L::Boolean(*v), K::Bool),
        Value::SingleQuotedString(s) if !negative => (L::String(s.clone()), K::Text),
        Value::Number(n, false) => {
            let s = if negative { format!("-{n}") } else { n.clone() };
            if n.bytes().all(|c| c.is_ascii_digit()) {
                let n = s.parse::<i64>().context("BIGINT out of range")?;
                if let Ok(i) = i32::try_from(n) {
                    (L::I32(i), K::I32)
                } else {
                    (L::I64(n), K::I64)
                }
            } else {
                let d = s.parse::<f64>()?;
                ensure!(d.is_finite(), "non-finite DOUBLE");
                (L::Fp64(d), K::Double)
            }
        }
        _ => bail!("unsupported literal"),
    };
    Ok((lit(v), k.ty(false)))
}

pub(crate) fn cast((x, ty): Bound, target: Ty) -> Expression {
    if ty.kind == K::Unknown {
        return lit(LiteralType::Null(target.kind.ty(true).proto()));
    }
    if ty.kind == target.kind && ty.nullable == target.nullable {
        return x;
    }
    expression(RexType::Cast(Box::new(e::Cast {
        r#type: Some(target.proto()),
        input: Some(Box::new(x)),
        failure_behavior: e::cast::FailureBehavior::ThrowException as i32,
    })))
}

pub(crate) fn field(i: usize) -> Expression {
    let field = e::reference_segment::StructField {
        field: i as i32,
        child: None,
    };
    let segment = e::ReferenceSegment {
        reference_type: Some(e::reference_segment::ReferenceType::StructField(Box::new(
            field,
        ))),
    };
    expression(RexType::Selection(Box::new(e::FieldReference {
        root_type: Some(e::field_reference::RootType::RootReference(
            Default::default(),
        )),
        reference_type: Some(e::field_reference::ReferenceType::DirectReference(segment)),
    })))
}

pub(crate) fn resolve(cols: &[Column], x: &Expr) -> Result<usize> {
    let (source, key) = match x {
        Expr::Identifier(id) => (None, ident(id)?),
        Expr::CompoundIdentifier(ids) if ids.len() == 2 => (Some(ident(&ids[0])?), ident(&ids[1])?),
        _ => bail!("expected column name"),
    };
    let mut hits = cols
        .iter()
        .enumerate()
        .filter(|(_, c)| c.name == key && source.as_ref().is_none_or(|s| *s == c.source));
    let (i, _) = hits.next().with_context(|| format!("unknown column {x}"))?;
    ensure!(hits.next().is_none(), "ambiguous column {x}");
    Ok(i)
}

// Bind BIGINT formals only to checked fields or literals. Track used
// parameters and charge each operation, including non-selected CASE arms.
pub(crate) struct TransitionBindings<'a> {
    pub arguments: &'a mut [(Expression, bool)],
    pub remaining: usize,
}

pub(crate) struct Binder<'a> {
    pub plan: &'a mut Plan,
    pub columns: &'a [Column],
    pub transition: Option<TransitionBindings<'a>>,
}
impl Binder<'_> {
    fn function(&mut self, library: &str, sig: &str, args: Vec<Expression>, ty: Ty) -> Bound {
        let options = if library == "arithmetic" && matches!(ty.kind, K::I32 | K::I64) {
            vec![FunctionOption {
                name: "overflow".into(),
                preference: vec!["ERROR".into()],
            }]
        } else {
            vec![]
        };
        (
            expression(RexType::ScalarFunction(e::ScalarFunction {
                function_reference: declare(self.plan, library, sig),
                arguments: args.into_iter().map(argument).collect(),
                options,
                output_type: Some(ty.proto()),
            })),
            ty,
        )
    }
    fn binary(&mut self, op: &str, a: &Expr, b: &Expr, depth: usize) -> Result<Bound> {
        let left = self.scalar(a, depth + 1)?;
        let right = self.scalar(b, depth + 1)?;
        let nullable = left.1.nullable || right.1.nullable;
        let k = left.1.kind.merge(right.1.kind)?;
        if self.transition.is_some() {
            let expected = if matches!(op, "and" | "or") {
                K::Bool
            } else {
                K::I64
            };
            ensure!(k == expected, "unexpected transition operand type");
        }
        let (lib, sig, input, output) = match op {
            "and" | "or" => {
                ensure!(
                    matches!(k, K::Bool | K::Unknown),
                    "expected BOOLEAN operands"
                );
                ("boolean", format!("{op}:bool"), K::Bool, K::Bool)
            }
            "add" | "subtract" | "multiply" => {
                let token = k.concrete().numeric()?;
                (
                    "arithmetic",
                    format!("{op}:{token}_{token}"),
                    k.concrete(),
                    k.concrete(),
                )
            }
            "least" | "greatest" => (
                "comparison",
                format!("{op}:any"),
                k.concrete(),
                k.concrete(),
            ),
            _ => ("comparison", format!("{op}:any_any"), k.concrete(), K::Bool),
        };
        let coerce = |v: Bound| {
            let ty = input.ty(v.1.nullable);
            cast(v, ty)
        };
        Ok(self.function(
            lib,
            &sig,
            vec![coerce(left), coerce(right)],
            output.ty(nullable),
        ))
    }
    pub fn predicate(&mut self, x: &Expr, depth: usize) -> Result<Expression> {
        let v = self.scalar(x, depth)?;
        ensure!(
            matches!(v.1.kind, K::Bool | K::Unknown),
            "expected BOOLEAN predicate"
        );
        let ty = K::Bool.ty(v.1.nullable);
        Ok(cast(v, ty))
    }
    pub fn scalar(&mut self, x: &Expr, depth: usize) -> Result<Bound> {
        ensure!(depth < 24, "expression too deep");
        if let Some(scope) = &mut self.transition {
            if matches!(
                x,
                Expr::BinaryOp { .. } | Expr::Function(_) | Expr::Case { .. }
            ) {
                ensure!(
                    scope.remaining > 0,
                    "transition expression exceeds 16 operations"
                );
                scope.remaining -= 1;
            }
        }
        match x {
            Expr::Nested(x) => self.scalar(x, depth + 1),
            Expr::Identifier(_) | Expr::CompoundIdentifier(_) => {
                let i = resolve(self.columns, x)?;
                if let Some(scope) = &mut self.transition {
                    let (value, used) = scope.arguments.get_mut(i).context("missing argument")?;
                    *used = true;
                    return Ok((value.clone(), K::I64.ty(false)));
                }
                Ok((field(i), self.columns[i].ty))
            }
            Expr::Value(_)
            | Expr::UnaryOp {
                op: UnaryOperator::Minus,
                ..
            } if self.transition.is_some() => {
                let (value, ty) = constant(x)?;
                if ty.kind == K::I64 {
                    return Ok((value, ty));
                }
                let n = integer(x)?.context("expected non-null BIGINT")?;
                Ok((lit(LiteralType::I64(n.into())), K::I64.ty(false)))
            }
            Expr::IsNull(a) | Expr::IsNotNull(a) if self.transition.is_none() => {
                let sig = if matches!(x, Expr::IsNull(_)) {
                    "is_null:any"
                } else {
                    "is_not_null:any"
                };
                let (v, _) = self.scalar(a, depth + 1)?;
                Ok(self.function("comparison", sig, vec![v], K::Bool.ty(false)))
            }
            Expr::UnaryOp {
                op: UnaryOperator::Not,
                expr,
            } if self.transition.is_none() => {
                let (v, t) = self.scalar(expr, depth + 1)?;
                ensure!(
                    matches!(t.kind, K::Unknown | K::Bool),
                    "NOT expects BOOLEAN"
                );
                let ty = K::Bool.ty(t.nullable);
                Ok(self.function("boolean", "not:bool", vec![cast((v, t), ty)], ty))
            }
            Expr::Value(_) | Expr::UnaryOp { .. } if self.transition.is_none() => constant(x),
            Expr::Cast {
                kind: CastKind::Cast,
                expr,
                data_type,
                array: false,
                format: None,
            } if self.transition.is_none() => {
                let bound = self.scalar(expr, depth + 1)?;
                explicit_cast(bound, data_type)
            }
            Expr::BinaryOp { left, op, right } => {
                let op = match op {
                    Op::Plus => "add",
                    Op::Minus => "subtract",
                    Op::Multiply => "multiply",
                    Op::Gt => "gt",
                    Op::GtEq => "gte",
                    Op::Lt => "lt",
                    Op::LtEq => "lte",
                    Op::Eq => "equal",
                    Op::NotEq => "not_equal",
                    Op::And => "and",
                    Op::Or => "or",
                    _ => bail!("unsupported operator {op}"),
                };
                self.binary(op, left, right, depth)
            }
            Expr::Function(f) => {
                let (n, args) = call(f)?;
                ensure!(
                    matches!(n.as_str(), "least" | "greatest"),
                    "unsupported scalar function {n}"
                );
                let [a, b] = args[..] else {
                    bail!("expected two arguments")
                };
                self.binary(&n, a, b, depth)
            }
            Expr::Case {
                operand: None,
                conditions,
                else_result,
                ..
            } => {
                if self.transition.is_some() {
                    ensure!(else_result.is_some(), "transition CASE requires ELSE");
                }
                let fallback = match else_result {
                    Some(v) => self.scalar(v, depth + 1)?,
                    None => (
                        lit(LiteralType::Null(K::I32.ty(true).proto())),
                        K::Unknown.ty(true),
                    ),
                };
                let mut ty = fallback.1;
                let mut branches = vec![];
                for clause in conditions {
                    let cond = self.predicate(&clause.condition, depth + 1)?;
                    let value = self.scalar(&clause.result, depth + 1)?;
                    ty.kind = ty.kind.merge(value.1.kind)?;
                    ty.nullable |= value.1.nullable;
                    branches.push((cond, value));
                }
                ty.kind = ty.kind.concrete();
                let ifs = branches
                    .into_iter()
                    .map(|(cond, v)| e::if_then::IfClause {
                        r#if: Some(cond),
                        then: Some(cast(v, ty)),
                    })
                    .collect();
                Ok((
                    expression(RexType::IfThen(Box::new(e::IfThen {
                        ifs,
                        r#else: Some(Box::new(cast(fallback, ty))),
                    }))),
                    ty,
                ))
            }
            _ => bail!("unsupported scalar expression"),
        }
    }
}
