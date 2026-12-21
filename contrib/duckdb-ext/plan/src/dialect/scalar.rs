use super::*;
fn float(s: &str) -> bool {
    matches!(s, "fp32" | "fp64")
}
fn integer(s: &str) -> bool {
    matches!(s, "i8" | "i16" | "i32" | "i64")
}
pub(super) fn lower(name: &str, args: &[Expr], enums: &[String]) -> Result<String> {
    if name == "and" || name == "or" {
        let conjunction = name == "and";
        return Ok(if args.is_empty() {
            conjunction.to_string()
        } else {
            format!(
                "({})",
                join(args, if conjunction { " AND " } else { " OR " })
            )
        });
    }
    if matches!(name, "add" | "subtract" | "add_intervals")
        && matches!(kind(&args[0].ty)?,K::PrecisionTimestamp(t) if t.precision == 9)
    {
        return Err("DuckDB interval arithmetic loses nanosecond precision".into());
    }
    let x = &args[0].fragment;
    let y = args.get(1).map(|e| e.fragment.as_str()).unwrap_or_default();
    let binary = |op: &str| format!("({x} {op} {y})");
    Ok(match name {
        "add" | "add_intervals" => binary("+"),
        "subtract" => binary("-"),
        "multiply" => binary("*"),
        "divide" if float(short(&args[0].ty)?) => binary("/"),
        "divide" | "modulus" => {
            let op = if name == "divide" { "//" } else { "%" };
            format!("({x} {op} CASE WHEN {x} IS NOT NULL AND {y} = 0 THEN error('division by zero') ELSE {y} END)")
        }
        "sign" if float(short(&args[0].ty)?) => {
            format!("(CASE WHEN isnan({x}) OR {x} = 0 THEN {x} ELSE sign({x}) END)")
        }
        "round" if integer(short(&args[0].ty)?) => format!("round(CAST({x} AS HUGEINT), {y})"),
        "negate" => format!("(-({x}))"),
        "bitwise_not" => format!("(~({x}))"),
        "bitwise_or" => binary("|"),
        "bitwise_and" => binary("&"),
        "bitwise_xor" => format!("xor({x}, {y})"),
        "equal" => binary("="),
        "not_equal" | "xor" => binary("<>"),
        "lt" => binary("<"),
        "lte" => binary("<="),
        "gt" => binary(">"),
        "gte" => binary(">="),
        "is_distinct_from" => binary("IS DISTINCT FROM"),
        "is_not_distinct_from" => binary("IS NOT DISTINCT FROM"),
        "between" => format!("({x} BETWEEN {y} AND {})", args[2].fragment),
        "is_null" => format!("({x} IS NULL)"),
        "is_not_null" => format!("({x} IS NOT NULL)"),
        "is_true" => format!("({x} IS TRUE)"),
        "is_not_true" => format!("({x} IS NOT TRUE)"),
        "is_false" => format!("({x} IS FALSE)"),
        "is_not_false" => format!("({x} IS NOT FALSE)"),
        "is_nan" => format!("isnan({x})"),
        "is_finite" => format!("isfinite({x})"),
        "is_infinite" => format!("isinf({x})"),
        "and_not" => format!("({x} AND NOT {y})"),
        "not" => format!("(NOT {x})"),
        "least" | "greatest" | "least_skip_null" | "greatest_skip_null" => {
            let op = if name.starts_with("least") {
                "least"
            } else {
                "greatest"
            };
            let call = format!("{op}({})", join(args, ", "));
            if name.ends_with("_skip_null") {
                call
            } else {
                let nulls = args
                    .iter()
                    .map(|e| format!("({} IS NULL)", e.fragment))
                    .collect::<Vec<_>>()
                    .join(" OR ");
                format!("(CASE WHEN {nulls} THEN NULL ELSE {call} END)")
            }
        }
        "concat" => format!("({})", join(args, " || ")),
        "like" => binary("LIKE"),
        "cardinality" => format!("len({x})"),
        "octet_length" => format!("octet_length(encode({x}))"),
        "extract" => return extract(&args[0], enums),
        _ => {
            // Resolve an exact, fixed DuckDB built-in symbol, never interpolate
            // a plan-supplied function identifier.
            let builtin = [
                "ceil",
                "floor",
                "round",
                "ln",
                "log10",
                "log2",
                "sqrt",
                "exp",
                "sign",
                "abs",
                "power",
                "cos",
                "sin",
                "tan",
                "acos",
                "asin",
                "atan",
                "atan2",
                "degrees",
                "radians",
                "coalesce",
                "nullif",
                "starts_with",
                "ends_with",
                "contains",
                "strpos",
                "replace",
                "char_length",
                "bit_length",
                "trim",
                "ltrim",
                "rtrim",
                "left",
                "right",
                "upper",
                "lower",
                "reverse",
                "substring",
                "string_split",
            ]
            .into_iter()
            .find(|&s| s == name)
            .ok_or("unsupported scalar implementation")?;
            format!("{builtin}({})", join(args, ", "))
        }
    })
}

fn extract(v: &Expr, enums: &[String]) -> Result<String> {
    let input = short(&v.ty)?;
    let x = &v.fragment;
    let component = enums.first().ok_or("missing extract field")?.as_str();
    if enums.len() > 1
        && !matches!(
            component,
            "QUARTER" | "MONTH" | "DAY" | "DAY_OF_YEAR" | "MONDAY_DAY_OF_WEEK" | "ISO_WEEK"
        )
    {
        return Err("unexpected extract indexing enum".into());
    }
    let (unit, indexed) = match component {
        "YEAR" if input != "pt" => ("year", false),
        "ISO_YEAR" if input != "pt" => ("isoyear", false),
        "UNIX_TIME" if input != "pt" => {
            // Floating epoch seconds lose precision near whole-second boundaries.
            let (epoch, scale) = if matches!(kind(&v.ty)?,K::PrecisionTimestamp(t) if t.precision==9)
            {
                ("epoch_ns", 1_000_000_000)
            } else {
                ("epoch_us", 1_000_000)
            };
            return Ok(format!(
                "(({epoch}({x}) // {scale}) - CAST(({epoch}({x}) % {scale}) < 0 AS BIGINT))"
            ));
        }
        "HOUR" if input != "date" => ("hour", false),
        "MINUTE" if input != "date" => ("minute", false),
        "SECOND" if input != "date" => ("second", false),
        "MILLISECOND" if input != "date" => return Ok(format!("(millisecond({x}) % 1000)")),
        "MICROSECOND" if input != "date" => return Ok(format!("(microsecond({x}) % 1000)")),
        "SUBSECOND" if input != "date" => return Ok(format!("(microsecond({x}) % 1000000)")),
        "QUARTER" => ("quarter", true),
        "MONTH" => ("month", true),
        "DAY" => ("day", true),
        "DAY_OF_YEAR" => ("dayofyear", true),
        "MONDAY_DAY_OF_WEEK" => ("isodow", true),
        "ISO_WEEK" => ("week", true),
        _ => return Err("unsupported extract component".into()),
    };
    let offset = match (indexed, enums.get(1).map(String::as_str)) {
        (false, None) | (true, Some("ONE")) => 0,
        (true, Some("ZERO")) => 1,
        _ => return Err("invalid extract indexing enum".into()),
    };
    Ok(format!("(date_part('{unit}', {x}) - {offset})"))
}
