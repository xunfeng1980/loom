#[path = "formal_parity/harness.rs"]
mod harness;
#[path = "formal_parity/lean.rs"]
mod lean;

use harness::{repo_root, rust_trace, serialize, Trace};
use prost::Message;
use substrait_l2core::{
    builder::{self, cast, field, filter, if_then, literal, named, project, values, PlanBuilder},
    proto::{
        expression::literal::LiteralType,
        r#type::{self as ty, Nullability},
        Expression, Plan, Type,
    },
    Program, RunLimits,
};

fn integer32(nullable: bool) -> Type {
    Type {
        kind: Some(ty::Kind::I32(ty::I32 {
            nullability: if nullable {
                Nullability::Nullable
            } else {
                Nullability::Required
            } as i32,
            ..Default::default()
        })),
    }
}

fn integer64(nullable: bool) -> Type {
    Type {
        kind: Some(ty::Kind::I64(ty::I64 {
            nullability: if nullable {
                Nullability::Nullable
            } else {
                Nullability::Required
            } as i32,
            ..Default::default()
        })),
    }
}

fn boolean(nullable: bool) -> Type {
    Type {
        kind: Some(ty::Kind::Bool(ty::Boolean {
            nullability: if nullable {
                Nullability::Nullable
            } else {
                Nullability::Required
            } as i32,
            ..Default::default()
        })),
    }
}

fn float32() -> Type {
    Type {
        kind: Some(ty::Kind::Fp32(ty::Fp32 {
            nullability: Nullability::Required as i32,
            ..Default::default()
        })),
    }
}

fn int(value: i32) -> Expression {
    literal(LiteralType::I32(value))
}

fn long(value: i64) -> Expression {
    literal(LiteralType::I64(value))
}

fn bool_lit(value: bool) -> Expression {
    literal(LiteralType::Boolean(value))
}

fn names(items: &[&str]) -> Vec<String> {
    items.iter().map(|name| (*name).into()).collect()
}

fn output_names(count: usize) -> Vec<String> {
    (0..count).map(|index| format!("out{index}")).collect()
}

fn one_column(rel: substrait_l2core::proto::Rel) -> Plan {
    PlanBuilder::new().root(rel, names(&["value"]))
}

fn arithmetic(
    builder: &mut PlanBuilder,
    operation: &str,
    ty: &str,
    arguments: Vec<Expression>,
    output: Type,
) -> Expression {
    builder.function(
        "arithmetic",
        &format!("{operation}:{ty}_{ty}"),
        arguments,
        output,
    )
}

fn comparison(
    builder: &mut PlanBuilder,
    operation: &str,
    arguments: Vec<Expression>,
    nullable: bool,
) -> Expression {
    builder.function(
        "comparison",
        &format!("{operation}:any_any"),
        arguments,
        boolean(nullable),
    )
}

fn boolean_function(
    builder: &mut PlanBuilder,
    operation: &str,
    arguments: Vec<Expression>,
    nullable: bool,
) -> Expression {
    builder.function(
        "boolean",
        &format!("{operation}:bool"),
        arguments,
        boolean(nullable),
    )
}

struct Case {
    name: &'static str,
    plan: Plan,
    limits: RunLimits,
    expected: Trace,
}

fn success(name: &'static str, plan: Plan, steps: i64, values: &'static str) -> Case {
    Case {
        name,
        plan,
        limits: RunLimits::default(),
        expected: Trace::success(steps, values),
    }
}

fn failure(name: &'static str, plan: Plan, limits: RunLimits, status: &'static str) -> Case {
    Case {
        name,
        plan,
        limits,
        expected: Trace::error(status),
    }
}

fn literal_plan() -> Plan {
    one_column(values(
        builder::schema(names(&["n"]), vec![integer32(false)]),
        vec![vec![int(7)], vec![int(9)]],
    ))
}

