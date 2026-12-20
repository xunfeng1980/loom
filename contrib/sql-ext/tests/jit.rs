#![cfg(feature = "frontend")]
#![cfg(feature = "jit")]
use loom_sql::{compile, Backend, Limits};
use serde_json::json;

const FOO: &str = include_str!("../examples/foozip.sql");
const FUSED: &str = include_str!("../examples/fused.sql");
const DATA: &[u8] = include_bytes!("../../../assets/foozip/sample.bin");
const TOTAL: &str = "SELECT sum(val) AS total FROM decoded WHERE val > 103;";

fn compare(sql: &str, bytes: Option<&[u8]>) {
    let q = compile(sql, bytes).unwrap_or_else(|e| panic!("{sql}: {e}"));
    let l = Limits::default();
    let actual = q
        .run(Backend::Jit, &l)
        .unwrap_or_else(|e| panic!("{sql}: {e}"));
    assert_eq!(actual.backend, Backend::Jit);
    let warm = q.run(Backend::Auto, &l).unwrap();
    assert_eq!(warm.cache_hit, Some(true));
    assert_eq!(warm.rows, actual.rows);
}

#[test]
fn standalone_pipelines_match() {
    for sql in [
        include_str!("../examples/clip.sql"),include_str!("../examples/orders.sql"),include_str!("../examples/sequence.sql"),
        "SELECT CASE WHEN TRUE THEN 1 ELSE 2147483647 + 1 END, FALSE AND 2147483647+1=1, TRUE OR 2147483647+1=1",
        "SELECT x, x IS NULL, x IS NOT NULL, greatest(least(x*3+7,100),0) FROM (VALUES(-5),(3),(100),(NULL)) AS t(x)",
        "SELECT x, CASE WHEN x IS NULL THEN FALSE WHEN x>0 THEN TRUE END FROM (VALUES (-1),(1),(NULL)) AS t(x)",
        "SELECT x+1 FROM (VALUES (2147483647), (1)) AS t(x) WHERE x < 7",
        "SELECT sum(x),count(*),min(x),max(x),count(x) FROM (VALUES (-2147483648),(-5),(2147483647),(NULL)) AS t(x)",
        "SELECT sum(x),count(*),min(x),max(x),count(x) FROM (VALUES (2)) AS t(x) WHERE FALSE",
        "SELECT sum(x),count(*),min(x),max(x),count(x) FROM (VALUES (NULL)) AS t(x)",
        "SELECT sum(x) FROM (VALUES (2147483647),(2147483647)) AS t(x)",
        "SELECT avg(x), avg(y), count(*) FROM (VALUES(1,NULL),(NULL,3),(2,9)) AS t(x,y)",
        "SELECT avg(x) FROM (VALUES(1),(2)) AS t(x) WHERE FALSE",
        "SELECT TRUE IS NULL, NOT NULL, NULL IS NOT NULL",
        "SELECT 5 ORDER BY 1 LIMIT 1",
        "SELECT x FROM (VALUES(2),(NULL),(1),(2)) AS t(x) ORDER BY x ASC NULLS FIRST LIMIT 3",
        "SELECT x FROM (VALUES(2),(NULL),(1),(2)) AS t(x) ORDER BY x DESC NULLS LAST LIMIT 2",
        "SELECT x FROM (VALUES(2),(NULL),(1),(2)) AS t(x) WHERE x IS NOT NULL ORDER BY x LIMIT 2",
        "SELECT x, avg(x) AS a FROM (VALUES(2),(1),(2)) AS t(x) GROUP BY x ORDER BY a DESC LIMIT 1"
    ]{compare(sql,None)}
    for a in ["TRUE", "FALSE", "NULL"] {
        for b in ["TRUE", "FALSE", "NULL"] {
            compare(&format!("SELECT {a} AND {b}, {a} OR {b}, NOT {a}"), None)
        }
    }
}

