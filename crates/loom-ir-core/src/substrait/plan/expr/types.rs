//! Typed boundary between positional Substrait values and DuckDB.
use super::*;

// Prost duplicates this pair of fields on every concrete type. Keep one
// exhaustive match for both shared and mutable access to the metadata.
macro_rules! metadata {
    ($kind:expr, $v:ident, $body:expr) => {
        match $kind {
            K::Bool($v) => $body,
            K::I8($v) => $body,
            K::I16($v) => $body,
            K::I32($v) => $body,
            K::I64($v) => $body,
            K::Fp32($v) => $body,
            K::Fp64($v) => $body,
            K::String($v) => $body,
            K::Binary($v) => $body,
            K::Date($v) => $body,
            K::IntervalYear($v) => $body,
            K::IntervalDay($v) => $body,
            K::IntervalCompound($v) => $body,
            K::Uuid($v) => $body,
            K::FixedChar($v) => $body,
            K::Varchar($v) => $body,
            K::FixedBinary($v) => $body,
            K::Decimal($v) => $body,
            K::PrecisionTime($v) => $body,
            K::PrecisionTimestamp($v) => $body,
            K::PrecisionTimestampTz($v) => $body,
            K::Struct($v) => $body,
            K::List($v) => $body,
            K::Map($v) => $body,
            K::Func(_) => return Err("unsupported function-valued type".into()),
            K::Unbound(_) => return Err("unsupported unbound type".into()),
            K::UserDefined($v) => $body,
            K::Alias(_) => return Err("unresolved type alias".into()),
        }
    };
}

pub(in super::super) fn nullable(t: &Type) -> Result<bool> {
    let (n, variation) = metadata!(kind(t)?, v, (v.nullability, v.type_variation_reference));
    if variation != 0 {
        return Err(format!("unsupported type variation {variation}"));
    }
    match ty::Nullability::try_from(n) {
        Ok(ty::Nullability::Required) => Ok(false),
        Ok(ty::Nullability::Nullable) => Ok(true),
        _ => Err("missing or invalid type nullability".into()),
    }
}

pub(super) fn nullability(optional: bool) -> i32 {
    if optional {
        ty::Nullability::Nullable as i32
    } else {
        ty::Nullability::Required as i32
    }
}

pub(super) fn bool_type(optional: bool) -> Type {
    typed(K::Bool(ty::Boolean {
        nullability: nullability(optional),
        ..Default::default()
    }))
}

pub(super) fn i64_type(optional: bool) -> Type {
    typed(K::I64(ty::I64 {
        nullability: nullability(optional),
        ..Default::default()
    }))
}

pub(super) fn with_nullability(t: &Type, optional: bool) -> Result<Type> {
    let mut t = t.clone();
    metadata!(
        t.kind.as_mut().ok_or("missing type")?,
        v,
        v.nullability = nullability(optional)
    );
    Ok(t)
}

pub(in super::super) fn make_nullable(t: &Type) -> Result<Type> {
    nullable(t)?;
    with_nullability(t, true)
}

pub(super) fn same_type(a: &Type, b: &Type) -> Result<bool> {
    Ok(a == b || (nullable(a)? != nullable(b)? && with_nullability(a, nullable(b)?)? == *b))
}

pub(super) fn kind(t: &Type) -> Result<&K> {
    t.kind.as_ref().ok_or_else(|| "missing type kind".into())
}

pub(super) fn typed(kind: K) -> Type {
    Type { kind: Some(kind) }
}

