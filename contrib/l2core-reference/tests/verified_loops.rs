//! Exercise the same program through the verifier and the interpreter.
use arrow_array::{Array, Int32Array};
use l2core_reference::full_verifier::{verify_l2_core, FullVerificationCode};
use l2core_reference::l2_core::{
    Capability, L2CoreProgram, L2CoreStmt as Stmt, L2DataType, OutputBuilderCapability,
    ResourceBudget, ScalarExpr as Expr, ScalarValue,
};
use l2core_reference::l2core_interp::{interpret_l2core, InputSlices, InterpError};

fn program(body: Vec<Stmt>, rows: u64) -> L2CoreProgram {
    L2CoreProgram {
        artifact_version: 1,
        required_features: vec![],
        optional_features: vec![],
        capabilities: vec![Capability::OutputBuilder(OutputBuilderCapability {
            id: "out".into(),
            arrow_type: L2DataType::Int32,
            nullable: true,
            max_events: rows,
        })],
        resource_budget: ResourceBudget::bounded_rows(rows),
        body,
    }
}

fn append() -> Stmt {
    Stmt::AppendValue {
        builder: "out".into(),
        value: Expr::Const(ScalarValue::Int32(42)),
    }
}

fn range(index: &str, count: u64, body: Vec<Stmt>) -> Stmt {
    Stmt::ForRange {
        index: index.into(),
        start: Expr::u64(0),
        end: Expr::u64(count),
        body,
    }
}

fn check(p: &L2CoreProgram) -> Int32Array {
    let report = verify_l2_core(p);
    assert!(report.is_ok(), "{:?}", report.diagnostics());
    let columns = interpret_l2core(p, &InputSlices::new()).unwrap();
    Int32Array::from(columns[0].data.clone())
}

fn over_budget(p: &L2CoreProgram) {
    let report = verify_l2_core(p);
    assert!(report.facts().is_none());
    assert_eq!(
        report.first_error().unwrap().code,
        FullVerificationCode::ResourceBudgetExceeded
    );
    assert!(interpret_l2core(p, &InputSlices::new()).is_err());
}

#[test]
fn nested_loops_charge_each_execution_and_reset_for_siblings() {
    let mut p = program(
        vec![
            range("i", 2, vec![range("j", 2, vec![append()])]),
            range(
                "i",
                1,
                vec![Stmt::AppendNull {
                    builder: "out".into(),
                }],
            ),
        ],
        5,
    );
    p.resource_budget.max_steps = 9;
    let arr = check(&p);
    assert_eq!(arr.len(), 5);
    assert!(arr.is_null(4));
    p.resource_budget.max_steps = 8;
    over_budget(&p);
    p.resource_budget.max_steps = 9;
    p.resource_budget.max_builder_events = 4;
    over_budget(&p);
    p.resource_budget.max_builder_events = 5;
    let Capability::OutputBuilder(b) = &mut p.capabilities[0] else {
        unreachable!()
    };
    b.max_events = 1;
    over_budget(&p);
}

#[test]
fn zero_trip_and_mutually_exclusive_branches_use_reachable_costs() {
    let mut p = program(
        vec![
            range("z", 0, vec![append()]),
            range(
                "i",
                3,
                vec![Stmt::If {
                    cond: Expr::Lt(Box::new(Expr::var("i")), Box::new(Expr::u64(2))),
                    then_body: vec![append()],
                    else_body: vec![Stmt::AppendNull {
                        builder: "out".into(),
                    }],
                }],
            ),
        ],
        3,
    );
    p.resource_budget.max_steps = 8;
    let arr = check(&p);
    assert_eq!(arr.len(), 3);
    assert_eq!(arr.null_count(), 1);
    p.resource_budget.max_builder_events = 2;
    over_budget(&p);
}

#[test]
fn cursor_starts_at_zero_and_advances_by_the_verified_stride() {
    let mut p = program(
        vec![Stmt::CursorLoop {
            cursor: "c".into(),
            limit: Expr::u64(5),
            progress: Expr::Add(Box::new(Expr::var("c")), Box::new(Expr::u64(2))),
            body: vec![Stmt::If {
                cond: Expr::Eq(Box::new(Expr::var("c")), Box::new(Expr::u64(2))),
                then_body: vec![Stmt::AppendNull {
                    builder: "out".into(),
                }],
                else_body: vec![append()],
            }],
        }],
        5,
    );
    p.resource_budget.max_steps = 7;
    p.resource_budget.max_builder_events = 3;
    let a = check(&p);
    assert_eq!(a.len(), 3);
    assert!(a.is_valid(0) && a.is_null(1) && a.is_valid(2));
    p.resource_budget.max_builder_events = 2;
    over_budget(&p);
    for bad in [
        Expr::u64(1),
        Expr::Add(Box::new(Expr::var("c")), Box::new(Expr::u64(0))),
    ] {
        let Stmt::CursorLoop { progress, .. } = &mut p.body[0] else {
            unreachable!()
        };
        *progress = bad;
        assert_eq!(
            verify_l2_core(&p).first_error().unwrap().code,
            FullVerificationCode::NonMonotoneCursorLoop
        );
        assert!(interpret_l2core(&p, &InputSlices::new()).is_err());
    }
}

#[test]
fn nested_execution_count_overflow_is_rejected_even_at_max_budget() {
    let p = program(
        vec![range(
            "i",
            1 << 32,
            vec![range("j", 1 << 32, vec![append()])],
        )],
        u64::MAX,
    );
    assert_eq!(
        verify_l2_core(&p).first_error().unwrap().code,
        FullVerificationCode::ResourceBudgetExceeded
    );
}

#[test]
fn zero_step_limit_is_a_real_limit() {
    let mut p = program(vec![append()], 1);
    p.resource_budget.max_steps = 0;
    assert!(matches!(
        interpret_l2core(&p, &InputSlices::new()),
        Err(InterpError::StepBudgetExceeded(0))
    ));
}

#[test]
#[ignore = "requires the compiled K definition; enforced by kloom-diff.sh"]
fn cursor_stride_matches_k_trace() {
    use l2core_reference::kloom_harness::{kloom_trace_for_program, KOracleOutcome};
    let p = program(
        vec![Stmt::CursorLoop {
            cursor: "cursor".into(),
            limit: Expr::u64(5),
            progress: Expr::Add(Box::new(Expr::var("cursor")), Box::new(Expr::u64(2))),
            body: vec![append()],
        }],
        16,
    );
    let array = check(&p);
    assert_eq!(array.len(), 3);
    let outcome = kloom_trace_for_program(&p).unwrap();
    let KOracleOutcome::ProducedTrace(trace) = outcome else {
        panic!("K did not produce a trace: {outcome:?}");
    };
    let mut expected = vec!["append-value:out:int32".to_string(); array.len()];
    expected.push("terminal:finished".into());
    assert_eq!(trace, expected);
}

#[test]
fn empty_range_does_not_define_a_scalar() {
    let p = program(
        vec![
            range(
                "i",
                0,
                vec![Stmt::LetScalar {
                    name: "never".into(),
                    expr: Expr::Const(ScalarValue::Int32(1)),
                }],
            ),
            Stmt::AppendValue {
                builder: "out".into(),
                value: Expr::var("never"),
            },
        ],
        1,
    );
    assert_eq!(
        verify_l2_core(&p).first_error().unwrap().code,
        FullVerificationCode::UnknownVariable
    );
    assert!(matches!(
        interpret_l2core(&p, &InputSlices::new()),
        Err(InterpError::UnboundVar(_))
    ));
}
