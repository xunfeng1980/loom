use loom_sql::{
    distribution::{fallibility::ErrorPolicy, Program},
    Cell, Limits,
};
use serde_json::json;

#[test]
fn checked_artifact_reports_risks_without_a_frontend_or_input() {
    let p = Program::load(include_bytes!("fixtures/analyze.substrait")).unwrap();
    let report = p.fallibility();
    assert_eq!(report.on_error, ErrorPolicy::Abort);
    assert!(report.require_infallible().is_err());
    assert_eq!(
        json!(report),
        json!({
            "on_error": "abort",
            "risks": ["invalid_input", "aggregate_overflow", "non_finite_aggregate"],
            "outputs": [
                {"name":"samples", "nullable":false},
                {"name":"low", "nullable":true},
                {"name":"high", "nullable":true},
                {"name":"total", "nullable":true},
                {"name":"mean", "nullable":true}
            ]
        })
    );
    #[cfg(feature = "jit")]
    {
        let limits = Limits::default();
        assert!(p.run(Some(&[0; 3]), &limits).is_err());
        assert!(p.run(Some(&[0; 5]), &limits).is_err());
        assert_eq!(
            p.run(Some(&[0; 4]), &limits).unwrap(),
            [[Cell::Int(0), Cell::Null, Cell::Null, Cell::Null, Cell::Null]]
        );
    }
}

#[cfg(feature = "frontend")]
mod compiler {
    use super::*;
    use loom_sql::distribution::{compile, fallibility::Risk::*};

    fn program(sql: &str) -> Program {
        Program::load(&compile(sql).unwrap_or_else(|e| panic!("{sql}: {e}"))).unwrap()
    }

    #[test]
    fn nullable_results_do_not_require_error_handling() {
        let p = program(
            "WITH a(k) AS (VALUES (1)), b(k,v) AS (VALUES (2,3))
             SELECT a.k, b.v, b.v IS NULL AS missing FROM a LEFT JOIN b ON a.k=b.k",
        );
        let report = p.fallibility();
        report.require_infallible().unwrap();
        assert_eq!(
            report
                .outputs
                .iter()
                .map(|o| (o.name.as_str(), o.nullable))
                .collect::<Vec<_>>(),
            [("k", false), ("v", true), ("missing", false)]
        );
        assert!(p.prepare(loom_sql::Backend::Auto).is_err());
    }

    #[test]
    fn conditional_and_nested_operations_are_conservative() {
        let p = program(
            "WITH t(x) AS (VALUES (1)), filtered AS (
                 SELECT x FROM t WHERE TRUE OR x - 1 > 0
             )
             SELECT CASE WHEN x = 1 THEN 2.0 ELSE 1.0e308 * 10.0 END AS y
             FROM filtered ORDER BY y LIMIT 1",
        );
        let report = p.fallibility();
        assert_eq!(report.risks, [IntegerOverflow, NonFiniteFloat].into());
        assert!(report.require_infallible().is_err());
        assert!(p.prepare(loom_sql::Backend::Auto).is_err());
        let report = program(include_str!("../examples/report.sql")).fallibility();
        assert_eq!(
            report.risks,
            [IntegerOverflow, AggregateOverflow, NonFiniteAggregate].into()
        );
    }

    #[test]
    fn checked_errors_are_reported_before_backend_selection() {
        for (sql, risk) in [
            (
                "SELECT x+1 FROM (VALUES (1),(2147483647)) AS t(x)",
                IntegerOverflow,
            ),
            ("SELECT 9223372036854775807 + 1", IntegerOverflow),
            ("SELECT 1.0e308 * 10.0", NonFiniteFloat),
            (
                "SELECT sum(x) FROM (VALUES (9223372036854775807),(1)) AS t(x)",
                AggregateOverflow,
            ),
            (
                "SELECT sum(x) FROM (VALUES (1.0e308),(1.0e308)) AS t(x)",
                NonFiniteAggregate,
            ),
            (
                "SELECT avg(x) FROM (VALUES (1.0e308),(1.0e308)) AS t(x)",
                NonFiniteAggregate,
            ),
        ] {
            let p = program(sql);
            let report = p.fallibility();
            assert_eq!(report.risks, [risk].into(), "{sql}");
            assert!(report.require_infallible().is_err());
        }
    }

    #[cfg(feature = "jit")]
    #[test]
    fn decoder_arithmetic_and_input_layout_are_distinct_risks() {
        let p = program(include_str!("../examples/foozip.sql"));
        assert_eq!(
            p.fallibility().risks,
            [InvalidInput, DecoderOverflow, AggregateOverflow].into()
        );
        let limits = Limits::default();
        let data = [255, 255, 255, 127, 1];
        let err = p.run(Some(&data), &limits).unwrap_err();
        assert!(err.to_string().contains("INTEGER overflow"));
        assert_eq!(p.run(Some(&[0; 4]), &limits).unwrap(), [[Cell::Null]]);
    }
}
