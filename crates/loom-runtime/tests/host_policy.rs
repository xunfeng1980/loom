#![cfg(feature = "jit")]

use std::process::Command;
const PLAN: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../conformance/v1/plans/packets.substrait"
);

#[test]
fn verify_matches_run_and_inspect_before_io() {
    for cmd in ["inspect", "verify", "run"] {
        for option in ["--allow-capabilities", "--allow-functions"] {
            for stream in [false, true] {
                let mut c = Command::new(env!("CARGO_BIN_EXE_loom-runtime"));
                c.args([cmd, PLAN, option, ""]);
                if cmd != "inspect" {
                    c.args(["--input", "/missing"]);
                    if stream {
                        c.arg("--stream");
                    }
                }
                let out = c.output().unwrap();
                assert!(!out.status.success());
                assert!(out.stdout.is_empty());
                let message = String::from_utf8(out.stderr).unwrap();
                assert!(message.contains("policy_denied"), "{message}");
            }
        }
    }
    let out = Command::new(env!("CARGO_BIN_EXE_loom-runtime"))
        .args(["verify", PLAN, "--input", "/missing", "--stream"])
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
}