fn filter_project_plan() -> Plan {
    let input = values(
        builder::schema(names(&["a", "b"]), vec![integer32(false), integer32(false)]),
        vec![
            vec![int(1), int(30)],
            vec![int(2), int(20)],
            vec![int(3), int(10)],
        ],
    );
    let mut builder = PlanBuilder::new();
    let predicate = comparison(&mut builder, "gt", vec![field(0), int(1)], false);
    let add = arithmetic(
        &mut builder,
        "add",
        "i32",
        vec![field(0), int(10)],
        integer32(false),
    );
    let selected = if_then(
        vec![(predicate.clone(), cast(add.clone(), integer64(false)))],
        long(0),
    );
    let projected = project(
        filter(input, predicate),
        vec![field(1), field(0), add, selected],
    )
    .unwrap();
    builder.root(projected, names(&["b", "a", "plus", "selected"]))
}

fn null_three_valued_plan() -> Plan {
    let input = values(
        builder::schema(
            names(&["unknown", "no", "yes", "missing", "five"]),
            vec![
                boolean(true),
                boolean(false),
                boolean(false),
                integer32(true),
                integer32(false),
            ],
        ),
        vec![vec![
            builder::null(boolean(true)),
            bool_lit(false),
            bool_lit(true),
            builder::null(integer32(true)),
            int(5),
        ]],
    );
    let mut builder = PlanBuilder::new();
    let expressions = vec![
        boolean_function(&mut builder, "not", vec![field(0)], true),
        boolean_function(&mut builder, "and", vec![field(0), field(2)], true),
        boolean_function(&mut builder, "or", vec![field(0), field(1)], true),
        boolean_function(&mut builder, "and", vec![field(1), field(0)], true),
        boolean_function(&mut builder, "or", vec![field(2), field(0)], true),
        comparison(&mut builder, "equal", vec![field(3), field(4)], true),
        builder.function("comparison", "is_null:any", vec![field(3)], boolean(false)),
        builder.function(
            "comparison",
            "is_not_null:any",
            vec![field(3)],
            boolean(false),
        ),
        comparison(&mut builder, "not_equal", vec![field(4), int(4)], false),
    ];
    builder.root(project(input, expressions).unwrap(), output_names(9))
}

fn strict_filter_plan() -> Plan {
    one_column(filter(
        values(
            builder::schema(names(&["p"]), vec![boolean(true)]),
            vec![
                vec![bool_lit(true)],
                vec![bool_lit(false)],
                vec![builder::null(boolean(true))],
            ],
        ),
        field(0),
    ))
}

fn short_circuit_plan() -> Plan {
    let input = values(
        builder::schema(names(&["seed"]), vec![boolean(false)]),
        vec![vec![bool_lit(true)]],
    );
    let mut builder = PlanBuilder::new();
    let overflow32 = arithmetic(
        &mut builder,
        "add",
        "i32",
        vec![int(i32::MAX), int(1)],
        integer32(false),
    );
    let overflow64 = arithmetic(
        &mut builder,
        "add",
        "i64",
        vec![long(i64::MAX), long(1)],
        integer64(false),
    );
    let overflow32 = comparison(&mut builder, "gt", vec![overflow32, int(0)], false);
    let overflow64 = comparison(&mut builder, "gt", vec![overflow64, long(0)], false);
    let and = boolean_function(
        &mut builder,
        "and",
        vec![bool_lit(false), overflow32],
        false,
    );
    let or = boolean_function(&mut builder, "or", vec![bool_lit(true), overflow64], false);
    builder.root(project(input, vec![and, or]).unwrap(), output_names(2))
}

