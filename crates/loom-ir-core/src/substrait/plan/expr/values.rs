use super::*;
use expression::{
    literal::{self, LiteralType as L},
    nested::NestedType as N,
    Literal,
};

fn decimal(d: &literal::Decimal) -> Result<()> {
    let bytes = d
        .value
        .as_slice()
        .try_into()
        .map_err(|_| "decimal must be 16 bytes")?;
    let n = i128::from_le_bytes(bytes);
    if !(1..=38).contains(&d.precision)
        || !(0..=d.precision).contains(&d.scale)
        || n.unsigned_abs() >= 10u128.pow(d.precision as u32)
    {
        return Err("invalid decimal precision, scale or value".into());
    }
    Ok(())
}

fn nanos(p: i32, v: i64) -> Result<i128> {
    if !(0..=9).contains(&p) {
        return Err("unsupported temporal precision".into());
    }
    Ok(i128::from(v) * 10i128.pow((9 - p) as u32))
}

fn months(v: &literal::IntervalYearToMonth) -> Result<()> {
    let months = v.years as i64 * 12 + v.months as i64;
    if v.years.unsigned_abs() > 10000 || v.months.unsigned_abs() > 120000 || months.abs() > 120000 {
        return Err("invalid year interval".into());
    }
    Ok(())
}

fn days(v: &literal::IntervalDayToSecond) -> Result<()> {
    let ns = nanos(v.precision, v.subseconds)?;
    let seconds = i128::from(v.days) * 86400 + i128::from(v.seconds);
    if ns.unsigned_abs() >= 1_000_000_000
        || v.days.unsigned_abs() > 3_650_000
        || (seconds * 1_000_000_000 + ns).unsigned_abs() > 3_650_000 * 86_400_000_000_000u128
    {
        return Err("invalid day interval".into());
    }
    Ok(())
}
fn text(s: &str) -> Result<()> {
    if s.contains('\0') {
        return Err("NUL in string".into());
    }
    Ok(())
}

impl Functions {
    pub(in super::super) fn literal(&self, l: &Literal) -> Result<Expr> {
        self.bounded(|| self.value(l))
    }

    fn value(&self, l: &Literal) -> Result<Expr> {
        if l.type_variation_reference != 0 {
            return Err("unsupported literal type variation".into());
        }
        let n = nullability(l.nullable);
        let value = l.literal_type.as_ref().ok_or("missing literal value")?;
        if let L::String(s) | L::FixedChar(s) = value {
            text(s)?;
        }
        let k = match value {
            L::Boolean(_) => K::Bool(ty::Boolean::default()),
            L::I8(x) if i8::try_from(*x).is_ok() => K::I8(ty::I8::default()),
            L::I16(x) if i16::try_from(*x).is_ok() => K::I16(ty::I16::default()),
            L::I8(_) | L::I16(_) => return Err("integer literal out of range".into()),
            L::I32(_) => K::I32(ty::I32::default()),
            L::I64(_) => K::I64(ty::I64::default()),
            L::Fp32(_) => K::Fp32(ty::Fp32::default()),
            L::Fp64(_) => K::Fp64(ty::Fp64::default()),
            L::String(_) => K::String(ty::String::default()),
            L::FixedChar(x) => K::FixedChar(ty::FixedChar {
                length: x.chars().count() as i32,
                ..Default::default()
            }),
            L::VarChar(x) => {
                text(&x.value)?;
                if x.value.chars().count() > x.length as usize {
                    return Err("varchar literal exceeds length".into());
                }
                K::Varchar(ty::VarChar {
                    length: x.length as i32,
                    ..Default::default()
                })
            }
            L::Binary(_) => K::Binary(ty::Binary::default()),
            L::FixedBinary(x) => K::FixedBinary(ty::FixedBinary {
                length: x.len() as i32,
                ..Default::default()
            }),
            L::Uuid(x) => {
                if x.len() != 16 {
                    return Err("uuid must be 16 bytes".into());
                }
                K::Uuid(ty::Uuid::default())
            }
            L::Decimal(x) => {
                decimal(x)?;
                K::Decimal(ty::Decimal {
                    precision: x.precision,
                    scale: x.scale,
                    ..Default::default()
                })
            }
            L::Date(_) => K::Date(ty::Date::default()),
            L::PrecisionTime(x) => {
                if !(0..86_400_000_000_000).contains(&nanos(x.precision, x.value)?) {
                    return Err("invalid time of day".into());
                }
                K::PrecisionTime(ty::PrecisionTime {
                    precision: x.precision,
                    ..Default::default()
                })
            }
            L::PrecisionTimestamp(x) => K::PrecisionTimestamp(ty::PrecisionTimestamp {
                precision: x.precision,
                ..Default::default()
            }),
            L::PrecisionTimestampTz(x) => K::PrecisionTimestampTz(ty::PrecisionTimestampTz {
                precision: x.precision,
                ..Default::default()
            }),
            L::IntervalYearToMonth(x) => {
                months(x)?;
                K::IntervalYear(ty::IntervalYear::default())
            }
            L::IntervalDayToSecond(x) => {
                days(x)?;
                K::IntervalDay(ty::IntervalDay {
                    precision: Some(x.precision),
                    ..Default::default()
                })
            }
            L::IntervalCompound(x) => {
                months(
                    x.interval_year_to_month
                        .as_ref()
                        .ok_or("missing year interval")?,
                )?;
                let d = x
                    .interval_day_to_second
                    .as_ref()
                    .ok_or("missing day interval")?;
                days(d)?;
                K::IntervalCompound(ty::IntervalCompound {
                    precision: d.precision,
                    ..Default::default()
                })
            }
            L::Null(t) => {
                let ty = self.resolve_type(t)?;
                if !nullable(&ty)? {
                    return Err("typed null requires nullable type".into());
                }
                return self.cast_result(Step::Value(value), &ty);
            }
            L::EmptyList(list) => {
                return self.cast_result(
                    Step::Value(value),
                    &self.resolve_type(&typed(K::List(Box::new(list.clone()))))?,
                )
            }
            L::EmptyMap(map) => {
                return self.cast_result(
                    Step::Value(value),
                    &self.resolve_type(&typed(K::Map(Box::new(map.clone()))))?,
                )
            }
            L::List(list) => {
                return list_value(
                    self,
                    list.values
                        .iter()
                        .map(|x| self.literal(x))
                        .collect::<Result<_>>()?,
                    n,
                )
            }
            L::Struct(s) => {
                return struct_value(
                    self,
                    s.fields
                        .iter()
                        .map(|x| self.literal(x))
                        .collect::<Result<_>>()?,
                    n,
                )
            }
            L::Map(map) => {
                let mut pairs = Vec::new();
                for pair in &map.key_values {
                    let key = pair.key.as_ref().ok_or("missing map key")?;
                    if matches!(key.literal_type, Some(L::Null(_))) {
                        return Err("null map key".into());
                    }
                    pairs.push((
                        self.literal(key)?,
                        self.literal(pair.value.as_ref().ok_or("missing map value")?)?,
                    ));
                }
                return map_value(self, pairs, n);
            }
            L::UserDefined(_) => return Err("unsupported user-defined literal".into()),
        };
        self.cast_result(
            Step::Value(value),
            &with_nullability(&typed(k), l.nullable)?,
        )
    }