pub(super) fn short(t: &Type) -> Result<&'static str> {
    Ok(match kind(t)? {
        K::Bool(_) => "bool",
        K::I8(_) => "i8",
        K::I16(_) => "i16",
        K::I32(_) => "i32",
        K::I64(_) => "i64",
        K::Fp32(_) => "fp32",
        K::Fp64(_) => "fp64",
        K::String(_) => "str",
        K::Binary(_) => "vbin",
        K::Date(_) => "date",
        K::IntervalYear(_) => "iyear",
        K::IntervalDay(_) => "iday",
        K::IntervalCompound(_) => "icompound",
        K::Uuid(_) => "uuid",
        K::FixedChar(_) => "fchar",
        K::Varchar(_) => "vchar",
        K::FixedBinary(_) => "fbin",
        K::Decimal(_) => "dec",
        K::UserDefined(_) => "i128",
        K::PrecisionTime(_) => "pt",
        K::PrecisionTimestamp(_) => "pts",
        K::PrecisionTimestampTz(_) => "ptstz",
        K::Struct(_) => "struct",
        K::List(_) => "list",
        K::Map(_) => "map",
        _ => return Err("unsupported signature type".into()),
    })
}

pub(in super::super) fn sql_type(t: &Type) -> Result<String> {
    render(t, 0, &mut 4096)
}

fn render(t: &Type, depth: usize, remaining: &mut usize) -> Result<String> {
    if depth >= MAX_DEPTH || *remaining == 0 {
        return Err("type exceeds depth or field limit".into());
    }
    *remaining -= 1;
    nullable(t)?;
    let mut child = |c: &Type| render(c, depth + 1, remaining);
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

impl Functions {
    pub(in super::super) fn resolve_type(&self, t: &Type) -> Result<Type> {
        let t = self.expand(t, 0, &mut Vec::new())?;
        sql_type(&t)?;
        Ok(t)
    }

    // Expand aliases structurally. Repeated references are charged for every
    // expansion, including those in the definition of another alias.
    fn expand(&self, t: &Type, depth: usize, path: &mut Vec<u32>) -> Result<Type> {
        self.charge(96)?;
        if depth >= MAX_DEPTH {
            return Err("type alias nesting limit".into());
        }
        match kind(t)? {
            K::UserDefined(u) => {
                if self.i128_anchor != Some(u.type_reference) || !u.type_parameters.is_empty() {
                    return Err("unsupported user-defined type or parameters".into());
                }
                nullable(t)?;
                Ok(t.clone())
            }
            K::Alias(a) => {
                let id = a.type_alias_reference;
                if path.contains(&id) {
                    return Err(format!("cyclic type alias {id}"));
                }
                let base = self
                    .aliases
                    .get(&id)
                    .ok_or_else(|| format!("unknown type alias {id}"))?;
                let optional = match ty::Nullability::try_from(a.nullability) {
                    Ok(ty::Nullability::Required) => false,
                    Ok(ty::Nullability::Nullable) => true,
                    _ => return Err("missing type alias nullability".into()),
                };
                path.push(id);
                let mut result = self.expand(base, depth + 1, path)?;
                metadata!(
                    result.kind.as_mut().ok_or("missing aliased type")?,
                    v,
                    v.nullability = nullability(optional)
                );
                path.pop();
                Ok(result)
            }
            K::Struct(s) => {
                let mut fields = Vec::new();
                for t in &s.types {
                    fields.push(self.expand(t, depth + 1, path)?);
                }
                Ok(typed(K::Struct(ty::Struct {
                    types: fields,
                    ..*s
                })))
            }
            K::List(l) => {
                let element = self.expand(
                    l.r#type.as_deref().ok_or("missing list element type")?,
                    depth + 1,
                    path,
                )?;
                Ok(typed(K::List(Box::new(ty::List {
                    r#type: Some(Box::new(element)),
                    ..**l
                }))))
            }
            K::Map(m) => {
                let key = self.expand(
                    m.key.as_deref().ok_or("missing map key type")?,
                    depth + 1,
                    path,
                )?;
                let value = self.expand(
                    m.value.as_deref().ok_or("missing map value type")?,
                    depth + 1,
                    path,
                )?;
                Ok(typed(K::Map(Box::new(ty::Map {
                    key: Some(Box::new(key)),
                    value: Some(Box::new(value)),
                    ..**m
                }))))
            }
            _ => {
                nullable(t)?;
                Ok(t.clone())
            }
        }
    }
}