fn if_unselected_plan() -> Plan {
    let input = values(
        builder::schema(names(&["seed"]), vec![integer32(false)]),
        vec![vec![int(0)]],
    );
    let mut builder = PlanBuilder::new();
    let overflow32 = arithmetic(
        &mut builder,
        "add",
        "i32",
        vec![int(i32::MAX), int(1)],
        integer32(false),
    );
    let overflow64 = arithmetic(
        &mut builder,
        "add",
        "i64",
        vec![long(i64::MIN), long(-1)],
        integer64(false),
    );
    let expressions = vec![
        if_then(vec![(bool_lit(true), int(7))], overflow32),
        if_then(vec![(bool_lit(false), overflow64)], long(9)),
    ];
    builder.root(project(input, expressions).unwrap(), output_names(2))
}

fn arithmetic_comparison_cast_plan() -> Plan {
    let input = values(
        builder::schema(names(&["a", "b"]), vec![integer32(false), integer32(false)]),
        vec![vec![int(20), int(6)]],
    );
    let mut builder = PlanBuilder::new();
    let expressions = vec![
        arithmetic(
            &mut builder,
            "subtract",
            "i32",
            vec![field(0), field(1)],
            integer32(false),
        ),
        arithmetic(
            &mut builder,
            "multiply",
            "i32",
            vec![field(1), int(3)],
            integer32(false),
        ),
        arithmetic(
            &mut builder,
            "add",
            "i64",
            vec![cast(field(0), integer64(false)), long(2)],
            integer64(false),
        ),
        comparison(&mut builder, "lt", vec![field(0), field(1)], false),
        comparison(&mut builder, "lte", vec![field(1), field(0)], false),
        comparison(&mut builder, "gt", vec![field(0), field(1)], false),
        comparison(&mut builder, "gte", vec![field(1), field(0)], false),
        comparison(&mut builder, "equal", vec![field(0), int(20)], false),
        comparison(
            &mut builder,
            "not_equal",
            vec![bool_lit(true), bool_lit(false)],
            false,
        ),
        boolean_function(&mut builder, "not", vec![bool_lit(false)], false),
    ];
    builder.root(project(input, expressions).unwrap(), output_names(10))
}

fn overflow_plan(ty: &str, operation: &str, left: Expression, right: Expression) -> Plan {
    let input_ty = if ty == "i32" {
        integer32(false)
    } else {
        integer64(false)
    };
    let input = values(
        builder::schema(names(&["seed"]), vec![input_ty.clone()]),
        vec![vec![if ty == "i32" { int(0) } else { long(0) }]],
    );
    let mut builder = PlanBuilder::new();
    let expression = arithmetic(&mut builder, operation, ty, vec![left, right], input_ty);
    builder.root(project(input, vec![expression]).unwrap(), output_names(1))
}

fn null_arithmetic_cast_plan() -> Plan {
    let input = values(
        builder::schema(names(&["a", "b"]), vec![integer32(true), integer64(true)]),
        vec![vec![
            builder::null(integer32(true)),
            builder::null(integer64(true)),
        ]],
    );
    let mut builder = PlanBuilder::new();
    let expressions = vec![
        arithmetic(
            &mut builder,
            "add",
            "i32",
            vec![field(0), int(1)],
            integer32(true),
        ),
        cast(field(0), integer64(true)),
        arithmetic(
            &mut builder,
            "multiply",
            "i64",
            vec![field(1), long(2)],
            integer64(true),
        ),
    ];
    builder.root(project(input, expressions).unwrap(), output_names(3))
}

fn nullable_cast_plan() -> Plan {
    one_column(values(
        builder::schema(names(&["x"]), vec![integer64(true)]),
        vec![vec![cast(int(1), integer64(true))]],
    ))
}

fn empty_result_plan() -> Plan {
    one_column(filter(
        values(
            builder::schema(names(&["n"]), vec![integer32(false)]),
            vec![vec![int(1)], vec![int(2)]],
        ),
        bool_lit(false),
    ))
}

fn empty_input_plan() -> Plan {
    one_column(values(
        builder::schema(names(&["n"]), vec![integer32(false)]),
        vec![],
    ))
}

