use crate::case::{
    Case, FixedCase, FixedShape, PlanCase, RecordQuery, StreamCase, StreamPlan, StreamQuery,
    ValuesCase, ValuesExpr, VariableCase,
};
use anyhow::{Context, Result};
use loom_sql::distribution::{compile, compile_with_schema};
use substrait_l2core::Program;

const FIXED: &str = include_str!("../../assets/program-distribution/kaitai/fixed.ksy");
const VARIABLE: &str = include_str!("../../assets/program-distribution/kaitai/variable.ksy");
const FOLD_SQL: &str = include_str!("../../assets/program-distribution/analyze.sql");
const DELTA_PLAN: &[u8] = include_bytes!("../../conformance/v1/plans/delta.substrait");

const ALL_WIDTHS: &str = r#"
meta: {id: numbers}
seq: [{id: items, type: row, repeat: eos}]
types:
  row:
    seq:
      - {id: a, type: u1}
      - {id: b, type: s2be}
      - {id: c, type: s4le}
      - {id: d, type: u4le}
      - {id: e, type: s8be}
      - {id: f, type: u8le}
      - {id: g, type: u2le}
      - {id: h, type: s4be}
      - {id: i, type: s1}
"#;

pub struct LoadedCase {
    pub program: Program,
    pub input: Option<Vec<u8>>,
}

pub fn load_buffer(case: &Case) -> Result<LoadedCase> {
    let (wire, input) = match &case.plan {
        PlanCase::Values(values) => (values_plan(values)?, None),
        PlanCase::Fold(fold) => (compile(FOLD_SQL)?, Some(fold.input())),
        PlanCase::Delta(delta) => (DELTA_PLAN.to_vec(), Some(delta.input())),
        PlanCase::Fixed(fixed) => (fixed_plan(fixed)?, Some(fixed.input())),
        PlanCase::Variable(variable) => (
            variable_plan(variable, variable.query)?,
            Some(variable.input()),
        ),
    };
    let program = Program::load(&wire).context("generated program failed Program::load")?;
    Ok(LoadedCase { program, input })
}

pub fn load_stream(case: &StreamCase) -> Result<LoadedCase> {
    let (wire, input) = match &case.plan {
        StreamPlan::Fixed(fixed) => {
            let sql = stream_sql(case.query);
            (compile_with_schema(sql, FIXED)?, Some(fixed.input()))
        }
        StreamPlan::Variable(variable) => {
            let sql = stream_sql(case.query);
            (
                compile_with_schema(sql, &variable_schema(variable.signed_length))?,
                Some(variable.input()),
            )
        }
    };
    let program = Program::load(&wire).context("generated stream failed Program::load")?;
    Ok(LoadedCase { program, input })
}

fn values_plan(case: &ValuesCase) -> Result<Vec<u8>> {
    let rows = case
        .rows
        .iter()
        .map(|row| {
            let x = row.x.map_or_else(|| "NULL".into(), |v| v.to_string());
            let b = match row.b {
                Some(true) => "TRUE",
                Some(false) => "FALSE",
                None => "NULL",
            };
            format!("({x},{b})")
        })
        .collect::<Vec<_>>()
        .join(",");
    let source = format!("(VALUES {rows}) AS t(x,b)");
    let ValuesCase {
        expr,
        scale,
        threshold,
        ..
    } = case;
    let projection = match expr {
        ValuesExpr::Project => "SELECT x, b".to_string(),
        ValuesExpr::FilterProject => format!("SELECT x + ({scale}), b"),
        ValuesExpr::Case => format!(
            "SELECT CASE WHEN b THEN x + ({scale}) WHEN x IS NULL THEN 7 ELSE 0 END, b IS NULL"
        ),
        ValuesExpr::ShortCircuit => {
            format!("SELECT b AND (x + ({scale}) > 0), b OR (x + ({scale}) > 0), NOT b")
        }
        ValuesExpr::GlobalAggregate => {
            return compile(&format!(
                "SELECT count(*), sum(x), avg(x), min(x), max(x) FROM {source}"
            ))
        }
    };
    let filter = match expr {
        ValuesExpr::FilterProject => format!(" WHERE b AND x > ({threshold})"),
        _ => String::new(),
    };
    compile(&format!("{projection} FROM {source}{filter}"))
}

fn fixed_plan(case: &FixedCase) -> Result<Vec<u8>> {
    if case.shape == FixedShape::AllWidths {
        return compile_with_schema("SELECT * FROM numbers", ALL_WIDTHS);
    }
    let sql = match case.query {
        RecordQuery::Scan => "SELECT device_id, temperature, timestamp, humidity FROM sensor",
        RecordQuery::FilterProject => {
            "SELECT device_id, temperature * 3, timestamp, humidity >= 100 FROM sensor WHERE temperature >= 20"
        }
        RecordQuery::GlobalAggregate => {
            "SELECT count(*), avg(temperature), max(temperature) FROM sensor WHERE temperature >= 20"
        }
    };
    compile_with_schema(sql, FIXED)
}

fn variable_plan(case: &VariableCase, query: RecordQuery) -> Result<Vec<u8>> {
    let sql = match query {
        RecordQuery::Scan => {
            "SELECT temperature, humidity + 1, len_payload FROM sensor WHERE humidity > 0"
        }
        RecordQuery::FilterProject => {
            "SELECT temperature, humidity + 1, len_payload FROM sensor WHERE humidity > 0"
        }
        RecordQuery::GlobalAggregate => {
            "SELECT count(*), avg(temperature), max(temperature) FROM sensor WHERE temperature >= 20"
        }
    };
    compile_with_schema(sql, &variable_schema(case.signed_length))
}

fn variable_schema(signed_length: bool) -> String {
    if signed_length {
        VARIABLE.replace("type: u1", "type: s8be")
    } else {
        VARIABLE.to_string()
    }
}

fn stream_sql(query: StreamQuery) -> &'static str {
    match query {
        StreamQuery::CountAvg => {
            "SELECT count(*), avg(temperature), max(temperature) FROM sensor WHERE temperature >= 20"
        }
        StreamQuery::Extremes => {
            "SELECT count(*), sum(temperature), min(humidity), max(humidity) FROM sensor"
        }
    }
}
