#![cfg(feature = "jit")]

use std::fs;
use std::io::Write;
use std::process::{Command, Output, Stdio};

use loom_ir_core::{
    indexed::{Kind, Plan},
    sidecar::{compute_chunk_hash, SidecarOverlay},
};
use loom_sql::distribution::compile_with_schema;
use serde_json::json;

const STATUS: &[u8] = include_bytes!("../../../assets/http-status.substrait");
const PAIR: &[u8] = include_bytes!("../../../assets/int32-pair.substrait");
const QUICKSTART: &[u8] = include_bytes!("../../../assets/quickstart.substrait");
const VARIABLE_SAMPLE: &[u8] =
    include_bytes!("../../../assets/program-distribution/kaitai/variable.bin");
const VARIABLE_SCHEMA: &str =
    include_str!("../../../assets/program-distribution/kaitai/variable.ksy");

fn aggregate_program() -> Vec<u8> {
    compile_with_schema(
        "SELECT count(*), sum(temperature), avg(temperature), max(humidity) FROM sensor WHERE temperature >= 20",
        VARIABLE_SCHEMA,
    )
    .unwrap()
}

fn loom() -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_loom"));
    cmd.env("PATH", "");
    cmd
}

fn run(program: &[u8], args: &[&str], input: &[u8]) -> Output {
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("case.substrait"), program).unwrap();
    let mut child = loom()
        .current_dir(dir.path())
        .args(["run", "case.substrait"])
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(input).unwrap();
    child.wait_with_output().unwrap()
}

fn reject(output: Output, message: &str) {
    assert!(!output.status.success(), "{output:?}");
    assert!(output.stdout.is_empty(), "{output:?}");
    assert!(
        String::from_utf8_lossy(&output.stderr).contains(message),
        "{output:?}"
    );
}

#[test]
#[expect(
    clippy::approx_constant,
    reason = "the frozen quickstart score is 2.718, not Euler’s number"
)]
fn quickstart_executes_with_jit_and_inspects() {
    let output = run(QUICKSTART, &[], b"");
    assert!(output.status.success(), "{output:?}");
    let actual: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(
        actual["columns"],
        json!(["flag", "id", "count", "ratio", "score", "name"])
    );
    assert_eq!(
        actual["rows"],
        serde_json::Value::Array(vec![
            json!([
                true,
                42,
                9999,
                3.140000104904175,
                2.718,
                "hello"
            ]);
            5
        ])
    );

    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("quickstart.substrait"), QUICKSTART).unwrap();
    let inspected = loom()
        .current_dir(dir.path())
        .args(["inspect", "quickstart.substrait"])
        .output()
        .unwrap();
    assert!(inspected.status.success(), "{inspected:?}");
    let report: serde_json::Value = serde_json::from_slice(&inspected.stdout).unwrap();
    assert_eq!(report["profile"], "substrait-l2core/1");
    assert_eq!(
        report["hash"],
        "be3bd8a96ad965da7b0a054927481127c18e706f9332c49d48674e75d08d147a"
    );
    assert_eq!(report["static_bounds"]["max_output_cells"], 30);
    reject(
        run(QUICKSTART, &["--input", "missing"], b""),
        "unexpected_input",
    );
}

#[test]
fn pair_record_input_decodes_little_endian_rows() {
    let output = run(PAIR, &["--input", "-"], &[42, 0, 0, 0, 249, 255, 255, 255]);
    assert!(output.status.success(), "{output:?}");
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&output.stdout).unwrap(),
        json!({"columns": ["value"], "rows": [[42], [-7]]})
    );

    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("pair.substrait"), PAIR).unwrap();
    fs::write(
        dir.path().join("numbers"),
        [1_i32, 2].map(|n| n.to_le_bytes()).concat(),
    )
    .unwrap();
    let output = loom()
        .current_dir(dir.path())
        .args(["run", "pair.substrait", "--input", "numbers"])
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&output.stdout).unwrap(),
        json!({"columns": ["value"], "rows": [[1], [2]]})
    );
}