fn cases() -> Vec<Case> {
    vec![
        success("test-001-literal", literal_plan(), 4, "[[i32:7],[i32:9]]"),
        success(
            "test-002-project-filter-reorder",
            filter_project_plan(),
            51,
            "[[i32:20,i32:2,i32:12,i64:12],[i32:10,i32:3,i32:13,i64:13]]",
        ),
        success(
            "test-003-null-three-valued",
            null_three_valued_plan(),
            31,
            "[[null:bool,null:bool,null:bool,bool:false,bool:true,null:bool,bool:true,bool:false,bool:true]]",
        ),
        success(
            "test-004-strict-true-filter",
            strict_filter_plan(),
            12,
            "[[bool:true]]",
        ),
        success(
            "test-005-short-circuit-overflow",
            short_circuit_plan(),
            17,
            "[[bool:false,bool:true]]",
        ),
        success(
            "test-006-if-unselected-overflow",
            if_unselected_plan(),
            15,
            "[[i32:7,i64:9]]",
        ),
        success(
            "test-007-arithmetic-comparison-cast",
            arithmetic_comparison_cast_plan(),
            34,
            "[[i32:14,i32:18,i64:22,bool:false,bool:true,bool:true,bool:false,bool:true,bool:true,bool:true]]",
        ),
        failure(
            "test-008-i32-overflow-add",
            overflow_plan("i32", "add", int(i32::MAX), int(1)),
            RunLimits::default(),
            "execution",
        ),
        failure(
            "test-009-i32-overflow-subtract",
            overflow_plan("i32", "subtract", int(i32::MIN), int(1)),
            RunLimits::default(),
            "execution",
        ),
        failure(
            "test-010-i32-overflow-multiply",
            overflow_plan("i32", "multiply", int(i32::MAX), int(2)),
            RunLimits::default(),
            "execution",
        ),
        failure(
            "test-011-i64-overflow-add",
            overflow_plan("i64", "add", long(i64::MAX), long(1)),
            RunLimits::default(),
            "execution",
        ),
        failure(
            "test-012-i64-overflow-subtract",
            overflow_plan("i64", "subtract", long(i64::MIN), long(1)),
            RunLimits::default(),
            "execution",
        ),
        failure(
            "test-013-i64-overflow-multiply",
            overflow_plan("i64", "multiply", long(i64::MAX), long(2)),
            RunLimits::default(),
            "execution",
        ),
        failure(
            "test-014-step-budget",
            literal_plan(),
            RunLimits {
                max_steps: 3,
                ..RunLimits::default()
            },
            "step_budget",
        ),
        failure(
            "test-015-whole-tree-step-precheck",
            if_unselected_plan(),
            RunLimits {
                max_steps: 14,
                ..RunLimits::default()
            },
            "step_budget",
        ),
        failure(
            "test-016-cell-budget",
            literal_plan(),
            RunLimits {
                max_output_cells: 1,
                ..RunLimits::default()
            },
            "output_cell_budget",
        ),
        success("test-017-empty-result", empty_result_plan(), 8, "[]"),
        success("test-018-empty-input", empty_input_plan(), 0, "[]"),
        success(
            "test-019-null-arithmetic-cast",
            null_arithmetic_cast_plan(),
            12,
            "[[null:i32,null:i64,null:i64]]",
        ),
        success(
            "test-020-nullable-cast-schema",
            nullable_cast_plan(),
            3,
            "[[i64:1]]",
        ),
    ]
}

fn check_standalone(case: &Case, text: &str, actual: &Trace) {
    let directory = repo_root().join("contrib/kloom/tests/l2s1");
    let path = directory.join(format!("{}.l2s1", case.name));
    let standalone = std::fs::read_to_string(&path)
        .unwrap_or_else(|error| panic!("read standalone corpus {}: {error}", path.display()));
    assert_eq!(text, standalone, "{}: standalone K input drift", case.name);
    let expected = std::fs::read_to_string(directory.join("expected.txt"))
        .expect("read standalone expected results");
    let line = format!(
        "{} {} {} {}",
        case.name, actual.status, actual.steps, actual.values
    );
    assert!(
        expected.lines().any(|candidate| candidate == line),
        "{}: standalone expected result is missing or stale: {line}",
        case.name
    );
}

