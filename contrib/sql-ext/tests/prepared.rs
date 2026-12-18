//! Exercise the same frozen programs with and without producer features.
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
fn prepared_views_rebind_without_carrying_authority_or_limits() {
    let p = Program::load(SENSOR).unwrap();
    let report = p.backend_capabilities();
    assert!(report.interp.supported());
    assert_eq!(report.jit.supported(), cfg!(feature = "jit"));
    assert_eq!(report.duckdb.supported(), cfg!(feature = "duckdb"));
    let backend = if cfg!(feature = "jit") {
        Backend::Jit
    } else {
        Backend::Interpreter
    };
    let q = p.prepare(Backend::Auto).unwrap();
    assert_eq!(q.backend(), backend);
    let limits = Limits::default();
    let grants = HostPolicy::only(&["decode", "compare", "aggregate"]).unwrap();
    let first = q.run_authorized(Some(A), &limits, &grants).unwrap();
    assert_eq!(first.backend, backend);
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
    assert_eq!(second.backend, backend);
    assert_eq!(json!(second.rows), json!([[4, 21, 50, 132, 33.0]]));
    assert_eq!(report, p.backend_capabilities());
}

#[test]
fn records_have_one_supported_backend_and_grants_precede_capability_checks() {
    let p = Program::load(PACKETS).unwrap();
    let support = p.backend_capabilities();
    for (backend, enabled, status) in [
        (Backend::Jit, cfg!(feature = "jit"), support.jit),
        (Backend::DuckDb, cfg!(feature = "duckdb"), support.duckdb),
    ] {
        if enabled {
            assert!(matches!(
                status,
                BackendCapability::Unsupported {
                    detail: Some(_),
                    ..
                }
            ));
        } else {
            assert!(matches!(status, BackendCapability::Disabled { .. }));
        }
        assert!(p.prepare(backend).is_err());
        let denied = p
            .run_authorized(None, backend, &Limits::default(), &HostPolicy::default())
            .unwrap_err();
        assert!(denied.is::<PolicyDenial>());
    }
    let q = p.prepare(Backend::Auto).unwrap();
    assert_eq!(q.backend(), Backend::Interpreter);
    let limits = Limits {
        max_steps: 139,
        ..Limits::default()
    };
    let short = Limits {
        max_steps: 138,
        ..limits
    };
    for _ in 0..2 {
        assert!(q.run(Some(&DATA[..DATA.len() - 1]), &limits).is_err());
        assert!(q.run(Some(DATA), &short).is_err());
        let denied = HostPolicy::only(&["decode", "compare", "boolean", "aggregate"]).unwrap();
        assert!(q
            .run_authorized(Some(DATA), &limits, &denied)
            .unwrap_err()
            .is::<PolicyDenial>());
        let out = q.run(Some(DATA), &limits).unwrap();
        assert_eq!(json!(out.rows), json!([[3, 25.0, 31]]));
    }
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
    let result = p
        .prepare(Backend::Interpreter)
        .unwrap()
        .run(Some(&data), &Limits::default())
        .unwrap();
    assert_eq!(json!(result.rows), json!([[0, null, null, null, null]]));
}

#[test]
fn concurrent_runs_never_share_cursors_or_policies() {
    let p = Program::load(PACKETS).unwrap();
    std::thread::scope(|scope| {
        for i in 0..8 {
            let p = &p;
            scope.spawn(move || {
                let q = p.prepare(Backend::Auto).unwrap();
                let limits = Limits::default();
                if i % 2 == 0 {
                    let r = q.run(Some(DATA), &limits).unwrap();
                    assert_eq!(json!(r.rows), json!([[3, 25.0, 31]]));
                } else {
                    assert!(q
                        .run_authorized(Some(DATA), &limits, &HostPolicy::default())
                        .unwrap_err()
                        .is::<PolicyDenial>());
                }
            });
        }
    });
}
