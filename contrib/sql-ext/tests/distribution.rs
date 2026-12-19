//! The golden plan is also exercised with --no-default-features.
use loom_sql::{
    distribution::{Program, MAX_PROGRAM},
    Cell, Limits,
};
use prost::Message;
use serde_json::json;
use substrait_prost::{plan_rel, rel::RelType, rel_common::EmitKind, Plan};

const PLAN: &[u8] = include_bytes!("fixtures/analyze.substrait");
const A: &[u8] = include_bytes!("../../../assets/program-distribution/sensor.bin");
const B: &[u8] = include_bytes!("../../../assets/program-distribution/sensor2.bin");

#[cfg(feature = "jit")]
#[test]
fn load_once_bind_many_inputs() {
    let p = Program::load(PLAN).unwrap();
    let limits = Limits::default();
    let run = |data: &[u8]| serde_json::to_value(p.run(Some(data), &limits).unwrap()).unwrap();
    assert_eq!(
        p.columns().unwrap(),
        ["samples", "low", "high", "total", "mean"]
    );
    assert_eq!(run(A), json!([[3, 20, 31, 75, 25.0]]));
    assert_eq!(run(B), json!([[4, 21, 50, 132, 33.0]]));
    assert_eq!(run(&[0; 20]), json!([[0, null, null, null, null]]));
    assert_eq!(run(&20_i32.to_le_bytes()), json!([[1, 20, 20, 20, 20.0]]));
    for input in [None, Some(&[][..]), Some(&A[..19]), Some(&A[..3])] {
        assert!(p.run(input, &limits).is_err());
    }
    let tight = Limits {
        max_steps: 4,
        ..limits
    };
    assert!(p.run(Some(A), &tight).is_err());
    assert_eq!(p.run(Some(A), &limits).unwrap()[0][0], Cell::Int(3));
}

#[test]
fn standalone_input_does_not_entitle_a_duckdb_scan() {
    let plan = loom_substrait_scan::validate_plan(PLAN, 0).unwrap();
    assert!(!plan.has_opaque_extensions());
    assert!(plan.authorize(&[], None).is_err());
    plan.authorize(&[], Some("sensor.bin")).unwrap();
    assert!(plan.check_capabilities().is_err());
    assert!(plan.bind(&[], Some("sensor.bin")).is_err());
}

#[test]
fn programs_are_checked_even_if_the_producer_name_matches() {
    for bytes in [
        b"SELECT 1".as_slice(),
        &PLAN[..PLAN.len() - 1],
        &vec![0; MAX_PROGRAM + 1],
        &[PLAN, &[0xf8, 0x07, 1]].concat(),
    ] {
        assert!(Program::load(bytes).is_err());
    }
    let change = |edit: fn(&mut Plan)| {
        let mut p = Plan::decode(PLAN).unwrap();
        edit(&mut p);
        assert!(Program::load(&p.encode_to_vec()).is_err());
    };
    change(|p| p.relations.push(p.relations[0].clone()));
    change(|p| p.expected_type_urls.clear());
    change(|p| p.version.as_mut().unwrap().producer = "loom-program/2".into());
    change(|p| p.extension_urns[0].urn = "extension:example:arithmetic".into());
    change(|p| p.extensions.swap(0, 1));
    change(|p| {
        let Some(plan_rel::RelType::Root(r)) = &mut p.relations[0].rel_type else {
            panic!()
        };
        let Some(RelType::Aggregate(a)) = &mut r.input.as_mut().unwrap().rel_type else {
            panic!()
        };
        a.measures[0].measure.as_mut().unwrap().invocation = 2;
    });
    change(|p| {
        let Some(plan_rel::RelType::Root(r)) = &mut p.relations[0].rel_type else {
            panic!()
        };
        let Some(RelType::Aggregate(a)) = &mut r.input.as_mut().unwrap().rel_type else {
            panic!()
        };
        let Some(RelType::Project(project)) = &mut a.input.as_mut().unwrap().rel_type else {
            panic!()
        };
        let Some(EmitKind::Emit(map)) = &mut project.common.as_mut().unwrap().emit_kind else {
            panic!()
        };
        map.output_mapping[0] = 0;
    });
}

