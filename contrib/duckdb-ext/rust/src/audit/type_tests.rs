use super::*;
use serde_json::{json, Value};
use substrait_prost::{
    expression::{cast::FailureBehavior, literal::LiteralType as L, RexType},
    r#type as ty,
    rel::RelType,
    ProjectRel,
};

fn read() -> Value {
    json!({"op":"read", "table":["db","main","t"], "columns":[
        {"name":"amount","ty":"DECIMAL(15,2)","nullable":true},
        {"name":"day","ty":"DATE","nullable":false},
        {"name":"label","ty":"VARCHAR","nullable":true}
    ]})
}

fn col(index: usize) -> Value {
    json!({"op":"col", "index":index})
}

fn literal(ty: &str, value: &str) -> Value {
    json!({"op":"lit", "ty":ty, "value":value})
}

fn call(name: &str, ty: &str, args: &[Value]) -> Value {
    json!({"op":"call", "name":name, "ty":ty, "args":args})
}

fn inspect(root: Value, types: &[&str]) -> Outcome {
    let names = (0..types.len())
        .map(|i| format!("f{i}"))
        .collect::<Vec<_>>();
    let request = json!({"names":names,"types":types,"grants":["db.main.t"],"root":root});
    audit(request.to_string().as_bytes())
}

fn project(exprs: &[Value], types: &[&str]) -> ProjectRel {
    let bytes = match inspect(json!({"op":"project","input":read(),"exprs":exprs}), types) {
        Outcome::Verified(bytes) => bytes,
        Outcome::Unsupported(reason) => panic!("unsupported: {reason:?}"),
        _ => panic!("unverified projection"),
    };
    let mut plan = Plan::decode(bytes.as_slice()).unwrap();
    let Some(plan_rel::RelType::Root(root)) = plan.relations.pop().unwrap().rel_type else {
        panic!("missing root");
    };
    let Some(RelType::Project(project)) = root.input.unwrap().rel_type else {
        panic!("missing projection");
    };
    *project
}

#[test]
fn distinct_scales_and_width_limits_use_only_exact_overloads() {
    let fee = literal("DECIMAL(5,4)", "0.1234");
    let gross = call("add", "DECIMAL(18,4)", &[col(0), fee.clone()]);
    let product = call("multiply", "DECIMAL(18,6)", &[col(0), fee.clone()]);
    let double = json!({"op":"cast","ty":"DOUBLE","safe":false,"input":product});
    let ratio = call("divide", "DOUBLE", &[double, literal("DOUBLE", "2")]);
    project(
        &[gross, product, ratio],
        &["DECIMAL(18,4)", "DECIMAL(18,6)", "DOUBLE"],
    );

    let wide = literal("DECIMAL(38,8)", "1.00000000");
    project(
        &[call("multiply", "DECIMAL(38,12)", &[wide, fee.clone()])],
        &["DECIMAL(38,12)"],
    );
    for (op, ty) in [
        ("multiply", "DECIMAL(38,6)"),
        ("multiply", "DECIMAL(37,12)"),
        ("add", "DECIMAL(38,8)"),
    ] {
        let wide = literal("DECIMAL(38,8)", "1.00000000");
        let expr = call(op, ty, &[wide, fee.clone()]);
        let root = json!({"op":"project","input":read(),"exprs":[expr]});
        assert!(matches!(inspect(root, &[ty]), Outcome::Unsupported(_)));
    }
}

#[test]
fn native_decimal_avg_retains_the_backend_finalizer_only_for_supported_shapes() {
    let mut root = json!({"op":"aggregate","input":read(),"groups":[],
        "measures":[{"op":"measure","name":"avg_decimal_native","ty":"DOUBLE",
        "distinct":false,"args":[col(0)]}]});
    let Outcome::Verified(bytes) = inspect(root.clone(), &["DOUBLE"]) else {
        panic!("expected a native AVG");
    };
    let sql = validate_plan(&bytes, 0)
        .unwrap()
        .bind(&["db.main.t".into()], None)
        .unwrap();
    assert!(sql.contains("avg("));
    for ty in ["INTEGER", "DECIMAL(38,2)", "DECIMAL(18,18)", "DECIMAL(4,1)"] {
        root["input"]["columns"][0]["ty"] = json!(ty);
        assert!(matches!(
            inspect(root.clone(), &["DOUBLE"]),
            Outcome::Unsupported(_)
        ));
    }
}

#[test]
fn signed_dates_and_decimal_literals_preserve_every_digit() {
    let exprs = project(
        &[
            literal("DATE", "-1"),
            literal("DECIMAL(38,4)", "-9999999999999999999999999999999999.0001"),
            literal("DECIMAL(3,3)", "0.001"),
        ],
        &["DATE", "DECIMAL(38,4)", "DECIMAL(3,3)"],
    )
    .expressions;
    let get = |i: usize| {
        let Some(RexType::Literal(value)) = &exprs[i].rex_type else {
            panic!()
        };
        value.literal_type.clone().unwrap()
    };
    assert_eq!(get(0), L::Date(-1));
    for (i, precision, scale, n) in [(1, 38, 4, -10i128.pow(38) + 9999), (2, 3, 3, 1)] {
        let L::Decimal(d) = get(i) else { panic!() };
        assert_eq!((d.precision, d.scale), (precision, scale));
        assert_eq!(d.value, n.to_le_bytes());
    }
}

