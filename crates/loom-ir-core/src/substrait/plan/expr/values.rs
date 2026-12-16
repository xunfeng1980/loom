use super::*;
use expression::{
    literal::{self, LiteralType as L},
    nested::NestedType as N,
    Literal,
};

fn hex(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push(DIGITS[(byte >> 4) as usize] as char);
        out.push(DIGITS[(byte & 15) as usize] as char);
    }
    out
}

fn decimal(d: &literal::Decimal) -> Result<String> {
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
    let mut digits = format!("{:0width$}", n.unsigned_abs(), width = d.scale as usize + 1);
    if d.scale > 0 {
        digits.insert(digits.len() - d.scale as usize, '.');
    }
    if n < 0 {
        digits.insert(0, '-');
    }
    quote(&digits)
}

fn microseconds(p: i32, v: i64) -> Result<i64> {
    if !(0..=6).contains(&p) {
        return Err("unsupported temporal precision".into());
    }
    v.checked_mul(10i64.pow((6 - p) as u32))
        .filter(|n| n.unsigned_abs() < i64::MAX as u64)
        .ok_or_else(|| "temporal value outside DuckDB range".into())
}

fn months(v: &literal::IntervalYearToMonth) -> Result<String> {
    let months = v.years as i64 * 12 + v.months as i64;
    if v.years.unsigned_abs() > 10000 || v.months.unsigned_abs() > 120000 || months.abs() > 120000 {
        return Err("invalid year interval".into());
    }
    Ok(format!("to_months({months})"))
}

