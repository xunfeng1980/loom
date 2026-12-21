//! Substrait 0.110.0 aggregates and windows share a binding contract. Keep
//! both wire encodings of windows on the same validation and rendering path.
use super::*;
use aggregate_function::AggregationInvocation;
use consistent_partition_window_rel::WindowRelFunction;
use expression::{
    literal::LiteralType as L,
    window_function::{bound, Bound, BoundsType},
    RexType,
};
use function_argument::ArgType;
use sort_field::{SortDirection, SortKind};

// Signature tokens omit outer nullability, and every anyN is spelled "any".
// See extensions/functions_*.yaml in the pinned Substrait release.
pub(super) fn supports(group: &str, name: &str, sig: &str) -> bool {
    match (group, name) {
        ("aggregate_generic" | "aggregate_decimal_output", "count") => matches!(sig, "" | "any"),
        ("aggregate_approx" | "aggregate_decimal_output", "approx_count_distinct")
        | ("aggregate_generic", "any_value") => sig == "any",
        ("arithmetic", "sum" | "sum0" | "avg" | "min" | "max" | "mode") => {
            matches!(sig, "i8" | "i16" | "i32" | "i64" | "fp32" | "fp64")
        }
        ("arithmetic", "std_dev" | "variance") => matches!(sig, "req_fp32" | "req_fp64"),
        ("arithmetic", "corr") => matches!(sig, "fp32_fp32" | "fp64_fp64"),
        ("arithmetic_decimal", "sum" | "sum0" | "min" | "max") => sig == "dec",
        (NUMERIC_URN, "sum") => matches!(sig, "i32" | "i64"),
        (NUMERIC_URN, "avg") => sig == "dec",
        ("datetime", "min" | "max") => {
            matches!(sig, "date" | "pts" | "ptstz" | "pt" | "iyear" | "iday")
        }
        ("boolean", "bool_and" | "bool_or") => sig == "bool",
        ("string", "string_agg") => sig == "str_str",
        ("arithmetic", _) => window_signature(name, sig),
        _ => false,
    }
}

fn window_signature(name: &str, sig: &str) -> bool {
    match name {
        "row_number" | "rank" | "dense_rank" | "percent_rank" | "cume_dist" => sig.is_empty(),
        "ntile" => matches!(sig, "i32" | "i64"),
        "first_value" | "last_value" => sig == "any",
        "nth_value" => sig == "any_i32",
        "lead" | "lag" => matches!(sig, "any" | "any_i32" | "any_i32_any"),
        _ => false,
    }
}

struct Call<'a> {
    id: u32,
    phase: i32,
    invocation: i32,
    arguments: &'a [FunctionArgument],
    options: &'a [FunctionOption],
    output: Option<&'a Type>,
}

impl Call<'_> {
    fn modifiers(&self, name: &str, sig: &str, window: bool) -> Result<(bool, bool)> {
        let window_only = window_signature(name, sig);
        if window_only && !window {
            return Err("window function cannot be used as an aggregate".into());
        }
        let distinct = match AggregationInvocation::try_from(self.invocation) {
            Ok(AggregationInvocation::All | AggregationInvocation::Unspecified) => false,
            Ok(AggregationInvocation::Distinct) => true,
            _ => return Err("invalid aggregation invocation".into()),
        };
        // The zero enum value means INTERMEDIATE_TO_RESULT. Only merge
        // aggregates whose intermediate state is exactly their scalar result.
        use AggregationPhase as Phase;
        let phase = Phase::try_from(self.phase).map_err(|_| "invalid aggregation phase")?;
        let merge = !matches!(phase, Phase::InitialToResult | Phase::InitialToIntermediate);
        if phase != Phase::InitialToResult
            && (distinct || !matches!(name, "min" | "max" | "sum" | "sum0" | "count" | "any_value"))
        {
            return Err(format!("unsupported partial aggregation phase for {name}"));
        }
        if distinct && (window_only || sig.is_empty()) {
            return Err(format!("unsupported DISTINCT for {name}"));
        }

        Ok((merge, distinct))
    }
    fn option(&self, name: &str, sig: &str) -> Result<Option<&str>> {
        if let Some((opt, rest)) = self.options.split_first() {
            if !rest.is_empty() {
                return Err("duplicate or unsupported aggregate option".into());
            }
            let (key, values, supported): (&str, &[&str], &[&str]) = match name {
                "count" | "sum" | "sum0" | "avg" if !sig.starts_with("fp") => {
                    ("overflow", &["SILENT", "SATURATE", "ERROR"], &["ERROR"])
                }
                "any_value" => ("ignore_nulls", &["TRUE", "FALSE"], &["TRUE", "FALSE"]),
                "nth_value" => ("on_domain_error", &["NAN", "ERROR"], &["ERROR"]),
                _ => return Err(format!("unsupported option for {name}")),
            };
            if !opt.name.eq_ignore_ascii_case(key)
                || opt
                    .preference
                    .iter()
                    .any(|p| !values.iter().any(|v| p.eq_ignore_ascii_case(v)))
            {
                return Err(format!("invalid option or preference for {name}"));
            }
            let choice = opt
                .preference
                .iter()
                .find(|p| supported.iter().any(|v| p.eq_ignore_ascii_case(v)))
                .ok_or("missing or unsupported option preference")?;
            Ok(Some(choice))
        } else {
            Ok(None)
        }
    }
}

