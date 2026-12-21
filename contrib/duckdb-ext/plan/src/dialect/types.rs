use super::*;
const MAX_DEPTH: usize = 32;
pub(super) fn sql_type(t: &Type) -> Result<String> {
    render_type(t, 0, &mut 4096)
}

fn render_type(t: &Type, depth: usize, remaining: &mut usize) -> Result<String> {
    if depth >= MAX_DEPTH || *remaining == 0 {
        return Err("type exceeds depth or field limit".into());
    }
    *remaining -= 1;

    let mut child = |c: &Type| render_type(c, depth + 1, remaining);
    Ok(match kind(t)? {
        K::Bool(_) => "BOOLEAN",
        K::I8(_) => "TINYINT",
        K::I16(_) => "SMALLINT",
        K::I32(_) => "INTEGER",
        K::I64(_) => "BIGINT",
        // expand() resolves the plan-local reference before rendering.
        K::UserDefined(t) if t.type_parameters.is_empty() => "HUGEINT",
        K::Fp32(_) => "FLOAT",
        K::Fp64(_) => "DOUBLE",
        K::String(_) => "VARCHAR",
        K::Binary(_) => "BLOB",
        K::Date(_) => "DATE",
        K::Uuid(_) => "UUID",
        K::IntervalYear(_) => "INTERVAL",
        K::IntervalDay(x) if matches!(x.precision, Some(0..=6)) => "INTERVAL",
        K::IntervalCompound(x) if (0..=6).contains(&x.precision) => "INTERVAL",
        K::FixedChar(x) if x.length > 0 => "VARCHAR",
        K::Varchar(x) if x.length > 0 => "VARCHAR",
        K::FixedBinary(x) if x.length > 0 => "BLOB",
        K::PrecisionTime(x) if (0..=6).contains(&x.precision) => "TIME",
        K::PrecisionTimestampTz(x) if (0..=6).contains(&x.precision) => "TIMESTAMPTZ",
        K::PrecisionTimestamp(x) => match x.precision {
            0 => "TIMESTAMP_S",
            3 => "TIMESTAMP_MS",
            6 => "TIMESTAMP",
            9 => "TIMESTAMP_NS",
            _ => return Err("unsupported timestamp precision".into()),
        },
        K::Decimal(x)
            if (1..=38).contains(&x.precision) && (0..=x.precision).contains(&x.scale) =>
        {
            return Ok(format!("DECIMAL({},{})", x.precision, x.scale))
        }
        K::Struct(s) if !s.types.is_empty() => {
            let mut fields = Vec::new();
            for (i, c) in s.types.iter().enumerate() {
                fields.push(format!("f{i} {}", child(c)?));
            }
            return Ok(format!("STRUCT({})", fields.join(", ")));
        }
        K::List(l) => {
            return Ok(format!(
                "{}[]",
                child(l.r#type.as_deref().ok_or("missing list element type")?)?
            ))
        }
        K::Map(m) => {
            return Ok(format!(
                "MAP({}, {})",
                child(m.key.as_deref().ok_or("missing map key type")?)?,
                child(m.value.as_deref().ok_or("missing map value type")?)?
            ))
        }
        _ => return Err("unsupported type or invalid type parameters".into()),
    }
    .into())
}
