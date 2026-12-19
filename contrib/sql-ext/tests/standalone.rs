#![cfg(all(feature = "frontend", feature = "jit"))]
use loom_sql::{compile, MAX_INPUT, MAX_SQL};
use loom_substrait_scan::validate_plan;
use prost::Message;
use std::process::Command;
use substrait_prost::{plan_rel, rel::RelType, Plan};

const CLIP: &str = include_str!("../examples/clip.sql");
const ORDERS: &str = include_str!("../examples/orders.sql");
const SEQUENCE: &str = include_str!("../examples/sequence.sql");
const FOO: &str = include_str!("../examples/foozip.sql");
const SAMPLE: &[u8] = include_bytes!("../../../assets/foozip/sample.bin");
const TOTAL: &str = "SELECT sum(val) AS total FROM decoded WHERE val > 103;";

fn query(sql: &str) -> Vec<Vec<Option<i64>>> {
    compile(sql, None).unwrap().execute().unwrap()
}

#[test]
fn case_and_trino_functions_propagate_nulls() {
    let clipped = vec![
        vec![Some(-5), Some(0)],
        vec![Some(3), Some(16)],
        vec![Some(100), Some(100)],
        vec![None, None],
    ];
    assert_eq!(query(CLIP), clipped);
    assert_eq!(query("SELECT x, least(greatest(x * 3 + 7, 0), 100) AS score FROM (VALUES (-5),(3),(100),(NULL)) AS t(x)"),clipped);
    assert_eq!(
        query("SELECT CASE WHEN 1 = 1 THEN 42 ELSE 2147483647 + 1 END"),
        [[Some(42)]]
    );
    assert_eq!(query("SELECT CASE WHEN NULL <> 0 THEN 7 END"), [[None]]);
}

#[test]
fn filter_and_wide_sum() {
    assert_eq!(query(ORDERS), [[Some(56)]]);
    assert_eq!(
        query("WITH a(x) AS (VALUES (2147483647),(1),(NULL)) SELECT sum(x) FROM a"),
        [[Some(2147483648)]]
    );
    assert_eq!(
        query("WITH a(x) AS (VALUES (1),(NULL)) SELECT sum(x) FROM a WHERE x < 0"),
        [[None]]
    );
    assert_eq!(
        query("SELECT sum(x) FROM (VALUES (NULL)) AS t(x)"),
        [[None]]
    );
    assert_eq!(
        query("WITH A(n) AS (VALUES (-2),(0),(NULL)) SELECT N * 2 FROM a WHERE n <> 0"),
        [[Some(-4)]]
    );
}

#[test]
fn portable_bounded_sequence() {
    assert_eq!(query(SEQUENCE), [[Some(10)]]);
    assert_eq!(query(&SEQUENCE.replace("n + 1", "n + 2")), [[Some(9)]]);
    for changed in [
        SEQUENCE.replace("n + 1", "n + 0"),
        SEQUENCE.replace("n < 4", "n < 2000"),
        SEQUENCE.replace("n < 4", "n > 0"),
    ] {
        assert!(compile(&changed, None).is_err());
    }
}

#[test]
fn export_is_a_complete_verified_plan_with_explicit_file_authorization() {
    let q = compile(FOO, Some(SAMPLE)).unwrap();
    assert_eq!(q.explain().unwrap(), "DecodeScan -> Filter -> SUM");
    assert_eq!(q.execute().unwrap(), [[Some(214)]]);
    let bytes = q.to_substrait();
    let verified = validate_plan(&bytes, 0).unwrap();
    assert!(!verified.has_opaque_extensions());
    assert!(verified.authorize(&[], None).is_err());
    verified.authorize(&[], Some("sample.bin")).unwrap();
    let mut plan = Plan::decode(bytes.as_slice()).unwrap();
    let Some(plan_rel::RelType::Root(root)) = &mut plan.relations[0].rel_type else {
        panic!()
    };
    let Some(RelType::Aggregate(a)) = &mut root.input.as_mut().unwrap().rel_type else {
        panic!()
    };
    a.measures[0].measure.as_mut().unwrap().function_reference = 999;
    assert!(validate_plan(&plan.encode_to_vec(), 0).is_err());
}

