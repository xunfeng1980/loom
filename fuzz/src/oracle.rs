use crate::{
    case::{Case, StreamCase},
    plan::{load_buffer, load_stream, LoadedCase},
};
use anyhow::{bail, ensure, Context, Result};
use substrait_l2core::{
    Backend, BoundProgram, Cell, Execution, HostCatalog, RunLimits, StreamOptions,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Comparison {
    Matched,
    MaterializationBudgetOnly,
}

#[derive(Clone, Debug, PartialEq)]
pub enum CanonicalCell {
    Null,
    Int(i64),
    Bool(bool),
    Text(String),
    Float(u32),
    Double(u64),
}

pub type CanonicalRows = Vec<Vec<CanonicalCell>>;

#[derive(Clone, Debug)]
pub enum Outcome {
    Success(CanonicalRows),
    Failure(NormalizedError),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ErrorClass {
    IncompleteInput,
    RecordValidation,
    UnsignedI64,
    InvalidFieldSize,
    IntegerOverflow,
    StepBudget,
    CellBudget,
    MaterializationBudget,
    RecordBytesBudget,
    InputBytesBudget,
    TextBudget,
    Poisoned,
    Other,
}

#[derive(Clone, Debug)]
pub struct NormalizedError {
    pub class: ErrorClass,
    pub row: Option<u64>,
    pub field: Option<String>,
    pub message: String,
}

impl NormalizedError {
    pub fn new(error: &dyn std::fmt::Display) -> Self {
        let message = format!("{error:#}");
        let class = classify(&message);
        let (row, field) = location(&message);
        Self {
            class,
            row,
            field,
            message,
        }
    }
}

pub fn run_buffer(case: &Case) -> Result<Comparison> {
    let loaded = load_buffer(case)?;
    let limits = RunLimits {
        max_steps: case.budgets.steps.resolve(RunLimits::default().max_steps),
        max_output_cells: case
            .budgets
            .cells
            .resolve(RunLimits::default().max_output_cells),
        max_output_bytes: case
            .budgets
            .bytes
            .resolve(RunLimits::default().max_output_bytes),
        ..RunLimits::default()
    };
    let catalog = match &loaded.input {
        Some(input) => HostCatalog::new().with_input(input.clone()),
        None => HostCatalog::new(),
    };
    let bound = loaded
        .program
        .bind(&catalog)
        .context("failed to bind a generated L2S1 plan")?;
    bound
        .preflight(Backend::Jit)
        .context("JIT preflight rejected a generated JIT-supported plan")?;
    let actual = buffered_outcome(&bound, &limits)?;
    let warm = match bound.run_with_backend(Backend::Jit, &limits) {
        Ok(execution) => {
            ensure!(
                execution.backend == Backend::Jit,
                "warm JIT changed backend"
            );
            if matches!(&actual, Outcome::Success(_)) {
                ensure!(
                    execution.cache_hit == Some(true),
                    "second JIT execution did not hit the kernel cache"
                );
            }
            Outcome::Success(canonical_rows(&execution))
        }
        Err(error) => Outcome::Failure(NormalizedError::new(&error)),
    };
    compare_outcomes(&actual, &warm).context("JIT cold/warm or error-reentry mismatch")?;
    Ok(Comparison::Matched)
}

fn buffered_outcome(bound: &BoundProgram<'_>, limits: &RunLimits) -> Result<Outcome> {
    match bound.run_with_backend(Backend::Jit, limits) {
        Ok(execution) => {
            ensure!(
                execution.backend == Backend::Jit,
                "backend changed during execution"
            );
            Ok(Outcome::Success(canonical_rows(&execution)))
        }
        Err(error) => Ok(Outcome::Failure(NormalizedError::new(&error))),
    }
}

pub fn run_stream(case: &StreamCase) -> Result<Comparison> {
    let loaded = load_stream(case)?;
    let limits = stream_limits(case);
    let options = stream_options(case);
    let catalog = HostCatalog::new().with_input(
        loaded
            .input
            .clone()
            .context("stream differential requires input")?,
    );
    let buffered = loaded
        .program
        .bind(&catalog)
        .context("failed to bind a generated L2S1 stream plan")?;
    buffered
        .preflight(Backend::Jit)
        .context("JIT stream preflight rejected a generated plan")?;
    let expected = buffered_outcome(&buffered, &limits)?;
    let actual = stream_outcome(&loaded, Backend::Jit, &limits, options, case)?;
    reconcile_materialization(&expected, &actual, || {
        let ample = RunLimits {
            max_output_bytes: RunLimits::default().max_output_bytes,
            ..limits
        };
        Ok((
            buffered_outcome(&buffered, &ample)?,
            stream_outcome(&loaded, Backend::Jit, &ample, options, case)?,
        ))
    })
}

fn stream_limits(case: &StreamCase) -> RunLimits {
    RunLimits {
        max_steps: case
            .budgets
            .sql
            .steps
            .resolve(RunLimits::default().max_steps),
        max_input_bytes: case
            .budgets
            .input_bytes
            .resolve(RunLimits::default().max_input_bytes),
        max_output_cells: case
            .budgets
            .sql
            .cells
            .resolve(RunLimits::default().max_output_cells),
        max_output_bytes: case
            .budgets
            .sql
            .bytes
            .resolve(RunLimits::default().max_output_bytes),
        ..RunLimits::default()
    }
}

fn stream_options(case: &StreamCase) -> StreamOptions {
    StreamOptions {
        chunk_bytes: case.shape.internal_chunk_bytes(),
        max_record_bytes: case
            .budgets
            .record_bytes
            .resolve(StreamOptions::default().max_record_bytes)
            .max(1),
        max_input_bytes: case.budgets.input_bytes.resolve(u32::MAX as usize) as u64,
        window_rows: None,
    }
}

fn stream_outcome(
    loaded: &LoadedCase,
    backend: Backend,
    limits: &RunLimits,
    options: StreamOptions,
    case: &StreamCase,
) -> Result<Outcome> {
    let input = loaded.input.as_deref().context("stream requires input")?;
    let catalog = HostCatalog::new().with_input([]);
    let bound = loaded
        .program
        .bind(&catalog)
        .context("failed to bind empty stream input")?;
    let mut stream = match bound.stream(backend, limits, options) {
        Ok(stream) => stream,
        Err(error) => return Ok(Outcome::Failure(NormalizedError::new(&error))),
    };
    ensure!(
        stream.backend() == backend,
        "stream selected a different backend"
    );
    let mut emissions = Vec::new();
    for partition in case.shape.partitions(input) {
        if let Err(error) = stream.push(partition, |execution| {
            emissions.push(canonical_rows(&execution));
            Ok(())
        }) {
            ensure!(
                emissions.is_empty(),
                "windowless stream published rows before failure"
            );
            let poisoned_push = stream.push(&[], |_| Ok(()));
            ensure!(
                poisoned_push
                    .as_ref()
                    .err()
                    .is_some_and(|e| NormalizedError::new(e).class == ErrorClass::Poisoned),
                "push after failure was not poisoned: {poisoned_push:?}"
            );
            let poisoned_finish = stream.finish(|_| Ok(()));
            ensure!(
                poisoned_finish
                    .as_ref()
                    .err()
                    .is_some_and(|e| NormalizedError::new(e).class == ErrorClass::Poisoned),
                "finish after failure was not poisoned: {poisoned_finish:?}"
            );
            return Ok(Outcome::Failure(NormalizedError::new(&error)));
        }
        ensure!(emissions.is_empty(), "windowless push published a result");
    }
    match stream.finish(|execution| {
        emissions.push(canonical_rows(&execution));
        Ok(())
    }) {
        Ok(()) => {
            ensure!(
                emissions.len() == 1,
                "successful stream emitted {} results",
                emissions.len()
            );
            Ok(Outcome::Success(emissions.pop().expect("one emission")))
        }
        Err(error) => {
            ensure!(
                emissions.is_empty(),
                "failed windowless stream published partial output"
            );
            Ok(Outcome::Failure(NormalizedError::new(&error)))
        }
    }
}

fn reconcile_materialization(
    expected: &Outcome,
    actual: &Outcome,
    ample_replay: impl FnOnce() -> Result<(Outcome, Outcome)>,
) -> Result<Comparison> {
    match compare_outcomes(expected, actual) {
        Ok(()) => Ok(Comparison::Matched),
        Err(error) if one_sided_materialization(expected, actual) => {
            let (tight_success, expected_succeeded) = match (expected, actual) {
                (success @ Outcome::Success(_), Outcome::Failure(error))
                    if error.class == ErrorClass::MaterializationBudget =>
                {
                    (success, true)
                }
                (Outcome::Failure(error), success @ Outcome::Success(_))
                    if error.class == ErrorClass::MaterializationBudget =>
                {
                    (success, false)
                }
                _ => return Err(error),
            };
            let (ample_expected, ample_actual) = ample_replay()?;
            let ample_success = if expected_succeeded {
                &ample_expected
            } else {
                &ample_actual
            };
            compare_outcomes(tight_success, ample_success)
                .context("successful side changed its result between tight and ample max_bytes")?;
            compare_outcomes(&ample_expected, &ample_actual).context(
                "differential persisted with ample max_bytes after a tight materialization difference",
            )?;
            Ok(Comparison::MaterializationBudgetOnly)
        }
        Err(error) => Err(error),
    }
}

fn one_sided_materialization(expected: &Outcome, actual: &Outcome) -> bool {
    matches!(expected, Outcome::Failure(e) if e.class == ErrorClass::MaterializationBudget)
        ^ matches!(actual, Outcome::Failure(e) if e.class == ErrorClass::MaterializationBudget)
}

fn compare_outcomes(expected: &Outcome, actual: &Outcome) -> Result<()> {
    match (expected, actual) {
        (Outcome::Success(expected), Outcome::Success(actual)) => {
            ensure!(
                expected == actual,
                "row mismatch:\nexpected {expected:#?}\nactual   {actual:#?}"
            );
        }
        (Outcome::Failure(expected), Outcome::Failure(actual)) => {
            ensure!(
                expected.class != ErrorClass::Other,
                "unclassified error: {}",
                expected.message
            );
            ensure!(
                actual.class != ErrorClass::Other,
                "unclassified error: {}",
                actual.message
            );
            ensure!(
                expected.class == actual.class
                    && expected.row == actual.row
                    && expected.field == actual.field,
                "error mismatch:\nexpected {expected:#?}\nactual   {actual:#?}"
            );
        }
        _ => bail!("success/failure mismatch:\nexpected {expected:#?}\nactual   {actual:#?}"),
    }
    Ok(())
}

fn canonical_rows(execution: &Execution) -> CanonicalRows {
    execution
        .rows
        .iter()
        .map(|row| {
            row.iter()
                .map(|cell| match cell {
                    Cell::Null => CanonicalCell::Null,
                    Cell::Int(v) => CanonicalCell::Int(*v),
                    Cell::Bool(v) => CanonicalCell::Bool(*v),
                    Cell::Text(v) => CanonicalCell::Text(v.to_string()),
                    Cell::Float(v) => CanonicalCell::Float(v.get().to_bits()),
                    Cell::Double(v) => CanonicalCell::Double(v.get().to_bits()),
                })
                .collect()
        })
        .collect()
}

fn classify(message: &str) -> ErrorClass {
    if message.contains("stream is poisoned") {
        ErrorClass::Poisoned
    } else if message.contains("invalid field size") || message.contains("field size must") {
        ErrorClass::InvalidFieldSize
    } else if message.contains("truncated record")
        || message.contains("incomplete input")
        || message.contains("unterminated record field")
        || message.contains("unexpected end of input")
    {
        ErrorClass::IncompleteInput
    } else if message.contains("unsigned value exceeds i64") {
        ErrorClass::UnsignedI64
    } else if message.contains("record validation failed") {
        ErrorClass::RecordValidation
    } else if message.contains("materialization byte budget") {
        ErrorClass::MaterializationBudget
    } else if message.contains("record text budget") {
        ErrorClass::TextBudget
    } else if message.contains("record byte budget")
        || message.contains("record input exceeds byte budget")
    {
        ErrorClass::RecordBytesBudget
    } else if message.contains("stream input byte limit")
        || message.contains("input exceeds RunLimits.max_input_bytes")
    {
        ErrorClass::InputBytesBudget
    } else if message.contains("result cell budget") {
        ErrorClass::CellBudget
    } else if message.contains("step budget") || message.contains("record row budget") {
        ErrorClass::StepBudget
    } else if message.contains("INTEGER overflow")
        || message.contains("BIGINT overflow")
        || message.contains("aggregate count overflow")
        || message.contains("record arithmetic overflow")
    {
        ErrorClass::IntegerOverflow
    } else {
        ErrorClass::Other
    }
}

fn location(message: &str) -> (Option<u64>, Option<String>) {
    for (index, _) in message.match_indices("record ") {
        let tail = &message[index + "record ".len()..];
        let digits = tail.len() - tail.trim_start_matches(|c: char| c.is_ascii_digit()).len();
        if digits == 0 {
            continue;
        }
        let Ok(row) = tail[..digits].parse() else {
            continue;
        };
        let rest = &tail[digits..];
        let Some(field) = rest.strip_prefix(" field ") else {
            continue;
        };
        let field = field.split(':').next().unwrap_or(field).to_string();
        return (Some(row), Some(field));
    }
    (None, None)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn errors_normalize_to_categories_and_locations() {
        let cases = [
            (
                "record 2 field payload: truncated record",
                ErrorClass::IncompleteInput,
                Some(2),
                Some("payload"),
            ),
            (
                "record 0 field tag: record validation failed",
                ErrorClass::RecordValidation,
                Some(0),
                Some("tag"),
            ),
            (
                "record 1 field f: unsigned value exceeds i64",
                ErrorClass::UnsignedI64,
                Some(1),
                Some("f"),
            ),
            (
                "record 3 field payload: invalid field size",
                ErrorClass::InvalidFieldSize,
                Some(3),
                Some("payload"),
            ),
            (
                "JIT INTEGER overflow",
                ErrorClass::IntegerOverflow,
                None,
                None,
            ),
            (
                "record row or step budget exceeded",
                ErrorClass::StepBudget,
                None,
                None,
            ),
            (
                "result cell budget exceeded",
                ErrorClass::CellBudget,
                None,
                None,
            ),
            (
                "materialization byte budget exceeded",
                ErrorClass::MaterializationBudget,
                None,
                None,
            ),
            (
                "record byte budget exceeded",
                ErrorClass::RecordBytesBudget,
                None,
                None,
            ),
            (
                "stream input byte limit exceeded",
                ErrorClass::InputBytesBudget,
                None,
                None,
            ),
            (
                "record text budget exceeded",
                ErrorClass::TextBudget,
                None,
                None,
            ),
        ];
        for (message, class, row, field) in cases {
            let error = NormalizedError::new(&anyhow::anyhow!(message));
            assert_eq!(error.class, class, "{message}");
            assert_eq!(error.row, row, "{message}");
            assert_eq!(error.field.as_deref(), field, "{message}");
        }
    }

    #[test]
    fn unknown_errors_never_compare_as_unsupported_or_matching() {
        let error = Outcome::Failure(NormalizedError::new(&anyhow::anyhow!(
            "LLVM verifier rejected IR"
        )));
        assert!(compare_outcomes(&error, &error).is_err());
    }

    fn materialization() -> Outcome {
        Outcome::Failure(NormalizedError::new(&anyhow::anyhow!(
            "materialization byte budget exceeded"
        )))
    }

    fn success(value: i64) -> Outcome {
        Outcome::Success(vec![vec![CanonicalCell::Int(value)]])
    }

    #[test]
    fn one_sided_materialization_requires_an_ample_budget_replay() {
        for reverse in [false, true] {
            let (expected, actual) = if reverse {
                (success(7), materialization())
            } else {
                (materialization(), success(7))
            };
            let comparison =
                reconcile_materialization(&expected, &actual, || Ok((success(7), success(7))))
                    .unwrap();
            assert_eq!(comparison, Comparison::MaterializationBudgetOnly);
        }
        assert!(
            reconcile_materialization(&materialization(), &success(7), || {
                Ok((success(7), materialization()))
            })
            .is_err()
        );
    }

    #[test]
    fn materialization_replay_rejects_budget_dependent_success_for_both_sides() {
        for reverse in [false, true] {
            let (expected, actual) = if reverse {
                (success(7), materialization())
            } else {
                (materialization(), success(7))
            };
            let error =
                reconcile_materialization(&expected, &actual, || Ok((success(8), success(8))));
            assert!(
                error.is_err(),
                "accepted budget-dependent rows: reverse={reverse}"
            );
        }
    }

    #[test]
    fn other_errors_are_never_exempted_by_materialization() {
        let unknown = || {
            Outcome::Failure(NormalizedError::new(&anyhow::anyhow!(
                "LLVM verifier rejected IR"
            )))
        };
        for (expected, actual) in [
            (unknown(), materialization()),
            (materialization(), unknown()),
        ] {
            assert!(reconcile_materialization(&expected, &actual, || {
                Ok((success(7), success(7)))
            })
            .is_err());
        }
    }
}
