use serde_json::Value;
use std::{fs, process::Command};

#[test]
fn ksy_imports_require_explicit_host_grants_and_disappear_after_compile() {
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
    let root = "meta: {id: packet, imports: [part]}\nseq: [{id: data, type: part}]";
    fs::write(path.join("packet.ksy"), root).unwrap();
    fs::write(
        path.join("part.ksy"),
        "meta: {id: part}\nseq: [{id: code, type: u1}]",
    )
    .unwrap();
    fs::write(path.join("select.sql"), "SELECT data_code FROM packet").unwrap();

    let standalone = ["compile", "packet.ksy", "-o", "plain.plan"];
    assert!(
        !loom(&standalone).status.success(),
        "ambient file used without grant"
    );
    let grant = ["--ksy-import", "part=part.ksy"];
    assert!(!loom(&[&standalone[..], &grant, &grant].concat())
        .status
        .success());
    assert!(!path.join("plain.plan").exists());
    let standalone = loom(&[&standalone[..], &grant].concat());
    assert!(standalone.status.success(), "{standalone:?}");
    let query = loom(&[
        "compile",
        "select.sql",
        "--schema",
        "packet.ksy",
        "--ksy-import",
        "part=part.ksy",
        "-o",
        "query.plan",
    ]);
    assert!(query.status.success(), "{query:?}");
    for name in ["part.ksy", "packet.ksy", "select.sql"] {
        fs::remove_file(path.join(name)).unwrap();
    }
    for plan in ["plain.plan", "query.plan"] {
        let report = loom(&["inspect", plan]);
        assert!(report.status.success(), "{report:?}");
        let meta: Value = serde_json::from_slice(&report.stdout).unwrap();
        assert_eq!(meta["profile"], "substrait-l2core/1");
        assert_eq!(meta["columns"], serde_json::json!(["data_code"]));
    }
}

#[test]
fn compile_sql_with_schema_and_inspect_without_either_source() {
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
    assert_eq!(meta["profile"], "substrait-l2core/1");
    assert_eq!(
        meta["columns"],
        serde_json::json!(["column_1", "column_2", "column_3"])
    );

    #[cfg(feature = "jit")]
    {
        let data = include_bytes!("../../../assets/program-distribution/kaitai/packets.bin");
        fs::write(path.join("packets.bin"), data).unwrap();
        let executed = loom(&["run", "analyze.substrait", "--input", "packets.bin"]);
        assert!(executed.status.success(), "{executed:?}");
        let result: Value = serde_json::from_slice(&executed.stdout).unwrap();
        assert_eq!(result["rows"], serde_json::json!([[3, 25.0, 31]]));
    }
}
