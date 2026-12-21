use std::fs;
use std::process::Command;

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
    let result = Command::new(env!("CARGO_BIN_EXE_loom-sensor"))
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
    let result = Command::new(env!("CARGO_BIN_EXE_loom-sensor"))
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
