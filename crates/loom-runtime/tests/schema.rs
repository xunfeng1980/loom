use loom_runtime::{
    builder::{self, cast, field, if_then, literal, project, values, PlanBuilder},
    proto::{
        expression::literal::LiteralType,
        r#type::{self as ty, Nullability},
        Type,
    },
    HostCatalog, Program, RunLimits,
};
use prost::Message;

fn integer32(nullable: bool) -> Type {
    Type {
        kind: Some(ty::Kind::I32(ty::I32 {
            nullability: nullability(nullable),
            ..Default::default()
        })),
    }
}

fn integer64(nullable: bool) -> Type {
    Type {
        kind: Some(ty::Kind::I64(ty::I64 {
            nullability: nullability(nullable),
            ..Default::default()
        })),
    }
}

fn nullability(nullable: bool) -> i32 {
    (if nullable {
        Nullability::Nullable
    } else {
        Nullability::Required
    }) as i32
}

fn load(plan: loom_runtime::proto::Plan) -> Result<Program, loom_runtime::Error> {
    Program::load(&plan.encode_to_vec())
}

fn output_nullability(program: &Program) -> i32 {
    let Some(ty::Kind::I64(ty)) = program.schema().types[0].kind.as_ref() else {
        panic!("expected i64 output")
    };
    ty.nullability
}

#[test]
fn narrowing_float_requires_arithmetic_and_reports_risk_without_a_function() {
    use loom_runtime::{Capability, HostPolicy, Risk};
    let input = values(
        builder::schema(vec!["seed".into()], vec![integer32(false)]),
        vec![vec![literal(LiteralType::I32(1))]],
    );
    let target = Type {
        kind: Some(ty::Kind::Fp32(ty::Fp32 {
            nullability: nullability(false),
            ..Default::default()
        })),
    };
    let expr = cast(literal(LiteralType::Fp64(3.25)), target);
    let program =
        load(PlanBuilder::new().root(project(input, vec![expr]).unwrap(), vec!["x".into()]))
            .unwrap();
    assert!(program.requirements().functions.is_empty());
    assert_eq!(
        program.requirements().capabilities,
        [Capability::Arithmetic].into()
    );
    assert_eq!(program.fallibility().risks, [Risk::NonFiniteFloat].into());
    assert!(HostPolicy::portable()
        .reject_fallible()
        .authorize(&program)
        .is_err());
    assert!(HostPolicy::only(&[]).unwrap().authorize(&program).is_err());
}

#[test]
fn cast_preserves_target_nullability() {
    let plan = PlanBuilder::new().root(
        values(
            builder::schema(vec!["x".into()], vec![integer64(true)]),
            vec![vec![cast(literal(LiteralType::I32(1)), integer64(true))]],
        ),
        vec!["x".into()],
    );
    let program = load(plan).unwrap();
    assert_eq!(output_nullability(&program), Nullability::Nullable as i32);
    assert_eq!(
        program
            .run(&HostCatalog::new(), &RunLimits::default())
            .unwrap_err()
            .code(),
        "backend_unavailable"
    );

    let rejected = PlanBuilder::new().root(
        values(
            builder::schema(vec!["x".into()], vec![integer64(false)]),
            vec![vec![cast(builder::null(integer32(true)), integer64(false))]],
        ),
        vec!["x".into()],
    );
    assert!(load(rejected).is_err());
}

#[test]
fn if_branches_require_equal_nullability() {
    let rejected = PlanBuilder::new().root(
        values(
            builder::schema(vec!["x".into()], vec![integer32(true)]),
            vec![vec![if_then(
                vec![(
                    literal(LiteralType::Boolean(true)),
                    builder::null(integer32(true)),
                )],
                literal(LiteralType::I32(0)),
            )]],
        ),
        vec!["x".into()],
    );
    assert!(load(rejected).is_err());
}

#[test]
fn identity_cast_can_unify_if_branch_nullability() {
    let input = values(
        builder::schema(vec!["seed".into()], vec![integer32(false)]),
        vec![vec![literal(LiteralType::I32(0))]],
    );
    let expression = if_then(
        vec![(
            literal(LiteralType::Boolean(true)),
            builder::null(integer32(true)),
        )],
        cast(field(0), integer32(true)),
    );
    let plan = PlanBuilder::new().root(
        project(input, vec![cast(expression, integer64(true))]).unwrap(),
        vec!["x".into()],
    );
    let program = load(plan).unwrap();
    assert_eq!(output_nullability(&program), Nullability::Nullable as i32);
    assert_eq!(
        program
            .run(&HostCatalog::new(), &RunLimits::default())
            .unwrap_err()
            .code(),
        "backend_unavailable"
    );
}
