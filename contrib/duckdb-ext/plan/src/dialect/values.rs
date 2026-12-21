use super::*;
use expression::{literal, literal::LiteralType as L};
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

fn months(v: &literal::IntervalYearToMonth) -> String {
    let months = v.years as i64 * 12 + v.months as i64;
    format!("to_months({months})")
}

fn days(v: &literal::IntervalDayToSecond) -> Result<String> {
    let us = microseconds(v.precision, v.subseconds)?;
    let fraction = i64::from(v.seconds) * 1_000_000 + us;
    Ok(format!(
        "(to_days({}) + to_microseconds({fraction}))",
        v.days
    ))
}

pub(super) fn value(l: &L) -> Result<String> {
    Ok(match l {
        L::Boolean(x) => x.to_string(),
        L::I8(x) | L::I16(x) | L::I32(x) => x.to_string(),
        L::I64(x) => x.to_string(),
        L::Fp32(x) => quote(&x.to_string())?,
        L::Fp64(x) => quote(&x.to_string())?,
        L::String(x) | L::FixedChar(x) => quote(x)?,
        L::VarChar(x) => quote(&x.value)?,
        L::Binary(x) | L::FixedBinary(x) => format!("from_hex('{}')", hex(x)),
        L::Uuid(x) => quote(&hex(x))?,
        L::Decimal(x) => decimal(x)?,
        L::Date(days) if !(-354285..=2932896).contains(days) => {
            return Err("date outside 1000..9999".into())
        }
        L::Date(days) => format!("(DATE '1970-01-01' + ({days}))"),
        L::PrecisionTime(x) => format!(
            "(TIME '00:00:00' + to_microseconds({}))",
            microseconds(x.precision, x.value)?
        ),
        L::PrecisionTimestamp(x)
            if x.precision == 9 && x.value.unsigned_abs() < i64::MAX as u64 =>
        {
            format!("make_timestamp_ns({})", x.value)
        }
        L::PrecisionTimestamp(x) => {
            format!("make_timestamp({})", microseconds(x.precision, x.value)?)
        }
        L::PrecisionTimestampTz(x) => {
            format!("make_timestamptz({})", microseconds(x.precision, x.value)?)
        }
        L::IntervalYearToMonth(x) => months(x),
        L::IntervalDayToSecond(x) => days(x)?,
        L::IntervalCompound(x) => format!(
            "({} + {})",
            months(
                x.interval_year_to_month
                    .as_ref()
                    .ok_or("missing interval")?
            ),
            days(
                x.interval_day_to_second
                    .as_ref()
                    .ok_or("missing interval")?
            )?
        ),
        L::Null(_) => "NULL".into(),
        L::EmptyList(_) => "[]".into(),
        L::EmptyMap(_) => "map()".into(),
        _ => return Err("unsupported scalar literal".into()),
    })
}
