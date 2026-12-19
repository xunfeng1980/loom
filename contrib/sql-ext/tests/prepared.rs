//! Exercise frozen programs with and without producer features.
use loom_ir_core::execution::{BackendSupport, StageError};
use loom_sql::{
    distribution::{BackendCapability, HostPolicy, PolicyDenial, Program},
    Backend, Limits,
};
use serde_json::json;
use std::process::Command;

const SENSOR: &[u8] = include_bytes!("fixtures/analyze.substrait");
const A: &[u8] = include_bytes!("../../../assets/program-distribution/sensor.bin");
const B: &[u8] = include_bytes!("../../../assets/program-distribution/sensor2.bin");
const PACKETS: &[u8] = include_bytes!("../../../conformance/v1/plans/packets.substrait");
const DATA: &[u8] = include_bytes!("../../../assets/program-distribution/kaitai/packets.bin");

#[test]
fn shared_backend_support_preserves_the_public_wire() {
    let cases = [
        (
            BackendSupport::Supported {
                max_input_rows: Some(7),
            },
            json!({"status": "supported", "max_input_rows": 7}),
        ),
        (
            BackendSupport::Disabled { reason: "off" },
            json!({"status": "disabled", "reason": "off"}),
        ),
        (
            BackendSupport::Unsupported {
                reason: "shape".into(),
                detail: Some("detail"),
            },
            json!({"status": "unsupported", "reason": "shape", "detail": "detail"}),
        ),
        (
            BackendSupport::Error {
                reason: "failed".into(),
            },
            json!({"status": "error", "reason": "failed"}),
        ),
    ];
    for (support, expected) in cases {
        let compatibility: BackendCapability = support;
        assert_eq!(serde_json::to_value(compatibility).unwrap(), expected);
    }
}

#[test]
fn preflight_errors_have_a_shared_stage_without_changing_text() {
    let p = Program::load(PACKETS).unwrap();
    let support = p.backend_capabilities().jit;
    let expected = match &support {
        BackendCapability::Disabled { reason } => (*reason).to_owned(),
        BackendCapability::Unsupported { reason, .. } | BackendCapability::Error { reason } => {
            reason.clone()
        }
        BackendCapability::Supported { .. } => panic!("record JIT unexpectedly supported"),
    };
    let expected_chain = match &support {
        BackendCapability::Unsupported {
            reason,
            detail: Some(detail),
        } => format!("{reason}: {detail}"),
        _ => expected.clone(),
    };
    let expected_code = match &support {
        BackendCapability::Error { .. } => "preflight",
        _ => "capability",
    };
    let error = p.prepare(Backend::Jit).unwrap_err();
    assert_eq!(error.to_string(), expected);
    assert_eq!(format!("{error:#}"), expected_chain);
    assert_eq!(
        error.downcast_ref::<StageError>().unwrap().code(),
        expected_code
    );
}

#[test]
fn interpreter_and_unsupported_auto_are_unavailable() {
    for plan in [SENSOR, PACKETS] {
        let p = Program::load(plan).unwrap();
        let error = p.prepare(Backend::Interpreter).unwrap_err();
        assert!(error.to_string().contains("backend_unavailable"));
    }
    let p = Program::load(SENSOR).unwrap();
    assert!(p
        .run_with_backend(Some(A), Backend::Interpreter, &Limits::default())
        .unwrap_err()
        .to_string()
        .contains("backend_unavailable"));
    let p = Program::load(PACKETS).unwrap();
    let error = p.prepare(Backend::Auto).unwrap_err();
    assert!(error.to_string().contains("backend_unavailable"));
    let error = p.run(Some(DATA), &Limits::default()).unwrap_err();
    assert!(error.to_string().contains("backend_unavailable"));
}

