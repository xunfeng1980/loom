#![cfg(feature = "jit")]

use loom_runtime::{
    builder::{self, field, PlanBuilder},
    proto::{
        expression::literal::LiteralType,
        r#type::{Kind, Nullability, I64},
        Type,
    },
    ExecutionUsage, HostPolicy, RunLimits, Stage, TransitionProgram, MAX_TRANSITION_EVENTS,
};
use prost::Message;

// Stage one adds the event to the state. Stage two proposes the event as the
// action and the doubled new state as its argument.
fn plan() -> Vec<u8> {
    let ty = Type {
        kind: Some(Kind::I64(I64 {
            nullability: Nullability::Required as i32,
            ..Default::default()
        })),
    };
    let mut b = PlanBuilder::new();
    let values = builder::values(
        builder::schema(vec!["total".into(), "delta".into()], vec![ty.clone(); 2]),
        vec![vec![builder::literal(LiteralType::I64(0)); 2]],
    );
    let add = b.function(
        "arithmetic",
        "add:i64_i64",
        vec![field(0), field(1)],
        ty.clone(),
    );
    let first = builder::project(values, vec![add, field(1)]).unwrap();
    let double = b.function(
        "arithmetic",
        "multiply:i64_i64",
        vec![field(0), builder::literal(LiteralType::I64(2))],
        ty,
    );
    let second = builder::project(first, vec![field(0), field(1), double]).unwrap();
    b.root(second, vec!["total".into(), "action".into(), "arg".into()])
        .encode_to_vec()
}

fn policy() -> HostPolicy {
    HostPolicy::only(&["arithmetic"]).unwrap()
}

fn program() -> TransitionProgram {
    TransitionProgram::load_authorized(&plan(), &policy()).unwrap()
}

#[test]
fn fold_matches_individual_steps_and_charges_every_stage() {
    let p = program();
    let cost = p.cost_per_event();
    assert_eq!(cost.steps, 12); // VALUES + 2 projects + 4 + 5 expression nodes
    assert_eq!(cost.input_bytes, 16);
    assert_eq!(cost.output_cells, 3);
    assert_eq!(cost.output_bytes, 24);
    let mut batch = p.start(&[10], RunLimits::default(), 3).unwrap();
    let mut single = program().start(&[10], RunLimits::default(), 3).unwrap();
    let events: &[&[i64]] = &[&[1], &[2], &[1]];
    let outputs = batch.fold(events, &policy(), &[1, 2]).unwrap();
    for (output, event) in outputs.iter().zip(events) {
        assert_eq!(*output, single.step(event, &policy(), &[1, 2]).unwrap());
    }
    assert_eq!(outputs[1].args, [26]);
    assert_eq!(outputs[2].state, [14]);
    assert_eq!(batch.state(), [14]);
    assert_eq!(batch.usage(), single.usage());
    assert_eq!(batch.usage().steps, 3 * cost.steps);
    assert_eq!(
        batch.step(&[1], &policy(), &[1]).unwrap_err().code(),
        "event_budget"
    );
    assert_eq!(batch.state(), [14]);
}

#[test]
fn denial_or_overflow_rolls_back_the_entire_batch_and_poisons_it() {
    for (second, code) in [
        (2, "action_denied"),
        (i64::MAX, "transition_execution"),
        (i64::MAX / 2, "transition_execution"),
    ] {
        let mut s = program().start(&[0], RunLimits::default(), 3).unwrap();
        let error = s.fold(&[&[1], &[second]], &policy(), &[1]).unwrap_err();
        assert_eq!(error.code(), code);
        assert_eq!(s.state(), [0]);
        assert_eq!(
            s.step(&[1], &policy(), &[1]).unwrap_err().code(),
            "transition_failed"
        );
    }
    let mut s = program().start(&[0], RunLimits::default(), 3).unwrap();
    let err = s
        .fold_checked(&[&[1], &[1]], &policy(), &[1], |o| o.args[0] <= 2)
        .unwrap_err();
    assert_eq!(err.code(), "action_denied");
    assert_eq!(s.state(), [0]);
}

#[test]
fn grants_are_rechecked_and_zero_is_not_an_implicit_action() {
    let denied = HostPolicy::only(&[]).unwrap();
    assert!(TransitionProgram::load_authorized(&plan(), &denied).is_err());
    let mut s = program().start(&[1], RunLimits::default(), 2).unwrap();
    s.step(&[1], &policy(), &[1]).unwrap();
    assert_eq!(
        s.step(&[1], &denied, &[1]).unwrap_err().code(),
        "policy_denied"
    );
    assert_eq!(s.state(), [2]);
    let mut s = program().start(&[1], RunLimits::default(), 2).unwrap();
    s.step(&[0], &policy(), &[0]).unwrap();
    assert_eq!(
        s.step(&[0], &policy(), &[]).unwrap_err().code(),
        "action_denied"
    );
}

#[test]
fn all_five_budgets_are_cumulative_and_shape_errors_fail_closed() {
    let c = program().cost_per_event();
    let defaults = RunLimits::default();
    for limits in [
        RunLimits {
            max_steps: c.steps,
            ..defaults
        },
        RunLimits {
            max_input_bytes: c.input_bytes,
            ..defaults
        },
        RunLimits {
            max_output_cells: c.output_cells,
            ..defaults
        },
        RunLimits {
            max_output_bytes: c.output_bytes,
            ..defaults
        },
        RunLimits {
            max_scratch_bytes: c.scratch_bytes,
            ..defaults
        },
    ] {
        let mut s = program().start(&[0], limits, 2).unwrap();
        s.step(&[1], &policy(), &[1]).unwrap();
        assert_eq!(
            s.step(&[1], &policy(), &[1]).unwrap_err().stage(),
            Stage::ResourceLimit
        );
        assert_eq!(s.state(), [1]);
        assert_eq!(s.usage(), c);
    }
    assert!(program().start(&[], defaults, 1).is_err());
    assert!(program().start(&[0, 0], defaults, 1).is_err());
    assert!(program().start(&[0], defaults, 0).is_err());
    assert!(program()
        .start(&[0], defaults, MAX_TRANSITION_EVENTS + 1)
        .is_err());
    let mut s = program().start(&[0], defaults, 2).unwrap();
    assert_eq!(
        s.step(&[1, 2], &policy(), &[1]).unwrap_err().code(),
        "transition_event_width"
    );
    assert_eq!(s.usage(), ExecutionUsage::default());
    let mut s = program().start(&[0], defaults, 1).unwrap();
    assert_eq!(
        s.fold(&[&[1], &[1]], &policy(), &[1]).unwrap_err().code(),
        "event_budget"
    );
    assert_eq!(s.usage(), ExecutionUsage::default());
}

#[test]
fn repeated_event_requires_a_granted_stop_before_exhaustion() {
    let mut s = program().start(&[0], RunLimits::default(), 4).unwrap();
    let first = s.repeat_until(&[1], 1, &policy(), &[1]).unwrap();
    assert_eq!(first.len(), 1);
    assert_eq!(s.state(), [1]);
    assert_eq!(
        s.repeat_until(&[1], 2, &policy(), &[1, 2])
            .unwrap_err()
            .code(),
        "event_budget"
    );
    assert_eq!(s.state(), [1]);
    assert_eq!(s.usage().steps, 4 * program().cost_per_event().steps);
}
