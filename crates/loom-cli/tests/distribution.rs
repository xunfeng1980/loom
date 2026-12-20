#![cfg(feature = "jit")]

use std::{fs, process::Command};

#[test]
fn compile_l2s1_then_execute_without_sql_or_kaitai_sources() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path();
    let run = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_loom"))
            .current_dir(path)
            .env("PATH", "")
            .args(args)
            .output()
            .unwrap()
    };
    fs::write(
        path.join("analyze.sql"),
        include_str!("../../../assets/program-distribution/analyze.sql"),
    )
    .unwrap();
    let compile = ["compile", "analyze.sql", "-o", "analyze.substrait"];
    let out = run(&compile);
    assert!(out.status.success(), "{out:?}");
    assert!(!run(&compile).status.success());
    fs::remove_file(path.join("analyze.sql")).unwrap();
    let program = fs::read(path.join("analyze.substrait")).unwrap();
    for (name, data, expected) in [
        (
            "sensor.bin",
            include_bytes!("../../../assets/program-distribution/sensor.bin").as_slice(),
            "[[3,20,31,75,25.0]]",
        ),
        (
            "sensor2.bin",
            include_bytes!("../../../assets/program-distribution/sensor2.bin").as_slice(),
            "[[4,21,50,132,33.0]]",
        ),
    ] {
        fs::write(path.join(name), data).unwrap();
        let out = run(&["run", "analyze.substrait", "--input", name]);
        assert!(out.status.success(), "{out:?}");
        let json: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(json["rows"].to_string(), expected);
        assert_eq!(fs::read(path.join("analyze.substrait")).unwrap(), program);
    }

    fs::write(
        path.join("sensor.ksy"),
        include_str!("../../../assets/program-distribution/sensor.ksy"),
    )
    .unwrap();
    let out = run(&["compile", "sensor.ksy", "-o", "temperature.substrait"]);
    assert!(out.status.success(), "{out:?}");
    fs::remove_file(path.join("sensor.ksy")).unwrap();
    let out = run(&["run", "temperature.substrait", "--input", "sensor.bin"]);
    assert!(out.status.success(), "{out:?}");
    let json: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(json["rows"].to_string(), "[[-5],[18],[20],[24],[31]]");

    fs::write(path.join("bad.substrait"), "SELECT 42").unwrap();
    let rejected = run(&["run", "bad.substrait", "--input", "missing.bin"]);
    assert!(!rejected.status.success() && rejected.stdout.is_empty());
    assert!(!String::from_utf8_lossy(&rejected.stderr).contains("missing.bin"));
    fs::write(path.join("analyze.sql"), "DELETE FROM sensor").unwrap();
    let out = run(&["compile", "analyze.sql", "-o", "bad-output.substrait"]);
    assert!(!out.status.success() && !path.join("bad-output.substrait").exists());
}
