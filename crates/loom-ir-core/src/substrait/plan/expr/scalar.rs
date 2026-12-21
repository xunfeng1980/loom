//! Supported overloads from substrait-io/substrait v0.110.0, extensions/
//! functions_*.yaml. Signatures identify the declaration, not the actual
//! argument types: any1 is spelled "any", and variadics appear exactly once.
use super::*;
use function_argument::ArgType;

fn integer(s: &str) -> bool {
    matches!(s, "i8" | "i16" | "i32" | "i64")
}
fn float(s: &str) -> bool {
    matches!(s, "fp32" | "fp64")
}
fn text(s: &str) -> bool {
    matches!(s, "str" | "vchar" | "fchar")
}

pub(super) fn supports(group: &str, name: &str, sig: &str) -> bool {
    let pair =
        |valid: fn(&str) -> bool| sig.split_once('_').is_some_and(|(x, y)| x == y && valid(x));
    match (group, name) {
        ("arithmetic", "add" | "subtract" | "multiply" | "divide") => pair(integer) || pair(float),
        ("arithmetic", "modulus" | "bitwise_and" | "bitwise_or" | "bitwise_xor") => pair(integer),
        ("arithmetic", "bitwise_not") => integer(sig),
        ("arithmetic", "negate" | "abs" | "sign") => integer(sig) || float(sig),
        ("arithmetic", "sqrt" | "exp") => sig == "i64" || float(sig),
        (
            "arithmetic",
            "cos" | "sin" | "tan" | "acos" | "asin" | "atan" | "degrees" | "radians",
        ) => float(sig),
        ("arithmetic", "power" | "atan2") => pair(float),
        ("arithmetic_decimal", "add" | "subtract" | "multiply") => sig == "dec_dec",
        (NUMERIC_URN, "multiply") => sig == "dec_dec",
        ("arithmetic_decimal", "abs" | "negate" | "sqrt") => sig == "dec",
        ("logarithmic", "ln" | "log10" | "log2") => float(sig) || matches!(sig, "i64" | "dec"),
        ("rounding", "floor" | "ceil") => float(sig),
        ("rounding", "round") => sig
            .strip_suffix("_i32")
            .is_some_and(|x| integer(x) || float(x)),
        ("boolean", "and" | "or" | "not") => sig == "bool",
        ("boolean", "xor" | "and_not") => sig == "bool_bool",
        (
            "comparison",
            "lt"
            | "lte"
            | "gt"
            | "gte"
            | "equal"
            | "not_equal"
            | "is_distinct_from"
            | "is_not_distinct_from"
            | "nullif",
        ) => sig == "any_any",
        ("comparison", "between") => sig == "any_any_any",
        (
            "comparison",
            "coalesce" | "least" | "greatest" | "least_skip_null" | "greatest_skip_null"
            | "is_null" | "is_not_null",
        ) => sig == "any",
        ("comparison", "is_true" | "is_not_true" | "is_false" | "is_not_false") => sig == "bool",
        ("comparison", "is_finite" | "is_infinite" | "is_nan") => float(sig),
        (
            "string",
            "char_length" | "bit_length" | "octet_length" | "lower" | "upper" | "reverse",
        ) => text(sig),
        ("string", "starts_with" | "ends_with" | "contains") => {
            sig.split_once('_').is_some_and(|(x, y)| text(x) && text(y))
        }
        ("string", "strpos") => pair(text),
        ("string", "trim" | "ltrim" | "rtrim" | "like" | "string_split") => {
            matches!(sig, "str_str" | "vchar_vchar")
        }
        ("string", "substring") => sig
            .split_once('_')
            .is_some_and(|(x, y)| text(x) && matches!(y, "i32" | "i32_i32")),
        ("string", "left" | "right") => matches!(sig, "str_i32" | "vchar_i32"),
        ("string", "concat") => sig == "str",
        ("string", "replace") => sig == "str_str_str",
        ("list", "cardinality") => sig == "list",
        ("list", "transform" | "filter" | "any_match" | "all_match") => sig == "list_func",
        ("datetime", "lt" | "lte" | "gt" | "gte") => {
            pair(|s| matches!(s, "pts" | "ptstz" | "date" | "iday" | "iyear"))
        }
        ("datetime", "extract") => matches!(
            sig,
            "req_date" | "req_pts" | "req_pt" | "req_req_date" | "req_req_pts"
        ),
        ("datetime", "add" | "subtract") => {
            matches!(sig, "date_iyear" | "pts_iyear" | "pts_iday" | "date_iday")
        }
        ("datetime", "add_intervals") => matches!(sig, "iyear_iyear" | "iday_iday"),
        _ => false,
    }
}