#[test]
fn shared_l2s1_k_rust_semantics() {
    let mode = std::env::var("LOOM_PARITY").unwrap_or_else(|_| "rust".into());
    assert!(
        matches!(mode.as_str(), "rust" | "k" | "lean"),
        "unsupported LOOM_PARITY={mode}; expected rust, k or lean"
    );
    let mut lean_cases = Vec::new();
    for case in cases() {
        let encoded = case.plan.encode_to_vec();
        let program = Program::load(&encoded).unwrap_or_else(|error| {
            panic!("{}: Program::load rejected corpus plan: {error}", case.name)
        });
        assert_eq!(
            program.plan(),
            &case.plan,
            "{}: loaded Plan changed",
            case.name
        );
        let text = serialize(&program, &case.limits)
            .unwrap_or_else(|error| panic!("{}: {error}", case.name));
        let actual = rust_trace(&program, &case.limits);
        assert_eq!(actual, case.expected, "{}: Rust trace", case.name);
        check_standalone(&case, &text, &actual);
        if mode == "k" {
            let k = harness::k_trace(&text);
            assert_eq!(
                k, actual,
                "{}: K/Rust differential\nK input:\n{text}",
                case.name
            );
        }
        if mode == "lean" {
            lean_cases.push(
                lean::lean_check(&program, &case.limits, &actual, lean_cases.len() + 1)
                    .unwrap_or_else(|error| panic!("{}: {error}", case.name)),
            );
        }
        println!(
            "{} {} {} {} {}",
            case.name, mode, actual.status, actual.steps, actual.values
        );
    }
    if mode == "lean" {
        lean::run(&lean_cases);
    }
}

#[test]
fn serializer_rejects_unsupported_constructs_without_placeholders() {
    let named_plan = PlanBuilder::new().root(
        named(
            names(&["table"]),
            builder::schema(names(&["n"]), vec![integer32(false)]),
        ),
        names(&["n"]),
    );
    let named_program = Program::load(&named_plan.encode_to_vec()).unwrap();
    let error = serialize(&named_program, &RunLimits::default()).unwrap_err();
    assert!(error.contains("only VirtualTable"), "{error}");

    let float_plan = one_column(values(
        builder::schema(names(&["x"]), vec![float32()]),
        vec![vec![literal(LiteralType::Fp32(1.0))]],
    ));
    let float_program = Program::load(&float_plan.encode_to_vec()).unwrap();
    let error = serialize(&float_program, &RunLimits::default()).unwrap_err();
    assert!(error.contains("Fp32"), "{error}");

    let multi_if = if_then(
        vec![(bool_lit(true), int(1)), (bool_lit(false), int(2))],
        int(3),
    );
    let multi_if_plan = PlanBuilder::new().root(
        values(
            builder::schema(names(&["x"]), vec![integer32(false)]),
            vec![vec![multi_if]],
        ),
        names(&["x"]),
    );
    let multi_if_program = Program::load(&multi_if_plan.encode_to_vec()).unwrap();
    let error = serialize(&multi_if_program, &RunLimits::default()).unwrap_err();
    assert!(error.contains("exactly one branch"), "{error}");

    let identity_cast = cast(int(1), integer32(false));
    let identity_plan = PlanBuilder::new().root(
        values(
            builder::schema(names(&["x"]), vec![integer32(false)]),
            vec![vec![identity_cast]],
        ),
        names(&["x"]),
    );
    let identity_program = Program::load(&identity_plan.encode_to_vec()).unwrap();
    let error = serialize(&identity_program, &RunLimits::default()).unwrap_err();
    assert!(error.contains("cast i32 to i32"), "{error}");
}
