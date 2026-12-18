#![cfg(feature = "frontend")]
use loom_sql::{compile, Limits};
use serde_json::{json, Value};

const REPORT: &str = include_str!("../examples/report.sql");
const ACCUMULATOR: &str = include_str!("../examples/accumulator.sql");
const FOO: &str = include_str!("../examples/foozip.sql");
const DATA: &[u8] = include_bytes!("../../../assets/foozip/sample.bin");

fn run(sql: &str) -> Value {
    let q = compile(sql, None).unwrap_or_else(|e| panic!("{sql}: {e}"));
    json!(q.execute_with(&Limits::default()).unwrap())
}

#[test]
fn report_and_exported_plan() {
    let q = compile(REPORT, None).unwrap();
    assert_eq!(
        q.explain().unwrap(),
        "HashJoin[Left](Values, Values) -> Filter -> GroupBy -> Sort -> Limit"
    );
    loom_substrait_scan::validate_plan(&q.to_substrait(), 0)
        .unwrap()
        .authorize(&[], None)
        .unwrap();
    assert_eq!(
        run(REPORT),
        json!([
            ["east", 3, 2, 56, 5, 12, 8.5],
            ["west", 1, 1, 15, 15, 15, 15.0],
            ["north", 1, 0, null, null, null, null]
        ])
    );
}

#[test]
fn three_valued_logic_and_types() {
    assert_eq!(run("SELECT b AND NULL, b OR NULL, NOT b, b IS NULL, b IS NOT NULL FROM (VALUES (TRUE),(FALSE),(NULL)) AS t(b)"),
    json!([[null,true,false,false,true],[false,null,true,false,true],[null,null,null,true,false]]));
    assert_eq!(run("SELECT FALSE AND 2147483647 + 1 = 0, TRUE OR 2147483647 + 1 = 0, CAST(2147483647 AS BIGINT) + 1, 1.25 * 2, CASE WHEN TRUE THEN 'ok' END"),json!([[false,true,2147483648_i64,2.5,"ok"]]));
    assert_eq!(run("SELECT x, x > 2 FROM (VALUES (1),(2147483648),(NULL)) AS t(x) ORDER BY 1 DESC NULLS FIRST"),json!([[null,null],[2147483648_i64,true],[1,false]]));
    assert_eq!(run("SELECT x FROM (VALUES ('b'),(NULL),('a')) AS t(x) WHERE x IS NOT NULL AND NOT (x = 'b')"),json!([["a"]]));
    assert_eq!(run("SELECT 5 ORDER BY 1 LIMIT 0"), json!([]));
    assert_eq!(run("SELECT 5 ORDER BY 1 LIMIT 1"), json!([[5]]));
}

#[test]
fn aggregate_mapping_empty_and_nulls() {
    let sql="WITH t(k,x) AS (VALUES ('a',1),('a',2),(NULL,NULL),(NULL,NULL)) SELECT count(*), k, avg(x), min(x), max(x), sum(x), count(x) FROM t GROUP BY k ORDER BY k";
    assert_eq!(
        run(sql),
        json!([
            [2, "a", 1.5, 1, 2, 3, 2],
            [2, null, null, null, null, null, 0]
        ])
    );
    assert_eq!(run("WITH t(x) AS (VALUES (1),(NULL)) SELECT count(*),count(x),sum(x),min(x),avg(x),max(x) FROM t WHERE FALSE"),json!([[0,0,null,null,null,null]]));
    assert_eq!(
        run("SELECT x FROM (VALUES (1),(1),(NULL)) AS t(x) GROUP BY x ORDER BY x"),
        json!([[1], [null]])
    );
    assert_eq!(run("WITH t(k,x) AS (VALUES (1,1),(1,3),(2,1)), r AS (SELECT k, sum(x) AS v FROM t GROUP BY k ORDER BY v DESC LIMIT 1) SELECT k,v+2 FROM r"),json!([[1,6]]));
    assert_eq!(run("SELECT b, x, SUM(v) FROM (VALUES (true,1,1.25),(true,1,2),(false,2,NULL)) AS t(b,x,v) GROUP BY x,b ORDER BY 2"),json!([[true,1,3.25],[false,2,null]]));
}

