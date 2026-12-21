#![cfg(feature = "frontend")]

use loom_runtime::Program;
use loom_sql::{distribution, MAX_SQL};
use prost::Message;
use std::process::Command;
use substrait_prost::Plan;

const CLIP: &str = include_str!("../examples/clip.sql");
const ORDERS: &str = include_str!("../examples/orders.sql");
const SEQUENCE: &str = include_str!("../examples/sequence.sql");
const FOO: &str = include_str!("../examples/foozip.sql");
#[cfg(feature = "jit")]
const SAMPLE: &[u8] = include_bytes!("../../../assets/foozip/sample.bin");
const TOTAL: &str = "SELECT sum(val) AS total FROM decoded WHERE val > 103;";

fn compile(sql: &str) -> Vec<u8> {
    distribution::compile(sql).unwrap_or_else(|error| panic!("{sql}: {error:#}"))
}

#[cfg(feature = "jit")]
fn load(sql: &str) -> Program {
    Program::load(&compile(sql)).unwrap_or_else(|error| panic!("{sql}: {error}"))
}

#[test]
fn sql_producer_emits_programs_accepted_by_l2core() {
    for sql in [CLIP, ORDERS, SEQUENCE, FOO] {
        let bytes = compile(sql);
        let plan = Plan::decode(bytes.as_slice()).unwrap();
        assert_eq!(
            plan.version.unwrap().producer,
            "substrait-l2core/1",
            "{sql}"
        );
        Program::load(&bytes).unwrap_or_else(|error| panic!("{sql}: {error}"));
    }
}

#[test]
fn l2core_rejects_legacy_producers_and_tampered_functions() {
    let bytes = compile(FOO);
    let mut legacy = Plan::decode(bytes.as_slice()).unwrap();
    legacy.version.as_mut().unwrap().producer = "loom-sql".into();
    let error = match Program::load(&legacy.encode_to_vec()) {
        Err(error) => error,
        Ok(_) => panic!("legacy producer was accepted"),
    };
    assert_eq!(error.code(), "unsupported_version");

    let mut plan = Plan::decode(bytes.as_slice()).unwrap();
    let Some(substrait_prost::plan_rel::RelType::Root(root)) = &mut plan.relations[0].rel_type
    else {
        panic!()
    };
    let Some(substrait_prost::rel::RelType::Aggregate(aggregate)) =
        &mut root.input.as_mut().unwrap().rel_type
    else {
        panic!()
    };
    aggregate.measures[0]
        .measure
        .as_mut()
        .unwrap()
        .function_reference = 999;
    assert!(Program::load(&plan.encode_to_vec()).is_err());
}

#[test]
fn l2core_rejects_relations_outside_the_profile() {
    let bytes = compile(include_str!("../examples/report.sql"));
    let error = match Program::load(&bytes) {
        Err(error) => error,
        Ok(_) => panic!("non-L2S1 relation was accepted"),
    };
    assert_eq!(error.code(), "unsupported_relation");
}

#[test]
fn kaitai_sql_producer_emits_an_l2core_program() {
    let bytes = distribution::compile_with_schema(
        "SELECT count(*), avg(temperature), max(temperature) FROM sensor WHERE temperature >= 20",
        include_str!("../../../assets/program-distribution/sensor.ksy"),
    )
    .unwrap();
    let plan = Plan::decode(bytes.as_slice()).unwrap();
    assert_eq!(plan.version.unwrap().producer, "substrait-l2core/1");
    Program::load(&bytes).unwrap();
}

#[test]
fn never_compile_unsupported_sql() {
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
        &SEQUENCE.replace("n + 1", "n + 0"),
        &SEQUENCE.replace("n < 4", "n < 2000"),
        &SEQUENCE.replace("n < 4", "n > 0"),
    ] {
        assert!(distribution::compile(sql).is_err(), "{sql}");
    }
    assert!(distribution::compile(&"x".repeat(MAX_SQL + 1)).is_err());
    assert!(
        distribution::compile(&format!("SELECT {}1{}", "(".repeat(64), ")".repeat(64))).is_err()
    );
}

#[test]
fn reject_unproven_recurrences() {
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
            distribution::compile(&FOO.replace(from, to)).is_err(),
            "{from} => {to}"
        );
    }
}

#[test]
fn standalone_binary_only_prints_migration_guidance() {
    let out = Command::new(env!("CARGO_BIN_EXE_loom-sql"))
        .env_clear()
        .env("PATH", "/nonexistent")
        .args([
            "examples/foozip.sql",
            "--input",
            "../../assets/foozip/sample.bin",
        ])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2));
    assert!(out.stdout.is_empty());
    let stderr = String::from_utf8(out.stderr).unwrap();
    assert!(stderr.contains("loom compile"), "{stderr}");
    assert!(stderr.contains("loom run"), "{stderr}");
    assert!(stderr.contains("loom-runtime"), "{stderr}");
}