struct Frame<'a> {
    mode: i32,
    lower: Option<&'a Bound>,
    upper: Option<&'a Bound>,
    partition: &'a [Expression],
}

impl Functions {
    pub(in super::super) fn agg(
        &self,
        a: &AggregateFunction,
        cols: &[Expr],
        filter: Option<&Expression>,
    ) -> Result<Expr> {
        let call = Call {
            id: a.function_reference,
            phase: a.phase,
            invocation: a.invocation,
            arguments: &a.arguments,
            options: &a.options,
            output: a.output_type.as_ref(),
        };
        self.bounded(|| self.analytic(call, cols, &a.sorts, filter, None))
    }

    pub(in super::super) fn window(
        &self,
        w: &WindowRelFunction,
        cols: &[Expr],
        partition: &[Expression],
        sorts: &[SortField],
    ) -> Result<Expr> {
        let call = Call {
            id: w.function_reference,
            phase: w.phase,
            invocation: w.invocation,
            arguments: &w.arguments,
            options: &w.options,
            output: w.output_type.as_ref(),
        };
        let frame = Frame {
            mode: w.bounds_type,
            lower: w.lower_bound.as_ref(),
            upper: w.upper_bound.as_ref(),
            partition,
        };
        self.bounded(|| self.analytic(call, cols, sorts, None, Some(frame)))
    }

    pub(super) fn window_expr(
        &self,
        w: &expression::WindowFunction,
        cols: &[Expr],
    ) -> Result<Expr> {
        let call = Call {
            id: w.function_reference,
            phase: w.phase,
            invocation: w.invocation,
            arguments: &w.arguments,
            options: &w.options,
            output: w.output_type.as_ref(),
        };
        let frame = Frame {
            mode: w.bounds_type,
            lower: w.lower_bound.as_deref(),
            upper: w.upper_bound.as_deref(),
            partition: &w.partitions,
        };
        self.analytic(call, cols, &w.sorts, None, Some(frame))
    }

