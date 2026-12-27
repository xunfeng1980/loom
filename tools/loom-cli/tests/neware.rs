#![cfg(feature = "jit")]

use loom_sql::distribution::compile_with_schema;
use serde_json::{json, Value};
use std::{fs, path::Path, process::Command};

const SCHEMA: &str = include_str!("../../../examples/neware/neware-130-19.ksy");
const QUERY: &str = include_str!("../../../examples/neware/measurements.sql");
const TIME: &str = include_str!("../../../examples/neware/source-time.sql");
const NEXT: &[u8] = include_bytes!("../../../assets/neware/next.nda");

fn command(dir: &Path, args: &[&str], success: bool) -> Vec<u8> {
    let result = Command::new(env!("CARGO_BIN_EXE_loom"))
        .current_dir(dir)
        .args(args)
        .output()
        .unwrap();
    assert_eq!(
        result.status.code(),
        Some(i32::from(!success)),
        "{args:?} {result:?}"
    );
    result.stdout
}

fn json(dir: &Path, args: &[&str]) -> Value {
    serde_json::from_slice(&command(dir, args, true)).unwrap()
}

#[test]
fn compile_the_published_recipe_and_keep_both_time_conventions_visible() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    fs::write(dir.join("query.sql"), QUERY).unwrap();
    fs::write(dir.join("layout.ksy"), SCHEMA).unwrap();
    fs::write(dir.join("other.nda"), NEXT).unwrap();
    fs::write(
        dir.join("first.loom.tar"),
        include_bytes!("../../../assets/neware/first.loom.tar"),
    )
    .unwrap();
    command(
        dir,
        &[
            "compile",
            "query.sql",
            "--schema",
            "layout.ksy",
            "-o",
            "bdf.substrait",
        ],
        true,
    );
    let first = json(dir, &["inspect", "first.loom.tar"]);
    assert_eq!(
        first["hash"],
        json(dir, &["inspect", "bdf.substrait"])["hash"]
    );
    fs::write(
        dir.join("source.substrait"),
        compile_with_schema(TIME, SCHEMA).unwrap(),
    )
    .unwrap();
    let reference = json(dir, &["run", "bdf.substrait", "--input", "other.nda"]);
    let source = json(dir, &["run", "source.substrait", "--input", "other.nda"]);
    assert_eq!(source["columns"], first["columns"]);
    assert_eq!(
        reference["rows"][1],
        json!([2, 131072.0, 3.5, -0.25, 131072, 1000000])
    );
    assert_eq!(
        source["rows"][1],
        json!([2, 131072.001, 3.5, -0.25, 131072, 1000000])
    );
}

#[test]
fn review_retained_measurements_with_only_a_new_plan() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let review = include_str!("../../../examples/neware/review.sql");
    fs::write(
        dir.join("review.substrait"),
        compile_with_schema(review, SCHEMA).unwrap(),
    )
    .unwrap();
    fs::write(
        dir.join("source.loom.tar"),
        include_bytes!("../../../assets/neware/first.loom.tar"),
    )
    .unwrap();
    let mut original = NEXT.to_vec();
    original[1048..1052].copy_from_slice(&3.80002_f32.to_le_bytes());
    fs::write(dir.join("near.nda"), &original).unwrap();
    command(
        dir,
        &[
            "pack",
            "source.loom.tar",
            "--input",
            "near.nda",
            "-o",
            "near.loom.tar",
        ],
        true,
    );
    fs::remove_file(dir.join("near.nda")).unwrap();
    let retained = fs::read(dir.join("near.loom.tar")).unwrap();
    let mut damaged = retained.clone();
    let offset = damaged
        .windows(original.len())
        .position(|w| w == original)
        .unwrap();
    damaged[offset + 1048] ^= 1;
    fs::write(dir.join("broken.loom.tar"), damaged).unwrap();
    let old = json(dir, &["inspect", "near.loom.tar"]);
    let check = json(dir, &["inspect", "review.substrait"]);
    assert_ne!(old["hash"], check["hash"]);
    command(
        dir,
        &[
            "export",
            "review.substrait",
            "--data-from",
            "near.loom.tar",
            "broken.loom.tar",
            "source.loom.tar",
            "--expect-plan",
            check["hash"].as_str().unwrap(),
            "-o",
            "review",
        ],
        false,
    );
    let log: Value =
        serde_json::from_slice(&fs::read(dir.join("review/report.json")).unwrap()).unwrap();
    assert_eq!(log["plan_blake3"], check["hash"]);
    assert_eq!(log["succeeded"], 2);
    assert_eq!(log["failed"], 1);
    let files = &log["files"];
    assert_eq!(files[0]["source_plan_blake3"], old["hash"]);
    assert_eq!(files[0]["input_blake3"], old["dataset"]["declared_blake3"]);
    assert_eq!(files[0]["output_rows"], 1);
    let csv = fs::read_to_string(dir.join("review/0001.csv")).unwrap();
    assert!(
        csv.starts_with("record_index,voltage_volt,excess_microvolt\n1,3.8000"),
        "{csv}"
    );
    assert_eq!(files[1]["status"], "rejected");
    assert!(files[1]["input_blake3"].is_null());
    assert!(!dir.join("review/0002.csv").exists());
    assert_eq!(files[2]["status"], "empty");
    assert_eq!(files[2]["output_rows"], 0);
    assert_eq!(fs::read(dir.join("near.loom.tar")).unwrap(), retained);
    assert!(!dir.join("near.nda").exists());
}