#[test]
fn malformed_decimal_shapes_values_and_schema_mismatches_are_unsupported() {
    for (ty, value) in [
        ("DECIMAL", "1"),
        ("DECIMAL(1,2)", "1"),
        ("DECIMAL(0,0)", "0"),
        ("DECIMAL(39,0)", "0"),
        ("DECIMAL(9,-1)", "0"),
        ("DECIMAL(+9,2)", "1.23"),
        ("DECIMAL(15,2)extra", "1.23"),
        ("DECIMAL(5,2)", "1000.00"),
        ("DECIMAL(5,2)", "5.555"),
        ("DECIMAL(5,2)", "1e-2"),
        ("DECIMAL(5,2)", "1.2."),
        ("DECIMAL(38,0)", "9999999999999999999999999999999999999999"),
        ("DATE", "2147483647"),
        ("DATE", "2026-01-01"),
    ] {
        let root = json!({"op":"project","input":read(),"exprs":[literal(ty,value)]});
        assert!(
            matches!(inspect(root, &[ty]), Outcome::Unsupported(_)),
            "{ty} {value}"
        );
    }
    for result in ["DECIMAL(15,3)", "DECIMAL(14,2)", "DOUBLE"] {
        assert!(matches!(
            inspect(read(), &[result, "DATE", "VARCHAR"]),
            Outcome::Unsupported(_)
        ));
    }
}

