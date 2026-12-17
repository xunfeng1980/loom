use super::*;
use expression::{literal::LiteralType, RexType};
use extensions::{
    simple_extension_declaration::{ExtensionFunction, MappingType},
    SimpleExtensionDeclaration, SimpleExtensionUrn,
};

pub(super) fn plan(group: &str, name: &str) -> Plan {
    Plan {
        extension_urns: vec![SimpleExtensionUrn {
            extension_urn_anchor: 0,
            urn: format!("extension:io.substrait:functions_{group}"),
        }],
        extensions: vec![SimpleExtensionDeclaration {
            mapping_type: Some(MappingType::ExtensionFunction(ExtensionFunction {
                name: name.into(),
                ..Default::default()
            })),
        }],
        ..Default::default()
    }
}

pub(super) fn lit(value: LiteralType) -> Expression {
    Expression {
        rex_type: Some(RexType::Literal(expression::Literal {
            literal_type: Some(value),
            ..Default::default()
        })),
    }
}

pub(super) fn arg(e: Expression) -> FunctionArgument {
    FunctionArgument {
        arg_type: Some(function_argument::ArgType::Value(e)),
    }
}

#[test]
fn signatures_are_urn_qualified_and_exact() {
    for (domain, name) in [
        ("arithmetic", "add"),
        ("comparison", "add:i32_i32"),
        ("arithmetic", "add:i32_i8"),
        ("aggregate_generic", "count"),
        ("comparison", "gt:i32_i32"),
        ("arithmetic", "abs:i32); drop table data; --"),
    ] {
        assert!(Functions::new(&plan(domain, name)).is_err());
    }
    let mut p = plan("comparison", "lt:any_any");
    let f = Functions::new(&p).unwrap();
    p.extensions.extend_from_within(..);
    assert!(Functions::new(&p).is_err());
    let call = |right, nullable| Expression {
        rex_type: Some(RexType::ScalarFunction(expression::ScalarFunction {
            arguments: vec![arg(lit(LiteralType::I32(1))), arg(lit(right))],
            output_type: Some(bool_type(nullable)),
            ..Default::default()
        })),
    };
    assert!(f.expr(&call(LiteralType::I32(2), false), &[]).is_ok());
    assert!(f.expr(&call(LiteralType::I32(2), true), &[]).is_err());
    assert!(f.expr(&call(LiteralType::I64(2), false), &[]).is_err());
}

#[test]
fn typed_values_are_range_checked_and_escaped() {
    let f = Functions::new(&Plan::default()).unwrap();
    for bad in [
        LiteralType::I8(128),
        LiteralType::I16(-32769),
        LiteralType::Uuid(vec![1; 17]),
        LiteralType::Null(bool_type(false)),
    ] {
        assert!(f.expr(&lit(bad), &[]).is_err());
    }
    let value = f
        .expr(&lit(LiteralType::String("x');--".into())), &[])
        .unwrap();
    assert!(value.sql.contains("'x'');--'"));
    let decimal = |precision| {
        lit(LiteralType::Decimal(expression::literal::Decimal {
            value: (-42i128).to_le_bytes().to_vec(),
            precision,
            scale: 2,
        }))
    };
    assert!(f.expr(&decimal(1), &[]).is_err());
    assert!(f.expr(&decimal(2), &[]).unwrap().sql.contains("-0.42"));
}

#[test]
fn aggregate_and_window_output_types_follow_the_declaration() {
    let f = Functions::new(&plan("arithmetic", "sum:i32")).unwrap();
    let mut a = AggregateFunction {
        arguments: vec![arg(lit(LiteralType::I32(7)))],
        output_type: Some(i64_type(true)),
        phase: 3,
        ..Default::default()
    };
    assert!(f.agg(&a, &[], None).is_ok());
    a.output_type = Some(i64_type(false));
    assert!(f.agg(&a, &[], None).is_err());
    let f = Functions::new(&plan("arithmetic", "row_number:")).unwrap();
    let mut w = consistent_partition_window_rel::WindowRelFunction {
        phase: 3,
        output_type: Some(i64_type(true)),
        ..Default::default()
    };
    assert!(f.window(&w, &[], &[], &[]).is_err());
    w.bounds_type = 1;
    assert!(f
        .window(&w, &[], &[], &[])
        .unwrap()
        .sql
        .contains("UNBOUNDED FOLLOWING"));
}