#[test]
fn equi_join_preserves_duplicates_and_skips_null_keys() {
    let sql="WITH a(k,n) AS (VALUES (1,2),(2,2),(NULL,2)), b(k,n,v) AS (VALUES (1,2,7),(1,2,9),(2,3,5),(NULL,2,3)) SELECT a.k,b.v FROM a JOIN b ON b.k=a.k AND a.n=b.n ORDER BY 1,2";
    assert_eq!(run(sql), json!([[1, 7], [1, 9]]));
    assert_eq!(
        run(&sql.replace(" JOIN ", " LEFT OUTER JOIN ")),
        json!([[1, 7], [1, 9], [2, null], [null, null]])
    );
    let sql=FOO.replace("SELECT sum(val) AS total FROM decoded WHERE val > 103;",", dims(k, label) AS (VALUES (105, 'east'),(109, 'west')) SELECT label, sum(val) FROM decoded JOIN dims ON val=k GROUP BY label ORDER BY label");
    let q = compile(&sql, Some(DATA)).unwrap();
    assert_eq!(
        json!(q.execute_with(&Limits::default()).unwrap()),
        json!([["east", 105], ["west", 109]])
    );
}

#[test]
fn recursive_state_and_exhaustion() {
    assert_eq!(run(ACCUMULATOR), json!([[0, 15]]));
    assert_eq!(run("WITH RECURSIVE s(n,a,b) AS (VALUES(0,0,1) UNION ALL SELECT n+1,b,a+b FROM s WHERE n < 10) SELECT a FROM s WHERE n=10"),json!([[55]]));
    for bad in ["n + 1", "n - 0", "n * 2"] {
        assert!(compile(&ACCUMULATOR.replace("n - 1", bad), None).is_err())
    }
    for bad in ["2147483647 + n", "bad + n", "n / 2"] {
        assert!(compile(&ACCUMULATOR.replace("total + n", bad), None).is_err())
    }
    let q = compile(ACCUMULATOR, None).unwrap();
    assert!(q
        .execute_with(&Limits {
            max_steps: 48,
            ..Default::default()
        })
        .is_err());
    assert!(q
        .execute_with(&Limits {
            max_steps: 49,
            ..Default::default()
        })
        .is_ok());
}

#[test]
fn budgets_are_shared_and_reset_each_run() {
    let q = compile(REPORT, None).unwrap();
    for l in [
        Limits {
            max_groups: 2,
            ..Default::default()
        },
        Limits {
            max_sort_rows: 2,
            ..Default::default()
        },
        Limits {
            max_build_rows: 3,
            ..Default::default()
        },
        Limits {
            max_steps: 12,
            ..Default::default()
        },
        Limits {
            max_cells: 20,
            ..Default::default()
        },
        Limits {
            max_bytes: 100,
            ..Default::default()
        },
    ] {
        assert!(
            q.execute_with(&l)
                .unwrap_err()
                .to_string()
                .contains("budget"),
            "{l:?}"
        );
        assert!(q.execute_with(&Limits::default()).is_ok());
    }
    let q=compile("WITH a(k) AS (VALUES(1),(1),(1)), b(k) AS (VALUES(1),(1),(1)) SELECT count(*) FROM a JOIN b ON a.k=b.k",None).unwrap();
    assert!(q
        .execute_with(&Limits {
            max_steps: 14,
            ..Default::default()
        })
        .is_err());
    assert_eq!(q.execute().unwrap(), [[Some(9)]]);
}