fn days(v: &literal::IntervalDayToSecond) -> Result<String> {
    let us = microseconds(v.precision, v.subseconds)?;
    let total = (i64::from(v.days) * 86400 + i64::from(v.seconds))
        .checked_mul(1_000_000)
        .and_then(|n| n.checked_add(us));
    if us.unsigned_abs() >= 1_000_000
        || v.days.unsigned_abs() > 3_650_000
        || total.is_none_or(|n| n.unsigned_abs() > 3_650_000 * 86_400_000_000u64)
    {
        return Err("invalid day interval".into());
    }
    let fraction = i64::from(v.seconds) * 1_000_000 + us;
    Ok(format!(
        "(to_days({}) + to_microseconds({fraction}))",
        v.days
    ))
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
        let (sql, k) = match l.literal_type.as_ref().ok_or("missing literal value")? {
            L::Boolean(x) => (x.to_string(), K::Bool(ty::Boolean::default())),
            L::I8(x) if i8::try_from(*x).is_ok() => (x.to_string(), K::I8(ty::I8::default())),
            L::I16(x) if i16::try_from(*x).is_ok() => (x.to_string(), K::I16(ty::I16::default())),
            L::I8(_) | L::I16(_) => return Err("integer literal out of range".into()),
            L::I32(x) => (x.to_string(), K::I32(ty::I32::default())),
            L::I64(x) => (x.to_string(), K::I64(ty::I64::default())),
            L::Fp32(x) => (quote(&x.to_string())?, K::Fp32(ty::Fp32::default())),
            L::Fp64(x) => (quote(&x.to_string())?, K::Fp64(ty::Fp64::default())),
            L::String(x) => (quote(x)?, K::String(ty::String::default())),
            L::FixedChar(x) => (
                quote(x)?,
                K::FixedChar(ty::FixedChar {
                    length: x.chars().count() as i32,
                    ..Default::default()
                }),
            ),
            L::VarChar(x) => {
                if x.value.chars().count() > x.length as usize {
                    return Err("varchar literal exceeds length".into());
                }
                (
                    quote(&x.value)?,
                    K::Varchar(ty::VarChar {
                        length: x.length as i32,
                        ..Default::default()
                    }),
                )
            }
            L::Binary(x) => (
                format!("from_hex('{}')", hex(x)),
                K::Binary(ty::Binary::default()),
            ),
            L::FixedBinary(x) => (
                format!("from_hex('{}')", hex(x)),
                K::FixedBinary(ty::FixedBinary {
                    length: x.len() as i32,
                    ..Default::default()
                }),
            ),
            L::Uuid(x) => {
                if x.len() != 16 {
                    return Err("uuid must be 16 bytes".into());
                }
                (quote(&hex(x))?, K::Uuid(ty::Uuid::default()))
            }
            L::Decimal(x) => (
                decimal(x)?,
                K::Decimal(ty::Decimal {
                    precision: x.precision,
                    scale: x.scale,
                    ..Default::default()
                }),
            ),
            L::Date(days) => {
                if !(-354285..=2932896).contains(days) {
                    return Err("date outside 1000..9999".into());
                }
                (
                    format!("(DATE '1970-01-01' + ({days}))"),
                    K::Date(ty::Date::default()),
                )
            }
            L::PrecisionTime(x) => {
                let us = microseconds(x.precision, x.value)?;
                if !(0..86_400_000_000).contains(&us) {
                    return Err("invalid time of day".into());
                }
                (
                    format!("(TIME '00:00:00' + to_microseconds({us}))"),
                    K::PrecisionTime(ty::PrecisionTime {
                        precision: x.precision,
                        ..Default::default()
                    }),
                )
            }
            L::PrecisionTimestamp(x) => {
                let sql = if x.precision == 9 && x.value.unsigned_abs() < i64::MAX as u64 {
                    format!("make_timestamp_ns({})", x.value)
                } else {
                    format!("make_timestamp({})", microseconds(x.precision, x.value)?)
                };
                (
                    sql,
                    K::PrecisionTimestamp(ty::PrecisionTimestamp {
                        precision: x.precision,
                        ..Default::default()
                    }),
                )
            }
            L::PrecisionTimestampTz(x) => (
                format!("make_timestamptz({})", microseconds(x.precision, x.value)?),
                K::PrecisionTimestampTz(ty::PrecisionTimestampTz {
                    precision: x.precision,
                    ..Default::default()
                }),
            ),
            L::IntervalYearToMonth(x) => (months(x)?, K::IntervalYear(ty::IntervalYear::default())),
            L::IntervalDayToSecond(x) => (
                days(x)?,
                K::IntervalDay(ty::IntervalDay {
                    precision: Some(x.precision),
                    ..Default::default()
                }),
            ),
            L::IntervalCompound(x) => {
                let m = months(
                    x.interval_year_to_month
                        .as_ref()
                        .ok_or("missing year interval")?,
                )?;
                let d = x
                    .interval_day_to_second
                    .as_ref()
                    .ok_or("missing day interval")?;
                (
                    format!("({m} + {})", days(d)?),
                    K::IntervalCompound(ty::IntervalCompound {
                        precision: d.precision,
                        ..Default::default()
                    }),
                )
            }
            L::Null(t) => {
                let ty = self.resolve_type(t)?;
                if !nullable(&ty)? {
                    return Err("typed null requires nullable type".into());
                }
                return cast_sql("NULL", &ty);
            }
            L::EmptyList(list) => {
                return cast_sql(
                    "[]",
                    &self.resolve_type(&typed(K::List(Box::new(list.clone()))))?,
                )
            }
            L::EmptyMap(map) => {
                return cast_sql(
                    "map()",
                    &self.resolve_type(&typed(K::Map(Box::new(map.clone()))))?,
                )
            }
            L::List(list) => {
                return list_value(
                    list.values
                        .iter()
                        .map(|x| self.literal(x))
                        .collect::<Result<_>>()?,
                    n,
                )
            }
            L::Struct(s) => {
                return struct_value(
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
                return map_value(pairs, n);
            }
            L::UserDefined(_) => return Err("unsupported user-defined literal".into()),
        };
        cast_sql(&sql, &with_nullability(&typed(k), l.nullable)?)
    }

    pub(super) fn nested(&self, x: &expression::Nested, cols: &[Expr]) -> Result<Expr> {
        if x.type_variation_reference != 0 {
            return Err("unsupported nested type variation".into());
        }
        let n = nullability(x.nullable);
        match x.nested_type.as_ref().ok_or("missing nested constructor")? {
            N::Struct(s) => struct_value(self.exprs(&s.fields, cols)?, n),
            N::List(l) => list_value(self.exprs(&l.values, cols)?, n),
            N::Map(m) => {
                let mut pairs = Vec::new();
                for pair in &m.key_values {
                    let key =
                        self.expr(pair.key.as_ref().ok_or("missing nested map key")?, cols)?;
                    let value =
                        self.expr(pair.value.as_ref().ok_or("missing nested map value")?, cols)?;
                    pairs.push((key, value));
                }
                map_value(pairs, n)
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

fn struct_value(fields: Vec<Expr>, n: i32) -> Result<Expr> {
    let ty = typed(K::Struct(ty::Struct {
        types: fields.iter().map(|e| e.ty.clone()).collect(),
        nullability: n,
        ..Default::default()
    }));
    cast_sql(&format!("row({})", join(&fields, ", ")), &ty)
}

fn list_value(values: Vec<Expr>, n: i32) -> Result<Expr> {
    let ty = typed(K::List(Box::new(ty::List {
        r#type: Some(Box::new(homogeneous(&values)?)),
        nullability: n,
        ..Default::default()
    })));
    cast_sql(&format!("[{}]", join(&values, ", ")), &ty)
}

fn map_value(pairs: Vec<(Expr, Expr)>, n: i32) -> Result<Expr> {
    let (keys, values): (Vec<_>, Vec<_>) = pairs.into_iter().unzip();
    let ty = typed(K::Map(Box::new(ty::Map {
        key: Some(Box::new(homogeneous(&keys)?)),
        value: Some(Box::new(homogeneous(&values)?)),
        nullability: n,
        ..Default::default()
    })));
    cast_sql(
        // DuckDB compares maps by entry order. Normalize unordered Substrait keys.
        &format!(
            "map_from_entries(list_sort(map_entries(map([{}],[{}]))))",
            join(&keys, ", "),
            join(&values, ", ")
        ),
        &ty,
    )
}