#[test]
fn decoder_fuses_and_reuses_across_files() {
    let q = compile(FUSED, Some(DATA)).unwrap();
    assert_eq!(
        q.explain().unwrap(),
        "DecodeScan -> Filter -> Project -> SUM"
    );
    let l = Limits::default();
    let cold = q.run(Backend::Jit, &l).unwrap();
    assert_eq!(cold.cache_hit, Some(false));
    assert_eq!(json!(cold.rows), json!([[656]]));
    let different = [103, 0, 0, 0, 1, 255, 2, 4, 128];
    let second = compile(FUSED, Some(&different)).unwrap();
    assert_ne!(q.to_substrait(), second.to_substrait());
    let warm = second.run(Backend::Jit, &l).unwrap();
    assert_eq!(warm.cache_hit, Some(true));
    assert_eq!(warm.rows, second.execute_with(&l).unwrap());
    assert_eq!(json!(warm.rows), json!([[975]]));
    let changed = compile(&FUSED.replace("val * 3", "val * 2"), Some(DATA))
        .unwrap()
        .run(Backend::Jit, &l)
        .unwrap();
    assert_eq!(changed.cache_hit, Some(false));
    assert_eq!(json!(changed.rows), json!([[442]]));
}
#[test]
fn signed_decode_and_seed_only() {
    let mut bytes = 100_i32.to_le_bytes().to_vec();
    bytes.extend((0..10000).map(|i| ((i * 47) % 256) as u8));
    for input in [
        DATA,
        bytes.as_slice(),
        &i32::MAX.to_le_bytes(),
        &i32::MIN.to_le_bytes(),
    ] {
        compare(FOO, Some(input));
        compare(&FOO.replace("val + bitwise", "val - bitwise"), Some(input));
        compare(
            &FOO.replace(TOTAL, "SELECT val FROM decoded WHERE val <= 104"),
            Some(input),
        );
    }
}
#[test]
fn overflow_and_resource_limits_do_not_retry() {
    for b in [Backend::Jit, Backend::Auto] {
        for sql in [
            "SELECT 2147483647+1",
            "SELECT -2147483648-1",
            "SELECT 50000*50000",
            "SELECT CASE WHEN FALSE THEN 1 ELSE 2147483647+1 END",
        ] {
            assert!(compile(sql, None)
                .unwrap()
                .run(b, &Limits::default())
                .unwrap_err()
                .to_string()
                .contains("overflow"));
        }
        let data = [255, 255, 255, 127, 1];
        assert!(compile(FOO, Some(&data))
            .unwrap()
            .run(b, &Limits::default())
            .unwrap_err()
            .to_string()
            .contains("overflow"));
        let q = compile(FOO, Some(DATA)).unwrap();
        for l in [
            Limits {
                max_steps: 3,
                ..Default::default()
            },
            Limits {
                max_cells: 0,
                ..Default::default()
            },
            Limits {
                max_bytes: 1,
                ..Default::default()
            },
        ] {
            assert!(q.run(b, &l).unwrap_err().to_string().contains("budget"));
        }
    }
}

#[test]
fn native_sort_has_an_independent_row_budget() {
    let q = compile("SELECT x FROM (VALUES(3),(1),(2)) AS t(x) ORDER BY x", None).unwrap();
    let error = q
        .run(
            Backend::Jit,
            &Limits {
                max_sort_rows: 2,
                ..Limits::default()
            },
        )
        .unwrap_err();
    assert!(error.to_string().contains("sort row budget"), "{error}");
    assert_eq!(
        json!(q.run(Backend::Jit, &Limits::default()).unwrap().rows),
        json!([[1], [2], [3]])
    );
}

#[test]
fn auto_rejects_other_verified_plans_without_fallback() {
    for sql in [
        include_str!("../examples/report.sql"),
        "SELECT 2147483648",
        "SELECT avg(x) FROM (VALUES(1.5),(2.5)) AS t(x)",
    ] {
        let q = compile(sql, None).unwrap();
        assert!(q.run(Backend::Jit, &Limits::default()).is_err());
        let error = q.run(Backend::Auto, &Limits::default()).unwrap_err();
        assert!(error.to_string().contains("backend_unavailable"), "{error}");
        let error = q.run(Backend::Interpreter, &Limits::default()).unwrap_err();
        assert!(error.to_string().contains("backend_unavailable"));
    }
}
#[test]
fn bounded_native_cache_evicts_oldest_entry() {
    let hit = |n| {
        compile(&format!("SELECT {n}"), None)
            .unwrap()
            .run(Backend::Jit, &Limits::default())
            .unwrap()
            .cache_hit
    };
    for n in 1..=16 {
        assert_eq!(hit(n), Some(false))
    }
    assert_eq!(hit(1), Some(true));
    assert_eq!(hit(17), Some(false));
    assert_eq!(hit(2), Some(false));
    assert_eq!(hit(1), Some(true));
}