#[test]
fn numeric_sum_requires_a_matching_extension_type_and_complete_phase() {
    use extensions::simple_extension_declaration::ExtensionType;
    let mut p = plan("arithmetic", "sum:i32");
    p.extension_urns[0].urn = NUMERIC_URN.into();
    assert!(Functions::new(&p).is_err());
    let mut decl = ExtensionType {
        type_anchor: 72,
        name: "i128".into(),
        ..Default::default()
    };
    p.extensions.push(SimpleExtensionDeclaration {
        mapping_type: Some(MappingType::ExtensionType(decl.clone())),
    });
    let f = Functions::new(&p).unwrap();
    let wide = ty::UserDefined {
        type_reference: 72,
        nullability: nullability(true),
        ..Default::default()
    };
    let mut call = AggregateFunction {
        arguments: vec![arg(lit(LiteralType::I32(3)))],
        output_type: Some(typed(K::UserDefined(wide.clone()))),
        phase: AggregationPhase::InitialToResult as i32,
        ..Default::default()
    };
    assert!(f.agg(&call, &[], None).unwrap().sql.contains("HUGEINT"));
    call.phase = AggregationPhase::InitialToIntermediate as i32;
    assert!(f.agg(&call, &[], None).is_err());
    call.phase = AggregationPhase::InitialToResult as i32;
    for invalid in [
        ty::UserDefined {
            type_reference: 73,
            ..wide.clone()
        },
        ty::UserDefined {
            type_variation_reference: 1,
            ..wide.clone()
        },
        ty::UserDefined {
            type_parameters: vec![Default::default()],
            ..wide
        },
    ] {
        assert!(f.resolve_type(&typed(K::UserDefined(invalid))).is_err());
    }
    call.output_type = Some(i64_type(true));
    assert!(f.agg(&call, &[], None).is_err());
    p.extensions.push(p.extensions[1].clone());
    assert!(Functions::new(&p).is_err());
    p.extensions.pop();
    decl.name = "other".into();
    p.extensions[1].mapping_type = Some(MappingType::ExtensionType(decl));
    assert!(Functions::new(&p).is_err());
}

#[test]
fn aliases_preserve_reference_nullability_and_reject_cycles() {
    let reference = typed(K::Alias(ty::TypeAliasReference {
        type_alias_reference: 0,
        nullability: nullability(true),
    }));
    let mut p = Plan {
        type_aliases: vec![TypeAlias {
            type_alias_anchor: 0,
            r#type: Some(bool_type(false)),
        }],
        ..Default::default()
    };
    let f = Functions::new(&p).unwrap();
    assert_eq!(f.resolve_type(&reference).unwrap(), bool_type(true));
    p.type_aliases[0].r#type = Some(typed(K::List(Box::new(ty::List {
        r#type: Some(Box::new(reference)),
        ..Default::default()
    }))));
    assert!(Functions::new(&p).is_err());
}

#[test]
fn scalar_preferences_and_expression_budget() {
    let f = Functions::new(&plan("arithmetic", "add:i64_i64")).unwrap();
    let mut call = expression::ScalarFunction {
        arguments: vec![arg(lit(LiteralType::I64(1))), arg(lit(LiteralType::I64(2)))],
        output_type: Some(i64_type(false)),
        options: vec![FunctionOption {
            name: "Overflow".into(),
            preference: vec!["SATURATE".into(), "error".into()],
        }],
        ..Default::default()
    };
    assert!(f.scalar(&call, &[]).is_ok());
    call.options[0].preference[0] = "bogus".into();
    assert!(f.scalar(&call, &[]).is_err());
    call.options.clear();
    let mut value = lit(LiteralType::I64(1));
    for _ in 0..MAX_DEPTH {
        call.arguments[0] = arg(value);
        value = Expression {
            rex_type: Some(RexType::ScalarFunction(call.clone())),
        };
    }
    assert!(f.expr(&value, &[]).unwrap_err().contains("nesting limit"));
}

mod lambdas {
    use super::*;
    use expression::{
        lambda_invocation::LambdaType, literal::LiteralType as L, Lambda, LambdaInvocation,
        NamedLambdaReference,
    };

    fn parameter(steps_out: u32, field: i32) -> Expression {
        let root = field_reference::RootType::LambdaParameterReference(
            field_reference::LambdaParameterReference { steps_out },
        );
        let segment = reference_segment::ReferenceType::StructField(Box::new(
            reference_segment::StructField { field, child: None },
        ));
        let reference =
            field_reference::ReferenceType::DirectReference(expression::ReferenceSegment {
                reference_type: Some(segment),
            });
        Expression {
            rex_type: Some(RexType::Selection(Box::new(expression::FieldReference {
                root_type: Some(root),
                reference_type: Some(reference),
            }))),
        }
    }

    fn def(body: Expression) -> Lambda {
        Lambda {
            parameters: Some(ty::Struct {
                types: vec![i64_type(false)],
                nullability: nullability(false),
                ..Default::default()
            }),
            body: Some(Box::new(body)),
        }
    }

