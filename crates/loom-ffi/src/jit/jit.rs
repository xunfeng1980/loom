use std::sync::Arc;

use arrow_array::RecordBatch;
use arrow_schema::{DataType, Schema};

use super::backend::{
    NativeBackendCancellation, NativeBackendDiagnostic, NativeBackendDiagnosticCode,
};
use crate::interp::native_arrow_semantic::NativeArrowSemanticCodegenBufferKind;
use crate::interp::native_arrow_semantic::{
    decide_validated_native_arrow_semantic_codegen_runtime,
    native_arrow_semantic_codegen_replay_evidence, prepare_native_arrow_semantic_codegen_support,
    validate_native_arrow_semantic_codegen_output, NativeArrowSemanticCodegenExecutionReport,
    NativeArrowSemanticCodegenOutputColumn, NativeArrowSemanticCodegenReplayEvidence,
    NativeArrowSemanticCodegenSupportReport, NativeArrowSemanticDiagnosticCode,
};

use super::pipeline::LLVM_LOWERING_PIPELINE;
use crate::interp::runtime_abi::{
    PredicateEnvelope, ProjectionSet, RuntimeExecutionDecision, RuntimeFallbackPolicy,
    RuntimePlanDecisionReport, RuntimeSafetyPolicy, SplitDescriptor,
};

pub const ARROW_SEMANTIC_CODEGEN_JIT_ENTRY_SYMBOL: &str = "loom_arrow_semantic_codegen_buffers";

// ---------------------------------------------------------------------------
// Per-shape native-route disable registry (Phase 48)  —  persistent store
// ---------------------------------------------------------------------------

use std::collections::HashSet;
use std::fs;
use std::io::Write;
use std::path::PathBuf;
use std::sync::{Mutex, OnceLock};

use serde::{Deserialize, Serialize};

const DISABLE_STORE_VERSION: u32 = 2;

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
struct DisableStore {
    version: u32,
    #[serde(default)]
    disabled_shapes: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    last_updated_secs: Option<u64>,
}

impl DisableStore {
    fn load_or_default(path: &std::path::Path) -> Self {
        if !path.exists() {
            return Self::default();
        }
        match fs::read_to_string(path) {
            Ok(text) => serde_json::from_str(&text)
                .ok()
                .filter(|store: &DisableStore| store.version == DISABLE_STORE_VERSION)
                .unwrap_or_default(),
            Err(_) => Self::default(),
        }
    }

    fn save(&self, path: &std::path::Path) -> Result<(), String> {
        let dir = path.parent().ok_or("disable store path has no parent")?;
        fs::create_dir_all(dir).map_err(|e| format!("create dir: {e}"))?;
        let json = serde_json::to_string_pretty(self).map_err(|e| format!("serialize: {e}"))?;
        let mut tmp = path.as_os_str().to_os_string();
        tmp.push(".tmp");
        let tmp_path = PathBuf::from(tmp);
        {
            let mut file = fs::File::create(&tmp_path).map_err(|e| format!("create temp: {e}"))?;
            file.write_all(json.as_bytes())
                .map_err(|e| format!("write temp: {e}"))?;
            file.sync_all().map_err(|e| format!("sync temp: {e}"))?;
        }
        fs::rename(&tmp_path, path).map_err(|e| format!("rename: {e}"))?;
        Ok(())
    }
}

fn disable_store_path() -> PathBuf {
    if let Ok(env) = std::env::var("LOOM_DISABLE_STORE_PATH") {
        return PathBuf::from(env);
    }
    if let Ok(xdg) = std::env::var("XDG_CACHE_HOME") {
        return PathBuf::from(xdg).join("loom").join("disabled-shapes.json");
    }
    if let Ok(home) = std::env::var("HOME") {
        return PathBuf::from(home)
            .join(".cache")
            .join("loom")
            .join("disabled-shapes.json");
    }
    // Fallback to current-dir (should never happen on normal OS)
    PathBuf::from("disabled-shapes.json")
}

static NATIVE_ROUTE_DISABLED_SHAPES: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();

fn disabled_shapes_registry() -> &'static Mutex<HashSet<String>> {
    NATIVE_ROUTE_DISABLED_SHAPES.get_or_init(|| {
        let path = disable_store_path();
        let store = DisableStore::load_or_default(&path);
        let set: HashSet<String> = store.disabled_shapes.into_iter().collect();
        Mutex::new(set)
    })
}

pub fn is_shape_disabled(schema_fingerprint: &str) -> bool {
    disabled_shapes_registry()
        .lock()
        .unwrap()
        .contains(schema_fingerprint)
}

pub fn disable_shape(schema_fingerprint: &str) {
    let mut guard = disabled_shapes_registry().lock().unwrap();
    let inserted = guard.insert(schema_fingerprint.to_string());
    drop(guard);
    if inserted {
        let path = disable_store_path();
        let store = DisableStore {
            version: DISABLE_STORE_VERSION,
            disabled_shapes: disabled_shapes_registry()
                .lock()
                .unwrap()
                .iter()
                .cloned()
                .collect(),
            last_updated_secs: Some(epoch_now_secs()),
        };
        // Best-effort persistence; failures are non-fatal.
        let _ = store.save(&path);
    }
}

