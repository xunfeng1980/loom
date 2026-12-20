#![cfg(feature = "jit")]

use serde::Deserialize;
use serde_json::Value;
use std::{collections::HashSet, error::Error, fs, path::Path};
use substrait_l2core::{HostCatalog, Program, RunLimits};

const ROOT: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../conformance/v1");

type TestResult = Result<(), Box<dyn Error>>;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Suite {
    version: u32,
    profile: String,
    invalid_plans: Vec<InvalidPlan>,
    programs: Vec<Group>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct InvalidPlan {
    plan: String,
    error: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Group {
    plan: String,
    columns: Vec<String>,
    cases: Vec<Case>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Case {
    id: String,
    input: Option<Vec<u8>>,
    #[serde(default)]
    limits: Overrides,
    expect: Expected,
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct Overrides {
    max_steps: Option<usize>,
    max_cells: Option<usize>,
    max_bytes: Option<usize>,
}

#[derive(Deserialize, Debug)]
#[serde(rename_all = "snake_case")]
enum Expected {
    Rows(Vec<Vec<Value>>),
    Error(Failure),
}

#[derive(Deserialize, Debug)]
#[serde(rename_all = "snake_case")]
enum Failure {
    MissingInput,
    UnusedInput,
    IncompleteRow,
    StepLimit,
    CellLimit,
    ByteLimit,
    DecoderOverflow,
    RecordValidation,
    IntegerOverflow,
    BackendUnavailable,
}

fn suite() -> Result<Suite, Box<dyn Error>> {
    let data = fs::read(Path::new(ROOT).join("cases.json"))?;
    let suite: Suite = serde_json::from_slice(&data)?;
    assert_eq!(suite.version, 1);
    assert_eq!(suite.profile, "substrait-l2core/1");
    assert!(!suite.invalid_plans.is_empty() && !suite.programs.is_empty());
    Ok(suite)
}

fn read_plan(name: &str) -> Result<Vec<u8>, Box<dyn Error>> {
    assert!(name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-'));
    Ok(fs::read(
        Path::new(ROOT).join(format!("plans/{name}.substrait")),
    )?)
}

#[test]
fn rejects_malformed_plans_at_load() -> TestResult {
    for InvalidPlan { plan, error } in suite()?.invalid_plans {
        let actual = Program::load(&read_plan(&plan)?)
            .err()
            .unwrap_or_else(|| panic!("loaded {plan}"));
        assert_eq!(actual.code(), error, "{plan}: {actual}");
    }
    Ok(())
}

impl Expected {
    fn accepts(&self, result: substrait_l2core::Result<Vec<Vec<substrait_l2core::Cell>>>) -> bool {
        match (self, result) {
            (Self::Rows(expected), Ok(rows)) => serde_json::to_value(rows)
                .is_ok_and(|actual| actual == Value::from(expected.clone())),
            (Self::Error(expected), Err(error)) => {
                let detail = error.detail();
                match expected {
                    Failure::MissingInput => error.code() == "missing_input",
                    Failure::UnusedInput => error.code() == "unexpected_input",
                    Failure::IncompleteRow => {
                        error.code() == "execution" && detail.contains("incomplete input row")
                    }
                    Failure::StepLimit => error.code() == "step_budget",
                    Failure::CellLimit => error.code() == "output_cell_budget",
                    Failure::ByteLimit => error.code() == "output_byte_budget",
                    Failure::DecoderOverflow | Failure::IntegerOverflow => {
                        error.code() == "execution" && detail.contains("overflow")
                    }
                    Failure::RecordValidation => {
                        error.code() == "execution" && detail.contains("record validation failed")
                    }
                    Failure::BackendUnavailable => error.code() == "backend_unavailable",
                }
            }
            _ => false,
        }
    }
}

#[test]
fn l2s1_jit_conformance() -> TestResult {
    let mut ids = HashSet::new();
    for Group {
        plan,
        columns,
        cases,
    } in suite()?.programs
    {
        let bytes = read_plan(&plan)?;
        let program = Program::load(&bytes)?;
        assert_eq!(
            program.plan().version.as_ref().unwrap().producer,
            "substrait-l2core/1"
        );
        assert_eq!(program.schema().names, columns, "{plan}");
        assert!(!cases.is_empty(), "{plan}: no cases");
        for case in cases {
            assert!(ids.insert(case.id.clone()), "duplicate case {}", case.id);
            let defaults = RunLimits::default();
            let limits = RunLimits {
                max_steps: case.limits.max_steps.unwrap_or(defaults.max_steps),
                max_output_cells: case.limits.max_cells.unwrap_or(defaults.max_output_cells),
                max_output_bytes: case.limits.max_bytes.unwrap_or(defaults.max_output_bytes),
                ..defaults
            };
            let catalog = match case.input {
                Some(input) => HostCatalog::new().with_input(input),
                None => HostCatalog::new(),
            };
            let result = program.run(&catalog, &limits);
            assert!(
                case.expect.accepts(result),
                "{plan}/{}: expected {:?}",
                case.id,
                case.expect
            );
        }
    }
    Ok(())
}