    fn analytic(
        &self,
        call: Call,
        cols: &[Expr],
        sorts: &[SortField],
        filter: Option<&Expression>,
        frame: Option<Frame>,
    ) -> Result<Expr> {
        let (group, name, sig) = self.anchor(call.id)?;
        if !supports(group, name, sig) {
            return Err("expected aggregate or window function".into());
        }
        let (merge, distinct) = call.modifiers(name, sig, frame.is_some())?;
        if group == NUMERIC_URN
            && (call.phase != AggregationPhase::InitialToResult as i32 || frame.is_some())
        {
            return Err("numeric extension requires a complete aggregate".into());
        }
        let mut distribution = None;
        let integer_average = name == "avg" && sig.starts_with('i');
        let expected = if merge {
            1
        } else {
            sig.split_terminator('_').count()
        };
        if call.arguments.len() != expected {
            return Err(format!("{name} expects {expected} arguments"));
        }
        let mut args = Vec::new();
        for (i, (a, token)) in call.arguments.iter().zip(sig.split('_')).enumerate() {
            if token == "req" {
                let Some(ArgType::Enum(value)) = &a.arg_type else {
                    return Err("expected distribution enum".into());
                };
                if !matches!(value.to_ascii_uppercase().as_str(), "SAMPLE" | "POPULATION") {
                    return Err("invalid distribution enum".into());
                }
                distribution = Some(value.as_str());
                continue;
            }
            let Some(ArgType::Value(value)) = &a.arg_type else {
                return Err(format!("arguments[{i}] must be a value"));
            };
            let e = self
                .expr(value, cols)
                .map_err(|e| format!("arguments[{i}]: {e}"))?;
            if token != "any"
                && !(merge && matches!(name, "sum" | "sum0" | "count"))
                && short(&e.ty)? != token
            {
                return Err(format!("arguments[{i}] must have type {token}"));
            }
            if name == "string_agg"
                && i == 1
                && !matches!(value.rex_type, Some(RexType::Literal(_)))
            {
                return Err("unsupported nonliteral string_agg separator".into());
            }
            args.push(e);
        }

        let ty = match (group, name) {
            (NUMERIC_URN, "sum") => typed(K::UserDefined(ty::UserDefined {
                type_reference: self.i128_anchor.ok_or("missing i128 type declaration")?,
                nullability: nullability(true),
                ..Default::default()
            })),
            (NUMERIC_URN, "avg") => {
                let K::Decimal(d) = kind(&args[0].ty)? else {
                    return Err("expected decimal AVG argument".into());
                };
                if !(5..=18).contains(&d.precision) || d.scale > 17 {
                    return Err("unsupported decimal AVG precision".into());
                }
                typed(K::Fp64(ty::Fp64 {
                    nullability: nullability(true),
                    ..Default::default()
                }))
            }
            _ => return_type(group, name, sig, &args)?,
        };
        if merge && args[0].ty != ty {
            return Err(format!("wrong intermediate type for {name}"));
        }
        if self.resolve_type(call.output.ok_or("missing output_type")?)? != ty {
            return Err(format!(
                "{name} output_type mismatch (including nullability)"
            ));
        }
        let keep_nulls = call
            .option(name, sig)?
            .is_some_and(|v| v.eq_ignore_ascii_case("FALSE"));
        if keep_nulls && frame.is_some() && distinct {
            return Err("unsupported DISTINCT with windowed first_value".into());
        }
        if name == "nth_value" {
            args[1].fragment = (self.emit)(Step::Offset(&args[1].fragment, OffsetCheck::Positive))?;
        }
        let mut order = vec![];
        let mut window = None;
        if let Some(frame) = frame {
            if matches!(name, "first_value" | "last_value")
                && (nullable(&args[0].ty)? || !frame.includes_current())
            {
                return Err("unsupported possibly null result of required value window".into());
            }
            window = Some(self.over(frame, cols, sorts)?);
        } else if !sorts.is_empty() {
            order = self.sort_keys(sorts, cols)?;
            if distinct
                && !sorts.iter().all(|s| {
                    call.arguments.iter().any(
                    |a| matches!(&a.arg_type,Some(ArgType::Value(v)) if Some(v)==s.expr.as_ref()),
                )
                })
            {
                return Err("unsupported DISTINCT order outside aggregate arguments".into());
            }
        }
        let filter = if let Some(filter) = filter {
            let f = self
                .expr(filter, cols)
                .map_err(|e| format!("filter: {e}"))?;
            if !matches!(kind(&f.ty)?, K::Bool(_)) {
                return Err("aggregate filter must be boolean".into());
            }
            Some(f.fragment)
        } else {
            None
        };
        self.cast_result(
            Step::Aggregate(Aggregate {
                name,
                distribution,
                args: &args,
                order: &order,
                distinct,
                merge,
                integer_average,
                keep_nulls,
                filter: filter.as_deref(),
                window: window.as_deref(),
            }),
            &ty,
        )
    }
}

fn return_type(group: &str, name: &str, sig: &str, args: &[Expr]) -> Result<Type> {
    let double = |opt| {
        typed(K::Fp64(ty::Fp64 {
            nullability: nullability(opt),
            ..Default::default()
        }))
    };
    let decimal = |scale, opt| {
        typed(K::Decimal(ty::Decimal {
            precision: 38,
            scale,
            nullability: nullability(opt),
            ..Default::default()
        }))
    };
    match name {
        "count" | "approx_count_distinct" if group == "aggregate_decimal_output" => {
            Ok(decimal(0, false))
        }
        "count" | "approx_count_distinct" => Ok(i64_type(false)),
        "row_number" | "rank" | "dense_rank" => Ok(i64_type(true)),
        "percent_rank" | "cume_dist" => Ok(double(true)),
        "sum" | "sum0" => {
            let opt = name == "sum";
            match sig {
                "fp32" | "fp64" => Ok(double(opt)),
                "dec" => {
                    let K::Decimal(d) = kind(&args[0].ty)? else {
                        return Err("expected decimal intermediate".into());
                    };
                    Ok(decimal(d.scale, opt))
                }
                _ => Ok(i64_type(opt)),
            }
        }
        "first_value" | "last_value" => with_nullability(&args[0].ty, false),
        "lead" | "lag" if args.len() == 3 && !same_type(&args[0].ty, &args[2].ty)? => {
            Err("window default type mismatch".into())
        }
        "string_agg" if !nullable(&args[0].ty)? && !nullable(&args[1].ty)? => {
            Err("unsupported required string_agg result on empty input".into())
        }
        _ => make_nullable(&args[0].ty),
    }
}

