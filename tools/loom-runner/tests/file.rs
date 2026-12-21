#![cfg(feature = "jit")]

use serde_json::{json, Value};
use std::io::Write;
use std::process::{Command, Output, Stdio};

const PLAN: &str = "assets/foozip/foozip.substrait";
const DATA: &str = "assets/foozip/sample.bin";
const SUM: &str = "assets/foozip/filtered-total.substrait";
const PARQUET: &str = "assets/data.parquet";
const INDEX: &str = "assets/data.parquet.substrait";

fn run(args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_loom-runtime"))
        .current_dir(concat!(env!("CARGO_MANIFEST_DIR"), "/../.."))
        .args(args)
        .output()
        .unwrap()
}

fn json_output(args: &[&str]) -> Value {
    let result = run(args);
    assert!(result.status.success(), "{result:?}");
    serde_json::from_slice(&result.stdout).unwrap()
}

fn rejected(result: Output, message: &str) {
    assert!(
        !result.status.success() && result.stdout.is_empty(),
        "{result:?}"
    );
    assert!(
        String::from_utf8_lossy(&result.stderr).contains(message),
        "{result:?}"
    );
}

#[test]
fn decode_and_compute_keep_the_original_file_contract() {
    let result = json_output(&["run", PLAN, "--input", DATA]);
    assert_eq!(
        result,
        json!({"columns":["value"], "rows":[[100],[103],[105],[109]]})
    );
    let total = json_output(&["run", SUM, "--input", DATA]);
    assert_eq!(total, json!({"columns":["total"], "rows":[[214]]}));
    let info = json_output(&["inspect", SUM]);
    assert!(info["profile"].as_str().unwrap().ends_with(".DecodeScan"));
    assert_eq!(info["file_binding"]["size"], 7);
    assert_eq!(info["anonymous_input_access"], "buffered");
    assert_ne!(info["hash"], json_output(&["inspect", PLAN])["hash"]);
    assert!(run(&["verify", SUM, "--input", "missing"]).status.success());
}

#[test]
fn sibling_discovery_preserves_nulls_empty_text_and_numeric_widths() {
    let data = json_output(&["read", PARQUET]);
    assert_eq!(data, json_output(&["run", INDEX, "--input", PARQUET]));
    assert_eq!(
        data["columns"],
        json!(["id", "amount", "ratio32", "ratio64", "name"])
    );
    assert_eq!(
        data["rows"],
        json!([
            [1, 100, 1.25, 1.5, "a"],
            [null, -200, -2.5, 2.5, null],
            [3, 0, 0.0, 0.0, ""],
            [4, 1099511627776_i64, 3.75, 3.5, "hello"],
            [null, i64::MIN, 0.0, f64::MIN, "a"]
        ])
    );
    rejected(run(&["read", PARQUET, "--input", DATA]), "duplicate option");
    rejected(run(&["read", DATA]), "sample.bin.substrait");
    rejected(
        run(&["read", "assets/versions/rust-lance-6.lance"]),
        "backend_unavailable",
    );
    rejected(run(&["read", PARQUET, "--stream"]), "unsupported_streaming");
    rejected(run(&["run", PLAN]), "missing_input");
}

#[test]
fn substitution_including_same_size_is_rejected_without_output() {
    for (plan, data) in [
        (
            PLAN,
            include_bytes!("../../../assets/foozip/sample.bin").as_slice(),
        ),
        (
            INDEX,
            include_bytes!("../../../assets/data.parquet").as_slice(),
        ),
    ] {
        for len in [data.len() - 1, data.len()] {
            let mut bytes = data[..len].to_vec();
            bytes[0] ^= 1;
            let mut child = Command::new(env!("CARGO_BIN_EXE_loom-runtime"))
                .current_dir(concat!(env!("CARGO_MANIFEST_DIR"), "/../.."))
                .args(["run", plan, "--input", "-"])
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap();
            child.stdin.take().unwrap().write_all(&bytes).unwrap();
            rejected(child.wait_with_output().unwrap(), "input_mismatch");
        }
    }
}

#[test]
fn deny_before_data_io_and_enforce_scan_limits() {
    for plan in [PLAN, INDEX] {
        for (flag, reason) in [
            ("--allow-capabilities", "policy_denied"),
            ("--max-input-bytes", "input_budget"),
            ("--max-steps", "step_budget"),
            ("--max-cells", "output_cell_budget"),
            ("--max-bytes", "output_byte_budget"),
            ("--max-scratch-bytes", "scratch_budget"),
        ] {
            let value = if flag == "--allow-capabilities" {
                ""
            } else {
                "0"
            };
            rejected(
                run(&["run", plan, "--input", "missing", flag, value]),
                reason,
            );
        }
    }
    rejected(
        run(&["run", SUM, "--input", "missing", "--allow-functions", ""]),
        "policy_denied",
    );
    rejected(
        run(&["read", PARQUET, "--max-scratch-bytes", "1"]),
        "scratch_budget",
    );
    rejected(
        run(&["inspect", INDEX, "--allow-capabilities", ""]),
        "policy_denied",
    );
}
