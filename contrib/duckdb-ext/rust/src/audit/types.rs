//! Types observed after binding. The SQL frontend has a smaller type profile.
use super::{decimal::Decimal, Result};
use crate::sql::wire::I128_ANCHOR;
use substrait_prost::{expression::literal::LiteralType as L, r#type as ty, Type};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Kind {
    Bool,
    I32,
    I64,
    I128,
    F64,
    String,
    Date,
    Decimal(Decimal),
}

impl Kind {
    pub(super) fn from_catalog(name: &str) -> Result<Self> {
        Ok(match name {
            "INTEGER" => Self::I32,
            "BIGINT" => Self::I64,
            "HUGEINT" => Self::I128,
            "BOOLEAN" => Self::Bool,
            "DOUBLE" => Self::F64,
            "VARCHAR" => Self::String,
            "DATE" => Self::Date,
            _ => Self::Decimal(Decimal::parse(name).ok_or(c"unsupported DuckDB type")?),
        })
    }

    pub(super) fn ty(self, nullable: bool) -> Type {
        let nullability = if nullable {
            ty::Nullability::Nullable
        } else {
            ty::Nullability::Required
        } as i32;
        let kind = match self {
            Self::Bool => ty::Kind::Bool(ty::Boolean {
                nullability,
                ..Default::default()
            }),
            Self::I32 => ty::Kind::I32(ty::I32 {
                nullability,
                ..Default::default()
            }),
            Self::I64 => ty::Kind::I64(ty::I64 {
                nullability,
                ..Default::default()
            }),
            Self::I128 => ty::Kind::UserDefined(ty::UserDefined {
                type_reference: I128_ANCHOR,
                nullability,
                ..Default::default()
            }),
            Self::F64 => ty::Kind::Fp64(ty::Fp64 {
                nullability,
                ..Default::default()
            }),
            Self::String => ty::Kind::String(ty::String {
                nullability,
                ..Default::default()
            }),
            Self::Date => ty::Kind::Date(ty::Date {
                nullability,
                ..Default::default()
            }),
            Self::Decimal(d) => ty::Kind::Decimal(ty::Decimal {
                precision: d.precision,
                scale: d.scale,
                nullability,
                ..Default::default()
            }),
        };
        Type { kind: Some(kind) }
    }

    pub(super) fn literal(self, value: String) -> Result<L> {
        let invalid = c"unsupported bound literal";
        Ok(match self {
            Self::Bool => L::Boolean(value.parse().map_err(|_| invalid)?),
            Self::I32 => L::I32(value.parse().map_err(|_| invalid)?),
            Self::I64 => L::I64(value.parse().map_err(|_| invalid)?),
            Self::I128 => return Err(c"unsupported HUGEINT literal"),
            Self::F64 => {
                let v: f64 = value.parse().map_err(|_| invalid)?;
                if !v.is_finite() {
                    return Err(invalid);
                }
                L::Fp64(v)
            }
            Self::String => L::String(value),
            Self::Date => {
                let days = value.parse().map_err(|_| invalid)?;
                // The verifier accepts finite signed epoch days in years 1000..9999.
                if !(-354285..=2932896).contains(&days) {
                    return Err(invalid);
                }
                L::Date(days)
            }
            Self::Decimal(d) => L::Decimal(d.literal(&value).ok_or(invalid)?),
        })
    }

    pub(super) fn numeric(self) -> Result<&'static str> {
        match self {
            Self::I32 => Ok("i32"),
            Self::I64 => Ok("i64"),
            Self::F64 => Ok("fp64"),
            _ => Err(c"expected numeric arguments"),
        }
    }
}