    pub(super) fn nested(&self, x: &expression::Nested, cols: &[Expr]) -> Result<Expr> {
        if x.type_variation_reference != 0 {
            return Err("unsupported nested type variation".into());
        }
        let n = nullability(x.nullable);
        match x.nested_type.as_ref().ok_or("missing nested constructor")? {
            N::Struct(s) => struct_value(self, self.exprs(&s.fields, cols)?, n),
            N::List(l) => list_value(self, self.exprs(&l.values, cols)?, n),
            N::Map(m) => {
                let mut pairs = Vec::new();
                for pair in &m.key_values {
                    let key =
                        self.expr(pair.key.as_ref().ok_or("missing nested map key")?, cols)?;
                    let value =
                        self.expr(pair.value.as_ref().ok_or("missing nested map value")?, cols)?;
                    pairs.push((key, value));
                }
                map_value(self, pairs, n)
            }
        }
    }
}

fn homogeneous(values: &[Expr]) -> Result<Type> {
    let ty = &values
        .first()
        .ok_or("empty constructor needs an explicit type")?
        .ty;
    if values.iter().any(|v| &v.ty != ty) {
        return Err("heterogeneous list or map".into());
    }
    Ok(ty.clone())
}

fn struct_value(f: &Functions, fields: Vec<Expr>, n: i32) -> Result<Expr> {
    let ty = typed(K::Struct(ty::Struct {
        types: fields.iter().map(|e| e.ty.clone()).collect(),
        nullability: n,
        ..Default::default()
    }));
    f.cast_result(Step::Tuple(&fields), &ty)
}

fn list_value(f: &Functions, values: Vec<Expr>, n: i32) -> Result<Expr> {
    let ty = typed(K::List(Box::new(ty::List {
        r#type: Some(Box::new(homogeneous(&values)?)),
        nullability: n,
        ..Default::default()
    })));
    f.cast_result(Step::List(&values), &ty)
}

fn map_value(f: &Functions, pairs: Vec<(Expr, Expr)>, n: i32) -> Result<Expr> {
    let (keys, values): (Vec<_>, Vec<_>) = pairs.into_iter().unzip();
    let ty = typed(K::Map(Box::new(ty::Map {
        key: Some(Box::new(homogeneous(&keys)?)),
        value: Some(Box::new(homogeneous(&values)?)),
        nullability: n,
        ..Default::default()
    })));
    f.cast_result(Step::Map(&keys, &values), &ty)
}
