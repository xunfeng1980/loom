#![cfg(feature = "jit")]
use loom_runtime::{HostPolicy, RunLimits, TensorOp, TensorProgram};

fn program(op: TensorOp) -> TensorProgram {
    TensorProgram::load_authorized(&TensorProgram::encode(op), &HostPolicy::portable()).unwrap()
}

#[test]
fn tensor_wire_and_grants_are_closed() {
    for op in TensorOp::ALL {
        let mut bytes = TensorProgram::encode(op);
        let allowed = HostPolicy::only(&["arithmetic"])
            .unwrap()
            .with_functions(&[&op.signature()])
            .unwrap();
        assert!(TensorProgram::load_authorized(&bytes, &allowed).is_ok());
        for deny in [
            HostPolicy::only(&[]).unwrap(),
            HostPolicy::portable().with_functions(&[]).unwrap(),
            HostPolicy::portable().with_columns(&["x"]).unwrap(),
            HostPolicy::portable().reject_fallible(),
        ] {
            assert_eq!(
                TensorProgram::load_authorized(&bytes, &deny)
                    .err()
                    .unwrap()
                    .code(),
                "policy_denied"
            );
        }
        bytes.extend([0xf8, 0x01, 0x01]);
        assert_eq!(
            TensorProgram::load_authorized(&bytes, &allowed)
                .err()
                .unwrap()
                .code(),
            "invalid_tensor_plan"
        );
    }
}

#[test]
fn matvec_checks_warm_calls_before_publishing() {
    let p = program(TensorOp::MatVec);
    let x = [1., 2., 3., 4., 5., 6.];
    let y = [2., -1., 3.];
    let mut z = [0.; 2];
    let allow = HostPolicy::portable();
    let limits = RunLimits::default();
    p.run_authorized(&x, &y, &mut z, &limits, &allow).unwrap();
    assert_eq!(z, [9., 21.]);
    assert!(p.run_authorized(&x, &y, &mut z, &limits, &allow).unwrap());
    let deny = allow
        .clone()
        .with_functions(&["loom_delta:list_list"])
        .unwrap();
    assert_eq!(
        p.run_authorized(&x, &y, &mut z, &limits, &deny)
            .unwrap_err()
            .code(),
        "policy_denied"
    );
    for limit in [
        RunLimits {
            max_steps: 23,
            ..limits
        },
        RunLimits {
            max_input_bytes: 71,
            ..limits
        },
        RunLimits {
            max_output_bytes: 15,
            ..limits
        },
        RunLimits {
            max_output_cells: 1,
            ..limits
        },
        RunLimits {
            max_scratch_bytes: 0,
            ..limits
        },
    ] {
        assert!(p.run_authorized(&x, &y, &mut z, &limit, &allow).is_err());
    }
    for invalid in [&x[..5], &[1., 1., 1., 1., 1., f64::NAN], &[0.; 3]] {
        assert!(p
            .run_authorized(invalid, &y, &mut z, &limits, &allow)
            .is_err());
    }
    assert_eq!(z, [9., 21.]);
}

#[test]
fn attention_handles_full_history_and_stable_softmax() {
    let p = program(TensorOp::Attention);
    let mut q = [0.; 512];
    q[0] = 1000.;
    let mut history = vec![0.; 64 * 512];
    for frame in history.chunks_mut(512) {
        frame[0] = 1000.;
        frame[256..].fill(4.);
    }
    let mut z = [0.; 256];
    let run = |k: &[f64], out: &mut [f64]| {
        p.run_authorized(&q, k, out, &RunLimits::default(), &HostPolicy::portable())
    };
    run(&history, &mut z).unwrap();
    assert_eq!(z, [2.; 256]);
    assert!(run(&history[1..], &mut z).is_err());
    assert!(run(&[0.; 65 * 512], &mut z).is_err());
    assert!(run(&[], &mut z).is_err());
}

#[test]
fn delta_and_rotary_reject_malformed_state() {
    let mut history = vec![0.; 64 * 257];
    let p = program(TensorOp::Delta);
    let mut z = [0.; 385];
    let run = |k: &[f64], out: &mut [f64]| {
        p.run_authorized(
            &[0.; 644],
            k,
            out,
            &RunLimits::default(),
            &HostPolicy::portable(),
        )
    };
    run(&history, &mut z).unwrap();
    assert!((z[256] + std::f64::consts::LN_2).abs() < 1e-12);
    history[256] = -1.;
    assert!(run(&history, &mut z).is_err());
    assert!(run(&[0.; 65 * 257], &mut z).is_err());
    let mut gamma = [0.; 257];
    gamma[256] = 64.;
    assert!(program(TensorOp::Rope)
        .run_authorized(
            &[0.; 256],
            &gamma,
            &mut [0.; 256],
            &RunLimits::default(),
            &HostPolicy::portable()
        )
        .is_err());
}
