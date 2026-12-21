#![cfg(feature = "jit")]

use serde_json::{json, Value};
use std::{
    fs,
    process::{Command, Output},
};

const TCP: &str = "assets/demos/tcp.substrait";
const PACKETS: &str = "assets/demos/packets.bin";
const QWEN: &str = "assets/demos/qwen.substrait";

fn cli(args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_loom"))
        .current_dir(concat!(env!("CARGO_MANIFEST_DIR"), "/../.."))
        .env("PATH", "")
        .args(args)
        .output()
        .unwrap()
}

fn success(args: &[&str]) -> Value {
    let o = cli(args);
    assert!(o.status.success(), "{o:?}");
    serde_json::from_slice(&o.stdout).unwrap()
}

fn reject(args: &[&str], message: &str) {
    let o = cli(args);
    assert!(
        !o.status.success()
            && o.stdout.is_empty()
            && String::from_utf8_lossy(&o.stderr).contains(message),
        "{o:?}"
    );
}

#[test]
fn demos_bind_by_exact_content_and_rebuild_from_source() {
    let d = tempfile::tempdir().unwrap();
    let q = d.path().join("renamed-a");
    let t = d.path().join("renamed-b");
    let q = q.to_str().unwrap();
    let t = t.to_str().unwrap();
    assert!(cli(&["compile", "--qwen35", "-o", q]).status.success());
    assert_eq!(
        fs::read(q).unwrap(),
        include_bytes!("../../../assets/demos/qwen.substrait")
    );
    assert_eq!(success(&["inspect", q])["layers"], 24);
    assert!(cli(&[
        "compile",
        "scripts/tcp/transition.sql",
        "--transition",
        "phase,cn,sn,src,dst,hdr,flags,seq_no,ack_no,n",
        "--functions",
        "scripts/tcp/rules.sql",
        "-o",
        t
    ])
    .status
    .success());
    assert_eq!(
        fs::read(t).unwrap(),
        include_bytes!("../../../assets/demos/tcp.substrait")
    );
    let output = success(&["run", t, "--input", PACKETS]);
    assert_eq!(output["delivered"], "Hello Loom");
    assert_eq!(output["state"], json!([4, 112, 512]));
    assert_eq!(output["trace"][4]["phase"], "CLOSED");
    let mut changed = fs::read(q).unwrap();
    changed.push(0);
    fs::write(q, changed).unwrap();
    assert!(!cli(&["verify", q]).status.success());
}

#[test]
fn reject_unauthorized_or_incomplete_replays_without_partial_output() {
    reject(
        &[
            "run",
            TCP,
            "--input",
            PACKETS,
            "--allow-actions",
            "[2,5,7,8]",
        ],
        "action_denied",
    );
    reject(
        &["run", TCP, "--input", PACKETS, "--max-steps", "1"],
        "step_budget",
    );
    let d = tempfile::tempdir().unwrap();
    let f = d.path().join("short");
    let bytes = include_bytes!("../../../assets/demos/packets.bin");
    fs::write(&f, &bytes[..bytes.len() - 1]).unwrap();
    reject(&["run", TCP, "--input", f.to_str().unwrap()], "truncated");
}

#[test]
fn qwen_checks_policy_and_limits_before_model_io() {
    assert!(cli(&["verify", QWEN]).status.success());
    reject(
        &[
            "run",
            QWEN,
            "--input",
            "你好",
            "--model-dir",
            "missing",
            "--allow-functions",
            "",
        ],
        "policy_denied",
    );
    reject(
        &[
            "run",
            QWEN,
            "--input",
            "hi",
            "--model-dir",
            "missing",
            "--max-new-tokens",
            "64",
        ],
        "tokens",
    );
    reject(
        &[
            "run",
            QWEN,
            "--input",
            "hi",
            "--model-dir",
            "missing",
            "--max-input-bytes",
            "128",
        ],
        "input_budget",
    );
    let d = tempfile::tempdir().unwrap();
    fs::write(d.path().join("tokenizer.json"), b"{}").unwrap();
    reject(
        &[
            "run",
            QWEN,
            "--input",
            "hello",
            "--model-dir",
            d.path().to_str().unwrap(),
        ],
        "wrong size",
    );
}

#[test]
#[ignore = "requires the two pinned Qwen3.5-0.8B assets under target/qwen35"]
fn full_qwen_matches_duckdb_fp64() {
    let english = success(&[
        "run",
        QWEN,
        "--input",
        "The capital of France is",
        "--raw",
        "--max-new-tokens",
        "2",
    ]);
    assert_eq!(english["prompt_ids"], json!([760, 6511, 314, 9338, 369]));
    assert_eq!(english["completion"], " Paris.");
    assert_eq!(english["tokens"], json!([11751, 13]));
    for (i, expected) in [14.870590656641433, 19.373945675530415].iter().enumerate() {
        assert!((english["logits"][i].as_f64().unwrap() - expected).abs() < 1e-8);
    }
    let chinese = success(&[
        "run",
        QWEN,
        "--input",
        "中国的首都是哪里？",
        "--max-new-tokens",
        "6",
    ]);
    assert_eq!(
        chinese["tokens"],
        json!([96328, 102357, 96878, 332, 98116, 221794])
    );
    assert_eq!(chinese["completion"], "中国的首都是**北京**。");
}