#[test]
fn no_matches_still_validates_the_last_record_and_hidden_fields() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let plan = compile_with_schema(
        "SELECT record_index FROM neware WHERE voltage_volt > 3.5",
        SCHEMA,
    )
    .unwrap();
    fs::write(dir.join("check.substrait"), plan).unwrap();
    fs::write(dir.join("ok.nda"), NEXT).unwrap();
    let mut broken = NEXT.to_vec();
    broken[NEXT.len() - 5] = 1;
    fs::write(dir.join("bad.nda"), &broken).unwrap();
    command(
        dir,
        &[
            "export",
            "check.substrait",
            "--input",
            "ok.nda",
            "bad.nda",
            "-o",
            "out",
        ],
        false,
    );
    let r: Value = serde_json::from_slice(&fs::read(dir.join("out/report.json")).unwrap()).unwrap();
    assert_eq!(r["files"][0]["status"], "empty");
    assert_eq!(r["files"][0]["output_rows"], 0);
    assert_eq!(
        fs::read_to_string(dir.join("out/0001.csv")).unwrap().trim(),
        "record_index"
    );
    assert_eq!(r["files"][1]["status"], "rejected");
    assert!(r["files"][1]["output_rows"].is_null());
    assert!(!dir.join("out/0002.csv").exists());

    let last = 1024 + 56;
    for (offset, bytes) in [
        (0, vec![0]),
        (14, vec![29]),
        (16, vec![3]),
        (18, u64::MAX.to_le_bytes().to_vec()),
        (34, vec![0]),
        (42, vec![0]),
        (82, vec![1]),
        (90, vec![0]),
        (359, vec![0]),
        (367, vec![0]),
        (1025, vec![0]),
        (last, vec![0]),
        (last + 8, vec![1]),
        (last + 16, 1_000_000_000_u32.to_le_bytes().to_vec()),
        (last + 20, f32::INFINITY.to_le_bytes().to_vec()),
        (last + 24, f32::NAN.to_le_bytes().to_vec()),
        (last + 56 + 3, vec![18]),
    ] {
        let mut data = NEXT.to_vec();
        data[offset..offset + bytes.len()].copy_from_slice(&bytes);
        assert_ne!(data, NEXT, "ineffective mutation {offset}");
        fs::write(dir.join("bad.nda"), data).unwrap();
        assert!(command(
            dir,
            &["run", "check.substrait", "--input", "bad.nda"],
            false
        )
        .is_empty());
    }
}

const EARLY: &str = include_str!("../../../examples/neware/neware-130-3.ksy");
const POINTS: &str = include_str!("../../../examples/neware/points.sql");