type SortKey = (Expr, SortDirection);
impl Functions {
    pub(in super::super) fn order(&self, sorts: &[SortField], cols: &[Expr]) -> Result<String> {
        if sorts.is_empty() {
            return Err("missing sort fields".into());
        }
        (self.emit)(Step::Order(&self.sort_keys(sorts, cols)?))
    }

    fn sort_keys(&self, sorts: &[SortField], cols: &[Expr]) -> Result<Vec<SortKey>> {
        let key = |s: &SortField| {
            let expr = self.expr(s.expr.as_ref().ok_or("missing sort expression")?, cols)?;
            let direction = match s.sort_kind.as_ref().ok_or("missing sort kind")? {
                SortKind::Direction(d) => {
                    SortDirection::try_from(*d).map_err(|_| "invalid sort direction")?
                }
                SortKind::ComparisonFunctionReference(id) => {
                    self.anchor(*id)?;
                    return Err("unsupported custom sort comparator".to_string());
                }
            };
            if direction == SortDirection::Unspecified {
                return Err("missing sort direction".into());
            }
            Ok((expr, direction))
        };
        sorts
            .iter()
            .enumerate()
            .map(|(i, s)| key(s).map_err(|e| format!("sorts[{i}]: {e}")))
            .collect()
    }

    fn over(&self, frame: Frame, cols: &[Expr], sorts: &[SortField]) -> Result<String> {
        let partitions = self
            .exprs(frame.partition, cols)
            .map_err(|e| format!("partition: {e}"))?;
        let keys = self.sort_keys(sorts, cols)?;
        let range = match BoundsType::try_from(frame.mode) {
            Ok(BoundsType::Rows) => false,
            Ok(BoundsType::Range) => true,
            _ => return Err("invalid or missing bounds_type".into()),
        };
        if range && frame.has_offset() {
            if keys.len() != 1 {
                return Err("RANGE offset requires exactly one sort field".into());
            };
            if sorts[0].sort_kind == Some(SortKind::Direction(SortDirection::Clustered as i32)) {
                return Err("RANGE offset requires an ordered sort field".into());
            }
        }
        let range_key = if range {
            keys.first().map(|k| &k.0.ty)
        } else {
            None
        };
        let render = |bound: Option<&Bound>| -> Result<FrameEndpoint> {
            // 0.110.0 consumers still have to read plans with only offset.
            #[allow(deprecated)]
            let (legacy, expr, direction) = match bound {
                None => return Ok(FrameEndpoint::Unbounded),
                Some(b) => match b.kind.as_ref().ok_or("missing bound kind")? {
                    bound::Kind::Unbounded(_) => return Ok(FrameEndpoint::Unbounded),
                    bound::Kind::CurrentRow(_) => return Ok(FrameEndpoint::Current),
                    bound::Kind::Preceding(v) => (v.offset, v.offset_expr.as_deref(), true),
                    bound::Kind::Following(v) => (v.offset, v.offset_expr.as_deref(), false),
                },
            };
            // offset_expr takes precedence even for dual-written legacy bounds.
            let distance = if let Some(e) = expr {
                let v = self.expr(e, cols)?;
                frame_distance(e, v, range_key, self.emit)?
            } else {
                if legacy <= 0 {
                    return Err("missing or nonpositive legacy offset".into());
                }
                if let Some(t) = range_key {
                    if !matches!(kind(t)?, K::I8(_) | K::I16(_) | K::I32(_) | K::I64(_)) {
                        return Err("unsupported legacy RANGE offset for noninteger key".into());
                    }
                }
                legacy.to_string()
            };
            Ok(FrameEndpoint::Offset(distance, direction))
        };
        let lower = render(frame.lower).map_err(|e| format!("lower_bound: {e}"))?;
        let upper = render(frame.upper).map_err(|e| format!("upper_bound: {e}"))?;
        (self.emit)(Step::Frame {
            partitions: &partitions,
            keys: &keys,
            range,
            lower,
            upper,
        })
    }
}

