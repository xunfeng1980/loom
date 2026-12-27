#![cfg(feature = "jit")]

use serde_json::{json, Value};
use std::{
    fs,
    path::Path,
    process::{Command, Output},
};

const SAMPLE: &[u8] = include_bytes!("../../../assets/neware/first.loom.tar");
const NEXT: &[u8] = include_bytes!("../../../assets/neware/next.nda");

fn workspace() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("first.loom.tar"), SAMPLE).unwrap();
    fs::write(dir.path().join("next.nda"), NEXT).unwrap();
    dir
}

fn call(dir: &Path, args: &[&str], success: bool) -> Output {
    let result = Command::new(env!("CARGO_BIN_EXE_loom-runtime"))
        .env_clear()
        .current_dir(dir)
        .args(args)
        .output()
        .unwrap();
    assert_eq!(
        result.status.code(),
        Some(i32::from(!success)),
        "{args:?}: {result:?}"
    );
    if success {
        assert!(result.stderr.is_empty(), "{result:?}");
    } else {
        assert!(result.stdout.is_empty(), "{result:?}");
    }
    result
}

fn good(dir: &Path, args: &[&str]) -> Value {
    serde_json::from_slice(&call(dir, args, true).stdout).unwrap()
}

fn denied(dir: &Path, args: &[&str], key: &str) {
    let result = call(dir, args, false);
    assert!(
        String::from_utf8_lossy(&result.stderr).contains(key),
        "{result:?}"
    );
}

fn report(dir: &Path) -> Value {
    serde_json::from_slice(&fs::read(dir.join("report.json")).unwrap()).unwrap()
}

#[test]
fn relocated_data_supplies_a_reusable_decoder_but_no_grants() {
    let tmp = workspace();
    let dir = tmp.path();
    let meta = good(dir, &["inspect", "first.loom.tar"]);
    let hash = meta["hash"].as_str().unwrap();
    assert_eq!(meta["dataset"]["payload_checked"], false);
    assert_eq!(meta["dataset"]["reusable"], true);
    assert_eq!(
        good(dir, &["read", "first.loom.tar", "--expect-plan", hash])["rows"][0],
        json!([1, 0.0, 3.5, -1.25, 0, 0])
    );
    let args = [
        "pack",
        "first.loom.tar",
        "--input",
        "next.nda",
        "-o",
        "second.loom.tar",
        "--expect-plan",
        hash,
    ];
    call(dir, &args, true);
    let bytes = fs::read(dir.join("second.loom.tar")).unwrap();
    denied(dir, &args, "publish");
    assert_eq!(fs::read(dir.join("second.loom.tar")).unwrap(), bytes);
    assert_eq!(good(dir, &["inspect", "second.loom.tar"])["hash"], hash);
    assert_eq!(
        good(dir, &["read", "second.loom.tar"])["rows"],
        json!([
            [1, 10.0, 3.25, 0.75, 10, 0],
            [2, 131072.0, 3.5, -0.25, 131072, 1000000]
        ])
    );
    denied(
        dir,
        &["read", "first.loom.tar", "--max-input-bytes", "1615"],
        "input_budget",
    );
    denied(
        dir,
        &["read", "first.loom.tar", "--max-steps", "0"],
        "step_budget",
    );
    denied(
        dir,
        &["read", "first.loom.tar", "--stream"],
        "backend_unavailable",
    );
    denied(
        dir,
        &["read", "first.loom.tar", "--input", "missing"],
        "supplies",
    );
    for (flag, value, error) in [
        ("--expect-plan", "0".repeat(64), "plan_mismatch"),
        ("--allow-capabilities", "decode".into(), "policy_denied"),
        ("--max-input-bytes", "1".into(), "input_budget"),
    ] {
        denied(
            dir,
            &[
                "export",
                "first.loom.tar",
                "--input",
                "missing",
                "-o",
                "out",
                flag,
                &value,
            ],
            error,
        );
        assert!(!dir.join("out").exists());
    }
}

#[test]
fn replacement_requires_an_explicit_plan_and_unambiguous_source_mode() {
    let tmp = workspace();
    let dir = tmp.path();
    fs::write(
        dir.join("new.substrait"),
        include_bytes!("../../../conformance/v1/plans/packets.substrait"),
    )
    .unwrap();
    let old = "first.loom.tar";
    let plan = "new.substrait";
    denied(dir, &["read", old, "--data-from", old], "loom read");
    denied(
        dir,
        &["pack", plan, "--data-from", old, "-o", "out.loom.tar"],
        "loom pack",
    );
    denied(
        dir,
        &["export", old, "--data-from", old, "-o", "out"],
        "standalone",
    );
    denied(
        dir,
        &["export", plan, "--data-from", "next.nda", "-o", "out"],
        ".loom.tar",
    );
    denied(
        dir,
        &[
            "export",
            plan,
            "--data-from",
            old,
            "--input",
            "next.nda",
            "-o",
            "out",
        ],
        "choose",
    );
    denied(
        dir,
        &[
            "export",
            plan,
            "--input",
            "next.nda",
            "--data-from",
            old,
            "-o",
            "out",
        ],
        "choose",
    );
    denied(
        dir,
        &[
            "export",
            plan,
            "--data-from",
            "missing.loom.tar",
            "-o",
            "out",
            "--expect-plan",
            &"0".repeat(64),
        ],
        "plan_mismatch",
    );
    assert!(!dir.join("out").exists());
    assert!(!dir.join("out.loom.tar").exists());
}

