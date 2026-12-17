//! DuckDB computes AVG(DECIMAL) from the unscaled integer sum divided
//! once by count * 10^scale. Casting a decimal SUM to double before
//! dividing by count rounds twice. Only use the binary64 finalizer when
//! the binder has confirmed the same evaluation precision on this host.

use super::{arg, cast, col, function, lit, measure, Decimal, Field, Kind, Result, L};
use substrait_prost::{aggregate_rel::Measure, Expression, Plan};

pub(super) fn lower(
    plan: &mut Plan,
    input: (Expression, Field),
    distinct: bool,
    index: usize,
    measures: &mut Vec<Measure>,
) -> Result<Expression> {
    let (node, field) = input;
    let Kind::Decimal(d) = field.kind else {
        return Err(c"expected decimal AVG input");
    };
    // At most 18 digits per value keeps the sum within DECIMAL(38,0)
    // for any u64 row count. Widen first to avoid DuckDB's 18-digit
    // multiply cap. The product needs 19 + (scale + 1) + 1 digits.
    if !(5..=18).contains(&d.precision) || d.scale > 17 {
        return Err(c"unsupported decimal AVG precision");
    }
    let decimal = |precision, scale| Field {
        kind: Kind::Decimal(Decimal { precision, scale }),
        nullable: field.nullable,
    };
    let factor = 10_i64.pow(d.scale as u32);
    let multiplier = Decimal {
        precision: d.scale + 1,
        scale: 0,
    };
    let scale = multiplier
        .literal(&factor.to_string())
        .ok_or(c"invalid AVG multiplier")?;
    let unscaled = function(
        plan,
        "arithmetic_decimal",
        "multiply:dec_dec",
        vec![
            arg(cast(node.clone(), decimal(19, d.scale), false)),
            arg(lit(L::Decimal(scale))),
        ],
        decimal(21 + d.scale, d.scale),
    );
    let units = cast(unscaled, decimal(d.precision, 0), false);
    measures.push(measure(
        plan,
        "arithmetic_decimal",
        "sum:dec",
        Some(units),
        Field {
            nullable: true,
            ..decimal(38, 0)
        },
        distinct,
    ));
    measures.push(measure(
        plan,
        "aggregate_generic",
        "count:any",
        Some(node),
        Field {
            kind: Kind::I64,
            nullable: false,
        },
        distinct,
    ));

    let fp = |nullable| Field {
        kind: Kind::F64,
        nullable,
    };
    let denominator = function(
        plan,
        "arithmetic",
        "multiply:fp64_fp64",
        vec![
            arg(cast(col(index + 1), fp(false), false)),
            arg(lit(L::Fp64(factor as f64))),
        ],
        fp(false),
    );
    // SUM stays NULL for an empty group or a group of only NULLs.
    Ok(function(
        plan,
        "arithmetic",
        "divide:fp64_fp64",
        vec![arg(cast(col(index), fp(true), false)), arg(denominator)],
        fp(true),
    ))
}
