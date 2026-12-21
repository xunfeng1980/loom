//! DuckDB lowering for checked operations. No fragments are persisted in plans.
use super::{quote, Result};
use loom_ir_core::substrait::plan::{Aggregate, Expr, FrameEndpoint, OffsetCheck, Step};
use substrait_prost::{expression, r#type::Kind as K, sort_field::SortDirection, Type};
mod analytic;
mod scalar;
mod types;
mod values;
use types::sql_type;

fn kind(t: &Type) -> Result<&K> {
    t.kind.as_ref().ok_or_else(|| "missing type".into())
}
fn short(t: &Type) -> Result<&'static str> {
    Ok(match kind(t)? {
        K::I8(_) => "i8",
        K::I16(_) => "i16",
        K::I32(_) => "i32",
        K::I64(_) => "i64",
        K::Fp32(_) => "fp32",
        K::Fp64(_) => "fp64",
        K::PrecisionTime(_) => "pt",
        K::Date(_) => "date",
        _ => "other",
    })
}
fn join(expressions: &[Expr], sep: &str) -> String {
    expressions
        .iter()
        .map(|e| e.fragment.as_str())
        .collect::<Vec<_>>()
        .join(sep)
}
pub(super) fn render(step: Step<'_>) -> Result<String> {
    use substrait_prost::{
        comparison_join_key::SimpleComparisonType as C,
        expression::subquery::set_comparison::{ComparisonOp as Op, ReductionOp},
        join_rel::JoinType as J,
        set_rel::SetOp,
    };
    use Step::*;
    Ok(match step {
        Column(a, i) => format!("{a}.c{i}"),
        Project(cols, rest) => {
            let projection = if cols.is_empty() {
                "1 AS __empty".into()
            } else {
                cols.iter()
                    .enumerate()
                    .map(|(i, e)| format!("{} AS c{i}", e.fragment))
                    .collect::<Vec<_>>()
                    .join(", ")
            };
            format!("SELECT {projection} {rest}")
        }
        From(q, a) => format!("FROM ({q}) {a}"),
        Source(q, a) => format!("FROM {q} AS {a}"),
        Cross(q, a, r, b) => format!("FROM ({q}) {a} CROSS JOIN ({r}) {b}"),
        Filter(q, a, p) => format!("SELECT * FROM ({q}) {a} WHERE {p}"),
        Row(fields) => {
            if fields.is_empty() {
                "(1)".into()
            } else {
                format!("({})", fields.join(","))
            }
        }
        Rows([], types) => {
            let cols = types
                .iter()
                .map(|t| {
                    Ok(Expr {
                        fragment: render(Null(t))?,
                        ty: t.clone(),
                    })
                })
                .collect::<Result<Vec<_>>>()?;
            render(Project(&cols, "WHERE FALSE"))?
        }
        Rows(rows, types) => {
            let names = (0..types.len().max(1))
                .map(|i| format!("c{i}"))
                .collect::<Vec<_>>()
                .join(",");
            format!("SELECT * FROM (VALUES {}) AS v({names})", rows.join(","))
        }
        Series(args, ty) => format!(
            "SELECT CAST(v AS {}) AS c0 FROM system.main.generate_series({}) AS g(v)",
            sql_type(ty)?,
            args.join(",")
        ),
        Set(parts, op) => {
            let term = match op {
                SetOp::UnionAll => "UNION ALL",
                SetOp::UnionDistinct => "UNION",
                SetOp::IntersectionMultiset => "INTERSECT",
                SetOp::IntersectionMultisetAll => "INTERSECT ALL",
                SetOp::MinusPrimary => "EXCEPT",
                SetOp::MinusPrimaryAll => "EXCEPT ALL",
                _ => return Err("unsupported set operation".into()),
            };
            format!("({})", parts.join(&format!(") {term} (")))
        }
        Null(t) => format!("NULL::{}", sql_type(t)?),
        Ordinal(n, wide) => format!("{n}::{}", if wide { "BIGINT" } else { "INTEGER" }),
        Group(a, keys) => {
            let by = if keys.is_empty() {
                "()".into()
            } else {
                keys.join(", ")
            };
            format!("FROM __loom_group_{a} {a} GROUP BY {by}")
        }
        Expand(a) => format!("FROM __loom_expand_{a} {a}"),
        Bind(a, q, result, expand) => format!(
            "WITH __loom_{}_{a} AS ({q}) {result}",
            if expand { "expand" } else { "group" }
        ),
        ScalarQuery(q) => format!("({q})"),
        Exists(q) => format!("EXISTS ({q})"),
        Unique(q, n) => {
            let fields = (0..n)
                .map(|i| format!("c{i} IS NOT NULL"))
                .collect::<Vec<_>>()
                .join(" AND ");
            format!(
                "NOT EXISTS (SELECT * FROM ({q}) u WHERE {fields} GROUP BY ALL HAVING count(*)>1)"
            )
        }
        InQuery(fields, q) => format!("(({}) IN ({q}))", fields.join(",")),
        CompareSet(lhs, q, op, reduce) => {
            let op = match op {
                Op::Eq => "=",
                Op::Ne => "<>",
                Op::Lt => "<",
                Op::Gt => ">",
                Op::Le => "<=",
                Op::Ge => ">=",
                _ => return Err("unsupported comparison".into()),
            };
            let reduce = match reduce {
                ReductionOp::Any => "ANY",
                ReductionOp::All => "ALL",
                _ => return Err("unsupported reduction".into()),
            };
            format!("({lhs} {op} {reduce} ({q}))")
        }
        Always => "TRUE".into(),
        Conditions(terms) => format!("({})", terms.join(") AND (")),
        Aliased(q, a) => format!("({q}) {a}"),
        Semi(a, b, on, anti) => format!(
            "FROM {a} WHERE {}EXISTS (SELECT 1 FROM {b} WHERE {on})",
            if anti { "NOT " } else { "" }
        ),
        Mark(b, on) => format!("(TRUE = ANY (SELECT ({on}) FROM {b}))"),
        MarkSource(a) => format!("FROM {a}"),
        Single(a, b, on, alias, cols) => {
            let singles = cols
                .iter()
                .enumerate()
                .map(|(i, e)| format!("first({}) AS c{i}", e.fragment))
                .collect::<Vec<_>>()
                .join(",");
            format!("FROM {a} CROSS JOIN LATERAL (SELECT {singles}, count(*) AS n FROM {b} WHERE {on}) {alias} WHERE CASE WHEN {alias}.n>1 THEN error('single join matched multiple rows') ELSE TRUE END")
        }
        Join(a, b, on, kind, lateral) => {
            let op = match kind {
                J::Left => "LEFT",
                J::Right => "RIGHT",
                J::Outer => "FULL OUTER",
                J::Inner => "INNER",
                _ => return Err("unsupported join".into()),
            };
            let lateral = if lateral { "LATERAL " } else { "" };
            format!("FROM {a} {op} JOIN {lateral}{b} ON {on}")
        }
        JoinKey(a, b, op) => match op {
            C::Eq => format!("({a} = {b})"),
            C::IsNotDistinctFrom => format!("({a} IS NOT DISTINCT FROM {b})"),
            C::MightEqual => format!("(({a} = {b}) IS NOT FALSE)"),
            _ => return Err("invalid key comparison".into()),
        },
        Type(t) => sql_type(t)?,
        Value(v) => values::value(v)?,
        Tuple(fields) => format!("row({})", join(fields, ", ")),
        List(fields) => format!("[{}]", join(fields, ", ")),
        Map(keys, values) => format!(
            "map_from_entries(list_sort(map_entries(map([{}],[{}]))))",
            join(keys, ", "),
            join(values, ", ")
        ),
        Convert(value, ty, tolerant, changed) => {
            if changed
                && (matches!(kind(ty)?,K::PrecisionTime(t) if t.precision < 6)
                    || matches!(kind(ty)?,K::PrecisionTimestampTz(t) if t.precision<6))
            {
                return Err("unsupported precision-reducing time cast".into());
            }
            render(Cast(&value.fragment, ty, tolerant))?
        }
        Cast(value, ty, tolerant) => format!(
            "{}CAST({value} AS {})",
            if tolerant { "TRY_" } else { "" },
            sql_type(ty)?
        ),
        // DuckDB may choose an 18-digit intermediate even if the sum needs 19.
        Call("arithmetic_decimal", name @ ("add" | "subtract"), args, enums, ty) => {
            let mut args = args.to_vec();
            for arg in &mut args {
                arg.fragment = render(Cast(&arg.fragment, ty, false))?;
            }
            scalar::lower(name, &args, enums)?
        }
        Call(_, name, args, enums, _) => scalar::lower(name, args, enums)?,
        Field(value, n) => format!("struct_extract_at({value}, {})", n + 1),
        Index(value, i) => format!(
            "list_extract({value}, {})",
            i64::from(i) + i64::from(i >= 0)
        ),
        Lookup(value, key) => format!("map_extract_value({value}, {key})"),
        Case(input, cases, fallback) => {
            let mut fragment = format!("CASE {}", input.map(|e| e.fragment).unwrap_or_default());
            for (test, result) in cases {
                fragment.push_str(&format!(" WHEN {} THEN {}", test.fragment, result.fragment));
            }
            format!("({fragment} ELSE {} END)", fallback.fragment)
        }
        Member(_, []) | TupleMember(_, []) => "FALSE".into(),
        Member(value, options) => format!("({} IN ({}))", value.fragment, join(options, ", ")),
        TupleMember(row, options) => {
            // ROW equality treats two nulls as equal. Use three-valued comparisons instead.
            let terms = options
                .iter()
                .map(|values| {
                    let items = row
                        .iter()
                        .zip(values)
                        .map(|(a, b)| format!("({} = {})", a.fragment, b.fragment))
                        .collect::<Vec<_>>();
                    format!("({})", items.join(" AND "))
                })
                .collect::<Vec<_>>();
            format!("({})", terms.join(" OR "))
        }
        Context(t) => match kind(t)? {
            K::Date(_) => "CURRENT_DATE",
            K::PrecisionTimestampTz(t) if t.precision == 6 => "CURRENT_TIMESTAMP",
            K::String(_) => "current_setting('TimeZone')",
            _ => return Err("unsupported context".into()),
        }
        .into(),
        LambdaSymbol(i) => format!("__loom_lambda_{i}"),
        Invoke(args, symbol, body) => format!(
            "list_extract(list_transform([row({})], lambda {symbol}: {body}), 1)",
            join(args, ", ")
        ),
        ListCall(name, input, symbol, body) => {
            let args = format!("{input}, lambda {symbol}: {body}");
            match name {
                "transform" => format!("list_transform({args})"),
                "filter" => format!("list_filter({args})"),
                "any_match" | "all_match" => {
                    let (op, identity) = if name == "any_match" {
                        ("OR", "FALSE")
                    } else {
                        ("AND", "TRUE")
                    };
                    format!("list_reduce(list_transform({args}), lambda a,b: a {op} b, {identity})")
                }
                _ => return Err("unsupported list operation".into()),
            }
        }
        Aggregate(a) => analytic::aggregate(&a)?,
        Order(keys) => analytic::order(keys, false),
        Offset(value, check) => analytic::offset(value, check),
        Frame {
            partitions,
            keys,
            range,
            lower,
            upper,
        } => analytic::frame(partitions, keys, range, lower, upper)?,
    })
}

#[cfg(test)]
mod tests;