#[test]
fn batch_identifies_the_exact_files_even_with_repeated_names() {
    let tmp = workspace();
    let dir = tmp.path();
    fs::create_dir(dir.join("other")).unwrap();
    let mut other = NEXT.to_vec();
    other[1024 + 24..1024 + 28].copy_from_slice(&4.5_f32.to_le_bytes());
    fs::write(dir.join("other/next.nda"), &other).unwrap();
    fs::write(dir.join("cut"), &NEXT[..NEXT.len() - 1]).unwrap();
    let args = [
        "export",
        "first.loom.tar",
        "--input",
        "next.nda",
        "cut",
        "gone",
        "other/next.nda",
        "-o",
        "out",
    ];
    denied(dir, &args, "2 exported, 2 failed");
    let target = dir.join("out");
    let receipt = report(&target);
    assert_eq!(
        receipt["max_steps_per_file"],
        loom_runtime::RunLimits::default().max_steps
    );
    assert_eq!(
        receipt["plan_blake3"],
        good(dir, &["inspect", "first.loom.tar"])["hash"]
    );
    assert_eq!(receipt["succeeded"], 2);
    assert_eq!(receipt["failed"], 2);
    for (i, source) in [(0, NEXT), (3, &other)] {
        let file = &receipt["files"][i];
        assert_eq!(file["status"], "ok");
        assert_eq!(file["output_rows"], 2);
        assert_eq!(file["input_blake3"], blake3::hash(source).to_string());
        let csv = fs::read(target.join(format!("{:04}.csv", i + 1))).unwrap();
        assert_eq!(file["csv_blake3"], blake3::hash(&csv).to_string());
    }
    for i in [1, 2] {
        let file = &receipt["files"][i];
        assert_eq!(file["status"], "rejected");
        assert!(
            file["csv"].is_null() && file["output_rows"].is_null() && file["error"].is_string()
        );
        assert!(!target.join(format!("{:04}.csv", i + 1)).exists());
    }
    assert_eq!(fs::read_dir(&target).unwrap().count(), 3);
    denied(dir, &args, "create out");
    assert_eq!(report(&target), receipt);

    denied(
        dir,
        &[
            "export",
            "first.loom.tar",
            "--input",
            "next.nda",
            "--max-steps",
            "1",
            "-o",
            "short",
        ],
        "0 exported, 1 failed",
    );
    let short = report(&dir.join("short"));
    assert_eq!(short["max_steps_per_file"], 1);
    assert!(short["files"][0]["error"]
        .as_str()
        .unwrap()
        .starts_with("resource_limit/step_budget:"));
    assert!(!dir.join("short/0001.csv").exists());
}

#[test]
fn metadata_never_certifies_the_body_or_publishes_partial_data() {
    let tmp = workspace();
    let dir = tmp.path();
    let mut changed = SAMPLE.to_vec();
    let last = changed.len() - 1;
    changed[last] = 1;
    fs::write(dir.join("broken.loom.tar"), changed).unwrap();
    let verified = call(dir, &["verify", "broken.loom.tar"], true);
    assert!(String::from_utf8_lossy(&verified.stdout).contains("metadata"));
    denied(dir, &["read", "broken.loom.tar"], "invalid_dataset");
    denied(dir, &["export", "broken.loom.tar", "-o", "bad"], "1 failed");
    assert_eq!(fs::read_dir(dir.join("bad")).unwrap().count(), 1);
    assert_eq!(report(&dir.join("bad"))["files"][0]["status"], "rejected");
    denied(
        dir,
        &[
            "pack",
            "broken.loom.tar",
            "--input",
            "missing",
            "-o",
            "new.loom.tar",
        ],
        "invalid_dataset",
    );
    denied(
        dir,
        &[
            "export",
            "broken.loom.tar",
            "--input",
            "next.nda",
            "-o",
            "reuse",
        ],
        "invalid_dataset",
    );
    assert!(!dir.join("reuse").exists());
    // The last record points at a count that disagrees with the section.
    let mut broken = NEXT.to_vec();
    broken[NEXT.len() - 5] = 3;
    fs::write(dir.join("last.nda"), broken).unwrap();
    denied(
        dir,
        &[
            "pack",
            "first.loom.tar",
            "--input",
            "last.nda",
            "-o",
            "new.loom.tar",
        ],
        "declared_records",
    );
    assert!(!dir.join("new.loom.tar").exists());
    assert_eq!(fs::read_dir(dir).unwrap().count(), 5);
}

#[test]
fn pinned_parquet_preserves_null_empty_text_and_rejects_substitution() {
    let tmp = workspace();
    let dir = tmp.path();
    fs::write(
        dir.join("p.substrait"),
        include_bytes!("../../../assets/data.parquet.substrait"),
    )
    .unwrap();
    fs::write(
        dir.join("data"),
        include_bytes!("../../../assets/data.parquet"),
    )
    .unwrap();
    call(
        dir,
        &["pack", "p.substrait", "--input", "data", "-o", "p.loom.tar"],
        true,
    );
    assert_eq!(
        good(dir, &["inspect", "p.loom.tar"])["dataset"]["reusable"],
        false
    );
    call(dir, &["export", "p.loom.tar", "-o", "tables"], true);
    let table = dir.join("tables");
    assert_eq!(report(&table)["csv_null"], r"\N");
    let mut reader = csv::Reader::from_path(table.join("0001.csv")).unwrap();
    let rows = reader.records().collect::<Result<Vec<_>, _>>().unwrap();
    assert_eq!(rows.len(), 5);
    assert_eq!(&rows[1][4], r"\N");
    assert_eq!(&rows[2][4], "");
    denied(
        dir,
        &["export", "p.loom.tar", "--input", "data", "-o", "copy"],
        "input_mismatch",
    );
    denied(
        dir,
        &[
            "pack",
            "p.loom.tar",
            "--input",
            "data",
            "-o",
            "copy.loom.tar",
        ],
        "input_mismatch",
    );
    assert!(!dir.join("copy").exists());
}
