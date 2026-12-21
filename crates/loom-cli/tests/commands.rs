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