#[test]
fn decimal_arithmetic_keeps_exact_intermediate_then_checks_bound_width() {
    let one = json!({"op":"cast","input":literal("INTEGER","1"),"ty":"DECIMAL(16,2)","safe":false});
    let discount = call("subtract", "DECIMAL(16,2)", &[one, col(0)]);
    let revenue = call("multiply", "DECIMAL(18,4)", &[col(0), discount]);
    let expressions = project(std::slice::from_ref(&revenue), &["DECIMAL(18,4)"]).expressions;
    let Some(RexType::Cast(c)) = &expressions[0].rex_type else {
        panic!()
    };
    assert_eq!(c.failure_behavior(), FailureBehavior::ThrowException);
    let decimal = |precision| Type {
        kind: Some(ty::Kind::Decimal(ty::Decimal {
            precision,
            scale: 4,
            nullability: ty::Nullability::Nullable as i32,
            ..Default::default()
        })),
    };
    assert_eq!(c.r#type, Some(decimal(18)));
    let Some(RexType::ScalarFunction(mul)) = &c.input.as_ref().unwrap().rex_type else {
        panic!()
    };
    assert_eq!(mul.output_type, Some(decimal(32)));
    for ty in ["DECIMAL(18,3)", "DECIMAL(10,4)", "DECIMAL(16,4)", "DOUBLE"] {
        let mut expr = revenue.clone();
        expr["ty"] = json!(ty);
        let root = json!({"op":"project","input":read(),"exprs":[expr]});
        assert!(matches!(inspect(root, &[ty]), Outcome::Unsupported(_)));
    }
}

#[test]
fn only_proven_substring_offsets_fit_the_substrait_overload() {
    let cast = |input| json!({"op":"cast","input":input,"ty":"BIGINT","safe":false});
    let substr = |start| {
        call(
            "substring",
            "VARCHAR",
            &[col(2), start, literal("BIGINT", "2")],
        )
    };
    project(&[substr(cast(literal("INTEGER", "1")))], &["VARCHAR"]);
    for start in [
        literal("BIGINT", "2147483648"),
        cast(col(0)),
        literal("DOUBLE", "1.0"),
    ] {
        let root = json!({"op":"project","input":read(),"exprs":[substr(start)]});
        assert!(matches!(
            inspect(root, &["VARCHAR"]),
            Outcome::Unsupported(_)
        ));
    }
}

#[test]
fn typed_nulls_preserve_branch_and_membership_semantics() {
    let null = json!({"op":"null","ty":"DATE"});
    let list = call("in", "BOOLEAN", &[col(1), null.clone()]);
    let branch = call("if_then", "DATE", &[list.clone(), col(1), null]);
    let compare = call("equal", "BOOLEAN", &[col(1), branch]);
    let expressions = project(&[list, compare], &["BOOLEAN", "BOOLEAN"]).expressions;
    let Some(RexType::ScalarFunction(eq)) = &expressions[1].rex_type else {
        panic!()
    };
    assert_eq!(eq.output_type, Some(Kind::Bool.ty(true)));
    for expr in [
        call("if_then", "DATE", &[col(1), col(1), col(1)]),
        call(
            "if_then",
            "DATE",
            &[literal("BOOLEAN", "true"), col(0), col(1)],
        ),
        call("in", "BOOLEAN", &[col(0), literal("DECIMAL(16,2)", "1.00")]),
        call("divide", "DOUBLE", &[col(0), col(0)]),
    ] {
        let ty = expr["ty"].as_str().unwrap();
        let root = json!({"op":"project","input":read(),"exprs":[expr]});
        assert!(matches!(inspect(root, &[ty]), Outcome::Unsupported(_)));
    }
}

#[test]
fn decimal_sum_and_temporal_extrema_validate_bound_results() {
    for (name, index, ty, ok) in [
        ("sum", 0, "DECIMAL(38,2)", true),
        ("min", 0, "DECIMAL(15,2)", true),
        ("max", 1, "DATE", true),
        ("sum", 0, "DECIMAL(15,2)", false),
        ("sum", 0, "DECIMAL(38,3)", false),
        ("avg", 0, "DOUBLE", false),
    ] {
        let root = json!({"op":"aggregate","input":read(),"groups":[],"measures":[
            {"op":"measure","name":name,"ty":ty,"distinct":false,"args":[col(index)]}
        ]});
        assert_eq!(
            matches!(inspect(root, &[ty]), Outcome::Verified(_)),
            ok,
            "{name} {ty}"
        );
    }
}

#[test]
fn date_string_and_conditional_calls_have_native_typed_nodes() {
    let year = call("year", "BIGINT", &[col(1)]);
    let period = call(
        "between",
        "BOOLEAN",
        &[col(1), literal("DATE", "-1"), literal("DATE", "12")],
    );
    let needle = literal("VARCHAR", "a");
    let list = call(
        "in",
        "BOOLEAN",
        &[col(2), needle.clone(), literal("VARCHAR", "b")],
    );
    let branch = call(
        "if_then",
        "DECIMAL(15,2)",
        &[list.clone(), col(0), literal("DECIMAL(15,2)", "0.00")],
    );
    let string = |name| call(name, "BOOLEAN", &[col(2), needle.clone()]);
    let exprs = project(
        &[
            year,
            period,
            list,
            branch,
            string("starts_with"),
            string("ends_with"),
            string("contains"),
        ],
        &[
            "BIGINT",
            "BOOLEAN",
            "BOOLEAN",
            "DECIMAL(15,2)",
            "BOOLEAN",
            "BOOLEAN",
            "BOOLEAN",
        ],
    )
    .expressions;
    assert!(matches!(
        exprs[2].rex_type,
        Some(RexType::SingularOrList(_))
    ));
    assert!(matches!(exprs[3].rex_type, Some(RexType::IfThen(_))));
}

#[test]
fn decimal_avg_preserves_the_scaled_divisor_and_original_output_positions() {
    let avg = |index: usize| {
        json!({"op":"measure","name":"avg_decimal_fp64","ty":"DOUBLE",
        "distinct":false,"args":[col(index)]})
    };
    let root = json!({"op":"aggregate","input":read(),"groups":[col(1)],
        "measures":[avg(0),{"op":"measure","name":"count_star","ty":"BIGINT",
        "distinct":false,"args":[]},avg(0)]});
    let types = ["DATE", "DOUBLE", "BIGINT", "DOUBLE"];
    let bytes = match inspect(root.clone(), &types) {
        Outcome::Verified(bytes) => bytes,
        Outcome::Unsupported(e) => panic!("{e:?}"),
        _ => panic!("unverified AVG"),
    };
    let mut plan = Plan::decode(bytes.as_slice()).unwrap();
    let Some(plan_rel::RelType::Root(root_rel)) = plan.relations.pop().unwrap().rel_type else {
        panic!()
    };
    let Some(RelType::Project(project)) = root_rel.input.unwrap().rel_type else {
        panic!()
    };
    let Some(substrait_prost::rel_common::EmitKind::Emit(emit)) = project.common.unwrap().emit_kind
    else {
        panic!()
    };
    assert_eq!(emit.output_mapping, [0, 6, 3, 7]);
    assert_eq!(project.expressions.len(), 2);
    let Some(RelType::Aggregate(aggregate)) = project.input.unwrap().rel_type else {
        panic!()
    };
    assert_eq!(aggregate.measures.len(), 5);
    let Some(RexType::ScalarFunction(divide)) = &project.expressions[0].rex_type else {
        panic!()
    };
    use substrait_prost::function_argument::ArgType;
    let Some(ArgType::Value(denominator)) = &divide.arguments[1].arg_type else {
        panic!()
    };
    let Some(RexType::ScalarFunction(mul)) = &denominator.rex_type else {
        panic!()
    };
    let Some(ArgType::Value(factor)) = &mul.arguments[1].arg_type else {
        panic!()
    };
    let Some(RexType::Literal(l)) = &factor.rex_type else {
        panic!()
    };
    assert_eq!(l.literal_type, Some(L::Fp64(100.0)));
    for ty in ["DATE", "DECIMAL(38,2)", "DECIMAL(18,18)", "DECIMAL(4,1)"] {
        let mut invalid = root.clone();
        invalid["input"]["columns"][0]["ty"] = json!(ty);
        assert!(matches!(inspect(invalid, &types), Outcome::Unsupported(_)));
    }
}