impl Frame<'_> {
    fn lower_follows(&self) -> bool {
        matches!(
            self.lower.and_then(|b| b.kind.as_ref()),
            Some(bound::Kind::Following(_))
        )
    }
    fn upper_precedes(&self) -> bool {
        matches!(
            self.upper.and_then(|b| b.kind.as_ref()),
            Some(bound::Kind::Preceding(_))
        )
    }
    fn includes_current(&self) -> bool {
        !self.lower_follows() && !self.upper_precedes()
    }
    fn has_offset(&self) -> bool {
        [self.lower, self.upper].into_iter().flatten().any(|b| {
            matches!(
                b.kind,
                Some(bound::Kind::Preceding(_) | bound::Kind::Following(_))
            )
        })
    }
}

// For ROWS, Substrait requires i64. For RANGE the offset D must satisfy
// add(T,D) -> T and subtract(T,D) -> T for the ordering type T.
fn frame_distance(e: &Expression, v: Expr, range_key: Option<&Type>, emit: Emit) -> Result<String> {
    let ty = kind(&v.ty)?;
    let guard = match (range_key.map(kind).transpose()?, ty) {
        (None, K::I64(_)) => OffsetCheck::NonNegative,
        (None, _) => return Err("ROWS offset_expr must be i64".into()),
        (Some(K::Date(_) | K::PrecisionTimestamp(_)), K::IntervalYear(_)) => OffsetCheck::Interval,
        (Some(K::PrecisionTimestamp(t)), K::IntervalDay(d)) if d.precision == Some(t.precision) => {
            OffsetCheck::Interval
        }
        (Some(K::I8(_)), K::I8(_))
        | (Some(K::I16(_)), K::I16(_))
        | (Some(K::I32(_)), K::I32(_))
        | (Some(K::I64(_)), K::I64(_)) => OffsetCheck::NonNegative,
        (Some(K::Fp32(_)), K::Fp32(_)) | (Some(K::Fp64(_)), K::Fp64(_)) => OffsetCheck::Finite,
        _ => return Err("unsupported or incompatible RANGE offset and ordering type".into()),
    };
    let Some(RexType::Literal(l)) = &e.rex_type else {
        return emit(Step::Offset(&v.fragment, guard));
    };
    let positive = match &l.literal_type {
        Some(L::I8(1..) | L::I16(1..) | L::I32(1..) | L::I64(1..)) => true,
        Some(L::Fp32(x)) => x.is_finite() && *x > 0.0,
        Some(L::Fp64(x)) => x.is_finite() && *x > 0.0,
        Some(L::IntervalYearToMonth(x)) => i64::from(x.years) * 12 + i64::from(x.months) > 0,
        Some(L::IntervalDayToSecond(x)) => {
            // The literal compiler has already bounded the subsecond component to less than one second.
            let seconds = i64::from(x.days) * 86400 + i64::from(x.seconds);
            seconds > 0 || (seconds == 0 && x.subseconds > 0)
        }
        _ => false,
    };
    if !positive {
        return Err("literal offset must be positive, use CurrentRow for zero".into());
    }
    Ok(v.fragment)
}

#[cfg(test)]
mod tests {
    use super::super::tests::{arg, lit, plan};
    use super::*;

    fn order_by(value: L) -> SortField {
        SortField {
            expr: Some(lit(value)),
            sort_kind: Some(SortKind::Direction(SortDirection::DescNullsFirst as i32)),
        }
    }

    fn sum() -> AggregateFunction {
        AggregateFunction {
            arguments: vec![arg(lit(L::I32(9)))],
            output_type: Some(i64_type(true)),
            phase: AggregationPhase::InitialToResult as i32,
            ..Default::default()
        }
    }

    #[test]
    fn sum_combines_only_typed_intermediate_values() {
        let f = Functions::new(&plan("arithmetic", "sum:i32")).unwrap();
        let mut a = sum();
        a.phase = AggregationPhase::InitialToIntermediate as i32;
        assert!(f.agg(&a, &[], None).is_ok());
        a.phase = AggregationPhase::Unspecified as i32;
        assert!(f.agg(&a, &[], None).is_err());
        a.arguments = vec![arg(lit(L::Null(i64_type(true))))];
        assert!(f.agg(&a, &[], None).is_ok());
        a.phase = 1234;
        assert!(f.agg(&a, &[], None).is_err());
    }

