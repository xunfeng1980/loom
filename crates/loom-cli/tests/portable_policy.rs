#![cfg(feature = "jit")]

use serde_json::json;
use std::{
    fs,
    path::Path,
    process::{Command, Output},
};

fn invoke(dir: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_loom"))
        .current_dir(dir)
        .env("DUCKDB_CLI", "no-executable")
        .env("PATH", "")
        .args(args)
        .output()
        .unwrap()
}

fn reject(dir: &Path, args: &[&str], message: &str) {
    let r = invoke(dir, args);
    assert!(!r.status.success() && r.stdout.is_empty(), "{r:?}");
    let err = String::from_utf8(r.stderr).unwrap();
    assert!(err.contains(message), "{err}");
    assert!(
        !err.contains("missing.bin"),
        "read the file before checking grants"
    );
}

#[test]
fn inspect_and_restrict_before_opening_input_or_starting_duckdb() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path();
    fs::write(
        dir.join("a.substrait"),
        include_bytes!("../../../contrib/sql-ext/tests/fixtures/analyze.substrait"),
    )
    .unwrap();
    let out = invoke(dir, &["inspect", "a.substrait"]);
    assert!(out.status.success(), "{out:?}");
    let info: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(
        info["requirements"]["capabilities"],
        json!(["decode", "compare", "aggregate"])
    );
    assert_eq!(info["requirements"]["functions"]["gte:any_any"], "compare");
    assert_eq!(info["requirements"]["functions"]["sum:i32"], "aggregate");
    assert_eq!(info["fallibility"]["on_error"], "abort");
    assert_eq!(info["input"]["kind"], "buffer");
    for (args, message) in [
        (
            &["--allow", "decode,compare"][..],
            "capability denied: aggregate",
        ),
        (&["--allow", "none"], "capability denied: decode"),
        (&["--allow", "decode,decode"], "duplicate capability"),
        (&["--allow", "network"], "unknown capability"),
        (
            &[
                "--allow-functions",
                "count:,gte:any_any,sum:i32,min:i32,max:i32",
            ],
            "function denied: avg:fp64",
        ),
        (&["--on-error", "reject"], "fallible program"),
        (&["--on-error", "skip"], "expected --on-error"),
        (&["--reject-nullable"], "nullable output denied: low"),
    ] {
        let base = [
            "run",
            "a.substrait",
            "--backend",
            "duckdb",
            "--input",
            "missing.bin",
        ];
        reject(dir, &[&base[..], args].concat(), message);
    }
}

#[test]
fn window_output_is_rejected_without_an_interpreter_fallback() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path();
    fs::write(
        dir.join("sensor.substrait"),
        include_bytes!("../../../conformance/v1/plans/sensor.substrait"),
    )
    .unwrap();
    fs::write(
        dir.join("sensor.bin"),
        include_bytes!("../../../assets/program-distribution/sensor.bin"),
    )
    .unwrap();
    let output = invoke(
        dir,
        &[
            "run",
            "sensor.substrait",
            "--input",
            "sensor.bin",
            "--window-rows",
            "2",
            "--output-format",
            "windows-v1",
        ],
    );
    assert!(!output.status.success());
    let event: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(event["type"], "error");
    assert_eq!(event["error"]["code"], "preflight_error");
    assert!(event["error"]["message"]
        .as_str()
        .unwrap()
        .contains("backend_unavailable"));
}

#[test]
fn compile_ksy_and_check_abort_without_partial_results() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path();
    fs::write(
        dir.join("t.ksy"),
        include_str!("../../../assets/program-distribution/sensor.ksy"),
    )
    .unwrap();
    let compile = ["compile", "t.ksy", "-o", "t.substrait"];
    reject(
        dir,
        &[&compile[..], &["--on-error", "reject"]].concat(),
        "fallible program",
    );
    assert!(!dir.join("t.substrait").exists());
    let out = invoke(dir, &compile);
    assert!(out.status.success(), "{out:?}");
    fs::remove_file(dir.join("t.ksy")).unwrap();
    let run = [
        "run",
        "t.substrait",
        "--input",
        "t.bin",
        "--allow",
        "decode",
        "--allow-functions",
        "none",
        "--reject-nullable",
    ];
    fs::write(
        dir.join("t.bin"),
        include_bytes!("../../../assets/program-distribution/sensor.bin"),
    )
    .unwrap();
    let out = invoke(dir, &run);
    assert!(out.status.success(), "{out:?}");
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&out.stdout).unwrap(),
        json!({"columns":["temperature"],"rows":[[-5],[18],[20],[24],[31]]})
    );
    fs::write(dir.join("t.bin"), [0; 7]).unwrap();
    reject(dir, &run, "incomplete input row");

    fs::write(dir.join("o.sql"), "SELECT value + 1 AS n FROM input_i32le").unwrap();
    assert!(invoke(
        dir,
        &[
            "compile",
            "o.sql",
            "-o",
            "o.substrait",
            "--on-error",
            "abort"
        ]
    )
    .status
    .success());
    fs::write(dir.join("t.bin"), [0, 0, 0, 0, 255, 255, 255, 127]).unwrap();
    reject(
        dir,
        &[
            "run",
            "o.substrait",
            "--input",
            "t.bin",
            "--on-error",
            "abort",
        ],
        "overflow",
    );
}
