//! Rust adapter for the language-independent corpus in conformance/v1.
//! No frontend, reference backend, or source queries are needed.
use anyhow::{ensure, Context, Result};
use loom_sql::{
    distribution::{HostPolicy, PolicyDenial, Program},
    Backend, Limits,
};
use serde::Deserialize;
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, HashSet},
    fs,
    path::Path,
};

const ROOT: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../conformance/v1");

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Suite {
    version: u32,
    invalid_plans: Vec<InvalidPlan>,
    programs: Vec<Group>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct InvalidPlan {
    plan: String,
    error: LoadFailure,
}

#[derive(Deserialize, Debug)]
#[serde(rename_all = "snake_case")]
enum LoadFailure {
    MalformedProtobuf,
    UnknownField,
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
    grants: Vec<String>,
    functions: Option<Vec<String>>,
    #[serde(default)]
    reject_fallible: bool,
    #[serde(default)]
    reject_nullable: bool,
    input: Option<Vec<u8>>,
    #[serde(default)]
    limits: Overrides,
    #[serde(default)]
    backend_limits: BTreeMap<OptionalBackend, Overrides>,
    expect: Expected,
    #[serde(default)]
    unsupported: Vec<OptionalBackend>,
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
    CapabilityDenied(Vec<String>),
    FunctionDenied(String),
    FallibleProgram(Vec<String>),
    NullableOutput(String),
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
}

#[derive(Deserialize, Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
#[serde(rename_all = "lowercase")]
enum OptionalBackend {
    Jit,
    DuckDb,
    #[serde(rename = "duckdb-native")]
    DuckDbNative,
}

fn suite() -> Result<Suite> {
    let data = fs::read(Path::new(ROOT).join("cases.json"))?;
    let suite: Suite = serde_json::from_slice(&data)?;
    ensure!(suite.version == 1, "unsupported corpus version");
    ensure!(!suite.invalid_plans.is_empty() && !suite.programs.is_empty());
    Ok(suite)
}

fn read_plan(name: &str) -> Result<Vec<u8>> {
    ensure!(name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-'));
    Ok(fs::read(
        Path::new(ROOT).join(format!("plans/{name}.substrait")),
    )?)
}

#[test]
fn rejects_malformed_plans_at_load() -> Result<()> {
    for InvalidPlan { plan, error } in suite()?.invalid_plans {
        let bytes = read_plan(&plan)?;
        let err = Program::load(&bytes)
            .err()
            .with_context(|| format!("loaded {plan}"))?;
        let cause = err.root_cause().to_string();
        let matches = match error {
            LoadFailure::MalformedProtobuf => {
                cause.starts_with("invalid plan: invalid Substrait protobuf: ")
            }
            LoadFailure::UnknownField => {
                cause == "invalid plan: unsupported field in substrait.Plan"
            }
        };
        ensure!(matches, "{plan}: expected {error:?}, got {err:#}");
    }
    Ok(())
}

// Check authorization using typed denials. Match the remaining runtime
// diagnostics here so other implementations can use their own error types.
impl Expected {
    fn accepts_error(&self, backend: Backend, error: &anyhow::Error) -> bool {
        use Failure::*;
        let denial = error.downcast_ref::<PolicyDenial>();
        match self {
            Self::Rows(_) => false,
            Self::CapabilityDenied(names) => {
                matches!(denial, Some(PolicyDenial::Capability(c)) if names.iter().any(|n| n == c.name()))
            }
            Self::FunctionDenied(signature) => {
                matches!(denial, Some(PolicyDenial::Function(sig)) if sig == signature)
            }
            Self::FallibleProgram(risks) => {
                matches!(denial, Some(PolicyDenial::Fallible(got)) if json!(got) == json!(risks))
            }
            Self::NullableOutput(name) => {
                matches!(denial, Some(PolicyDenial::Nullable(got)) if name == got)
            }
            Self::Error(reason) => {
                let message = error.to_string();
                // The interpreter includes the enclosing structural group.
                let message = message
                    .strip_prefix("record 0 field _group_0: ")
                    .unwrap_or(&message);
                message
                    == match reason {
                        MissingInput => "program requires --input",
                        UnusedInput => "unused --input",
                        IncompleteRow => "incomplete input row",
                        StepLimit if backend == Backend::Jit => match message {
                            "record row or step budget exceeded" => message,
                            _ => "step budget exceeded",
                        },
                        StepLimit => "step budget exceeded",
                        CellLimit => "result cell budget exceeded",
                        ByteLimit => "materialization byte budget exceeded",
                        DecoderOverflow | IntegerOverflow if backend == Backend::Jit => {
                            "JIT INTEGER overflow"
                        }
                        DecoderOverflow => "decoder INTEGER overflow",
                        IntegerOverflow => "INTEGER overflow",
                        RecordValidation => "record 0 field temperature: record validation failed",
                    }
            }
        }
    }
}

fn names(strings: &[String]) -> Vec<&str> {
    strings.iter().map(String::as_str).collect()
}

impl Case {
    fn check(&self, program: &Program, backend: Backend) -> Result<()> {
        let mut policy = HostPolicy::only(&names(&self.grants))?;
        if let Some(functions) = &self.functions {
            policy = policy.with_functions(&names(functions))?;
        }
        if self.reject_fallible {
            policy = policy.reject_fallible();
        }
        if self.reject_nullable {
            policy = policy.reject_nullable();
        }
        let backend_key = match backend {
            Backend::Jit => Some(OptionalBackend::Jit),
            Backend::DuckDb => Some(OptionalBackend::DuckDb),
            Backend::DuckDbNative => Some(OptionalBackend::DuckDbNative),
            Backend::Interpreter | Backend::Auto => None,
        };
        let overrides = backend_key
            .and_then(|key| self.backend_limits.get(&key))
            .unwrap_or(&self.limits);
        let defaults = Limits::default();
        let limits = Limits {
            max_steps: overrides
                .max_steps
                .or(self.limits.max_steps)
                .unwrap_or(defaults.max_steps),
            max_cells: overrides
                .max_cells
                .or(self.limits.max_cells)
                .unwrap_or(defaults.max_cells),
            max_bytes: overrides
                .max_bytes
                .or(self.limits.max_bytes)
                .unwrap_or(defaults.max_bytes),
            ..defaults
        };

        let result = program.run_authorized(self.input.as_deref(), backend, &limits, &policy);
        for refused in &self.unsupported {
            let reason = match (refused, backend) {
                (OptionalBackend::Jit, Backend::Jit) => "JIT supports INTEGER/BOOLEAN scans, filters, projections and global SUM/COUNT/MIN/MAX/AVG",
                (OptionalBackend::DuckDb, Backend::DuckDb) => "unsupported DuckDB portable profile",
                (OptionalBackend::DuckDbNative, Backend::DuckDbNative) => "DuckDB native requires a fixed integer stream and a supported global aggregate",
                _ => continue,
            };
            let error = result.err().context("expected explicit profile refusal")?;
            ensure!(
                error.to_string() == reason,
                "expected profile refusal, got {error:#}"
            );
            return Ok(());
        }
        match result {
            Ok(output) => {
                ensure!(
                    output.backend == backend,
                    "fell back to {:?}",
                    output.backend
                );
                let Expected::Rows(expected) = &self.expect else {
                    anyhow::bail!("expected {:?}, got {:?}", self.expect, output.rows);
                };
                let actual = json!(output.rows);
                ensure!(
                    actual == json!(expected),
                    "expected {expected:?}, got {actual}"
                );
            }
            Err(error) => ensure!(
                self.expect.accepts_error(backend, &error),
                "expected {:?}, got {error:#}",
                self.expect
            ),
        }
        Ok(())
    }
}

fn run_suite(backend: Backend) -> Result<()> {
    let mut ids = HashSet::new();
    for Group {
        plan,
        columns,
        cases,
    } in suite()?.programs
    {
        let program = Program::load(&read_plan(&plan)?).with_context(|| plan.clone())?;
        ensure!(program.columns()? == columns, "{plan}: incorrect columns");
        ensure!(!cases.is_empty(), "{plan}: no cases");
        // A shape refusal is known before a case supplies its grants or bytes.
        // Policy and data errors still take precedence where the API requires.
        let refused = cases.iter().any(|case| {
            case.unsupported.iter().any(|b| {
                matches!(
                    (b, backend),
                    (OptionalBackend::Jit, Backend::Jit)
                        | (OptionalBackend::DuckDb, Backend::DuckDb)
                        | (OptionalBackend::DuckDbNative, Backend::DuckDbNative)
                )
            })
        });
        let support = program.backend_capabilities();
        let status = match backend {
            Backend::Interpreter => support.interp,
            Backend::Jit => support.jit,
            Backend::DuckDb => support.duckdb,
            Backend::DuckDbNative => support.duckdb_native,
            Backend::Auto => {
                anyhow::bail!("conformance requires an explicit backend")
            }
        };
        ensure!(
            matches!(
                (&status, refused),
                (
                    loom_sql::distribution::BackendCapability::Supported { .. },
                    false
                ) | (
                    loom_sql::distribution::BackendCapability::Unsupported { .. },
                    true
                )
            ) && program.prepare(backend).is_err() == refused,
            "{plan}: unexpected {backend:?} preflight {status:?}"
        );
        for case in cases {
            ensure!(ids.insert(case.id.clone()), "duplicate case {}", case.id);
            case.check(&program, backend)
                .with_context(|| format!("{backend:?} {plan}/{}", case.id))?;
        }
    }
    Ok(())
}

#[test]
#[cfg(feature = "duckdb-native")]
fn duckdb_native() -> Result<()> {
    run_suite(Backend::DuckDbNative)
}

#[test]
fn interpreter() -> Result<()> {
    run_suite(Backend::Interpreter)
}

#[test]
#[cfg(feature = "jit")]
fn jit() -> Result<()> {
    run_suite(Backend::Jit)
}

// loom-cli enables the adapter for every workspace build. The optional
// backend suite requests both features explicitly and supplies DuckDB.
#[test]
#[cfg(all(feature = "jit", feature = "duckdb"))]
fn duckdb() -> Result<()> {
    run_suite(Backend::DuckDb)
}