#[test]
fn expression_budget_includes_short_circuit_and_unselected_branches() {
    let q = compile(
        "SELECT FALSE AND (1 + 2 = 3), CASE WHEN TRUE THEN 1 ELSE 2 + 3 END",
        None,
    )
    .unwrap();
    assert!(q
        .execute_with(&Limits {
            max_steps: 14,
            ..Default::default()
        })
        .is_err());
    assert_eq!(
        q.execute_with(&Limits {
            max_steps: 15,
            ..Default::default()
        })
        .unwrap(),
        [[loom_sql::Cell::Bool(false), loom_sql::Cell::Int(1)]]
    );
}

#[test]
fn reject_unbound_and_unbounded_shapes() {
    for sql in [
        "SELECT 1 WHERE 1","SELECT 1 OR TRUE","SELECT 1 + '1'","SELECT 1.0 AND 1.0",
        "SELECT sum(1), 2","SELECT 1 AS n ORDER BY x","SELECT sum('x')",
        "SELECT x FROM (VALUES(1),('x')) AS a(x)",
        "SELECT x FROM (VALUES(1)) AS a(x) JOIN (VALUES(1)) AS b(x) ON a.x=b.x",
        "SELECT a.x FROM (VALUES(1)) AS a(x) JOIN (VALUES(1)) AS b(x) ON a.x=a.x",
        "SELECT a.x FROM (VALUES(1)) AS a(x) JOIN (VALUES(1)) AS b(x) ON a.x>b.x",
        "SELECT a.x FROM (VALUES(1)) AS a(x) CROSS JOIN (VALUES(1)) AS b(x)",
        "WITH a(x) AS (VALUES (1)) SELECT 2","SELECT count(DISTINCT x) FROM (VALUES(1)) AS t(x)",
        "WITH RECURSIVE s(n) AS (VALUES(1) UNION ALL SELECT n+1 FROM s WHERE n<5 LIMIT 2) SELECT n FROM s"
    ]{assert!(compile(sql,None).is_err(),"{sql}")}
    for sql in [
        "SELECT 9223372036854775807 + 1",
        "SELECT sum(x) FROM (VALUES (9223372036854775807),(1)) AS t(x)",
        "SELECT 1.0e308 * 10.0",
    ] {
        assert!(
            compile(sql, None)
                .unwrap()
                .execute_with(&Limits::default())
                .is_err(),
            "{sql}"
        );
    }
}

#[test]
fn limited_sort_keeps_only_top_rows_and_preserves_ties() {
    let sql="SELECT t.k, t.id FROM (VALUES (1,0),(1,1),(NULL,2),(5,3),(5,4),(NULL,5),(8,6)) AS t(k,id) ORDER BY t.k DESC NULLS FIRST";
    let all = run(sql);
    for n in 0..=7 {
        let q = compile(&format!("{sql} LIMIT {n}"), None).unwrap();
        let rows = q
            .execute_with(&Limits {
                max_sort_rows: n,
                ..Default::default()
            })
            .unwrap();
        assert_eq!(json!(rows), json!(&all.as_array().unwrap()[..n]));
    }
    assert_eq!(run("SELECT x, count(*) FROM (VALUES (CAST(NULL AS VARCHAR)), ('x')) AS t(x) GROUP BY x ORDER BY x"),json!([["x",1],[null,1]]));
    let mut data = 1_i32.to_le_bytes().to_vec();
    data.extend(std::iter::repeat_n(1, 999_999));
    let sql = FOO.replace(
        "SELECT sum(val) AS total FROM decoded WHERE val > 103;",
        "SELECT val FROM decoded ORDER BY val DESC LIMIT 3",
    );
    let q = compile(&sql, Some(&data)).unwrap();
    assert_eq!(
        json!(q
            .execute_with(&Limits {
                max_sort_rows: 3,
                max_bytes: 1024,
                ..Default::default()
            })
            .unwrap()),
        json!([[1000000], [999999], [999998]])
    );
}
