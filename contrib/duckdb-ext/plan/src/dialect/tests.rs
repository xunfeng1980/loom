use super::*;
use expression::{literal, literal::LiteralType as L};
use substrait_prost::r#type as ty;

fn integer(fragment: &str) -> Expr {
    Expr {
        fragment: fragment.into(),
        ty: Type {
            kind: Some(K::I64(ty::I64 {
                nullability: ty::Nullability::Required as i32,
                ..Default::default()
            })),
        },
    }
}

#[test]
fn literal_escaping_and_numeric_representation() {
    assert_eq!(
        render(Step::Value(&L::String("x');--".into()))).unwrap(),
        "'x'');--'"
    );
    let dec = L::Decimal(literal::Decimal {
        precision: 2,
        scale: 2,
        value: (-42i128).to_le_bytes().to_vec(),
    });
    assert_eq!(render(Step::Value(&dec)).unwrap(), "'-0.42'");
    let wide = Type {
        kind: Some(K::UserDefined(ty::UserDefined {
            type_reference: 72,
            nullability: ty::Nullability::Nullable as i32,
            ..Default::default()
        })),
    };
    assert_eq!(render(Step::Type(&wide)).unwrap(), "HUGEINT");
}

#[test]
fn scoped_lambdas_bind_the_argument_once() {
    let symbol = render(Step::LambdaSymbol(0)).unwrap();
    let body = render(Step::Field(&symbol, 0)).unwrap();
    let invocation = render(Step::Invoke(&[integer("42")], &symbol, &body)).unwrap();
    assert_eq!(invocation.matches("42").count(), 1);
    assert!(invocation.contains("struct_extract_at(__loom_lambda_0, 1)"));
    for name in ["filter", "transform"] {
        let call = render(Step::ListCall(name, "xs", &symbol, &symbol)).unwrap();
        assert!(call.starts_with(&format!("list_{name}(")));
    }
}

#[test]
fn aggregate_modifiers_and_window_bounds_are_lowered() {
    let args = [integer("x")];
    let keys = [(integer("x"), SortDirection::DescNullsFirst)];
    let mut a = Aggregate {
        name: "count",
        distribution: None,
        args: &args,
        order: &[],
        distinct: false,
        merge: true,
        integer_average: false,
        keep_nulls: false,
        filter: None,
        window: None,
    };
    assert_eq!(analytic::aggregate(&a).unwrap(), "coalesce(sum(x), 0)");
    a.merge = false;
    a.name = "any_value";
    assert_eq!(analytic::aggregate(&a).unwrap(), "any_value(x)");
    a.keep_nulls = true;
    assert_eq!(analytic::aggregate(&a).unwrap(), "first(x)");
    a.keep_nulls = false;
    a.name = "std_dev";
    a.distribution = Some("PoPuLaTiOn");
    assert_eq!(analytic::aggregate(&a).unwrap(), "stddev_pop(x)");
    a.distribution = None;
    a.name = "mode";
    a.order = &keys;
    assert!(analytic::aggregate(&a)
        .unwrap()
        .contains("DESC NULLS FIRST, CAST(1 AS INTEGER)"));
    a.name = "avg";
    a.distinct = true;
    a.integer_average = true;
    a.filter = Some("ok");
    let sql = analytic::aggregate(&a).unwrap();
    for term in ["DISTINCT", "DESC NULLS FIRST", "FILTER (WHERE", " // "] {
        assert!(sql.contains(term), "{sql}");
    }
    let frame = render(Step::Frame {
        partitions: &args,
        keys: &keys,
        range: false,
        lower: FrameEndpoint::Offset("3".into(), true),
        upper: FrameEndpoint::Unbounded,
    })
    .unwrap();
    assert!(frame.contains("PARTITION BY x ORDER BY x DESC NULLS FIRST"));
    assert!(frame.contains("3 PRECEDING AND UNBOUNDED FOLLOWING"));
    let clustered = render(Step::Order(&[(integer("k"), SortDirection::Clustered)])).unwrap();
    assert_eq!(clustered, "k ASC NULLS FIRST");
}
