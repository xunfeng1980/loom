//! Values for the verified SQL profile. A field has one type across an
//! entire relation, so keys need no dynamic SQL type conversions.
use crate::Query;
use anyhow::{bail, ensure, Context, Result};
use serde::{Serialize, Serializer};
use std::{cmp::Ordering, sync::Arc};
use substrait_prost::{
    expression::{
        field_reference::ReferenceType::DirectReference, literal::LiteralType as L,
        reference_segment::ReferenceType::StructField, RexType,
    },
    extensions::simple_extension_declaration::MappingType,
    function_argument::ArgType,
    r#type::Kind,
    Expression, FunctionArgument,
};

/// Finite doubles with a single encoding for zero, including hash keys.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub struct Real(u64);
impl Ord for Real {
    fn cmp(&self, other: &Self) -> Ordering {
        self.get().total_cmp(&other.get())
    }
}
impl PartialOrd for Real {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}
impl Real {
    pub fn get(self) -> f64 {
        f64::from_bits(self.0)
    }
}

/// Finite singles with a single encoding for zero, including hash keys.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub struct Real32(u32);
impl Ord for Real32 {
    fn cmp(&self, other: &Self) -> Ordering {
        self.get().total_cmp(&other.get())
    }
}
impl PartialOrd for Real32 {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}
impl Real32 {
    pub fn get(self) -> f32 {
        f32::from_bits(self.0)
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Hash, PartialOrd, Ord)]
pub enum Cell {
    Null,
    Int(i64),
    Bool(bool),
    Text(Arc<str>),
    Float(Real32),
    Double(Real),
}
use Cell::*;
impl Serialize for Cell {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        match self {
            Null => s.serialize_none(),
            Int(x) => s.serialize_i64(*x),
            Bool(x) => s.serialize_bool(*x),
            Text(x) => s.serialize_str(x),
            Float(x) => s.serialize_f32(x.get()),
            Double(x) => s.serialize_f64(x.get()),
        }
    }
}
impl Cell {
    pub(crate) fn matches(&self, ty: &substrait_prost::Type) -> bool {
        use substrait_prost::r#type::Nullability;
        let (valid, nullability) = match &ty.kind {
            Some(Kind::I32(t)) => (
                matches!(self,Int(i) if i32::try_from(*i).is_ok()),
                t.nullability,
            ),
            Some(Kind::I64(t)) => (matches!(self, Int(_)), t.nullability),
            Some(Kind::Fp32(t)) => (matches!(self, Float(_)), t.nullability),
            Some(Kind::Fp64(t)) => (matches!(self, Double(_)), t.nullability),
            Some(Kind::Bool(t)) => (matches!(self, Bool(_)), t.nullability),
            Some(Kind::String(t)) => (matches!(self, Text(_)), t.nullability),
            _ => return false,
        };
        valid || (matches!(self, Null) && nullability == Nullability::Nullable as i32)
    }