    #[test]
    fn count_merges_counts_and_returns_zero_for_empty_groups() {
        let f = Functions::new(&plan("aggregate_generic", "count:")).unwrap();
        let mut a = AggregateFunction {
            arguments: vec![arg(lit(L::I64(4)))],
            output_type: Some(i64_type(false)),
            phase: AggregationPhase::IntermediateToResult as i32,
            ..Default::default()
        };
        assert_eq!(
            f.agg(&a, &[], None).unwrap().ty,
            *a.output_type.as_ref().unwrap()
        );
        a.arguments.clear();
        assert!(f.agg(&a, &[], None).is_err());
    }

    #[test]
    fn ordered_mode_and_any_value_check_null_options() {
        let mut a = sum();
        let f = Functions::new(&plan("arithmetic", "mode:i32")).unwrap();
        a.output_type = Some(make_nullable(&f.expr(&lit(L::I32(1)), &[]).unwrap().ty).unwrap());
        a.sorts.push(order_by(L::I32(2)));
        assert_eq!(
            f.agg(&a, &[], None).unwrap().ty,
            *a.output_type.as_ref().unwrap()
        );
        let f = Functions::new(&plan("aggregate_generic", "any_value:any")).unwrap();
        a.options.push(FunctionOption {
            name: "IGNORE_NULLS".into(),
            preference: vec!["false".into(), "true".into()],
        });
        assert!(f.agg(&a, &[], None).is_ok());
        a.options[0].preference.reverse();
        assert!(f.agg(&a, &[], None).is_ok());
    }

    #[test]
    fn distinct_filter_and_order_are_checked_separately() {
        let f = Functions::new(&plan("arithmetic", "avg:i32")).unwrap();
        let mut a = sum();
        a.invocation = AggregationInvocation::Distinct as i32;
        a.output_type = Some(make_nullable(&f.expr(&lit(L::I32(2)), &[]).unwrap().ty).unwrap());
        a.sorts.push(order_by(L::I32(9)));
        assert!(f.agg(&a, &[], Some(&lit(L::Boolean(true)))).is_ok());
        assert!(f.agg(&a, &[], Some(&lit(L::I32(1)))).is_err());
        a.sorts.push(SortField::default());
        assert!(f.agg(&a, &[], None).unwrap_err().contains("sorts[1]"));
        a.sorts.clear();
        a.invocation = 100;
        assert!(f.agg(&a, &[], None).is_err());
    }

    #[test]
    fn zero_arity_requires_an_exact_signature_and_all_invocation() {
        let f = Functions::new(&plan("aggregate_generic", "count:")).unwrap();
        let mut a = sum();
        a.output_type = Some(i64_type(false));
        assert!(f.agg(&a, &[], None).is_err());
        a.arguments.clear();
        assert!(f.agg(&a, &[], None).is_ok());
        a.invocation = AggregationInvocation::Distinct as i32;
        assert!(f.agg(&a, &[], None).is_err());
        a.invocation = 0;
        a.options.push(FunctionOption {
            name: "overflow".into(),
            preference: vec!["SATURATE".into(), "error".into()],
        });
        assert!(f.agg(&a, &[], None).is_ok());
        a.options[0].preference.pop();
        assert!(f.agg(&a, &[], None).is_err());
        a.options[0].preference = vec!["UNKNOWN".into(), "ERROR".into()];
        assert!(f.agg(&a, &[], None).is_err());
    }

    #[test]
    fn only_declared_functions_and_arguments_can_be_bound() {
        let scalar = Functions::new(&plan("arithmetic", "abs:i32")).unwrap();
        assert!(scalar.agg(&sum(), &[], None).is_err());
        let f = Functions::new(&plan("arithmetic", "std_dev:req_fp64")).unwrap();
        let mut a = sum();
        let x = lit(L::Fp64(9.0));
        a.output_type = Some(make_nullable(&f.expr(&x, &[]).unwrap().ty).unwrap());
        let choice = |value: &str| FunctionArgument {
            arg_type: Some(ArgType::Enum(value.into())),
        };
        a.arguments = vec![choice("PoPuLaTiOn"), arg(x)];
        assert!(f.agg(&a, &[], None).is_ok());
        a.arguments[0] = choice("sample); --");
        assert!(f.agg(&a, &[], None).is_err());
        a.arguments[0] = arg(lit(L::String("sample".into())));
        assert!(f.agg(&a, &[], None).is_err());
    }

