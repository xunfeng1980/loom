use std::process::Command;

const CLI: &str = env!("CARGO_BIN_EXE_loom");

#[test]
fn sensor_commands_are_not_dispatched_by_the_generic_cli() {
    let output = Command::new(CLI)
        .args(["execute", "--plan", "task.json", "--policy", "policy.json"])
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("unknown command"));
    assert!(output.stdout.is_empty());
}

#[test]
fn help_matches_compiled_format_support() {
    let output = Command::new(CLI).arg("help").output().unwrap();
    assert!(output.status.success());
    let help = String::from_utf8(output.stdout).unwrap();
    assert!(!help.contains("TASK.json"));
    assert_eq!(
        help.contains("loom sidecar generate"),
        cfg!(feature = "formats")
    );
}

#[cfg(not(feature = "formats"))]
#[test]
fn disabled_format_support_fails_before_io() {
    let output = Command::new(CLI)
        .args(["sidecar", "generate", "missing.parquet"])
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("requires the formats feature"));
}

#[cfg(all(feature = "formats", feature = "jit"))]
#[test]
fn generated_safetensors_scans_use_the_same_runner_and_pin() {
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().join("w.safetensors");
    let header = br#"{"w":{"dtype":"F32","shape":[3],"data_offsets":[0,12]}} "#;
    let mut bytes = (header.len() as u64).to_le_bytes().to_vec();
    bytes.extend_from_slice(header);
    for n in [1.0_f32, -2.5, 3.5] {
        bytes.extend_from_slice(&n.to_le_bytes());
    }
    let invoke = |args: &[&str]| {
        Command::new(CLI)
            .current_dir(dir.path())
            .args(args)
            .output()
            .unwrap()
    };
    for format in ["indexed", "fixed-width"] {
        std::fs::write(&data, &bytes).unwrap();
        let generated = invoke(&["sidecar", "generate", "w.safetensors", "--format", format]);
        assert!(generated.status.success(), "{generated:?}");
        let args = match format {
            "indexed" => vec!["read", "w.safetensors"],
            _ => vec![
                "run",
                "w.safetensors.fixed-width.substrait",
                "--input",
                "w.safetensors",
            ],
        };
        let result = invoke(&args);
        assert!(result.status.success(), "{result:?}");
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&result.stdout).unwrap(),
            serde_json::json!({"columns":["w"],"rows":[[1.0],[-2.5],[3.5]]})
        );
        let mut changed = bytes.clone();
        *changed.last_mut().unwrap() ^= 1;
        std::fs::write(&data, changed).unwrap();
        let result = invoke(&args);
        assert!(!result.status.success() && result.stdout.is_empty());
        assert!(String::from_utf8_lossy(&result.stderr).contains("input_mismatch"));
    }
}