    pub(crate) fn float(v: f32) -> Result<Self> {
        ensure!(v.is_finite(), "REAL overflow");
        Ok(Float(Real32(if v == 0.0 { 0 } else { v.to_bits() })))
    }
    pub(crate) fn double(v: f64) -> Result<Self> {
        ensure!(v.is_finite(), "DOUBLE overflow");
        Ok(Double(Real(if v == 0.0 { 0 } else { v.to_bits() })))
    }
    fn binary(self, r: Self, sig: &str) -> Result<Self> {
        let op = sig.split_once(':').context("invalid signature")?.0;
        match op {
            "and" if self == Bool(false) || r == Bool(false) => Ok(Bool(false)),
            "or" if self == Bool(true) || r == Bool(true) => Ok(Bool(true)),
            _ if self == Null || r == Null => Ok(Null),
            "and" => Ok(Bool(true)),
            "or" => Ok(Bool(false)),
            "least" => Ok(self.min(r)),
            "greatest" => Ok(self.max(r)),
            "gt" => Ok(Bool(self > r)),
            "gte" => Ok(Bool(self >= r)),
            "lt" => Ok(Bool(self < r)),
            "lte" => Ok(Bool(self <= r)),
            "equal" => Ok(Bool(self == r)),
            "not_equal" => Ok(Bool(self != r)),
            _ => match (self, r) {
                (Int(a), Int(b)) => {
                    let n = match op {
                        "add" => a.checked_add(b),
                        "subtract" => a.checked_sub(b),
                        "multiply" => a.checked_mul(b),
                        _ => bail!("unsupported arithmetic"),
                    }
                    .context("BIGINT overflow")?;
                    ensure!(
                        !sig.ends_with(":i32_i32") || i32::try_from(n).is_ok(),
                        "INTEGER overflow"
                    );
                    Ok(Int(n))
                }
                (Float(a), Float(b)) => Self::float(match op {
                    "add" => a.get() + b.get(),
                    "subtract" => a.get() - b.get(),
                    "multiply" => a.get() * b.get(),
                    _ => bail!("unsupported arithmetic"),
                }),
                (Double(a), Double(b)) => Self::double(match op {
                    "add" => a.get() + b.get(),
                    "subtract" => a.get() - b.get(),
                    "multiply" => a.get() * b.get(),
                    _ => bail!("unsupported arithmetic"),
                }),
                _ => bail!("invalid arithmetic types"),
            },
        }
    }
}
pub(crate) fn argument(a: &FunctionArgument) -> Result<&Expression> {
    let Some(ArgType::Value(x)) = &a.arg_type else {
        bail!("expected value argument")
    };
    Ok(x)
}
pub(crate) fn index(x: &Expression) -> Result<usize> {
    let Some(RexType::Selection(s)) = &x.rex_type else {
        bail!("expected field")
    };
    let Some(DirectReference(r)) = &s.reference_type else {
        bail!("expected direct reference")
    };
    let Some(StructField(f)) = &r.reference_type else {
        bail!("expected struct field")
    };
    Ok(usize::try_from(f.field)?)
}
pub(crate) fn expression_steps(x: &Expression) -> Result<usize> {
    fn visit(x: &Expression, steps: &mut usize) -> Result<()> {
        *steps = steps.checked_add(1).context("expression step overflow")?;
        match x.rex_type.as_ref().context("missing expression")? {
            RexType::Literal(_) | RexType::Selection(_) => {}
            RexType::Cast(c) => visit(c.input.as_deref().context("missing cast input")?, steps)?,
            RexType::IfThen(i) => {
                for branch in &i.ifs {
                    visit(branch.r#if.as_ref().context("missing condition")?, steps)?;
                    visit(branch.then.as_ref().context("missing branch")?, steps)?;
                }
                visit(i.r#else.as_deref().context("missing ELSE")?, steps)?;
            }
            RexType::ScalarFunction(f) => {
                for a in &f.arguments {
                    visit(argument(a)?, steps)?;
                }
            }
            _ => bail!("unsupported expression"),
        }
        Ok(())
    }
    let mut steps = 0;
    visit(x, &mut steps)?;
    Ok(steps)
}

impl Query<'_> {
    pub(crate) fn signature(&self, anchor: u32) -> Result<&str> {
        let Some(MappingType::ExtensionFunction(f)) = self
            .checked
            .plan()
            .extensions
            .get(anchor as usize)
            .and_then(|d| d.mapping_type.as_ref())
        else {
            bail!("unknown function")
        };
        ensure!(f.function_anchor == anchor, "unknown anchor");
        Ok(&f.name)
    }
    pub(crate) fn op(&self, anchor: u32) -> Result<&str> {
        Ok(self
            .signature(anchor)?
            .split_once(':')
            .context("invalid function")?
            .0)
    }

    pub(crate) fn eval(&self, x: &Expression, row: &[Cell]) -> Result<Cell> {
        match x.rex_type.as_ref().context("missing expression")? {
            RexType::Literal(l) => match &l.literal_type {
                Some(L::Null(_)) => Ok(Null),
                Some(L::I32(v)) => Ok(Int((*v).into())),
                Some(L::I64(v)) => Ok(Int(*v)),
                Some(L::Fp32(v)) => Cell::float(*v),
                Some(L::Fp64(v)) => Cell::double(*v),
                Some(L::Boolean(v)) => Ok(Bool(*v)),
                Some(L::String(v)) => Ok(Text(v.as_str().into())),
                _ => bail!("unsupported literal"),
            },
            RexType::Selection(_) => row.get(index(x)?).cloned().context("missing field"),
            RexType::Cast(c) => {
                let v = self.eval(c.input.as_deref().context("missing cast input")?, row)?;
                match (v, c.r#type.as_ref().and_then(|t| t.kind.as_ref())) {
                    (Int(i), Some(Kind::Fp32(_))) => Cell::float(i as f32),
                    (Int(i), Some(Kind::Fp64(_))) => Cell::double(i as f64),
                    (Float(v), Some(Kind::Fp64(_))) => Cell::double(v.get() as f64),
                    (v, _) => Ok(v), // identity, integer widening or nullability
                }
            }
            RexType::IfThen(i) => {
                for branch in &i.ifs {
                    if self.eval(branch.r#if.as_ref().context("missing condition")?, row)?
                        == Bool(true)
                    {
                        return self.eval(branch.then.as_ref().context("missing branch")?, row);
                    }
                }
                self.eval(i.r#else.as_deref().context("missing ELSE")?, row)
            }
            RexType::ScalarFunction(f) => {
                let sig = self.signature(f.function_reference)?;
                let a = self.eval(
                    argument(f.arguments.first().context("missing argument")?)?,
                    row,
                )?;
                match sig {
                    "is_null:any" => Ok(Bool(a == Null)),
                    "is_not_null:any" => Ok(Bool(a != Null)),
                    "not:bool" => match a {
                        Null => Ok(Null),
                        Bool(x) => Ok(Bool(!x)),
                        _ => bail!("expected BOOLEAN"),
                    },
                    "and:bool" if a == Bool(false) => Ok(a),
                    "or:bool" if a == Bool(true) => Ok(a),
                    _ => a.binary(
                        self.eval(
                            argument(f.arguments.get(1).context("missing argument")?)?,
                            row,
                        )?,
                        sig,
                    ),
                }
            }
            _ => bail!("unsupported expression"),
        }
    }
}
