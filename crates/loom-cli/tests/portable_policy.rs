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
fn portable_windows_v1_matches_the_device_contract_and_keeps_legacy_default() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path();
    fs::write(
        dir.join("sensor.substrait"),
        include_bytes!("../../../conformance/v1/plans/sensor.substrait"),
    )
    .unwrap();
    let sensor = include_bytes!("../../../assets/program-distribution/sensor.bin");
    fs::write(dir.join("sensor.bin"), sensor).unwrap();
    let base = [
        "run",
        "sensor.substrait",
        "--input",
        "sensor.bin",
        "--window-rows",
        "2",
    ];
    let legacy = invoke(dir, &base);
    assert!(legacy.status.success(), "{legacy:?}");
    let expected_legacy = concat!(
        "{\"columns\":[\"samples\",\"low\",\"high\",\"total\",\"mean\"],\"rows\":[[0,null,null,null,null]]}\n",
        "{\"columns\":[\"samples\",\"low\",\"high\",\"total\",\"mean\"],\"rows\":[[2,20,24,44,22.0]]}\n",
        "{\"columns\":[\"samples\",\"low\",\"high\",\"total\",\"mean\"],\"rows\":[[1,31,31,31,31.0]]}\n"
    );
    assert_eq!(String::from_utf8(legacy.stdout).unwrap(), expected_legacy);

    let output = invoke(
        dir,
        &[&base[..], &["--output-format", "windows-v1"]].concat(),
    );
    assert!(output.status.success(), "{output:?}");
    let events = String::from_utf8(output.stdout)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap())
        .collect::<Vec<_>>();
    assert_eq!(
        json!(events),
        json!([
            {"protocol":"loom-window-output/v1","type":"window","window_id":0,"first":0,"last":2,"final":false,"backend":"interp","columns":["samples","low","high","total","mean"],"rows":[[0,null,null,null,null]]},
            {"protocol":"loom-window-output/v1","type":"window","window_id":1,"first":2,"last":4,"final":false,"backend":"interp","columns":["samples","low","high","total","mean"],"rows":[[2,20,24,44,22.0]]},
            {"protocol":"loom-window-output/v1","type":"window","window_id":2,"first":4,"last":5,"final":false,"backend":"interp","columns":["samples","low","high","total","mean"],"rows":[[1,31,31,31,31.0]]},
            {"protocol":"loom-window-output/v1","type":"end","final":true,"window_count":3,"source_rows":5}
        ])
    );

    fs::write(dir.join("sensor.bin"), &sensor[..15]).unwrap();
    let output = invoke(
        dir,
        &[&base[..], &["--output-format", "windows-v1"]].concat(),
    );
    assert!(!output.status.success());
    let events = String::from_utf8(output.stdout)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap())
        .collect::<Vec<_>>();
    assert_eq!(events.len(), 2);
    assert_eq!(events[0]["type"], "window");
    assert_eq!(events[1]["type"], "error");
    assert_eq!(events[1]["final"], true);
    assert_eq!(events[1]["next_window_id"], 1);
    assert_eq!(events[1]["next_source_row"], 2);
    assert_eq!(events[1]["error"]["code"], "invalid_input");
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