// Only the fields used in this projection are meaningful in the test double.
fn early_points(tail: usize) -> Vec<u8> {
    const TEST: usize = 1024 + 2 * 88 + 3;
    let post = TEST + 420;
    let last = post + 88;
    let mut data = vec![0; last + tail];
    data[..6].copy_from_slice(b"NEWARE");
    data[14] = 130;
    data[16] = 3;
    for (offset, n) in [
        (18, TEST - 3),
        (26, 3),
        (34, TEST),
        (42, 420),
        (82, 1024),
        (90, 176),
        (114, post),
        (122, 88),
        (130, last),
        (146, last),
        (154, tail),
    ] {
        data[offset..offset + 8].copy_from_slice(&(n as u64).to_le_bytes());
    }
    data[TEST] = 3;
    data[TEST + 2..TEST + 4].copy_from_slice(&420u16.to_le_bytes());
    data[TEST + 4..TEST + 8].copy_from_slice(&0x4000_001cu32.to_le_bytes());
    data[TEST + 416] = 2;
    for (i, (v, ma)) in [(3.25_f32, 750_f32), (3.5, -250.)].into_iter().enumerate() {
        let offset = 1024 + i * 88;
        data[offset] = 42;
        data[offset + 4] = 0x55;
        data[offset + 16] = i as u8 + 1;
        data[offset + 36..offset + 40].copy_from_slice(&v.to_le_bytes());
        data[offset + 40..offset + 44].copy_from_slice(&ma.to_le_bytes());
    }
    data
}

#[test]
fn one_projection_on_two_layouts_does_not_invent_an_elapsed_clock() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    assert!(compile_with_schema(QUERY, EARLY).is_err());
    for (name, layout) in [("early.substrait", EARLY), ("later.substrait", SCHEMA)] {
        fs::write(dir.join(name), compile_with_schema(POINTS, layout).unwrap()).unwrap();
    }
    fs::write(dir.join("later.nda"), NEXT).unwrap();
    let later = json(dir, &["run", "later.substrait", "--input", "later.nda"]);
    assert_eq!(
        later["columns"],
        json!(["record_index", "voltage_volt", "current_ampere"])
    );
    assert_eq!(later["rows"], json!([[1, 3.25, 0.75], [2, 3.5, -0.25]]));
    for tail in [0, 352] {
        fs::write(dir.join("early.nda"), early_points(tail)).unwrap();
        let early = json(dir, &["run", "early.substrait", "--input", "early.nda"]);
        assert_eq!(early["columns"], later["columns"]);
        assert_eq!(early["rows"], later["rows"]);
    }
    for (plan, input) in [
        ("early.substrait", "later.nda"),
        ("later.substrait", "early.nda"),
    ] {
        assert!(command(dir, &["run", plan, "--input", input], false).is_empty());
    }
    // Directory lengths, final record, tag consistency, mask and count remain
    // part of validation even though the clock and metadata are never output.
    let test = 1024 + 2 * 88 + 3;
    let last = 1024 + 88;
    let original = early_points(352);
    for offset in [
        16,
        18,
        34,
        42,
        82,
        90,
        114,
        122,
        130,
        138,
        146,
        154,
        last,
        last + 4,
        last + 16,
        test,
        test + 2,
        test + 416,
    ] {
        let mut bad = original.clone();
        bad[offset] ^= 1;
        fs::write(dir.join("bad.nda"), bad).unwrap();
        assert!(command(
            dir,
            &["run", "early.substrait", "--input", "bad.nda"],
            false
        )
        .is_empty());
    }
    for (offset, bit) in [(test + 4, 2), (test + 7, 6)] {
        let mut bad = original.clone();
        bad[offset] ^= 1 << bit;
        fs::write(dir.join("bad.nda"), bad).unwrap();
        assert!(command(
            dir,
            &["run", "early.substrait", "--input", "bad.nda"],
            false
        )
        .is_empty());
    }
    fs::write(dir.join("bad.nda"), &original[..original.len() - 1]).unwrap();
    assert!(command(
        dir,
        &["run", "early.substrait", "--input", "bad.nda"],
        false
    )
    .is_empty());
}