    #[test]
    fn sort_fields_require_ordering_or_clustering() {
        let f = Functions::new(&Plan::default()).unwrap();
        let mut s = order_by(L::I32(1));
        for k in [
            None,
            Some(SortKind::Direction(0)),
            Some(SortKind::Direction(9)),
            Some(SortKind::ComparisonFunctionReference(7)),
        ] {
            s.sort_kind = k;
            assert!(f.order(std::slice::from_ref(&s), &[]).is_err());
        }
        s.sort_kind = Some(SortKind::Direction(SortDirection::Clustered as i32));
        assert!(f.order(&[s], &[]).is_ok());
    }

    #[allow(deprecated)]
    fn preceding(offset: i64, x: Option<L>) -> Bound {
        Bound {
            kind: Some(bound::Kind::Preceding(Box::new(bound::Preceding {
                offset,
                offset_expr: x.map(|v| Box::new(lit(v))),
            }))),
        }
    }

    #[test]
    fn range_checks_interval_precision_and_finite_distances() {
        use expression::literal::{IntervalDayToSecond, PrecisionTimestamp};
        let f = Functions::new(&plan("arithmetic", "sum:i32")).unwrap();
        let check = |key, offset| {
            let w = WindowRelFunction {
                arguments: sum().arguments,
                phase: sum().phase,
                output_type: sum().output_type,
                bounds_type: BoundsType::Range as i32,
                lower_bound: Some(preceding(0, Some(offset))),
                ..Default::default()
            };
            f.window(&w, &[], &[], &[order_by(key)])
        };
        let t = L::PrecisionTimestamp(PrecisionTimestamp {
            precision: 6,
            value: 0,
        });
        let d = |precision, days| {
            L::IntervalDayToSecond(IntervalDayToSecond {
                precision,
                days,
                ..Default::default()
            })
        };
        assert!(check(t.clone(), d(6, 1)).is_ok());
        assert!(check(t.clone(), d(3, 1)).is_err());
        assert!(check(t, d(6, -1)).is_err());
        assert!(check(L::Fp64(2.0), L::Fp64(0.5)).is_ok());
        assert!(check(L::Fp64(2.0), L::Fp64(f64::NAN)).is_err());
    }

    #[test]
    fn shared_and_inline_windows_use_the_same_bounds() {
        let f = Functions::new(&plan("arithmetic", "sum:i32")).unwrap();
        let mut w = WindowRelFunction {
            arguments: sum().arguments,
            phase: sum().phase,
            output_type: sum().output_type,
            bounds_type: BoundsType::Rows as i32,
            lower_bound: Some(preceding(17, Some(L::I64(3)))),
            ..Default::default()
        };
        let x = expression::WindowFunction {
            arguments: w.arguments.clone(),
            output_type: w.output_type.clone(),
            phase: w.phase,
            bounds_type: w.bounds_type,
            lower_bound: w.lower_bound.clone().map(Box::new),
            sorts: vec![order_by(L::I32(8))],
            partitions: vec![lit(L::Boolean(true))],
            ..Default::default()
        };
        assert_eq!(
            f.window_expr(&x, &[]).unwrap().ty,
            f.window(&w, &[], &x.partitions, &x.sorts).unwrap().ty
        );

        for invalid in [
            preceding(0, None),
            preceding(-1, None),
            preceding(1, Some(L::I64(0))),
            preceding(1, Some(L::I32(1))),
            preceding(1, Some(L::Null(i64_type(true)))),
        ] {
            w.lower_bound = Some(invalid);
            assert!(f.window(&w, &[], &[], &[]).is_err());
        }
        w.lower_bound = Some(preceding(2, Some(L::I32(2))));
        w.bounds_type = BoundsType::Range as i32;
        assert!(f.window(&w, &[], &[], &x.sorts).is_ok());
        assert!(f.window(&w, &[], &[], &[]).is_err());
        assert!(f.window(&w, &[], &[], &[order_by(L::I64(8))]).is_err());
        assert!(f
            .window(&w, &[], &[], &[x.sorts[0].clone(), x.sorts[0].clone()])
            .is_err());
    }
}