#[test]
fn streaming_file_and_stdin_match_across_chunk_sizes() {
    let input = VARIABLE_SAMPLE.repeat(3);
    for chunk in [1, 3, 65_533, 65_536] {
        let chunk = chunk.to_string();
        let max_input = input.len().to_string();
        let output = run(
            &aggregate_program(),
            &[
                "--input",
                "-",
                "--stream",
                "--chunk-bytes",
                &chunk,
                "--max-record-bytes",
                "35",
                "--max-input-bytes",
                &max_input,
            ],
            &input,
        );
        assert!(output.status.success(), "{output:?}");
        let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(report["rows"], json!([[9, 603, 67.0, 100]]));
    }

    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("aggregate.substrait"), aggregate_program()).unwrap();
    fs::write(dir.path().join("input.bin"), &input).unwrap();
    let output = loom()
        .current_dir(dir.path())
        .args([
            "run",
            "aggregate.substrait",
            "--input",
            "input.bin",
            "--stream",
            "--chunk-bytes",
            "65533",
            "--max-record-bytes",
            "35",
        ])
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["rows"], json!([[9, 603, 67.0, 100]]));
}

#[test]
fn stream_preflight_rejects_unsupported_plans_before_opening_input() {
    let output = run(PAIR, &["--input", "missing", "--stream"], b"");
    assert!(!String::from_utf8_lossy(&output.stderr).contains("open missing"));
    reject(output, "backend_unavailable");
    reject(
        run(PAIR, &["--input", "-", "--chunk-bytes", "1"], b""),
        "loom run PROGRAM.substrait",
    );
    reject(run(PAIR, &["--stream"], b""), "requires --input");
}

#[test]
fn prefixed_stream_matches_buffered_across_chunks() {
    let input = include_bytes!("../../../assets/program-distribution/kaitai/packets.bin");
    let prefixed = compile_with_schema(
        "SELECT count(*), avg(temperature), max(temperature) FROM sensor WHERE temperature >= 20",
        include_str!("../../../assets/program-distribution/kaitai/sensor.ksy"),
    )
    .unwrap();
    let buffered = run(&prefixed, &["--input", "-"], input);
    assert!(buffered.status.success(), "{buffered:?}");
    for chunk in ["1", "2", "31", "1048576"] {
        let args = ["--input", "-", "--stream", "--chunk-bytes", chunk];
        let streamed = run(&prefixed, &args, input);
        assert!(streamed.status.success(), "{streamed:?}");
        assert_eq!(streamed.stdout, buffered.stdout);
        reject(
            run(&prefixed, &args, &input[..input.len() - 1]),
            "truncated",
        );
    }
}

#[test]
fn invalid_inputs_and_limits_never_emit_rows() {
    let input = [1_i32, 2].map(i32::to_le_bytes).concat();
    reject(run(PAIR, &[], b""), "missing_input");
    reject(run(PAIR, &["--input", "-"], &[1, 2, 3]), "execution");
    for (flag, value, expected) in [
        ("--max-input-bytes", "7", "input_budget"),
        ("--max-steps", "0", "resource_limit"),
        ("--max-cells", "0", "output_cell_budget"),
        ("--max-bytes", "0", "output_byte_budget"),
    ] {
        reject(run(PAIR, &["--input", "-", flag, value], &input), expected);
    }
}

#[test]
fn malformed_plans_are_rejected_before_opening_input() {
    for (program, message) in [
        (b"(artifact_version: 1)".as_slice(), "invalid_protobuf"),
        (b"L2IR\x01\x00".as_slice(), "invalid_protobuf"),
        (b"LIX1{}".as_slice(), "invalid_protobuf"),
    ] {
        let output = run(program, &["--input", "missing"], b"");
        assert!(!String::from_utf8_lossy(&output.stderr).contains("open missing"));
        reject(output, message);
    }
}

#[test]
fn retired_commands_and_run_options_are_rejected() {
    for command in ["gen-ir", "convert", "verify-l2core"] {
        reject(
            loom().args([command, "case.substrait"]).output().unwrap(),
            "unknown command",
        );
    }
    for args in [
        &["--allow-bytes", "12"][..],
        &["--ir", "other.substrait"][..],
        &["--op", "text", "HTTP/1.1 200"][..],
        &["--dry-run"][..],
        &["--backend", "interp"][..],
    ] {
        reject(run(STATUS, args, b""), "loom run PROGRAM.substrait");
    }
}