fn preferences(name: &str, first: &str) -> &'static [(&'static str, &'static str)] {
    match name {
        "add" | "subtract" | "multiply" | "divide" if float(first) => {
            &[("rounding", "TIE_TO_EVEN")]
        }
        "add" | "subtract" | "multiply" if integer(first) || first == "dec" => {
            &[("overflow", "ERROR")]
        }
        "abs" | "negate" if integer(first) => &[("overflow", "ERROR")],
        "divide" if integer(first) => &[
            ("overflow", "ERROR"),
            ("on_division_by_zero", "ERROR"),
            ("on_domain_error", "ERROR"),
        ],
        "modulus" => &[
            ("overflow", "ERROR"),
            ("on_domain_error", "ERROR"),
            ("division_type", "TRUNCATE"),
        ],
        "round" => &[("rounding", "TIE_AWAY_FROM_ZERO")],
        "substring" => &[("negative_start", "WRAP_FROM_END")],
        "like" | "starts_with" | "ends_with" | "contains" | "strpos" | "replace" => {
            &[("case_sensitivity", "CASE_SENSITIVE")]
        }
        "upper" | "lower" => &[("char_set", "UTF8")],
        "concat" => &[("null_handling", "ACCEPT_NULLS")],
        _ => &[],
    }
}

fn options(name: &str, first: &str, options: &[FunctionOption]) -> Result<()> {
    let supported = preferences(name, first);
    let mut seen = HashSet::new();
    for o in options {
        let key = o.name.to_ascii_lowercase();
        let (_, behavior) = supported
            .iter()
            .find(|(k, _)| *k == key)
            .ok_or("unsupported function option")?;
        let valid: &[&str] = match key.as_str() {
            "overflow" => &["SILENT", "SATURATE", "ERROR"],
            "on_division_by_zero" | "on_domain_error" => &["NULL", "ERROR"],
            "rounding" if name == "round" => &[
                "TIE_TO_EVEN",
                "TIE_AWAY_FROM_ZERO",
                "TRUNCATE",
                "CEILING",
                "FLOOR",
                "AWAY_FROM_ZERO",
                "TIE_DOWN",
                "TIE_UP",
                "TIE_TOWARDS_ZERO",
                "TIE_TO_ODD",
            ],
            "rounding" => &[
                "TIE_TO_EVEN",
                "TIE_AWAY_FROM_ZERO",
                "TRUNCATE",
                "CEILING",
                "FLOOR",
            ],
            "division_type" => &["TRUNCATE", "FLOOR"],
            "negative_start" => &["WRAP_FROM_END", "LEFT_OF_BEGINNING", "ERROR"],
            "case_sensitivity" => &[
                "CASE_SENSITIVE",
                "CASE_INSENSITIVE",
                "CASE_INSENSITIVE_ASCII",
            ],
            "char_set" => &["UTF8", "ASCII_ONLY"],
            "null_handling" => &["IGNORE_NULLS", "ACCEPT_NULLS"],
            _ => return Err("invalid function option".into()),
        };
        if !seen.insert(key) {
            return Err("duplicate function option".into());
        }
        if o.preference.is_empty()
            || o.preference
                .iter()
                .any(|v| !valid.iter().any(|x| x.eq_ignore_ascii_case(v)))
        {
            return Err("missing or invalid option preference".into());
        }
        if !o
            .preference
            .iter()
            .any(|v| v.eq_ignore_ascii_case(behavior))
        {
            return Err("unsupported function option preference".into());
        }
    }
    Ok(())
}

impl Functions {
    pub(super) fn scalar(&self, f: &expression::ScalarFunction, cols: &[Expr]) -> Result<Expr> {
        let (group, name, sig) = self.anchor(f.function_reference)?;
        if !supports(group, name, sig) {
            return Err("function is not scalar".into());
        }
        if group == "list" && sig == "list_func" {
            return self.list_function(name, f, cols);
        }
        let signature = sig.split('_').collect::<Vec<_>>();
        let arity = f.arguments.len();
        let valid = match name {
            "and" | "or" => true,
            "concat" => arity >= 1,
            "coalesce" | "least" | "greatest" | "least_skip_null" | "greatest_skip_null" => {
                arity >= 2
            }
            _ => arity == signature.len(),
        };
        if !valid {
            return Err(format!("wrong arity {arity} for {name}:{sig}"));
        }
        let mut args = Vec::<Expr>::new();
        let mut enums = Vec::new();
        let mut optional = false;
        for (i, arg) in f.arguments.iter().enumerate() {
            let expected = signature[i.min(signature.len() - 1)];
            match (expected, arg.arg_type.as_ref()) {
                ("req", Some(ArgType::Enum(v))) => enums.push(v.to_ascii_uppercase()),
                (_, Some(ArgType::Value(e))) => {
                    let v = self
                        .expr(e, cols)
                        .map_err(|why| format!("argument[{i}]: {why}"))?;
                    if expected == "any" {
                        if let Some(first) = args.first() {
                            if !same_type(&first.ty, &v.ty)? {
                                return Err(format!("argument[{i}] does not match any1"));
                            }
                        }
                    } else if expected != short(&v.ty)? {
                        return Err(format!("argument[{i}] expected {expected}"));
                    }
                    optional |= nullable(&v.ty)?;
                    args.push(v);
                }
                _ => return Err(format!("invalid argument[{i}] kind")),
            }
        }
        if name == "substring"
            && arity == 2
            && f.options.iter().any(|o| {
                o.name.eq_ignore_ascii_case("negative_start")
                    && o.preference.iter().any(|v| v.eq_ignore_ascii_case("ERROR"))
            })
        {
            return Err("invalid negative_start preference for two-argument substring".into());
        }
        options(name, signature[0], &f.options)?;
        let result = result_type(group, name, &args, optional)?;
        let declared =
            self.resolve_type(f.output_type.as_ref().ok_or("missing scalar output_type")?)?;
        if result != declared {
            return Err(format!(
                "output_type mismatch for {name}:{sig}, expected {} ({})",
                short(&result)?,
                if nullable(&result)? {
                    "nullable"
                } else {
                    "required"
                }
            ));
        }
        if name == "extract" {
            validate_extract(short(&args[0].ty)?, &enums)?;
        }
        self.cast_result(Step::Call(group, name, &args, &enums, &declared), &declared)
    }
}