#[test]
fn decoder_sign_extension_and_data_binding() {
    let sql = FOO.replace(TOTAL, "SELECT val FROM decoded");
    let read = |input| compile(&sql, Some(input)).unwrap().execute().unwrap();
    assert_eq!(
        read(SAMPLE),
        [[Some(100)], [Some(103)], [Some(105)], [Some(109)]]
    );
    assert_eq!(
        read(&[0, 0, 0, 0, 255, 128, 127]),
        [[Some(0)], [Some(-1)], [Some(-129)], [Some(-2)]]
    );
    assert_eq!(read(&[255, 255, 255, 255]), [[Some(-1)]]);
    let different = [100, 0, 0, 0, 3, 2, 5];
    assert_ne!(
        compile(&sql, Some(SAMPLE)).unwrap().to_substrait(),
        compile(&sql, Some(&different)).unwrap().to_substrait()
    );
    let minus = sql.replace("val + bitwise", "val - bitwise");
    assert_eq!(
        compile(&minus, Some(SAMPLE)).unwrap().execute().unwrap(),
        [[Some(100)], [Some(97)], [Some(95)], [Some(91)]]
    );
}

#[test]
fn many_deltas_compared_to_an_independent_sum() {
    let mut data = 10_i32.to_le_bytes().to_vec();
    data.extend((0..10000).map(|i| ((i * 47) % 256) as u8));
    let mut state = 10_i32;
    let mut total = 0_i64;
    for &byte in &data[4..] {
        state += i32::from(byte as i8);
        if state > 103 {
            total += i64::from(state)
        }
    }
    assert!(total > 0);
    assert_eq!(
        compile(FOO, Some(&data)).unwrap().execute().unwrap(),
        [[Some(total)]]
    );
}

#[test]
fn never_run_unsupported_sql() {
    for sql in [
        "DELETE FROM users",
        "SELECT 1; SELECT 2",
        "SELECT * FROM users",
        "SELECT * FROM read_blob('file')",
        "SELECT random()",
        "SELECT 1 ORDER BY 2",
        "SELECT 5 LIMIT -1",
        "SELECT 1 INTO tmp",
        "WITH a(x) AS (VALUES (1)) SELECT distinct x FROM a",
        "WITH a(x) AS (VALUES (1)) SELECT y FROM a",
        "WITH a(x) AS (VALUES (1)) SELECT sum(x) OVER () FROM a",
        "WITH a(x) AS (VALUES (1)) SELECT x FROM a GROUP BY x + 1",
        "SELECT 1 AS x, 2 AS X",
        "SELECT 9223372036854775808",
    ] {
        assert!(compile(sql, None).is_err(), "{sql}");
    }
    assert!(compile(FOO, None).is_err());
    assert!(compile(CLIP, Some(SAMPLE)).is_err());
}

#[test]
fn reject_unproven_recurrences_and_resource_overruns() {
    for (from, to) in [
        ("pos + 1", "pos + 2"),
        ("pos <=", "pos <"),
        ("pos, 1", "pos, 2"),
        ("24)", "23)"),
        ("X'000000'", "X'000001'"),
        ("SELECT 5", "SELECT 4"),
        ("UNION ALL", "UNION"),
        ("FROM source_bytes", "FROM source_bytes WHERE 1=0"),
        ("val + bitwise", "val * bitwise"),
        ("sum(val)", "sum(pos)"),
        (TOTAL, "SELECT * FROM decoded"),
    ] {
        assert!(
            compile(&FOO.replace(from, to), Some(SAMPLE)).is_err(),
            "{from} => {to}"
        );
    }
    assert!(compile(FOO, Some(&[1, 2, 3])).is_err());
    assert!(compile(FOO, Some(&vec![0; MAX_INPUT + 1])).is_err());
    assert!(compile(&"x".repeat(MAX_SQL + 1), None).is_err());
    assert!(compile(
        &format!("SELECT {}1{}", "(".repeat(64), ")".repeat(64)),
        None
    )
    .is_err());
}

#[test]
fn overflow_is_a_runtime_error() {
    assert!(compile("SELECT 2147483647 + 1", None)
        .unwrap()
        .execute()
        .is_err());
    assert!(compile(FOO, Some(&[255, 255, 255, 127, 1]))
        .unwrap()
        .execute()
        .is_err());
}

#[test]
fn binary_needs_no_external_commands() {
    let out = Command::new(env!("CARGO_BIN_EXE_loom-sql"))
        .env_clear()
        .env("PATH", "/nonexistent")
        .args([
            "examples/foozip.sql",
            "--input",
            "../../assets/foozip/sample.bin",
            "--explain",
        ])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&out.stdout).unwrap(),
        serde_json::json!({"columns":["total"],"rows":[[214]]})
    );
}
