//! Exercise the broker boundary without depending on a running Docker daemon.
#![cfg(unix)]

use std::fs;
use std::net::TcpListener;
use std::os::unix::fs::PermissionsExt;
use std::process::Command;

#[test]
fn missing_worker_and_untrusted_replies_cannot_release_data() {
    let base = tempfile::tempdir().unwrap();
    let root = base.path();
    let receiver = TcpListener::bind("127.0.0.1:0").unwrap();
    receiver.set_nonblocking(true).unwrap();
    let policy = include_str!("../../../assets/sensor-report/policy.json").replace(
        "127.0.0.1:8080",
        &receiver.local_addr().unwrap().to_string(),
    );
    fs::write(root.join("policy.json"), policy).unwrap();
    fs::write(
        root.join("sensor.bin"),
        b"\x2a\0\0\0\xf9\xff\xff\xffPRIVATE",
    )
    .unwrap();
    let run = |error: &str| {
        let result = Command::new(env!("CARGO_BIN_EXE_loom"))
            .args(["execute", "--sandbox", "--plan"])
            .arg(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/../../assets/sensor-report/task.json"
            ))
            .args(["--policy", "policy.json"])
            .current_dir(root)
            .env("PATH", root)
            .output()
            .unwrap();
        assert!(!result.status.success());
        let audit: serde_json::Value = serde_json::from_slice(&result.stdout).unwrap();
        assert_eq!(audit["violations"], serde_json::json!([error]));
        assert_eq!(audit["file_bytes_read"], 8);
        assert_eq!(audit["network_requests"], 0);
        assert!(audit["result"].is_null());
        assert_eq!(
            receiver.accept().unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock
        );
    };
    run("sandbox_spawn");
    let stub = root.join("docker");
    for (reply, error) in [
        ("O", "status_mismatch"),
        ("AA", "sandbox_protocol"),
        ("Aextra", "sandbox_protocol"),
        ("", "sandbox_protocol"),
    ] {
        fs::write(
            &stub,
            format!("#!/bin/sh\n/bin/cat > request\nprintf '%s' '{reply}'\n"),
        )
        .unwrap();
        fs::set_permissions(&stub, fs::Permissions::from_mode(0o700)).unwrap();
        run(error);
        let frame = fs::read(root.join("request")).unwrap();
        let program =
            ron::from_str(include_str!("../../../assets/sensor-report/detect.ron")).unwrap();
        let expected = loom_sensor::request(&program, &[42, 0, 0, 0, 249, 255, 255, 255]).unwrap();
        assert_eq!(frame, expected);
    }
}
