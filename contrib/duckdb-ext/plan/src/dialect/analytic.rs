use super::*;
type Key = (Expr, SortDirection);
pub(super) fn order(keys: &[Key], widen: bool) -> String {
    use SortDirection::*;
    keys.iter()
        .map(|(e, d)| {
            let dir = match d {
                AscNullsFirst | Clustered => "ASC NULLS FIRST",
                AscNullsLast => "ASC NULLS LAST",
                DescNullsFirst => "DESC NULLS FIRST",
                DescNullsLast => "DESC NULLS LAST",
                Unspecified => unreachable!(),
            };
            if widen {
                format!("CAST({} AS HUGEINT) {dir}", e.fragment)
            } else {
                format!("{} {dir}", e.fragment)
            }
        })
        .collect::<Vec<_>>()
        .join(", ")
}
pub(super) fn aggregate(a: &Aggregate<'_>) -> Result<String> {
    let fun = match (
        a.name,
        a.distribution.map(str::to_ascii_uppercase).as_deref(),
    ) {
        ("std_dev", Some("SAMPLE")) => "stddev_samp",
        ("std_dev", Some("POPULATION")) => "stddev_pop",
        ("variance", Some("SAMPLE")) => "var_samp",
        ("variance", Some("POPULATION")) => "var_pop",
        (_, None) if a.keep_nulls => {
            if a.window.is_some() {
                "first_value"
            } else {
                "first"
            }
        }
        (_, None) => a.name,
        _ => return Err("invalid distribution".into()),
    };
    let mut input = join(a.args, ", ");
    if a.name == "count" && a.args.is_empty() {
        input = if a.order.is_empty() { "*" } else { "1" }.into();
    }
    if a.distinct {
        input.insert_str(0, "DISTINCT ");
    }
    if !a.order.is_empty() {
        input.push_str(" ORDER BY ");
        input.push_str(&order(a.order, false));
        // Avoid DuckDB's percentile interpretation of MODE with a single sort key.
        if a.name == "mode" && a.order.len() == 1 {
            input.push_str(", CAST(1 AS INTEGER)");
        }
    }
    let suffix = a
        .filter
        .map(|v| format!(" FILTER (WHERE {v})"))
        .unwrap_or_else(|| a.window.unwrap_or_default().into());
    Ok(if a.integer_average {
        format!("(sum({input}){suffix} // NULLIF(count({input}){suffix}, 0))")
    } else if a.name == "sum0" || a.name == "count" && a.merge {
        format!("coalesce(sum({input}){suffix}, 0)")
    } else {
        format!("{fun}({input}){suffix}")
    })
}
pub(super) fn offset(fragment: &str, check: OffsetCheck) -> String {
    let guard = match check {
        OffsetCheck::Positive => "d > 0",
        OffsetCheck::NonNegative => "d >= 0",
        OffsetCheck::Finite => "isfinite(d) AND d >= 0",
        OffsetCheck::Interval => "d >= INTERVAL '0 day'",
    };
    format!("list_transform([{fragment}], lambda d: CASE WHEN {guard} THEN d ELSE error('invalid window offset') END)[1]")
}
pub(super) fn frame(
    partitions: &[Expr],
    keys: &[Key],
    range: bool,
    lower: FrameEndpoint,
    upper: FrameEndpoint,
) -> Result<String> {
    use FrameEndpoint::*;
    if range && matches!((&lower, &upper), (Offset(_, false), Offset(_, true))) {
        return Err("unsupported crossed RANGE offsets".into());
    }
    // Keep v +/- offset in range even at the extremes of i64.
    let widen = range
        && (matches!(lower, Offset(..)) || matches!(upper, Offset(..)))
        && matches!(
            keys.first().and_then(|k| k.0.ty.kind.as_ref()),
            Some(K::I8(_) | K::I16(_) | K::I32(_) | K::I64(_))
        );
    let mut clauses = Vec::new();
    if !partitions.is_empty() {
        clauses.push(format!("PARTITION BY {}", join(partitions, ", ")));
    }
    if !keys.is_empty() {
        clauses.push(format!("ORDER BY {}", order(keys, widen)));
    }
    let mode = if range { "RANGE" } else { "ROWS" };
    let zero = if range
        && matches!(
            keys.first().and_then(|k| k.0.ty.kind.as_ref()),
            Some(K::Date(_) | K::PrecisionTimestamp(_))
        ) {
        "INTERVAL '0 day'"
    } else {
        "0"
    };
    let edge = |bound: &FrameEndpoint, side: &str| match bound {
        Current => "CURRENT ROW".into(),
        Unbounded => format!("UNBOUNDED {side}"),
        Offset(v, p) => format!("{v} {}", if *p { "PRECEDING" } else { "FOLLOWING" }),
    };
    let mut l = edge(&lower, "PRECEDING");
    let mut u = edge(&upper, "FOLLOWING");
    match (lower, upper) {
        (Offset(v, false), Offset(_, true)) => l = format!("-({v}) PRECEDING"),
        (Offset(_, false), Current) => u = format!("{zero} FOLLOWING"),
        (Current, Offset(_, true)) => l = format!("{zero} PRECEDING"),
        _ => {}
    }
    clauses.push(format!("{mode} BETWEEN {l} AND {u}"));
    Ok(format!(" OVER ({})", clauses.join(" ")))
}