#[test]
fn generated_parquet_sidecar_matches_fixed_bytes_and_hashes() {
    let original = include_bytes!("../../../assets/data.parquet");
    let expected = include_bytes!("../../../assets/data.parquet.substrait");
    assert_eq!(
        compute_chunk_hash(original),
        "blake3:c948287cd58d71ab6621d461700c1700194e949de3cc4421e81fd331a0b6213d"
    );
    assert_eq!(
        compute_chunk_hash(expected),
        "blake3:9ec62da714ba086486a8eec03c581966da2d0df505c8756a674ac624ecc69b5e"
    );

    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::write(root.join("input.parquet"), original).unwrap();
    let result = loom()
        .current_dir(root)
        .args(["sidecar", "generate", "input.parquet"])
        .output()
        .unwrap();
    assert!(result.status.success(), "{result:?}");
    assert_eq!(fs::read(root.join("input.parquet")).unwrap(), original);
    let bytes = fs::read(root.join("input.parquet.substrait")).unwrap();
    assert_eq!(bytes, expected);

    let overlay = SidecarOverlay::decode(&bytes).unwrap();
    let (plan, rows) = Plan::verified(&overlay).unwrap();
    assert_eq!(rows, 5);
    assert_eq!(
        plan.fields
            .iter()
            .map(|field| (field.name.as_str(), field.kind, field.nullable))
            .collect::<Vec<_>>(),
        [
            ("id", Kind::I32, true),
            ("amount", Kind::I64, false),
            ("ratio32", Kind::F32, false),
            ("ratio64", Kind::F64, false),
            ("name", Kind::Utf8, true),
        ]
    );
    assert_eq!(overlay.bindings.len(), 1);
    assert_eq!(
        overlay.bindings[0].content_hash,
        compute_chunk_hash(original)
    );
    assert_eq!(overlay.bindings[0].ir_identity, overlay.plan_hash());
}

#[test]
fn kernel_sidecar_embed_routes_are_gone() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let original = include_bytes!("../../../assets/data.parquet");
    fs::write(root.join("input.parquet"), original).unwrap();
    for mode in ["embed", "embed-external"] {
        reject(
            loom()
                .current_dir(root)
                .args(["sidecar", mode, "input.parquet"])
                .output()
                .unwrap(),
            "USAGE: loom sidecar generate",
        );
        assert_eq!(fs::read(root.join("input.parquet")).unwrap(), original);
        assert!(!root.join("input.parquet.substrait").exists());
    }
}

#[test]
fn sensor_task_requires_a_substrait_program_before_accessing_data() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let source = include_bytes!("../../../assets/sensor-report/detect.plan");
    fs::write(root.join("detect.plan"), source).unwrap();
    fs::write(
        root.join("task.json"),
        include_str!("../../../assets/sensor-report/task.json"),
    )
    .unwrap();
    fs::write(
        root.join("policy.json"),
        include_str!("../../../assets/sensor-report/policy.json"),
    )
    .unwrap();
    let result = loom()
        .current_dir(root)
        .args(["verify", "--plan", "task.json", "--policy", "policy.json"])
        .output()
        .unwrap();
    assert!(result.status.success(), "{result:?}");
    let audit: serde_json::Value = serde_json::from_slice(&result.stdout).unwrap();
    assert_eq!(audit["verified"], true);
    assert_eq!(audit["file_bytes_read"], 0);
    assert_eq!(audit["network_requests"], 0);

    let mut malformed = source.to_vec();
    malformed.push(0);
    fs::write(root.join("detect.plan"), malformed).unwrap();
    let result = loom()
        .current_dir(root)
        .args(["execute", "--plan", "task.json", "--policy", "policy.json"])
        .output()
        .unwrap();
    assert!(!result.status.success());
    let audit: serde_json::Value = serde_json::from_slice(&result.stdout).unwrap();
    assert_eq!(audit["violations"], serde_json::json!(["invalid_ir"]));
    assert_eq!(audit["file_bytes_read"], 0);
    assert_eq!(audit["network_requests"], 0);
}