fn result_type(group: &str, name: &str, args: &[Expr], optional: bool) -> Result<Type> {
    if group == "boolean" {
        return Ok(bool_type(optional));
    }
    let first = &args.first().ok_or("missing argument")?.ty;
    match name {
        "lt" | "lte" | "gt" | "gte" | "equal" | "not_equal" | "between" | "is_nan"
        | "is_finite" | "is_infinite" | "like" | "starts_with" | "ends_with" | "contains" => {
            if group == "datetime" && !same_type(first, &args[1].ty)? {
                return Err("temporal precision mismatch".into());
            }
            Ok(bool_type(optional))
        }
        "is_null"
        | "is_not_null"
        | "is_true"
        | "is_false"
        | "is_not_true"
        | "is_not_false"
        | "is_distinct_from"
        | "is_not_distinct_from" => Ok(bool_type(false)),
        "round" | "nullif" => make_nullable(first),
        "cardinality" | "char_length" | "bit_length" | "octet_length" | "strpos" | "extract" => {
            Ok(i64_type(optional))
        }
        "ln" | "log10" | "log2" | "sqrt" | "exp" if !float(short(first)?) => {
            Ok(typed(K::Fp64(ty::Fp64 {
                nullability: nullability(optional),
                ..Default::default()
            })))
        }
        "substring" if short(first)? == "fchar" => Ok(typed(K::String(ty::String {
            nullability: nullability(optional),
            ..Default::default()
        }))),
        "string_split" => Ok(typed(K::List(Box::new(ty::List {
            r#type: Some(Box::new(with_nullability(first, false)?)),
            nullability: nullability(optional),
            ..Default::default()
        })))),
        "add" | "subtract" | "multiply" if matches!(group, "arithmetic_decimal" | NUMERIC_URN) => {
            let (K::Decimal(x), K::Decimal(y)) = (kind(first)?, kind(&args[1].ty)?) else {
                return Err("expected decimals".into());
            };
            let (p, s) = if name == "multiply" {
                (x.precision + y.precision + 1, x.scale + y.scale)
            } else {
                let scale = x.scale.max(y.scale);
                (
                    scale + (x.precision - x.scale).max(y.precision - y.scale) + 1,
                    scale,
                )
            };
            // Standard scale borrowing leaves up to six fractional digits
            // intact. A wider exact product needs the explicit Loom overload.
            let borrow = p > 38 && s > 6;
            if s > 38 || borrow != (group == NUMERIC_URN) {
                return Err("unsupported widened decimal intermediate".into());
            }
            let scale = s;
            Ok(typed(K::Decimal(ty::Decimal {
                precision: p.min(38),
                scale,
                nullability: nullability(optional),
                ..Default::default()
            })))
        }
        "add" | "subtract" | "add_intervals" if group == "datetime" => {
            if let K::IntervalDay(d) = kind(&args[1].ty)? {
                let p = d.precision.ok_or("missing interval precision")?;
                match kind(first)? {
                    K::Date(_) => {
                        return Ok(typed(K::PrecisionTimestamp(ty::PrecisionTimestamp {
                            precision: p,
                            nullability: nullability(optional),
                            ..Default::default()
                        })))
                    }
                    K::PrecisionTimestamp(t) if t.precision == p => {}
                    K::IntervalDay(a) if a.precision == Some(p) => {}
                    _ => return Err("temporal precision mismatch".into()),
                }
            }
            with_nullability(first, optional)
        }
        _ => with_nullability(first, optional),
    }
}

fn validate_extract(input: &str, enums: &[String]) -> Result<()> {
    let field = enums.first().ok_or("missing extract field")?.as_str();
    let indexed = match field {
        "YEAR" | "ISO_YEAR" | "UNIX_TIME" if input != "pt" => false,
        "HOUR" | "MINUTE" | "SECOND" | "MILLISECOND" | "MICROSECOND" | "SUBSECOND"
            if input != "date" =>
        {
            false
        }
        "QUARTER" | "MONTH" | "DAY" | "DAY_OF_YEAR" | "MONDAY_DAY_OF_WEEK" | "ISO_WEEK" => true,
        _ => return Err("unsupported extract component".into()),
    };
    match (indexed, enums.get(1).map(String::as_str)) {
        (false, None) | (true, Some("ONE" | "ZERO")) => Ok(()),
        _ => Err("invalid extract indexing enum".into()),
    }
}