fn epoch_now_secs() -> u64 {
    use std::time::SystemTime;
    SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

/// Clear the disabled-shapes registry **and** delete the persistent store.
/// Exposed for integration-test cleanup.  Never called in production code.
#[doc(hidden)]
pub fn reset_disabled_shapes() {
    disabled_shapes_registry().lock().unwrap().clear();
    let path = disable_store_path();
    let _ = fs::remove_file(&path);
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArrowSemanticCodegenJitOutput {
    pub entry_symbol: String,
    pub row_count: u64,
    pub column_count: usize,
    pub backend_identity: String,
    pub columns: Vec<NativeArrowSemanticCodegenOutputColumn>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ArrowSemanticCodegenRouteStatus {
    NativeCandidate,
    InterpreterFallback,
    FailClosed,
    Cancelled,
}

impl ArrowSemanticCodegenRouteStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::NativeCandidate => "native-candidate",
            Self::InterpreterFallback => "interpreter-fallback",
            Self::FailClosed => "fail-closed",
            Self::Cancelled => "cancelled",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ArrowSemanticCodegenCancellationCheckpoint {
    BeforeSupport,
    BeforeJit,
    BeforeValidation,
}

impl ArrowSemanticCodegenCancellationCheckpoint {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::BeforeSupport => "before-support",
            Self::BeforeJit => "before-jit",
            Self::BeforeValidation => "before-validation",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArrowSemanticCodegenResourceEvidence {
    pub route_steps_completed: Vec<String>,
    pub cancellation_checkpoint: Option<String>,
    pub output_buffer_ownership: String,
    pub output_buffer_lifetime: String,
    pub release_assumption: String,
    pub output_value_buffer_bytes: u64,
    pub output_validity_buffer_bytes: u64,
    pub raw_pointer_identity_used: bool,
}

#[derive(Debug, Clone)]
pub struct ArrowSemanticCodegenProductionRouteReport {
    pub status: ArrowSemanticCodegenRouteStatus,
    pub support: NativeArrowSemanticCodegenSupportReport,
    pub jit_output: Option<ArrowSemanticCodegenJitOutput>,
    pub execution: Option<NativeArrowSemanticCodegenExecutionReport>,
    pub runtime_decision: Option<RuntimePlanDecisionReport>,
    pub replay_evidence: Option<NativeArrowSemanticCodegenReplayEvidence>,
    pub cacheable: bool,
    pub resource_evidence: ArrowSemanticCodegenResourceEvidence,
    pub diagnostics: Vec<NativeBackendDiagnostic>,
}

pub fn execute_arrow_semantic_codegen_jit(
    support: &NativeArrowSemanticCodegenSupportReport,
    cancellation: &NativeBackendCancellation,
) -> Result<ArrowSemanticCodegenJitOutput, NativeBackendDiagnostic> {
    if cancellation.cancelled {
        return Err(NativeBackendDiagnostic::new(
            NativeBackendDiagnosticCode::Cancelled,
            "$.cancellation.before_jit",
            cancellation.reason.clone().unwrap_or_else(|| {
                "production Arrow semantic codegen JIT was cancelled".to_string()
            }),
        ));
    }

    if !support.is_supported() {
        let message = support
            .first_error()
            .map(|diagnostic| diagnostic.message.clone())
            .unwrap_or_else(|| {
                "production Arrow semantic codegen requires supported inputs".to_string()
            });
        return Err(NativeBackendDiagnostic::new(
            NativeBackendDiagnosticCode::InvalidBackendArtifact,
            "$.codegen.support",
            message,
        ));
    }

    execute_arrow_semantic_codegen_jit_backend(support)
}

pub fn execute_arrow_semantic_codegen_production_route(
    reference: &RecordBatch,
    cancellation: &NativeBackendCancellation,
    projection: ProjectionSet,
    predicate: PredicateEnvelope,
    split: SplitDescriptor,
    policy: RuntimeSafetyPolicy,
) -> ArrowSemanticCodegenProductionRouteReport {
    execute_arrow_semantic_codegen_production_route_inner(
        reference,
        cancellation,
        None,
        projection,
        predicate,
        split,
        policy,
    )
}

pub fn execute_arrow_semantic_codegen_production_route_with_cancellation_checkpoint(
    reference: &RecordBatch,
    checkpoint: ArrowSemanticCodegenCancellationCheckpoint,
    projection: ProjectionSet,
    predicate: PredicateEnvelope,
    split: SplitDescriptor,
    policy: RuntimeSafetyPolicy,
) -> ArrowSemanticCodegenProductionRouteReport {
    execute_arrow_semantic_codegen_production_route_inner(
        reference,
        &NativeBackendCancellation::default(),
        Some(checkpoint),
        projection,
        predicate,
        split,
        policy,
    )
}

fn execute_arrow_semantic_codegen_production_route_inner(
    reference: &RecordBatch,
    cancellation: &NativeBackendCancellation,
    checkpoint: Option<ArrowSemanticCodegenCancellationCheckpoint>,
    projection: ProjectionSet,
    predicate: PredicateEnvelope,
    split: SplitDescriptor,
    policy: RuntimeSafetyPolicy,
) -> ArrowSemanticCodegenProductionRouteReport {
    let cancel_before_support = cancellation.cancelled
        || checkpoint == Some(ArrowSemanticCodegenCancellationCheckpoint::BeforeSupport);
    if cancellation.cancelled {
        return cancelled_arrow_semantic_codegen_route(
            unsupported_route_support(),
            None,
            ArrowSemanticCodegenCancellationCheckpoint::BeforeSupport,
            cancellation.reason.clone().unwrap_or_else(|| {
                "production Arrow semantic codegen route was cancelled before support extraction"
                    .to_string()
            }),
            Vec::new(),
        );
    }
    if cancel_before_support {
        return ArrowSemanticCodegenProductionRouteReport {
            status: ArrowSemanticCodegenRouteStatus::Cancelled,
            support: unsupported_route_support(),
            jit_output: None,
            execution: None,
            runtime_decision: None,
            replay_evidence: None,
            cacheable: false,
            resource_evidence: arrow_semantic_resource_evidence(
                &[],
                Some(ArrowSemanticCodegenCancellationCheckpoint::BeforeSupport),
                None,
            ),
            diagnostics: vec![NativeBackendDiagnostic::new(
                NativeBackendDiagnosticCode::Cancelled,
                "$.cancellation.before_support",
                checkpoint
                    .map(|checkpoint| {
                        format!(
                            "production Arrow semantic codegen route was cancelled at {}",
                            checkpoint.as_str()
                        )
                    })
                    .unwrap_or_else(|| {
                    "production Arrow semantic codegen route was cancelled before support extraction"
                        .to_string()
                }),
            )],
        };
    }

    let support = prepare_native_arrow_semantic_codegen_support(reference);
    if !support.is_supported() {
        let status = fallback_or_fail_closed(policy);
        let message = support
            .first_error()
            .map(|diagnostic| diagnostic.message.clone())
            .unwrap_or_else(|| {
                "production Arrow semantic codegen route requires supported inputs".to_string()
            });
        return ArrowSemanticCodegenProductionRouteReport {
            status,
            support,
            jit_output: None,
            execution: None,
            runtime_decision: None,
            replay_evidence: None,
            cacheable: false,
            resource_evidence: arrow_semantic_resource_evidence(&["support-rejected"], None, None),
            diagnostics: vec![NativeBackendDiagnostic::new(
                NativeBackendDiagnosticCode::InvalidBackendArtifact,
                "$.codegen.support",
                message,
            )],
        };
    }

    // A shape disabled by a prior native/reference RecordBatch divergence
    // short-circuits before JIT execution.
    let schema_fingerprint = support.schema_fingerprint.clone();
    if is_shape_disabled(&schema_fingerprint) {
        let status = fallback_or_fail_closed(policy);
        return ArrowSemanticCodegenProductionRouteReport {
            status,
            support,
            jit_output: None,
            execution: None,
            runtime_decision: None,
            replay_evidence: None,
            cacheable: false,
            resource_evidence: arrow_semantic_resource_evidence(
                &["support-extracted", "shape-disabled"],
                None,
                None,
            ),
            diagnostics: vec![NativeBackendDiagnostic::new(
                NativeBackendDiagnosticCode::NativeShapeDisabled,
                "$.codegen.shape",
                format!(
                    "native route disabled for schema fingerprint {} due to prior divergence",
                    schema_fingerprint
                ),
            )],
        };
    }

    let before_jit_cancellation;
    let jit_cancellation =
        if checkpoint == Some(ArrowSemanticCodegenCancellationCheckpoint::BeforeJit) {
            before_jit_cancellation = NativeBackendCancellation::cancelled(
                "production Arrow semantic codegen route was cancelled before JIT execution",
            );
            &before_jit_cancellation
        } else {
            cancellation
        };
    let jit = match execute_arrow_semantic_codegen_jit(&support, jit_cancellation) {
        Ok(output) => output,
        Err(diagnostic) => {
            let status = if diagnostic.code == NativeBackendDiagnosticCode::Cancelled {
                ArrowSemanticCodegenRouteStatus::Cancelled
            } else {
                fallback_or_fail_closed(policy)
            };
            return ArrowSemanticCodegenProductionRouteReport {
                status,
                support,
                jit_output: None,
                execution: None,
                runtime_decision: None,
                replay_evidence: None,
                cacheable: false,
                resource_evidence: arrow_semantic_resource_evidence(
                    &["support-extracted"],
                    if diagnostic.code == NativeBackendDiagnosticCode::Cancelled {
                        Some(ArrowSemanticCodegenCancellationCheckpoint::BeforeJit)
                    } else {
                        None
                    },
                    None,
                ),
                diagnostics: vec![diagnostic],
            };
        }
    };

    let before_validation_cancellation;
    let validation_cancellation =
        if checkpoint == Some(ArrowSemanticCodegenCancellationCheckpoint::BeforeValidation) {
            before_validation_cancellation = NativeBackendCancellation::cancelled(
                "production Arrow semantic codegen route was cancelled before validation",
            );
            &before_validation_cancellation
        } else {
            cancellation
        };
    validate_arrow_semantic_codegen_production_route_output_with_cancellation(
        reference,
        support,
        jit,
        validation_cancellation,
        projection,
        predicate,
        split,
        policy,
    )
}

pub fn validate_arrow_semantic_codegen_production_route_output(
    reference: &RecordBatch,
    support: NativeArrowSemanticCodegenSupportReport,
    jit_output: ArrowSemanticCodegenJitOutput,
    projection: ProjectionSet,
    predicate: PredicateEnvelope,
    split: SplitDescriptor,
    policy: RuntimeSafetyPolicy,
) -> ArrowSemanticCodegenProductionRouteReport {
    validate_arrow_semantic_codegen_production_route_output_with_cancellation(
        reference,
        support,
        jit_output,
        &NativeBackendCancellation::default(),
        projection,
        predicate,
        split,
        policy,
    )
}

pub fn validate_arrow_semantic_codegen_production_route_output_with_cancellation(
    reference: &RecordBatch,
    support: NativeArrowSemanticCodegenSupportReport,
    jit_output: ArrowSemanticCodegenJitOutput,
    cancellation: &NativeBackendCancellation,
    projection: ProjectionSet,
    predicate: PredicateEnvelope,
    split: SplitDescriptor,
    policy: RuntimeSafetyPolicy,
) -> ArrowSemanticCodegenProductionRouteReport {
    if cancellation.cancelled {
        return cancelled_arrow_semantic_codegen_route(
            support,
            Some(jit_output),
            ArrowSemanticCodegenCancellationCheckpoint::BeforeValidation,
            cancellation.reason.clone().unwrap_or_else(|| {
                "production Arrow semantic codegen route was cancelled before validation"
                    .to_string()
            }),
            vec!["support-extracted", "jit-executed"],
        );
    }

    if let Err(diagnostic) = validate_arrow_semantic_jit_metadata(&support, &jit_output) {
        let status = fallback_or_fail_closed(policy);
        return ArrowSemanticCodegenProductionRouteReport {
            status,
            support,
            jit_output: Some(jit_output),
            execution: None,
            runtime_decision: None,
            replay_evidence: None,
            cacheable: false,
            resource_evidence: arrow_semantic_resource_evidence(
                &["support-extracted", "jit-executed"],
                None,
                None,
            ),
            diagnostics: vec![diagnostic],
        };
    }

    let execution = validate_native_arrow_semantic_codegen_output(
        reference,
        &support,
        jit_output.backend_identity.clone(),
        jit_output.columns.clone(),
    );

    let has_divergence = execution.validation().is_some_and(|validation| {
        validation.diagnostics().iter().any(|diagnostic| {
            matches!(
                diagnostic.code,
                NativeArrowSemanticDiagnosticCode::NativeOutputMismatch
                    | NativeArrowSemanticDiagnosticCode::NativeSchemaMismatch
            )
        })
    });

    let runtime_decision =
        decide_validated_native_arrow_semantic_codegen_runtime(&execution, policy);

    let replay_result = native_arrow_semantic_codegen_replay_evidence(
        reference, &support, &execution, projection, predicate, split, policy,
    );
    let replay_diagnostic = replay_result.as_ref().err().cloned();
    let replay_evidence = replay_result.ok();

    let (cacheable, status, replay_evidence) = if has_divergence {
        disable_shape(&execution.schema_fingerprint);
        (false, fallback_or_fail_closed(policy), None)
    } else {
        let cacheable = replay_evidence.is_some()
            && runtime_decision.decision == RuntimeExecutionDecision::NativeCandidate;
        let status = if cacheable {
            ArrowSemanticCodegenRouteStatus::NativeCandidate
        } else {
            fallback_or_fail_closed(policy)
        };
        (cacheable, status, replay_evidence)
    };

    let mut diagnostics: Vec<NativeBackendDiagnostic> = execution
        .diagnostics()
        .iter()
        .map(|diagnostic| {
            NativeBackendDiagnostic::new(
                NativeBackendDiagnosticCode::NativeOutputMismatch,
                diagnostic.path.clone(),
                diagnostic.message.clone(),
            )
        })
        .collect();
    if has_divergence {
        diagnostics.push(NativeBackendDiagnostic::new(
            NativeBackendDiagnosticCode::NativeShapeDisabled,
            "$.codegen.shape",
            format!(
                "native route disabled for schema fingerprint {} due to RecordBatch divergence",
                execution.schema_fingerprint
            ),
        ));
    }
    if !has_divergence && execution.diagnostics().is_empty() {
        if let Some(diagnostic) = replay_diagnostic {
            diagnostics.push(NativeBackendDiagnostic::new(
                NativeBackendDiagnosticCode::InvalidBackendArtifact,
                diagnostic.path,
                diagnostic.message,
            ));
        }
    }
    let resource_evidence = arrow_semantic_resource_evidence(
        &["support-extracted", "jit-executed", "validated"],
        None,
        Some(&jit_output),
    );

    ArrowSemanticCodegenProductionRouteReport {
        status,
        support,
        jit_output: Some(jit_output),
        execution: Some(execution),
        runtime_decision: Some(runtime_decision),
        replay_evidence,
        cacheable,
        resource_evidence,
        diagnostics,
    }
}

fn validate_arrow_semantic_jit_metadata(
    support: &NativeArrowSemanticCodegenSupportReport,
    jit_output: &ArrowSemanticCodegenJitOutput,
) -> Result<(), NativeBackendDiagnostic> {
    if jit_output.entry_symbol != ARROW_SEMANTIC_CODEGEN_JIT_ENTRY_SYMBOL {
        return Err(NativeBackendDiagnostic::new(
            NativeBackendDiagnosticCode::JitSymbolMissing,
            "$.jit.arrow_semantic.entry_symbol",
            format!(
                "production Arrow semantic JIT returned entry symbol '{}', expected '{}'",
                jit_output.entry_symbol, ARROW_SEMANTIC_CODEGEN_JIT_ENTRY_SYMBOL
            ),
        ));
    }

    if jit_output.row_count != support.row_count {
        return Err(NativeBackendDiagnostic::new(
            NativeBackendDiagnosticCode::InvalidBackendArtifact,
            "$.jit.arrow_semantic.row_count",
            format!(
                "production Arrow semantic JIT returned row count {}, expected {}",
                jit_output.row_count, support.row_count
            ),
        ));
    }

    if jit_output.column_count != support.column_count {
        return Err(NativeBackendDiagnostic::new(
            NativeBackendDiagnosticCode::InvalidBackendArtifact,
            "$.jit.arrow_semantic.column_count",
            format!(
                "production Arrow semantic JIT returned column count {}, expected {}",
                jit_output.column_count, support.column_count
            ),
        ));
    }

    if jit_output.columns.len() != support.column_count {
        return Err(NativeBackendDiagnostic::new(
            NativeBackendDiagnosticCode::NativeOutputMismatch,
            "$.jit.arrow_semantic.columns",
            format!(
                "production Arrow semantic JIT returned {} output column(s), expected {}",
                jit_output.columns.len(),
                support.column_count
            ),
        ));
    }

    Ok(())
}

fn cancelled_arrow_semantic_codegen_route(
    support: NativeArrowSemanticCodegenSupportReport,
    jit_output: Option<ArrowSemanticCodegenJitOutput>,
    checkpoint: ArrowSemanticCodegenCancellationCheckpoint,
    message: String,
    completed_steps: Vec<&str>,
) -> ArrowSemanticCodegenProductionRouteReport {
    ArrowSemanticCodegenProductionRouteReport {
        status: ArrowSemanticCodegenRouteStatus::Cancelled,
        support,
        jit_output,
        execution: None,
        runtime_decision: None,
        replay_evidence: None,
        cacheable: false,
        resource_evidence: arrow_semantic_resource_evidence(
            &completed_steps,
            Some(checkpoint),
            None,
        ),
        diagnostics: vec![NativeBackendDiagnostic::new(
            NativeBackendDiagnosticCode::Cancelled,
            format!("$.cancellation.{}", checkpoint.as_str().replace('-', "_")),
            message,
        )],
    }
}

fn arrow_semantic_resource_evidence(
    completed_steps: &[&str],
    cancellation_checkpoint: Option<ArrowSemanticCodegenCancellationCheckpoint>,
    jit_output: Option<&ArrowSemanticCodegenJitOutput>,
) -> ArrowSemanticCodegenResourceEvidence {
    let (output_value_buffer_bytes, output_validity_buffer_bytes) = jit_output
        .map(|output| {
            output.columns.iter().fold((0_u64, 0_u64), |acc, column| {
                (
                    acc.0 + column.value_buffer.len() as u64,
                    acc.1
                        + column
                            .validity_buffer
                            .as_ref()
                            .map(|buffer| buffer.len() as u64)
                            .unwrap_or(0),
                )
            })
        })
        .unwrap_or((0, 0));

    ArrowSemanticCodegenResourceEvidence {
        route_steps_completed: completed_steps
            .iter()
            .map(|step| (*step).to_string())
            .collect(),
        cancellation_checkpoint: cancellation_checkpoint
            .map(|checkpoint| checkpoint.as_str().to_string()),
        output_buffer_ownership: "owned-rust-vec".to_string(),
        output_buffer_lifetime: "route-report-owned-before-host-abi-handoff".to_string(),
        release_assumption: "dropped-by-rust-owner; no raw pointer release callback exposed yet"
            .to_string(),
        output_value_buffer_bytes,
        output_validity_buffer_bytes,
        raw_pointer_identity_used: false,
    }
}

fn fallback_or_fail_closed(policy: RuntimeSafetyPolicy) -> ArrowSemanticCodegenRouteStatus {
    if matches!(policy.fallback, RuntimeFallbackPolicy::AllowInterpreter) {
        ArrowSemanticCodegenRouteStatus::InterpreterFallback
    } else {
        ArrowSemanticCodegenRouteStatus::FailClosed
    }
}

fn unsupported_route_support() -> NativeArrowSemanticCodegenSupportReport {
    prepare_native_arrow_semantic_codegen_support(&RecordBatch::new_empty(
        Arc::new(Schema::empty()),
    ))
}

fn execute_arrow_semantic_codegen_jit_backend(
    support: &NativeArrowSemanticCodegenSupportReport,
) -> Result<ArrowSemanticCodegenJitOutput, NativeBackendDiagnostic> {
    use melior::dialect::DialectRegistry;
    use melior::ir::Module;
    use melior::pass;
    use melior::utility::{
        parse_pass_pipeline, register_all_dialects, register_all_llvm_translations,
        register_all_passes,
    };
    use melior::{Context, ExecutionEngine};

    let slot_plans = arrow_semantic_slot_plans(support)?;
    let mlir_text = lower_arrow_semantic_slots_to_standard_mlir(&slot_plans);

    let context = Context::new();
    let registry = DialectRegistry::new();
    register_all_dialects(&registry);
    context.append_dialect_registry(&registry);
    context.load_all_available_dialects();
    register_all_llvm_translations(&context);
    register_all_passes();

    let mut module = Module::parse(&context, &mlir_text).ok_or_else(|| {
        NativeBackendDiagnostic::new(
            NativeBackendDiagnosticCode::JitUnavailable,
            "$.jit.arrow_semantic.mlir.parse",
            "production Arrow semantic JIT failed to parse generated MLIR module",
        )
    })?;

    let pass_manager = pass::PassManager::new(&context);
    parse_pass_pipeline(
        pass_manager.as_operation_pass_manager(),
        LLVM_LOWERING_PIPELINE,
    )
    .map_err(|err| {
        NativeBackendDiagnostic::new(
            NativeBackendDiagnosticCode::JitUnavailable,
            "$.jit.arrow_semantic.mlir.pass_pipeline",
            format!(
                "production Arrow semantic JIT failed to parse LLVM lowering pipeline: {err:?}"
            ),
        )
    })?;
    pass_manager.run(&mut module).map_err(|err| {
        NativeBackendDiagnostic::new(
            NativeBackendDiagnosticCode::JitUnavailable,
            "$.jit.arrow_semantic.mlir.lower_to_llvm",
            format!("production Arrow semantic JIT failed to lower MLIR module to LLVM: {err:?}"),
        )
    })?;

    let engine = ExecutionEngine::new(&module, 2, &[], false, false);
    if engine
        .lookup(ARROW_SEMANTIC_CODEGEN_JIT_ENTRY_SYMBOL)
        .is_null()
    {
        return Err(NativeBackendDiagnostic::new(
            NativeBackendDiagnosticCode::JitSymbolMissing,
            "$.jit.arrow_semantic.symbol",
            format!("JIT entry symbol '{ARROW_SEMANTIC_CODEGEN_JIT_ENTRY_SYMBOL}' was not found"),
        ));
    }

    let mut slots = slot_plans
        .iter()
        .map(ArrowSemanticJitSlotStorage::new)
        .collect::<Result<Vec<_>, _>>()?;
    let mut args = Vec::with_capacity(slots.len() * 2);
    for slot in slots.iter_mut() {
        args.push(slot.input_descriptor_ptr());
    }
    for slot in slots.iter_mut() {
        args.push(slot.output_descriptor_ptr());
    }

    unsafe {
        engine
            .invoke_packed(ARROW_SEMANTIC_CODEGEN_JIT_ENTRY_SYMBOL, &mut args)
            .map_err(|err| {
                NativeBackendDiagnostic::new(
                    NativeBackendDiagnosticCode::JitUnavailable,
                    "$.jit.arrow_semantic.invoke",
                    format!(
                        "production Arrow semantic JIT ExecutionEngine invocation failed: {err:?}"
                    ),
                )
            })?;
    }

    let columns = arrow_semantic_output_columns_from_slots(support, slots)?;
    Ok(ArrowSemanticCodegenJitOutput {
        entry_symbol: ARROW_SEMANTIC_CODEGEN_JIT_ENTRY_SYMBOL.to_string(),
        row_count: support.row_count,
        column_count: support.column_count,
        backend_identity: format!(
            "backend=loom-ffi;entry={};pipeline={};feature=melior",
            ARROW_SEMANTIC_CODEGEN_JIT_ENTRY_SYMBOL, LLVM_LOWERING_PIPELINE
        ),
        columns,
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ArrowSemanticSlotKind {
    I32,
    I64,
    F32,
    F64,
    Bytes,
}

impl ArrowSemanticSlotKind {
    fn mlir_type(self) -> &'static str {
        match self {
            Self::I32 => "i32",
            Self::I64 => "i64",
            Self::F32 => "f32",
            Self::F64 => "f64",
            Self::Bytes => "i8",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ArrowSemanticSlotRole {
    Value,
    Validity,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ArrowSemanticSlotPlan {
    column_index: usize,
    role: ArrowSemanticSlotRole,
    symbol: String,
    kind: ArrowSemanticSlotKind,
    input_bytes: Vec<u8>,
}

fn arrow_semantic_slot_plans(
    support: &NativeArrowSemanticCodegenSupportReport,
) -> Result<Vec<ArrowSemanticSlotPlan>, NativeBackendDiagnostic> {
    let mut slots = Vec::new();
    for column in support.columns() {
        let value_kind = match (&column.value_buffer_kind, &column.data_type) {
            (NativeArrowSemanticCodegenBufferKind::BooleanValueBitmap, DataType::Boolean) => {
                ArrowSemanticSlotKind::Bytes
            }
            (NativeArrowSemanticCodegenBufferKind::FixedWidthValue, DataType::Int32) => {
                ArrowSemanticSlotKind::I32
            }
            (NativeArrowSemanticCodegenBufferKind::FixedWidthValue, DataType::Int64) => {
                ArrowSemanticSlotKind::I64
            }
            (NativeArrowSemanticCodegenBufferKind::FixedWidthValue, DataType::Float32) => {
                ArrowSemanticSlotKind::F32
            }
            (NativeArrowSemanticCodegenBufferKind::FixedWidthValue, DataType::Float64) => {
                ArrowSemanticSlotKind::F64
            }
            _ => {
                return Err(NativeBackendDiagnostic::new(
                    NativeBackendDiagnosticCode::InvalidBackendArtifact,
                    format!("$.codegen.columns[{}].value_buffer_kind", column.index),
                    "production Arrow semantic JIT received an unsupported value buffer kind/type pair",
                ));
            }
        };
        slots.push(ArrowSemanticSlotPlan {
            column_index: column.index,
            role: ArrowSemanticSlotRole::Value,
            symbol: format!("c{}_value", column.index),
            kind: value_kind,
            input_bytes: column.value_buffer.clone(),
        });
        if let Some(validity) = column.validity_buffer.as_ref() {
            slots.push(ArrowSemanticSlotPlan {
                column_index: column.index,
                role: ArrowSemanticSlotRole::Validity,
                symbol: format!("c{}_validity", column.index),
                kind: ArrowSemanticSlotKind::Bytes,
                input_bytes: validity.clone(),
            });
        }
    }
    Ok(slots)
}

fn lower_arrow_semantic_slots_to_standard_mlir(slots: &[ArrowSemanticSlotPlan]) -> String {
    let input_args = slots
        .iter()
        .map(|slot| format!("%{}_in: memref<?x{}>", slot.symbol, slot.kind.mlir_type()));
    let output_args = slots
        .iter()
        .map(|slot| format!("%{}_out: memref<?x{}>", slot.symbol, slot.kind.mlir_type()));
    let args = input_args.chain(output_args).collect::<Vec<_>>().join(", ");

    let mut text = String::new();
    text.push_str("module {\n");
    text.push_str(&format!(
        "  func.func @{ARROW_SEMANTIC_CODEGEN_JIT_ENTRY_SYMBOL}({args}) attributes {{ llvm.emit_c_interface }} {{\n"
    ));
    text.push_str("    %c0 = arith.constant 0 : index\n");
    text.push_str("    %c1 = arith.constant 1 : index\n");
    for slot in slots {
        let ty = slot.kind.mlir_type();
        text.push_str(&format!(
            "    %len_{} = memref.dim %{}_in, %c0 : memref<?x{}>\n",
            slot.symbol, slot.symbol, ty
        ));
        text.push_str(&format!(
            "    scf.for %i_{} = %c0 to %len_{} step %c1 {{\n",
            slot.symbol, slot.symbol
        ));
        text.push_str(&format!(
            "      %value_{} = memref.load %{}_in[%i_{}] : memref<?x{}>\n",
            slot.symbol, slot.symbol, slot.symbol, ty
        ));
        text.push_str(&format!(
            "      memref.store %value_{}, %{}_out[%i_{}] : memref<?x{}>\n",
            slot.symbol, slot.symbol, slot.symbol, ty
        ));
        text.push_str("    }\n");
    }
    text.push_str("    return\n");
    text.push_str("  }\n");
    text.push_str("}\n");
    text
}

#[repr(C)]
struct MemRef1D<T> {
    allocated: *mut T,
    aligned: *mut T,
    offset: isize,
    size0: isize,
    stride0: isize,
}

impl<T> MemRef1D<T> {
    fn new(values: &mut [T]) -> Self {
        let ptr = values.as_mut_ptr();
        Self {
            allocated: ptr,
            aligned: ptr,
            offset: 0,
            size0: values.len() as isize,
            stride0: 1,
        }
    }
}

struct ArrowSemanticJitSlotStorage {
    column_index: usize,
    role: ArrowSemanticSlotRole,
    inner: ArrowSemanticJitSlotInner,
}

enum ArrowSemanticJitSlotInner {
    I32 {
        input: Vec<i32>,
        output: Vec<i32>,
        input_desc: MemRef1D<i32>,
        output_desc: MemRef1D<i32>,
        input_arg: *mut MemRef1D<i32>,
        output_arg: *mut MemRef1D<i32>,
    },
    I64 {
        input: Vec<i64>,
        output: Vec<i64>,
        input_desc: MemRef1D<i64>,
        output_desc: MemRef1D<i64>,
        input_arg: *mut MemRef1D<i64>,
        output_arg: *mut MemRef1D<i64>,
    },
    F32 {
        input: Vec<f32>,
        output: Vec<f32>,
        input_desc: MemRef1D<f32>,
        output_desc: MemRef1D<f32>,
        input_arg: *mut MemRef1D<f32>,
        output_arg: *mut MemRef1D<f32>,
    },
    F64 {
        input: Vec<f64>,
        output: Vec<f64>,
        input_desc: MemRef1D<f64>,
        output_desc: MemRef1D<f64>,
        input_arg: *mut MemRef1D<f64>,
        output_arg: *mut MemRef1D<f64>,
    },
    Bytes {
        input: Vec<u8>,
        output: Vec<u8>,
        input_desc: MemRef1D<u8>,
        output_desc: MemRef1D<u8>,
        input_arg: *mut MemRef1D<u8>,
        output_arg: *mut MemRef1D<u8>,
    },
}

impl ArrowSemanticJitSlotStorage {
    fn new(plan: &ArrowSemanticSlotPlan) -> Result<Self, NativeBackendDiagnostic> {
        let inner = match plan.kind {
            ArrowSemanticSlotKind::I32 => {
                let mut input = bytes_to_i32(&plan.input_bytes)?;
                let mut output = vec![0i32; input.len()];
                let input_desc = MemRef1D::new(&mut input);
                let output_desc = MemRef1D::new(&mut output);
                ArrowSemanticJitSlotInner::I32 {
                    input,
                    output,
                    input_desc,
                    output_desc,
                    input_arg: std::ptr::null_mut(),
                    output_arg: std::ptr::null_mut(),
                }
            }
            ArrowSemanticSlotKind::I64 => {
                let mut input = bytes_to_i64(&plan.input_bytes)?;
                let mut output = vec![0i64; input.len()];
                let input_desc = MemRef1D::new(&mut input);
                let output_desc = MemRef1D::new(&mut output);
                ArrowSemanticJitSlotInner::I64 {
                    input,
                    output,
                    input_desc,
                    output_desc,
                    input_arg: std::ptr::null_mut(),
                    output_arg: std::ptr::null_mut(),
                }
            }
            ArrowSemanticSlotKind::F32 => {
                let mut input = bytes_to_f32(&plan.input_bytes)?;
                let mut output = vec![0f32; input.len()];
                let input_desc = MemRef1D::new(&mut input);
                let output_desc = MemRef1D::new(&mut output);
                ArrowSemanticJitSlotInner::F32 {
                    input,
                    output,
                    input_desc,
                    output_desc,
                    input_arg: std::ptr::null_mut(),
                    output_arg: std::ptr::null_mut(),
                }
            }
            ArrowSemanticSlotKind::F64 => {
                let mut input = bytes_to_f64(&plan.input_bytes)?;
                let mut output = vec![0f64; input.len()];
                let input_desc = MemRef1D::new(&mut input);
                let output_desc = MemRef1D::new(&mut output);
                ArrowSemanticJitSlotInner::F64 {
                    input,
                    output,
                    input_desc,
                    output_desc,
                    input_arg: std::ptr::null_mut(),
                    output_arg: std::ptr::null_mut(),
                }
            }
            ArrowSemanticSlotKind::Bytes => {
                let mut input = plan.input_bytes.clone();
                let mut output = vec![0u8; input.len()];
                let input_desc = MemRef1D::new(&mut input);
                let output_desc = MemRef1D::new(&mut output);
                ArrowSemanticJitSlotInner::Bytes {
                    input,
                    output,
                    input_desc,
                    output_desc,
                    input_arg: std::ptr::null_mut(),
                    output_arg: std::ptr::null_mut(),
                }
            }
        };
        Ok(Self {
            column_index: plan.column_index,
            role: plan.role,
            inner,
        })
    }

    fn input_descriptor_ptr(&mut self) -> *mut () {
        match &mut self.inner {
            ArrowSemanticJitSlotInner::I32 {
                input_desc,
                input_arg,
                ..
            } => {
                *input_arg = input_desc as *mut MemRef1D<i32>;
                input_arg as *mut *mut MemRef1D<i32> as *mut ()
            }
            ArrowSemanticJitSlotInner::I64 {
                input_desc,
                input_arg,
                ..
            } => {
                *input_arg = input_desc as *mut MemRef1D<i64>;
                input_arg as *mut *mut MemRef1D<i64> as *mut ()
            }
            ArrowSemanticJitSlotInner::F32 {
                input_desc,
                input_arg,
                ..
            } => {
                *input_arg = input_desc as *mut MemRef1D<f32>;
                input_arg as *mut *mut MemRef1D<f32> as *mut ()
            }
            ArrowSemanticJitSlotInner::F64 {
                input_desc,
                input_arg,
                ..
            } => {
                *input_arg = input_desc as *mut MemRef1D<f64>;
                input_arg as *mut *mut MemRef1D<f64> as *mut ()
            }
            ArrowSemanticJitSlotInner::Bytes {
                input_desc,
                input_arg,
                ..
            } => {
                *input_arg = input_desc as *mut MemRef1D<u8>;
                input_arg as *mut *mut MemRef1D<u8> as *mut ()
            }
        }
    }

    fn output_descriptor_ptr(&mut self) -> *mut () {
        match &mut self.inner {
            ArrowSemanticJitSlotInner::I32 {
                output_desc,
                output_arg,
                ..
            } => {
                *output_arg = output_desc as *mut MemRef1D<i32>;
                output_arg as *mut *mut MemRef1D<i32> as *mut ()
            }
            ArrowSemanticJitSlotInner::I64 {
                output_desc,
                output_arg,
                ..
            } => {
                *output_arg = output_desc as *mut MemRef1D<i64>;
                output_arg as *mut *mut MemRef1D<i64> as *mut ()
            }
            ArrowSemanticJitSlotInner::F32 {
                output_desc,
                output_arg,
                ..
            } => {
                *output_arg = output_desc as *mut MemRef1D<f32>;
                output_arg as *mut *mut MemRef1D<f32> as *mut ()
            }
            ArrowSemanticJitSlotInner::F64 {
                output_desc,
                output_arg,
                ..
            } => {
                *output_arg = output_desc as *mut MemRef1D<f64>;
                output_arg as *mut *mut MemRef1D<f64> as *mut ()
            }
            ArrowSemanticJitSlotInner::Bytes {
                output_desc,
                output_arg,
                ..
            } => {
                *output_arg = output_desc as *mut MemRef1D<u8>;
                output_arg as *mut *mut MemRef1D<u8> as *mut ()
            }
        }
    }

    fn into_output_bytes(self) -> (usize, ArrowSemanticSlotRole, Vec<u8>) {
        let bytes = match self.inner {
            ArrowSemanticJitSlotInner::I32 { input, output, .. } => {
                let _keepalive = input;
                output.into_iter().flat_map(i32::to_le_bytes).collect()
            }
            ArrowSemanticJitSlotInner::I64 { input, output, .. } => {
                let _keepalive = input;
                output.into_iter().flat_map(i64::to_le_bytes).collect()
            }
            ArrowSemanticJitSlotInner::F32 { input, output, .. } => {
                let _keepalive = input;
                output.into_iter().flat_map(f32::to_le_bytes).collect()
            }
            ArrowSemanticJitSlotInner::F64 { input, output, .. } => {
                let _keepalive = input;
                output.into_iter().flat_map(f64::to_le_bytes).collect()
            }
            ArrowSemanticJitSlotInner::Bytes { input, output, .. } => {
                let _keepalive = input;
                output
            }
        };
        (self.column_index, self.role, bytes)
    }
}

fn arrow_semantic_output_columns_from_slots(
    support: &NativeArrowSemanticCodegenSupportReport,
    slots: Vec<ArrowSemanticJitSlotStorage>,
) -> Result<Vec<NativeArrowSemanticCodegenOutputColumn>, NativeBackendDiagnostic> {
    let mut outputs = slots
        .into_iter()
        .map(ArrowSemanticJitSlotStorage::into_output_bytes)
        .collect::<Vec<_>>();
    let mut columns = Vec::with_capacity(support.column_count);
    for column in support.columns() {
        let value_pos = outputs
            .iter()
            .position(|(idx, role, _)| {
                *idx == column.index && *role == ArrowSemanticSlotRole::Value
            })
            .ok_or_else(|| {
                NativeBackendDiagnostic::new(
                    NativeBackendDiagnosticCode::NativeOutputMismatch,
                    format!("$.jit.arrow_semantic.columns[{}].value", column.index),
                    "production Arrow semantic JIT did not return a value buffer",
                )
            })?;
        let (_, _, value_buffer) = outputs.remove(value_pos);
        let validity_buffer = if column.validity_buffer.is_some() {
            let validity_pos = outputs
                .iter()
                .position(|(idx, role, _)| {
                    *idx == column.index && *role == ArrowSemanticSlotRole::Validity
                })
                .ok_or_else(|| {
                    NativeBackendDiagnostic::new(
                        NativeBackendDiagnosticCode::NativeOutputMismatch,
                        format!("$.jit.arrow_semantic.columns[{}].validity", column.index),
                        "production Arrow semantic JIT did not return a validity buffer",
                    )
                })?;
            let (_, _, validity) = outputs.remove(validity_pos);
            Some(validity)
        } else {
            None
        };
        columns.push(NativeArrowSemanticCodegenOutputColumn {
            index: column.index,
            value_buffer,
            validity_buffer,
        });
    }
    Ok(columns)
}

fn bytes_to_i32(bytes: &[u8]) -> Result<Vec<i32>, NativeBackendDiagnostic> {
    chunks_to_values(bytes, i32::from_le_bytes, "Int32")
}

fn bytes_to_i64(bytes: &[u8]) -> Result<Vec<i64>, NativeBackendDiagnostic> {
    chunks_to_values(bytes, i64::from_le_bytes, "Int64")
}

fn bytes_to_f32(bytes: &[u8]) -> Result<Vec<f32>, NativeBackendDiagnostic> {
    chunks_to_values(bytes, f32::from_le_bytes, "Float32")
}

fn bytes_to_f64(bytes: &[u8]) -> Result<Vec<f64>, NativeBackendDiagnostic> {
    chunks_to_values(bytes, f64::from_le_bytes, "Float64")
}

fn chunks_to_values<const N: usize, T>(
    bytes: &[u8],
    convert: impl Fn([u8; N]) -> T,
    kind: &str,
) -> Result<Vec<T>, NativeBackendDiagnostic> {
    if bytes.len() % N != 0 {
        return Err(NativeBackendDiagnostic::new(
            NativeBackendDiagnosticCode::InvalidBackendArtifact,
            "$.jit.input_value_buffers",
            format!(
                "{kind} input buffer length {} is not {N}-byte aligned",
                bytes.len()
            ),
        ));
    }
    Ok(bytes
        .chunks_exact(N)
        .map(|chunk| {
            let mut array = [0u8; N];
            array.copy_from_slice(chunk);
            convert(array)
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    // -----------------------------------------------------------------------
    // Persistent disable-store tests (Phase 48 P3)
    // -----------------------------------------------------------------------

    #[test]
    fn disable_store_round_trip() {
        let tmp = tempfile::NamedTempFile::new().unwrap();
        let path = tmp.path();
        let store = DisableStore {
            version: DISABLE_STORE_VERSION,
            disabled_shapes: vec!["fp-a".to_string(), "fp-b".to_string()],
            last_updated_secs: Some(42),
        };
        store.save(path).unwrap();
        let loaded = DisableStore::load_or_default(path);
        assert_eq!(loaded.version, DISABLE_STORE_VERSION);
        assert_eq!(loaded.disabled_shapes.len(), 2);
        assert!(loaded.disabled_shapes.contains(&"fp-a".to_string()));
        assert!(loaded.disabled_shapes.contains(&"fp-b".to_string()));
        assert_eq!(loaded.last_updated_secs, Some(42));
    }

    #[test]
    fn disable_store_rejects_previous_validation_version() {
        let tmp = tempfile::NamedTempFile::new().unwrap();
        let store = DisableStore {
            version: DISABLE_STORE_VERSION - 1,
            disabled_shapes: vec!["legacy-fingerprint".to_string()],
            last_updated_secs: Some(42),
        };
        store.save(tmp.path()).unwrap();
        let loaded = DisableStore::load_or_default(tmp.path());
        assert!(loaded.disabled_shapes.is_empty());
    }

    #[test]
    fn disable_store_missing_file_returns_default() {
        let path = std::path::Path::new("/nonexistent/path/disabled-shapes.json");
        let store = DisableStore::load_or_default(path);
        assert_eq!(store.version, 0);
        assert!(store.disabled_shapes.is_empty());
    }

    #[test]
    fn disable_store_path_env_override() {
        let prev = std::env::var("LOOM_DISABLE_STORE_PATH").ok();
        std::env::set_var("LOOM_DISABLE_STORE_PATH", "/tmp/custom.json");
        assert_eq!(
            disable_store_path(),
            std::path::PathBuf::from("/tmp/custom.json")
        );
        match prev {
            Some(v) => std::env::set_var("LOOM_DISABLE_STORE_PATH", v),
            None => std::env::remove_var("LOOM_DISABLE_STORE_PATH"),
        }
    }

    #[test]
    fn disable_store_path_xdg_cache() {
        let prev_loom = std::env::var("LOOM_DISABLE_STORE_PATH").ok();
        let prev_xdg = std::env::var("XDG_CACHE_HOME").ok();
        std::env::remove_var("LOOM_DISABLE_STORE_PATH");
        std::env::set_var("XDG_CACHE_HOME", "/xdg_cache");
        assert_eq!(
            disable_store_path(),
            std::path::PathBuf::from("/xdg_cache/loom/disabled-shapes.json")
        );
        match prev_loom {
            Some(v) => std::env::set_var("LOOM_DISABLE_STORE_PATH", v),
            None => std::env::remove_var("LOOM_DISABLE_STORE_PATH"),
        }
        match prev_xdg {
            Some(v) => std::env::set_var("XDG_CACHE_HOME", v),
            None => std::env::remove_var("XDG_CACHE_HOME"),
        }
    }

    #[test]
    fn registry_disable_and_check() {
        reset_disabled_shapes();
        assert!(!is_shape_disabled("fp-test-1"));
        disable_shape("fp-test-1");
        assert!(is_shape_disabled("fp-test-1"));
        assert!(!is_shape_disabled("fp-test-2"));
        reset_disabled_shapes();
        assert!(!is_shape_disabled("fp-test-1"));
    }
}