#[test]
fn runtime_binary_can_inspect_and_run_but_never_compile() {
    use std::process::Command;
    let run = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_loom-runtime"))
            .env("PATH", "")
            .args(args)
            .output()
            .unwrap()
    };
    let info = run(&["inspect", "tests/fixtures/analyze.substrait"]);
    assert!(info.status.success(), "{info:?}");
    let info: serde_json::Value = serde_json::from_slice(&info.stdout).unwrap();
    assert!(info["backends"].get("interp").is_none());
    assert_eq!(info["input"]["min_rows"], 1);
    assert_eq!(info["input"]["row_steps"], 1);
    #[cfg(not(feature = "jit"))]
    assert_eq!(info["backends"]["jit"]["status"], "disabled");
    #[cfg(not(feature = "duckdb"))]
    assert_eq!(info["backends"]["duckdb"]["status"], "disabled");
    let output = run(&[
        "run",
        "tests/fixtures/analyze.substrait",
        "--input",
        "../../assets/program-distribution/sensor2.bin",
    ]);
    #[cfg(feature = "jit")]
    {
        assert!(output.status.success(), "{output:?}");
        let result: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(result["rows"], json!([[4, 21, 50, 132, 33.0]]));
    }
    #[cfg(not(feature = "jit"))]
    {
        assert!(!output.status.success());
        assert!(String::from_utf8_lossy(&output.stderr).contains("backend_unavailable"));
    }
    for args in [
        &["compile", "a.sql", "-o", "a.substrait"][..],
        &["run", "tests/fixtures/analyze.substrait", "--op", "stdin"],
        &["run", "tests/fixtures/analyze.substrait"],
    ] {
        let output = run(args);
        assert!(!output.status.success());
        assert!(output.stdout.is_empty());
    }
}

#[cfg(feature = "frontend")]
mod compiler {
    use super::*;
    use loom_sql::distribution::compile;
    #[test]
    fn portable_artifact_is_reproducible_without_data() {
        let sql = include_str!("../../../assets/program-distribution/analyze.sql");
        assert_eq!(compile(sql).unwrap(), PLAN);
        for sql in [
            "SELECT * FROM read_csv('secret')",
            "SELECT * FROM remote_data",
            "SELECT * FROM input_i32le a JOIN input_i32le b ON a.value=b.value",
            "WITH input_i32le(value) AS (VALUES (42)) SELECT * FROM input_i32le",
        ] {
            assert!(compile(sql).is_err(), "{sql}");
        }
    }

    #[cfg(feature = "jit")]
    #[test]
    fn stateful_decoder_is_reusable_and_checked() {
        let sql = include_str!("../examples/foozip.sql");
        let p = Program::load(&compile(sql).unwrap()).unwrap();
        let limits = Limits::default();
        let data = include_bytes!("../../../assets/foozip/sample.bin");
        assert_eq!(p.run(Some(data), &limits).unwrap(), [[Cell::Int(214)]]);
        assert_eq!(
            p.run(Some(&[104, 0, 0, 0, 2]), &limits).unwrap(),
            [[Cell::Int(210)]]
        );
        assert!(p.run(Some(&[255, 255, 255, 127, 1]), &limits).is_err());
        // A pinned scan cannot be relabelled to turn it into a portable read.
        let pinned = loom_sql::compile(sql, Some(data)).unwrap().to_substrait();
        let mut forged = Plan::decode(pinned.as_slice()).unwrap();
        forged.version.as_mut().unwrap().producer = "loom-program/1".into();
        assert!(Program::load(&forged.encode_to_vec()).is_err());
    }

    #[cfg(feature = "jit")]
    #[test]
    fn distributed_results_match_standalone_jit() {
        for sql in [
            include_str!("../examples/orders.sql"),
            include_str!("../examples/sequence.sql"),
            include_str!("../examples/clip.sql"),
            "SELECT TRUE AS ok",
        ] {
            let p = Program::load(&compile(sql).unwrap()).unwrap();
            let limits = Limits::default();
            assert!(p.run(Some(A), &limits).is_err());
            assert_eq!(
                p.run(None, &limits).unwrap(),
                loom_sql::compile(sql, None)
                    .unwrap()
                    .execute_with(&limits)
                    .unwrap()
            );
        }
    }
}