#[cfg(feature = "jit")]
mod execution {
    use super::*;
    use loom_runtime::{HostCatalog, RunLimits};
    use loom_sql::MAX_INPUT;
    use serde_json::{json, Value};

    fn execute(sql: &str, input: Option<&[u8]>) -> Value {
        let program = load(sql);
        let catalog = match input {
            Some(bytes) => HostCatalog::new().with_input(bytes),
            None => HostCatalog::new(),
        };
        let rows = program
            .run(&catalog, &RunLimits::default())
            .unwrap_or_else(|error| panic!("{sql}: {error}"));
        json!({"columns": program.schema().names, "rows": rows})
    }

    fn query(sql: &str) -> Vec<Vec<Option<i64>>> {
        serde_json::from_value(execute(sql, None)["rows"].clone()).unwrap()
    }

    fn query_input(sql: &str, input: &[u8]) -> Vec<Vec<Option<i64>>> {
        serde_json::from_value(execute(sql, Some(input))["rows"].clone()).unwrap()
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
        assert_eq!(query("SELECT x, least(greatest(x * 3 + 7, 0), 100) AS score FROM (VALUES (-5),(3),(100),(NULL)) AS t(x)"), clipped);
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
    fn bounded_sequence() {
        assert_eq!(query(SEQUENCE), [[Some(10)]]);
        assert_eq!(query(&SEQUENCE.replace("n + 1", "n + 2")), [[Some(9)]]);
    }

    #[test]
    fn l2core_executes_decoder_and_binds_each_input() {
        assert_eq!(
            execute(FOO, Some(SAMPLE)),
            json!({"columns":["total"],"rows":[[214]]})
        );
        let sql = FOO.replace(TOTAL, "SELECT val FROM decoded");
        assert_eq!(
            query_input(&sql, SAMPLE),
            [[Some(100)], [Some(103)], [Some(105)], [Some(109)]]
        );
        assert_eq!(
            query_input(&sql, &[0, 0, 0, 0, 255, 128, 127]),
            [[Some(0)], [Some(-1)], [Some(-129)], [Some(-2)]]
        );
        assert_eq!(query_input(&sql, &[255, 255, 255, 255]), [[Some(-1)]]);

        let different = [100, 0, 0, 0, 3, 2, 5];
        let program = load(FOO);
        let run = |input| {
            program
                .run(&HostCatalog::new().with_input(input), &RunLimits::default())
                .unwrap()
        };
        assert_eq!(json!(run(SAMPLE)), json!([[214]]));
        assert_eq!(json!(run(different.as_slice())), json!([[215]]));
        let minus = sql.replace("val + bitwise", "val - bitwise");
        assert_eq!(
            query_input(&minus, SAMPLE),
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
        assert_eq!(query_input(FOO, &data), [[Some(total)]]);
    }

    #[test]
    fn kaitai_sql_executes_through_l2core() {
        let bytes = distribution::compile_with_schema(
            "SELECT count(*), avg(temperature), max(temperature) FROM sensor WHERE temperature >= 20",
            include_str!("../../../assets/program-distribution/sensor.ksy"),
        )
        .unwrap();
        let program = Program::load(&bytes).unwrap();
        let catalog = HostCatalog::new().with_input(
            include_bytes!("../../../assets/program-distribution/sensor.bin").as_slice(),
        );
        let rows = program.run(&catalog, &RunLimits::default()).unwrap();
        assert_eq!(json!(rows), json!([[3, 25.0, 31]]));
    }

    #[test]
    fn l2core_enforces_input_binding_and_resource_limits() {
        let error = load(FOO)
            .run(&HostCatalog::new(), &RunLimits::default())
            .unwrap_err();
        assert_eq!(error.code(), "missing_input");
        let error = load(CLIP)
            .run(
                &HostCatalog::new().with_input(SAMPLE),
                &RunLimits::default(),
            )
            .unwrap_err();
        assert_eq!(error.code(), "unexpected_input");
        assert!(load(FOO)
            .run(
                &HostCatalog::new().with_input([1, 2, 3]),
                &RunLimits::default()
            )
            .is_err());
        assert!(load(FOO)
            .run(
                &HostCatalog::new().with_input(vec![0; MAX_INPUT + 1]),
                &RunLimits::default()
            )
            .is_err());
    }

    #[test]
    fn overflow_is_an_l2core_runtime_error() {
        assert!(load("SELECT 2147483647 + 1")
            .run(&HostCatalog::new(), &RunLimits::default())
            .is_err());
        assert!(load(FOO)
            .run(
                &HostCatalog::new().with_input([255, 255, 255, 127, 1]),
                &RunLimits::default()
            )
            .is_err());
    }
}
