use serde_json::{json, Value};
use std::{fs, process::Command};

#[test]
fn compile_sql_with_schema_and_run_without_either_source() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path();
    let loom = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_loom"))
            .current_dir(path)
            .env("PATH", "")
            .args(args)
            .output()
            .unwrap()
    };
    fs::write(
        path.join("analyze.sql"),
        include_str!("../../../assets/program-distribution/kaitai/analyze.sql"),
    )
    .unwrap();
    fs::write(
        path.join("sensor.ksy"),
        include_str!("../../../assets/program-distribution/kaitai/sensor.ksy"),
    )
    .unwrap();

    let args = [
        "compile",
        "analyze.sql",
        "--schema",
        "sensor.ksy",
        "-o",
        "analyze.substrait",
    ];
    for bad in [
        [&args[..], &["--schema", "sensor.ksy"]].concat(),
        [&args[..], &["--on-error", "reject"]].concat(),
        vec![
            "compile",
            "sensor.ksy",
            "--schema",
            "sensor.ksy",
            "-o",
            "analyze.substrait",
        ],
        vec![
            "compile",
            "analyze.sql",
            "--schema",
            "missing.ksy",
            "-o",
            "analyze.substrait",
        ],
    ] {
        assert!(!loom(&bad).status.success());
        assert!(!path.join("analyze.substrait").exists());
    }
    let out = loom(&args);
    assert!(out.status.success(), "{out:?}");
    assert!(!loom(&args).status.success());
    fs::remove_file(path.join("analyze.sql")).unwrap();
    fs::remove_file(path.join("sensor.ksy")).unwrap();

    let report = loom(&["inspect", "analyze.substrait"]);
    assert!(report.status.success(), "{report:?}");
    let meta: Value = serde_json::from_slice(&report.stdout).unwrap();
    assert_eq!(meta["input"]["kind"], "record");
    assert_eq!(meta["input"]["repeat"], "COUNT");
    assert!(meta["input"]["row_steps"].as_u64().unwrap() > 1);
    let args = ["run", "analyze.substrait", "--input", "packets.bin"];
    let denied = loom(&[&args[..], &["--allow", "decode,compare,aggregate"]].concat());
    assert!(!denied.status.success() && denied.stdout.is_empty());
    assert!(String::from_utf8_lossy(&denied.stderr).contains("capability denied: arithmetic"));
    let data = include_bytes!("../../../assets/program-distribution/kaitai/packets.bin");
    fs::write(path.join("packets.bin"), data).unwrap();
    let good = loom(&args);
    assert!(good.status.success(), "{good:?}");
    let output: Value = serde_json::from_slice(&good.stdout).unwrap();
    assert_eq!(output["rows"], json!([[3, 25.0, 31]]));
    for flags in [
        ["--max-steps", "5"],
        ["--max-bytes", "1"],
        ["--on-error", "reject"],
    ] {
        let failed = loom(&[&args[..], &flags].concat());
        assert!(!failed.status.success() && failed.stdout.is_empty());
    }
    fs::write(path.join("packets.bin"), &data[..data.len() - 1]).unwrap();
    let failed = loom(&args);
    assert!(!failed.status.success() && failed.stdout.is_empty());
}