    fn named(id: u32, body: Expression) -> NamedLambda {
        NamedLambda {
            lambda_anchor: id,
            lambda: Some(def(body)),
            name: Some("user-supplied'; --".into()),
        }
    }

    fn target(id: u32) -> LambdaType {
        LambdaType::NamedLambda(NamedLambdaReference {
            lambda_reference: id,
        })
    }

    fn invoke(target: LambdaType, fields: Vec<Expression>) -> Expression {
        Expression {
            rex_type: Some(RexType::LambdaInvocation(Box::new(LambdaInvocation {
                lambda_type: Some(target),
                arguments: Some(expression::nested::Struct { fields }),
            }))),
        }
    }

    #[test]
    fn forward_named_calls_are_closed_typed_and_bound_once() {
        let mut p = Plan::default();
        p.named_lambdas
            .push(named(0, invoke(target(2), vec![parameter(0, 0)])));
        p.named_lambdas.push(named(2, parameter(0, 0)));
        let f = Functions::new(&p).unwrap();
        let value = f
            .expr(&invoke(target(0), vec![lit(L::I64(42))]), &[])
            .unwrap();
        assert_eq!(value.ty, i64_type(false));
        assert_eq!(value.sql.matches("42").count(), 1);
        assert!(!value.sql.contains("user-supplied"));
        for args in [
            vec![],
            vec![lit(L::I32(42))],
            vec![lit(L::Null(i64_type(true)))],
        ] {
            assert!(f.expr(&invoke(target(0), args), &[]).is_err());
        }
        assert!(f
            .expr(&invoke(target(1), vec![lit(L::I64(42))]), &[])
            .is_err());
    }

    #[test]
    fn unused_declarations_cannot_contain_cycles_or_invalid_parameters() {
        let mut p = Plan::default();
        for invalid in [
            vec![named(0, parameter(0, 0)), named(0, parameter(0, 0))],
            vec![named(0, invoke(target(9), vec![parameter(0, 0)]))],
            vec![named(0, parameter(1, 0))],
            vec![named(0, parameter(0, -1))],
            vec![named(0, parameter(0, 1))],
        ] {
            p.named_lambdas = invalid;
            assert!(Functions::new(&p).is_err());
        }
        p.named_lambdas = vec![
            named(1, invoke(target(2), vec![parameter(0, 0)])),
            named(2, invoke(target(1), vec![parameter(0, 0)])),
        ];
        assert!(Functions::new(&p).err().unwrap().contains("cyclic"));
    }

    #[test]
    fn nested_inline_lambdas_capture_only_enclosing_scopes() {
        let f = Functions::new(&Plan::default()).unwrap();
        let call = |body| {
            invoke(
                LambdaType::Lambda(Box::new(def(body))),
                vec![lit(L::I64(7))],
            )
        };
        assert!(f.expr(&call(call(parameter(2, 0))), &[]).is_err());
        let value = f.expr(&call(call(parameter(1, 0))), &[]).unwrap();
        assert!(value.sql.contains("struct_extract_at(__loom_lambda_0, 1)"));
        assert!(f.expr(&parameter(0, 0), &[]).is_err());
    }

    #[test]
    fn list_functions_bind_named_and_inline_callbacks() {
        let mut p = plan("list", "transform:list_func");
        p.named_lambdas.push(named(0, parameter(0, 0)));
        let f = Functions::new(&p).unwrap();
        let list = lit(L::List(expression::literal::List {
            values: vec![expression::Literal {
                literal_type: Some(L::I64(5)),
                ..Default::default()
            }],
        }));
        let ty = f.expr(&list, &[]).unwrap().ty;
        let call = |callback| expression::ScalarFunction {
            arguments: vec![
                arg(list.clone()),
                arg(Expression {
                    rex_type: Some(callback),
                }),
            ],
            output_type: Some(ty.clone()),
            ..Default::default()
        };
        let named_call = call(RexType::NamedLambdaReference(NamedLambdaReference {
            lambda_reference: 0,
        }));
        let result = f.scalar(&named_call, &[]).unwrap();
        assert!(result.sql.contains("list_transform"));
        assert_eq!(result.ty, ty);
        let f = Functions::new(&plan("list", "filter:list_func")).unwrap();
        let predicate = call(RexType::Lambda(Box::new(def(lit(L::Null(bool_type(
            true,
        )))))));
        assert!(f
            .scalar(&predicate, &[])
            .unwrap()
            .sql
            .contains("list_filter"));
        assert!(f
            .scalar(&call(RexType::Lambda(Box::new(def(parameter(0, 0))))), &[])
            .is_err());
        assert!(f.scalar(&named_call, &[]).is_err());
    }
}
