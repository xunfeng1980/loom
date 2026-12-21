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

// Independent scalar oracle: compare discarded bits to half a BF16 ulp.
fn bf16(x: f32) -> f32 {
    let bits = x.to_bits();
    let hi = bits >> 16;
    let lo = bits & 0xffff;
    let up = lo > 0x8000 || (lo == 0x8000 && hi & 1 != 0);
    f32::from_bits((hi + u32::from(up)) << 16)
}

#[test]
fn simd_matrix_tiles_cover_small_widths_unaligned_rows_and_tails() {
    let allow = HostPolicy::portable();
    let limits = RunLimits::default();
    let fp64 = program(TensorOp::MatVec);
    let fp32 = program(TensorOp::MatVecF32);
    let low = program(TensorOp::MatVecBf16);
    for (rows, width) in [
        (1, 1),
        (2, 2),
        (3, 3),
        (5, 4),
        (7, 5),
        (4, 6),
        (31, 7),
        (32, 4096),
    ] {
        let a: Vec<_> = (0..rows * width)
            .map(|i| (i % 31) as f32 / 7.0 - 1.125)
            .collect();
        let b: Vec<_> = (0..width).map(|i| (i % 17) as f32 / 5.0 - 2.5).collect();
        let aa: Vec<_> = a.iter().copied().map(f64::from).collect();
        let bb: Vec<_> = b.iter().copied().map(f64::from).collect();
        let mut z = vec![0.; rows];
        fp64.run_authorized(&aa, &bb, &mut z, &limits, &allow)
            .unwrap();
        for (row, &got) in aa.chunks_exact(width).zip(&z) {
            let expected = row.iter().zip(&bb).fold(0.0, |acc, (&x, &y)| acc + x * y);
            assert_eq!(got.to_bits(), expected.to_bits());
        }
        for (p, round) in [(&fp32, false), (&low, true)] {
            let mut out = vec![0.; rows];
            p.run_f32_authorized(&a, &b, &mut out, &limits, &allow)
                .unwrap();
            for (row, got) in a.chunks_exact(width).zip(out) {
                let mut sums = [0.0f32; 4];
                for (j, (&x, &y)) in row.iter().zip(&b).enumerate() {
                    sums[j % 4] += if round { bf16(x) * bf16(y) } else { x * y };
                }
                let expected = (sums[0] + sums[2]) + (sums[1] + sums[3]);
                assert_eq!(got.to_bits(), expected.to_bits());
            }
        }
    }
}

#[test]
fn low_precision_is_explicit_and_rechecks_policy_and_byte_limits() {
    let low = program(TensorOp::MatVecBf16);
    let allowed = HostPolicy::portable();
    let limits = RunLimits {
        max_input_bytes: 20,
        max_output_bytes: 16,
        ..Default::default()
    };
    let even = 1.0 + 1.0 / 256.0;
    let odd = 1.0 + 3.0 / 256.0;
    let values = [even, odd, -even, -odd];
    let mut output = [0.; 4];
    low.run_f32_authorized(&values, &[1.], &mut output, &limits, &allowed)
        .unwrap();
    assert_eq!(output, [1., 1.015625, -1., -1.015625]);
    let old = output;
    let other = allowed
        .clone()
        .with_functions(&["loom_matvec_f32:list_list"])
        .unwrap();
    assert_eq!(
        low.run_f32_authorized(&values, &[1.], &mut output, &limits, &other)
            .unwrap_err()
            .code(),
        "policy_denied"
    );
    let short = RunLimits {
        max_input_bytes: 19,
        ..limits
    };
    assert_eq!(
        low.run_f32_authorized(&values, &[1.], &mut output, &short, &allowed)
            .unwrap_err()
            .code(),
        "input_budget"
    );
    assert!(low
        .run_f32_authorized(&values, &[f32::INFINITY], &mut output, &limits, &allowed)
        .is_err());
    assert!(program(TensorOp::MatVec)
        .run_f32_authorized(&values, &[1.], &mut output, &limits, &allowed)
        .is_err());
    assert!(low
        .run_authorized(&[1.], &[1.], &mut [0.], &limits, &allowed)
        .is_err());
    assert_eq!(output, old);
}