#[cfg(feature = "jit")]
#[test]
fn prepared_views_rebind_without_carrying_authority_or_limits() {
    let p = Program::load(SENSOR).unwrap();
    let report = p.backend_capabilities();
    assert!(report.jit.supported());
    assert_eq!(report.duckdb.supported(), cfg!(feature = "duckdb"));
    let q = p.prepare(Backend::Auto).unwrap();
    assert_eq!(q.backend(), Backend::Jit);
    let limits = Limits::default();
    let grants = HostPolicy::only(&["decode", "compare", "aggregate"]).unwrap();
    let first = q.run_authorized(Some(A), &limits, &grants).unwrap();
    assert_eq!(first.backend, Backend::Jit);
    assert_eq!(json!(first.rows), json!([[3, 20, 31, 75, 25.0]]));
    let denied = q
        .run_authorized(Some(&[]), &limits, &HostPolicy::default())
        .unwrap_err();
    assert!(denied.is::<PolicyDenial>());
    assert!(q.run(None, &limits).is_err());
    assert!(q.run(Some(&A[..3]), &limits).is_err());
    assert!(q
        .run(
            Some(B),
            &Limits {
                max_steps: 5,
                ..limits
            }
        )
        .is_err());
    let second = q.run_authorized(Some(B), &limits, &grants).unwrap();
    assert_eq!(second.backend, Backend::Jit);
    assert_eq!(json!(second.rows), json!([[4, 21, 50, 132, 33.0]]));
    assert_eq!(report, p.backend_capabilities());
}

#[cfg(not(feature = "jit"))]
#[test]
fn automatic_sensor_execution_reports_missing_jit() {
    let p = Program::load(SENSOR).unwrap();
    let error = p.prepare(Backend::Auto).unwrap_err();
    assert!(error.to_string().contains("backend_unavailable"));
    assert!(format!("{error:#}").contains("LLVM JIT not enabled"));
}

#[test]
fn preflight_never_opens_an_input_or_starts_an_unsupported_backend() {
    let call = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_loom-runtime"))
            .env("PATH", "")
            .env("DUCKDB_CLI", "no-db")
            .args(args)
            .output()
            .unwrap()
    };
    let plan = "../../conformance/v1/plans/packets.substrait";
    let inspect = call(&["inspect", plan]);
    assert!(inspect.status.success(), "{inspect:?}");
    let info: serde_json::Value = serde_json::from_slice(&inspect.stdout).unwrap();
    assert!(info["backends"].get("interp").is_none());
    for (name, enabled) in [
        ("jit", cfg!(feature = "jit")),
        ("duckdb", cfg!(feature = "duckdb")),
        ("duckdb-native", cfg!(feature = "duckdb-native")),
    ] {
        let report = &info["backends"][name];
        assert_eq!(
            report["status"],
            if enabled { "unsupported" } else { "disabled" }
        );
        let args = [
            "run",
            plan,
            "--backend",
            name,
            "--input",
            "missing-do-not-open.bin",
        ];
        let fail = call(&args);
        assert!(!fail.status.success() && fail.stdout.is_empty());
        let message = String::from_utf8_lossy(&fail.stderr);
        assert!(
            message.contains(report["reason"].as_str().unwrap()),
            "{message}"
        );
        assert!(!message.contains("missing-do-not-open"), "{message}");
        let denied = call(&[&args[..], &["--allow", "none"]].concat());
        assert!(String::from_utf8_lossy(&denied.stderr).contains("capability denied"));
    }
}

#[cfg(feature = "duckdb")]
#[test]
fn duckdb_dynamic_limit_is_distinct_from_static_support() {
    let p = Program::load(SENSOR).unwrap();
    let cap = p.backend_capabilities();
    let n = loom_substrait_scan::duckdb::MAX_BUFFER_ROWS;
    assert_eq!(
        cap.duckdb,
        BackendCapability::Supported {
            max_input_rows: Some(n)
        }
    );
    let q = p.prepare(Backend::DuckDb).unwrap();
    let data = vec![0; (n + 1) * 4];
    let error = q.run(Some(&data), &Limits::default()).unwrap_err();
    assert_eq!(error.to_string(), "DuckDB decoded input row limit exceeded");
    assert_eq!(p.backend_capabilities(), cap);
}

#[cfg(feature = "jit")]
#[test]
fn concurrent_runs_never_share_cursors_or_policies() {
    let p = Program::load(SENSOR).unwrap();
    std::thread::scope(|scope| {
        for i in 0..8 {
            let p = &p;
            scope.spawn(move || {
                let q = p.prepare(Backend::Auto).unwrap();
                let limits = Limits::default();
                if i % 2 == 0 {
                    let r = q.run(Some(A), &limits).unwrap();
                    assert_eq!(json!(r.rows), json!([[3, 20, 31, 75, 25.0]]));
                } else {
                    assert!(q
                        .run_authorized(Some(A), &limits, &HostPolicy::default())
                        .unwrap_err()
                        .is::<PolicyDenial>());
                }
            });
        }
    });
}
