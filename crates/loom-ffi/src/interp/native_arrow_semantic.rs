//! Engine-neutral native execution for Arrow semantic artifacts.
//!
//! Phase 35 deliberately keeps this backend out of host adapter and FFI code. The
//! executor verifies `LMC2(LMA1)` or explicit direct `LMA1` bytes, decodes the
//! Arrow semantic payload, copies supported fixed-width primitive columns
//! through typed Arrow builders, and can compare the result with the decoded
//! reference batch.

use std::sync::Arc;

use arrow_array::{
    types::{Float32Type, Float64Type, Int32Type, Int64Type},
    Array, ArrayRef, BooleanArray, PrimitiveArray, RecordBatch,
};
use arrow_buffer::{BooleanBuffer, Buffer, NullBuffer};
use arrow_data::ArrayData;
use arrow_schema::{DataType, Field, Schema, SchemaRef};

use super::arrow_builder_output::OutputBuilder;
use super::arrow_semantic_codec::{
    decode_arrow_semantic_container_payload, decode_arrow_semantic_payload,
    is_arrow_semantic_container, is_arrow_semantic_payload,
};
use super::artifact_types::{
    verify_artifact, ArtifactVerificationOptions, ArtifactVerificationReport,
    ArtifactVerificationStatus,
};
use super::l2_kernel_registry::L2KernelRegistry;
use super::runtime_abi::{
    decide_runtime_execution, PredicateEnvelope, ProjectionSet, RuntimeAbiVersion,
    RuntimeBackendIdentity, RuntimeCacheKey, RuntimeCacheKeyInput, RuntimeDiagnosticCode,
    RuntimeEmissionDisposition, RuntimeExecutionDecision, RuntimeFallbackPolicy,
    RuntimeLoweringDisposition, RuntimePlanDecisionReport, RuntimeReaderSupport,
    RuntimeSafetyPolicy, SplitDescriptor,
};

pub const NATIVE_ARROW_SEMANTIC_BACKEND: &str = "loom-native-arrow-semantic";
pub const PRODUCTION_NATIVE_ARROW_SEMANTIC_CODEGEN_BACKEND: &str =
    "loom-production-native-arrow-semantic-codegen";
pub const NATIVE_ARROW_SEMANTIC_VALIDATION_VERSION: &str = "record-batch-equivalence-v1";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NativeArrowSemanticDiagnosticCode {
    VerifierRejected,
    UnsupportedArtifact,
    UnsupportedPayload,
    UnsupportedBatchShape,
    UnsupportedType,
    UnsupportedQueryShape,
    NativeOutputMismatch,
    NativeSchemaMismatch,
}

impl NativeArrowSemanticDiagnosticCode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::VerifierRejected => "verifier-rejected",
            Self::UnsupportedArtifact => "unsupported-artifact",
            Self::UnsupportedPayload => "unsupported-payload",
            Self::UnsupportedBatchShape => "unsupported-batch-shape",
            Self::UnsupportedType => "unsupported-type",
            Self::UnsupportedQueryShape => "unsupported-query-shape",
            Self::NativeOutputMismatch => "native-output-mismatch",
            Self::NativeSchemaMismatch => "native-schema-mismatch",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NativeArrowSemanticDiagnostic {
    pub code: NativeArrowSemanticDiagnosticCode,
    pub path: String,
    pub message: String,
}

impl NativeArrowSemanticDiagnostic {
    fn new(
        code: NativeArrowSemanticDiagnosticCode,
        path: impl Into<String>,
        message: impl Into<String>,
    ) -> Self {
        Self {
            code,
            path: path.into(),
            message: message.into(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NativeArrowSemanticCodegenBufferKind {
    FixedWidthValue,
    BooleanValueBitmap,
}

impl NativeArrowSemanticCodegenBufferKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::FixedWidthValue => "fixed-width-value",
            Self::BooleanValueBitmap => "boolean-value-bitmap",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NativeArrowSemanticCodegenColumnInput {
    pub index: usize,
    pub name: String,
    pub data_type: DataType,
    pub nullable: bool,
    pub row_count: u64,
    pub null_count: u64,
    pub value_buffer_kind: NativeArrowSemanticCodegenBufferKind,
    pub value_buffer: Vec<u8>,
    pub validity_buffer: Option<Vec<u8>>,
}

impl NativeArrowSemanticCodegenColumnInput {
    pub fn value_buffer_bytes(&self) -> usize {
        self.value_buffer.len()
    }

    pub fn validity_buffer_bytes(&self) -> usize {
        self.validity_buffer
            .as_ref()
            .map(|buffer| buffer.len())
            .unwrap_or(0)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NativeArrowSemanticCodegenSupportReport {
    pub backend: String,
    pub artifact_kind: String,
    pub payload_kind: String,
    pub row_count: u64,
    pub column_count: usize,
    pub schema_fingerprint: String,
    schema: SchemaRef,
    columns: Vec<NativeArrowSemanticCodegenColumnInput>,
    diagnostics: Vec<NativeArrowSemanticDiagnostic>,
}

impl NativeArrowSemanticCodegenSupportReport {
    pub fn is_supported(&self) -> bool {
        self.diagnostics.is_empty() && !self.columns.is_empty()
    }

    pub fn columns(&self) -> &[NativeArrowSemanticCodegenColumnInput] {
        &self.columns
    }

    pub fn diagnostics(&self) -> &[NativeArrowSemanticDiagnostic] {
        &self.diagnostics
    }

    pub fn first_error(&self) -> Option<&NativeArrowSemanticDiagnostic> {
        self.diagnostics.first()
    }

    fn rejected(diagnostic: NativeArrowSemanticDiagnostic) -> Self {
        Self {
            backend: PRODUCTION_NATIVE_ARROW_SEMANTIC_CODEGEN_BACKEND.to_string(),
            artifact_kind: String::new(),
            payload_kind: String::new(),
            row_count: 0,
            column_count: 0,
            schema_fingerprint: String::new(),
            schema: Arc::new(Schema::empty()),
            columns: Vec::new(),
            diagnostics: vec![diagnostic],
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NativeArrowSemanticCodegenOutputColumn {
    pub index: usize,
    pub value_buffer: Vec<u8>,
    pub validity_buffer: Option<Vec<u8>>,
}

#[derive(Debug, Clone)]
pub struct NativeArrowSemanticCodegenExecutionReport {
    pub backend: String,
    pub backend_identity: String,
    pub artifact_kind: String,
    pub payload_kind: String,
    pub row_count: u64,
    pub column_count: usize,
    pub schema_fingerprint: String,
    output: Option<RecordBatch>,
    validation: Option<NativeArrowSemanticValidationReport>,
    diagnostics: Vec<NativeArrowSemanticDiagnostic>,
}

impl NativeArrowSemanticCodegenExecutionReport {
    pub fn is_supported(&self) -> bool {
        self.diagnostics.is_empty()
            && self.output.is_some()
            && self
                .validation
                .as_ref()
                .is_some_and(|report| report.is_validated())
    }

    pub fn output(&self) -> Option<&RecordBatch> {
        self.output.as_ref()
    }

    pub fn validation(&self) -> Option<&NativeArrowSemanticValidationReport> {
        self.validation.as_ref()
    }

    pub fn diagnostics(&self) -> &[NativeArrowSemanticDiagnostic] {
        &self.diagnostics
    }

    pub fn first_error(&self) -> Option<&NativeArrowSemanticDiagnostic> {
        self.diagnostics.first()
    }

    fn rejected(
        support: Option<&NativeArrowSemanticCodegenSupportReport>,
        backend_identity: impl Into<String>,
        diagnostic: NativeArrowSemanticDiagnostic,
    ) -> Self {
        Self {
            backend: PRODUCTION_NATIVE_ARROW_SEMANTIC_CODEGEN_BACKEND.to_string(),
            backend_identity: backend_identity.into(),
            artifact_kind: support
                .map(|report| report.artifact_kind.clone())
                .unwrap_or_default(),
            payload_kind: support
                .map(|report| report.payload_kind.clone())
                .unwrap_or_default(),
            row_count: support.map(|report| report.row_count).unwrap_or(0),
            column_count: support.map(|report| report.column_count).unwrap_or(0),
            schema_fingerprint: support
                .map(|report| report.schema_fingerprint.clone())
                .unwrap_or_default(),
            output: None,
            validation: None,
            diagnostics: vec![diagnostic],
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NativeArrowSemanticCodegenReplayEvidence {
    pub backend: String,
    pub artifact_digest: String,
    pub artifact_kind: String,
    pub payload_kind: String,
    pub schema_fingerprint: String,
    pub support_fingerprint: String,
    pub output_buffer_fingerprint: String,
    pub reference_batch_fingerprint: String,
    pub native_batch_fingerprint: String,
    pub validation_fingerprint: String,
    pub runtime_cache_stable_id: String,
    pub runtime_cache_canonical_input: String,
    pub replay_fingerprint: String,
}

#[derive(Debug, Clone)]
pub struct NativeArrowSemanticExecutionReport {
    pub backend: String,
    pub artifact_kind: String,
    pub payload_kind: String,
    pub row_count: u64,
    pub column_count: usize,
    output: Option<RecordBatch>,
    diagnostics: Vec<NativeArrowSemanticDiagnostic>,
}

impl NativeArrowSemanticExecutionReport {
    pub fn is_supported(&self) -> bool {
        self.diagnostics.is_empty() && self.output.is_some()
    }

    pub fn output(&self) -> Option<&RecordBatch> {
        self.output.as_ref()
    }

    pub fn diagnostics(&self) -> &[NativeArrowSemanticDiagnostic] {
        &self.diagnostics
    }

    pub fn first_error(&self) -> Option<&NativeArrowSemanticDiagnostic> {
        self.diagnostics.first()
    }

    fn rejected(diagnostic: NativeArrowSemanticDiagnostic) -> Self {
        Self {
            backend: NATIVE_ARROW_SEMANTIC_BACKEND.to_string(),
            artifact_kind: String::new(),
            payload_kind: String::new(),
            row_count: 0,
            column_count: 0,
            output: None,
            diagnostics: vec![diagnostic],
        }
    }
}

#[derive(Debug, Clone)]
pub struct NativeArrowSemanticEquivalenceReport {
    pub backend: String,
    pub artifact_kind: String,
    pub row_count: u64,
    pub column_count: usize,
    pub equivalent: bool,
    diagnostics: Vec<NativeArrowSemanticDiagnostic>,
}

impl NativeArrowSemanticEquivalenceReport {
    pub fn is_equivalent(&self) -> bool {
        self.equivalent && self.diagnostics.is_empty()
    }

    pub fn diagnostics(&self) -> &[NativeArrowSemanticDiagnostic] {
        &self.diagnostics
    }
}

#[derive(Debug, Clone)]
pub struct NativeArrowSemanticValidationReport {
    pub backend: String,
    pub artifact_kind: String,
    pub row_count: u64,
    pub column_count: usize,
    pub schema_equivalent: bool,
    pub value_equivalent: bool,
    pub reference_batch_fingerprint: String,
    pub native_batch_fingerprint: String,
    diagnostics: Vec<NativeArrowSemanticDiagnostic>,
}

impl NativeArrowSemanticValidationReport {
    pub fn is_validated(&self) -> bool {
        self.schema_equivalent && self.value_equivalent && self.diagnostics.is_empty()
    }

    pub fn diagnostics(&self) -> &[NativeArrowSemanticDiagnostic] {
        &self.diagnostics
    }

    pub fn first_error(&self) -> Option<&NativeArrowSemanticDiagnostic> {
        self.diagnostics.first()
    }

    fn rejected(
        artifact_kind: String,
        output: &RecordBatch,
        diagnostic: NativeArrowSemanticDiagnostic,
    ) -> Self {
        Self {
            backend: NATIVE_ARROW_SEMANTIC_BACKEND.to_string(),
            artifact_kind,
            row_count: output.num_rows() as u64,
            column_count: output.num_columns(),
            schema_equivalent: false,
            value_equivalent: false,
            reference_batch_fingerprint: String::new(),
            native_batch_fingerprint: String::new(),
            diagnostics: vec![diagnostic],
        }
    }
}

/// Execute the Arrow-semantic reference path and rematerialize supported columns.
///
/// The embedded Arrow batch is the reference for subsequent native output
/// validation. This entry point does not decode physical input bytes.
pub fn execute_native_arrow_semantic(bytes: &[u8]) -> NativeArrowSemanticExecutionReport {
    execute_native_arrow_semantic_with_options(bytes, &ArtifactVerificationOptions::default())
}

pub fn execute_native_arrow_semantic_with_options(
    bytes: &[u8],
    options: &ArtifactVerificationOptions,
) -> NativeArrowSemanticExecutionReport {
    let registry = L2KernelRegistry::default_for_mvp0();
    let verification = verify_artifact(bytes, &registry, options);
    execute_verified_native_arrow_semantic(bytes, &verification)
}

pub fn execute_verified_native_arrow_semantic(
    bytes: &[u8],
    verification: &ArtifactVerificationReport,
) -> NativeArrowSemanticExecutionReport {
    if verification.status() != ArtifactVerificationStatus::Accepted || !verification.is_ok() {
        return NativeArrowSemanticExecutionReport::rejected(NativeArrowSemanticDiagnostic::new(
            NativeArrowSemanticDiagnosticCode::VerifierRejected,
            "$.verification",
            "native Arrow semantic execution requires an accepted artifact verifier report",
        ));
    }

    let Some(facts) = verification.facts() else {
        return NativeArrowSemanticExecutionReport::rejected(NativeArrowSemanticDiagnostic::new(
            NativeArrowSemanticDiagnosticCode::VerifierRejected,
            "$.facts",
            "accepted artifact verifier report did not expose facts",
        ));
    };

    // Phase 50.1: LMC2/LMA1 kept for backward compat with existing test fixtures.
    // Phase 50 will re-anchor native execution to sidecar overlay.
    // DO NOT remove LMC2/LMA1 acceptance until sidecar-native track is production-ready.
    if !matches!(facts.artifact_kind.as_str(), "LMC2" | "LMA1") {
        return NativeArrowSemanticExecutionReport::rejected(NativeArrowSemanticDiagnostic::new(
            NativeArrowSemanticDiagnosticCode::UnsupportedArtifact,
            "$.facts.artifact_kind",
            format!(
                "unsupported artifact kind '{}'; expected LMC2 or LMA1",
                facts.artifact_kind
            ),
        ));
    }

    if facts.payload_kind.as_deref() != Some("Arrow semantic payload") {
        return NativeArrowSemanticExecutionReport::rejected(NativeArrowSemanticDiagnostic::new(
            NativeArrowSemanticDiagnosticCode::UnsupportedPayload,
            "$.facts.payload_kind",
            "native Arrow semantic execution requires an Arrow semantic payload",
        ));
    }

    let reference = match decode_reference_batch(bytes) {
        Ok(batch) => batch,
        Err(diagnostic) => return NativeArrowSemanticExecutionReport::rejected(diagnostic),
    };

    let mut copied_columns = Vec::with_capacity(reference.num_columns());
    for (idx, column) in reference.columns().iter().enumerate() {
        match copy_supported_column(column.as_ref(), idx) {
            Ok(array) => copied_columns.push(array),
            Err(diagnostic) => return NativeArrowSemanticExecutionReport::rejected(diagnostic),
        }
    }

    let row_count = reference.num_rows() as u64;
    let column_count = reference.num_columns();
    let output = match RecordBatch::try_new(reference.schema(), copied_columns) {
        Ok(batch) => batch,
        Err(_) => {
            return NativeArrowSemanticExecutionReport::rejected(
                NativeArrowSemanticDiagnostic::new(
                    NativeArrowSemanticDiagnosticCode::UnsupportedBatchShape,
                    "$.native.output",
                    "native Arrow semantic output batch construction failed",
                ),
            );
        }
    };

    NativeArrowSemanticExecutionReport {
        backend: NATIVE_ARROW_SEMANTIC_BACKEND.to_string(),
        artifact_kind: facts.artifact_kind.clone(),
        payload_kind: facts.payload_kind.clone().unwrap_or_default(),
        row_count,
        column_count,
        output: Some(output),
        diagnostics: Vec::new(),
    }
}

pub fn prepare_native_arrow_semantic_codegen_support(
    bytes: &[u8],
) -> NativeArrowSemanticCodegenSupportReport {
    prepare_native_arrow_semantic_codegen_support_with_options(
        bytes,
        &ArtifactVerificationOptions::default(),
    )
}

pub fn prepare_native_arrow_semantic_codegen_support_with_options(
    bytes: &[u8],
    options: &ArtifactVerificationOptions,
) -> NativeArrowSemanticCodegenSupportReport {
    let registry = L2KernelRegistry::default_for_mvp0();
    let verification = verify_artifact(bytes, &registry, options);
    prepare_verified_native_arrow_semantic_codegen_support(bytes, &verification)
}

pub fn prepare_verified_native_arrow_semantic_codegen_support(
    bytes: &[u8],
    verification: &ArtifactVerificationReport,
) -> NativeArrowSemanticCodegenSupportReport {
    if verification.status() != ArtifactVerificationStatus::Accepted || !verification.is_ok() {
        return NativeArrowSemanticCodegenSupportReport::rejected(
            NativeArrowSemanticDiagnostic::new(
                NativeArrowSemanticDiagnosticCode::VerifierRejected,
                "$.verification",
                "production native Arrow semantic codegen requires an accepted artifact verifier report",
            ),
        );
    }

    let Some(facts) = verification.facts() else {
        return NativeArrowSemanticCodegenSupportReport::rejected(
            NativeArrowSemanticDiagnostic::new(
                NativeArrowSemanticDiagnosticCode::VerifierRejected,
                "$.facts",
                "accepted artifact verifier report did not expose facts",
            ),
        );
    };

    // Phase 50.1: LMC2/LMA1 kept for backward compat with existing test fixtures.
    // Phase 50 will re-anchor native execution to sidecar overlay.
    // DO NOT remove LMC2/LMA1 acceptance until sidecar-native track is production-ready.
    if !matches!(facts.artifact_kind.as_str(), "LMC2" | "LMA1") {
        return NativeArrowSemanticCodegenSupportReport::rejected(
            NativeArrowSemanticDiagnostic::new(
                NativeArrowSemanticDiagnosticCode::UnsupportedArtifact,
                "$.facts.artifact_kind",
                format!(
                    "unsupported artifact kind '{}'; expected LMC2 or LMA1",
                    facts.artifact_kind
                ),
            ),
        );
    }

    if facts.payload_kind.as_deref() != Some("Arrow semantic payload") {
        return NativeArrowSemanticCodegenSupportReport::rejected(
            NativeArrowSemanticDiagnostic::new(
                NativeArrowSemanticDiagnosticCode::UnsupportedPayload,
                "$.facts.payload_kind",
                "production native Arrow semantic codegen requires an Arrow semantic payload",
            ),
        );
    }

    let reference = match decode_reference_batch(bytes) {
        Ok(batch) => batch,
        Err(diagnostic) => return NativeArrowSemanticCodegenSupportReport::rejected(diagnostic),
    };

    let mut columns = Vec::with_capacity(reference.num_columns());
    for (idx, field) in reference.schema().fields().iter().enumerate() {
        match extract_codegen_column_input(idx, field, reference.column(idx).as_ref()) {
            Ok(column) => columns.push(column),
            Err(diagnostic) => {
                return NativeArrowSemanticCodegenSupportReport::rejected(diagnostic)
            }
        }
    }

    if columns.is_empty() {
        return NativeArrowSemanticCodegenSupportReport::rejected(
            NativeArrowSemanticDiagnostic::new(
                NativeArrowSemanticDiagnosticCode::UnsupportedBatchShape,
                "$.schema.fields",
                "production native Arrow semantic codegen requires at least one supported column",
            ),
        );
    }

    NativeArrowSemanticCodegenSupportReport {
        backend: PRODUCTION_NATIVE_ARROW_SEMANTIC_CODEGEN_BACKEND.to_string(),
        artifact_kind: facts.artifact_kind.clone(),
        payload_kind: facts.payload_kind.clone().unwrap_or_default(),
        row_count: reference.num_rows() as u64,
        column_count: reference.num_columns(),
        schema_fingerprint: schema_fingerprint(&reference),
        schema: reference.schema(),
        columns,
        diagnostics: Vec::new(),
    }
}

pub fn validate_native_arrow_semantic_codegen_output(
    bytes: &[u8],
    support: &NativeArrowSemanticCodegenSupportReport,
    backend_identity: impl Into<String>,
    output_columns: Vec<NativeArrowSemanticCodegenOutputColumn>,
) -> NativeArrowSemanticCodegenExecutionReport {
    validate_native_arrow_semantic_codegen_output_inner(
        bytes,
        support,
        backend_identity.into(),
        output_columns,
    )
}

fn validate_native_arrow_semantic_codegen_output_inner(
    bytes: &[u8],
    support: &NativeArrowSemanticCodegenSupportReport,
    backend_identity: String,
    output_columns: Vec<NativeArrowSemanticCodegenOutputColumn>,
) -> NativeArrowSemanticCodegenExecutionReport {
    if !support.is_supported() {
        let diagnostic = support.first_error().cloned().unwrap_or_else(|| {
            NativeArrowSemanticDiagnostic::new(
                NativeArrowSemanticDiagnosticCode::UnsupportedPayload,
                "$.codegen.support",
                "production native codegen output validation requires supported codegen inputs",
            )
        });
        return NativeArrowSemanticCodegenExecutionReport::rejected(
            Some(support),
            backend_identity,
            diagnostic,
        );
    }

    let batch = match record_batch_from_codegen_output(support, output_columns) {
        Ok(batch) => batch,
        Err(diagnostic) => {
            return NativeArrowSemanticCodegenExecutionReport::rejected(
                Some(support),
                backend_identity,
                diagnostic,
            );
        }
    };

    let validation =
        validate_native_arrow_semantic_output_inner(bytes, support.artifact_kind.clone(), &batch);
    let diagnostics = validation.diagnostics().to_vec();
    NativeArrowSemanticCodegenExecutionReport {
        backend: PRODUCTION_NATIVE_ARROW_SEMANTIC_CODEGEN_BACKEND.to_string(),
        backend_identity,
        artifact_kind: support.artifact_kind.clone(),
        payload_kind: support.payload_kind.clone(),
        row_count: support.row_count,
        column_count: support.column_count,
        schema_fingerprint: support.schema_fingerprint.clone(),
        output: Some(batch),
        validation: Some(validation),
        diagnostics,
    }
}

pub fn decide_validated_native_arrow_semantic_codegen_runtime(
    execution: &NativeArrowSemanticCodegenExecutionReport,
    policy: RuntimeSafetyPolicy,
) -> RuntimePlanDecisionReport {
    let verifier_rejected = execution.first_error().is_some_and(|diagnostic| {
        diagnostic.code == NativeArrowSemanticDiagnosticCode::VerifierRejected
    });
    decide_runtime_execution(&crate::runtime_abi::RuntimeDecisionInput {
        artifact_status: if verifier_rejected {
            ArtifactVerificationStatus::Rejected
        } else {
            ArtifactVerificationStatus::Accepted
        },
        constraints_discharged: false,
        production_lowering_supported: execution.is_supported(),
        reader_support: if verifier_rejected {
            RuntimeReaderSupport::Rejected
        } else {
            RuntimeReaderSupport::Accepted
        },
        emission_disposition: RuntimeEmissionDisposition::SemanticArrow,
        lowering_disposition: if execution.is_supported() {
            RuntimeLoweringDisposition::ProductionLoweringSupported
        } else {
            RuntimeLoweringDisposition::InterpreterOnly
        },
        projection_supported: true,
        predicate_supported: true,
        split_supported: true,
        concurrency_safe: true,
        policy,
    })
}

pub fn validated_native_arrow_semantic_codegen_runtime_cache_key(
    bytes: &[u8],
    execution: &NativeArrowSemanticCodegenExecutionReport,
    projection: ProjectionSet,
    policy: RuntimeSafetyPolicy,
) -> Result<RuntimeCacheKey, NativeArrowSemanticDiagnostic> {
    validated_native_arrow_semantic_codegen_runtime_cache_key_with_shape(
        bytes,
        execution,
        projection,
        PredicateEnvelope::None,
        SplitDescriptor::FullScan {
            row_count: execution.row_count,
        },
        policy,
    )
}

pub fn validated_native_arrow_semantic_codegen_runtime_cache_key_with_shape(
    bytes: &[u8],
    execution: &NativeArrowSemanticCodegenExecutionReport,
    projection: ProjectionSet,
    predicate: PredicateEnvelope,
    split: SplitDescriptor,
    policy: RuntimeSafetyPolicy,
) -> Result<RuntimeCacheKey, NativeArrowSemanticDiagnostic> {
    let decision = decide_validated_native_arrow_semantic_codegen_runtime(execution, policy);
    if decision.decision != RuntimeExecutionDecision::NativeCandidate || !execution.is_supported() {
        let fallback_disabled = decision
            .diagnostics
            .iter()
            .any(|diagnostic| diagnostic.code == RuntimeDiagnosticCode::FallbackDisabled);
        let fallback_note = if fallback_disabled
            && matches!(policy.fallback, RuntimeFallbackPolicy::FailClosedOnly)
        {
            " and interpreter fallback is disabled"
        } else {
            ""
        };
        return Err(NativeArrowSemanticDiagnostic::new(
            NativeArrowSemanticDiagnosticCode::UnsupportedPayload,
            "$.cache.native_arrow_semantic_codegen",
            format!(
                "only RecordBatch-validated production native codegen output may seed runtime cache keys{fallback_note}"
            ),
        ));
    }
    validate_supported_codegen_query_shape(execution, &projection, &predicate, &split)?;

    let validation = execution
        .validation()
        .expect("supported codegen execution must expose validation");
    Ok(RuntimeCacheKey::build(&RuntimeCacheKeyInput {
        abi_version: RuntimeAbiVersion::CURRENT,
        artifact_digest: stable_digest("artifact", bytes),
        facts_fingerprint: format!(
            "artifact_kind={};payload_kind={};schema={};schema_equivalent={};reference={};native={}",
            execution.artifact_kind,
            execution.payload_kind,
            execution.schema_fingerprint,
            validation.schema_equivalent,
            validation.reference_batch_fingerprint,
            validation.native_batch_fingerprint
        ),
        verifier_identity: "not-required".to_string(),
        production_lowering_fingerprint: format!(
            "backend={};identity={};validation={};rows={};columns={};output={}",
            PRODUCTION_NATIVE_ARROW_SEMANTIC_CODEGEN_BACKEND,
            execution.backend_identity,
            NATIVE_ARROW_SEMANTIC_VALIDATION_VERSION,
            execution.row_count,
            execution.column_count,
            output_buffer_fingerprint_for_execution(execution)
                .unwrap_or_else(|_| "output=unavailable".to_string())
        ),
        backend_identity: RuntimeBackendIdentity {
            backend: PRODUCTION_NATIVE_ARROW_SEMANTIC_CODEGEN_BACKEND.to_string(),
            backend_version: NATIVE_ARROW_SEMANTIC_VALIDATION_VERSION.to_string(),
            toolchain: execution.backend_identity.clone(),
            target_triple: "engine-neutral".to_string(),
            cpu_features: Vec::new(),
        },
        projection,
        predicate,
        split,
        policy,
    }))
}

pub fn native_arrow_semantic_codegen_replay_evidence(
    bytes: &[u8],
    support: &NativeArrowSemanticCodegenSupportReport,
    execution: &NativeArrowSemanticCodegenExecutionReport,
    projection: ProjectionSet,
    predicate: PredicateEnvelope,
    split: SplitDescriptor,
    policy: RuntimeSafetyPolicy,
) -> Result<NativeArrowSemanticCodegenReplayEvidence, NativeArrowSemanticDiagnostic> {
    if !support.is_supported() {
        let diagnostic = support.first_error().cloned().unwrap_or_else(|| {
            NativeArrowSemanticDiagnostic::new(
                NativeArrowSemanticDiagnosticCode::UnsupportedPayload,
                "$.codegen.replay.support",
                "production native codegen replay evidence requires supported inputs",
            )
        });
        return Err(diagnostic);
    }
    if !execution.is_supported() {
        let diagnostic = execution.first_error().cloned().unwrap_or_else(|| {
            NativeArrowSemanticDiagnostic::new(
                NativeArrowSemanticDiagnosticCode::UnsupportedPayload,
                "$.codegen.replay.execution",
                "production native codegen replay evidence requires RecordBatch-validated execution",
            )
        });
        return Err(diagnostic);
    }

    let validation = execution
        .validation()
        .expect("supported codegen execution must expose validation");
    let cache_key = validated_native_arrow_semantic_codegen_runtime_cache_key_with_shape(
        bytes, execution, projection, predicate, split, policy,
    )?;
    let artifact_digest = stable_digest("artifact", bytes);
    let support_fingerprint = support_fingerprint(support);
    let output_buffer_fingerprint = output_buffer_fingerprint_for_execution(execution)?;
    let reference_batch_fingerprint = validation.reference_batch_fingerprint.clone();
    let native_batch_fingerprint = validation.native_batch_fingerprint.clone();
    let validation_fingerprint = stable_digest(
        NATIVE_ARROW_SEMANTIC_VALIDATION_VERSION,
        format!(
            "schema={};values={};reference={reference_batch_fingerprint};native={native_batch_fingerprint}",
            validation.schema_equivalent, validation.value_equivalent,
        )
        .as_bytes(),
    );
    let replay_fingerprint = stable_digest(
        "codegen-replay-v2",
        format!(
            "artifact={artifact_digest};support={support_fingerprint};output={output_buffer_fingerprint};validation={validation_fingerprint};cache={}:{}",
            cache_key.stable_id, cache_key.canonical_input
        )
        .as_bytes(),
    );

    Ok(NativeArrowSemanticCodegenReplayEvidence {
        backend: PRODUCTION_NATIVE_ARROW_SEMANTIC_CODEGEN_BACKEND.to_string(),
        artifact_digest,
        artifact_kind: execution.artifact_kind.clone(),
        payload_kind: execution.payload_kind.clone(),
        schema_fingerprint: execution.schema_fingerprint.clone(),
        support_fingerprint,
        output_buffer_fingerprint,
        reference_batch_fingerprint,
        native_batch_fingerprint,
        validation_fingerprint,
        runtime_cache_stable_id: cache_key.stable_id,
        runtime_cache_canonical_input: cache_key.canonical_input,
        replay_fingerprint,
    })
}

fn validate_supported_codegen_query_shape(
    execution: &NativeArrowSemanticCodegenExecutionReport,
    projection: &ProjectionSet,
    predicate: &PredicateEnvelope,
    split: &SplitDescriptor,
) -> Result<(), NativeArrowSemanticDiagnostic> {
    if !matches!(projection, ProjectionSet::All) {
        return Err(NativeArrowSemanticDiagnostic::new(
            NativeArrowSemanticDiagnosticCode::UnsupportedQueryShape,
            "$.runtime.projection",
            "production native Arrow semantic codegen currently supports full projection only",
        ));
    }

    if !matches!(predicate, PredicateEnvelope::None) {
        return Err(NativeArrowSemanticDiagnostic::new(
            NativeArrowSemanticDiagnosticCode::UnsupportedQueryShape,
            "$.runtime.predicate",
            "production native Arrow semantic codegen currently supports unfiltered scans only",
        ));
    }

    match split {
        SplitDescriptor::FullScan { row_count } if *row_count == execution.row_count => Ok(()),
        SplitDescriptor::FullScan { row_count } => Err(NativeArrowSemanticDiagnostic::new(
            NativeArrowSemanticDiagnosticCode::UnsupportedQueryShape,
            "$.runtime.split.row_count",
            format!(
                "production native Arrow semantic codegen full-scan row count {row_count} does not match execution row count {}",
                execution.row_count
            ),
        )),
        SplitDescriptor::RowRange { .. } => Err(NativeArrowSemanticDiagnostic::new(
            NativeArrowSemanticDiagnosticCode::UnsupportedQueryShape,
            "$.runtime.split",
            "production native Arrow semantic codegen currently supports full-scan splits only",
        )),
    }
}

pub fn verify_native_arrow_semantic_equivalence(
    bytes: &[u8],
) -> NativeArrowSemanticEquivalenceReport {
    let execution = execute_native_arrow_semantic(bytes);
    verify_native_arrow_semantic_equivalence_from_execution(bytes, &execution)
}

pub fn verify_native_arrow_semantic_equivalence_from_execution(
    bytes: &[u8],
    execution: &NativeArrowSemanticExecutionReport,
) -> NativeArrowSemanticEquivalenceReport {
    if !execution.is_supported() {
        return NativeArrowSemanticEquivalenceReport {
            backend: NATIVE_ARROW_SEMANTIC_BACKEND.to_string(),
            artifact_kind: execution.artifact_kind.clone(),
            row_count: execution.row_count,
            column_count: execution.column_count,
            equivalent: false,
            diagnostics: execution.diagnostics.clone(),
        };
    }

    let reference = match decode_reference_batch(bytes) {
        Ok(batch) => batch,
        Err(diagnostic) => {
            return NativeArrowSemanticEquivalenceReport {
                backend: NATIVE_ARROW_SEMANTIC_BACKEND.to_string(),
                artifact_kind: execution.artifact_kind.clone(),
                row_count: execution.row_count,
                column_count: execution.column_count,
                equivalent: false,
                diagnostics: vec![diagnostic],
            };
        }
    };

    let output = execution
        .output()
        .expect("supported execution report must expose output");
    let equivalent = output == &reference;
    let diagnostics = if equivalent {
        Vec::new()
    } else {
        vec![NativeArrowSemanticDiagnostic::new(
            NativeArrowSemanticDiagnosticCode::NativeOutputMismatch,
            "$.native.output",
            "native Arrow semantic output does not match decoded reference batch",
        )]
    };

    NativeArrowSemanticEquivalenceReport {
        backend: NATIVE_ARROW_SEMANTIC_BACKEND.to_string(),
        artifact_kind: execution.artifact_kind.clone(),
        row_count: execution.row_count,
        column_count: execution.column_count,
        equivalent,
        diagnostics,
    }
}

pub fn verify_native_arrow_semantic_output_equivalence(
    bytes: &[u8],
    artifact_kind: impl Into<String>,
    output: &RecordBatch,
) -> NativeArrowSemanticEquivalenceReport {
    verify_native_arrow_semantic_equivalence_for_output(bytes, artifact_kind.into(), output)
}

pub fn validate_native_arrow_semantic(bytes: &[u8]) -> NativeArrowSemanticValidationReport {
    let execution = execute_native_arrow_semantic(bytes);
    if !execution.is_supported() {
        return NativeArrowSemanticValidationReport {
            backend: NATIVE_ARROW_SEMANTIC_BACKEND.to_string(),
            artifact_kind: execution.artifact_kind.clone(),
            row_count: execution.row_count,
            column_count: execution.column_count,
            schema_equivalent: false,
            value_equivalent: false,
            reference_batch_fingerprint: String::new(),
            native_batch_fingerprint: String::new(),
            diagnostics: execution.diagnostics.clone(),
        };
    }
    let output = execution
        .output()
        .expect("supported execution report must expose output");
    validate_native_arrow_semantic_output(bytes, execution.artifact_kind.clone(), output)
}

pub fn validate_native_arrow_semantic_output(
    bytes: &[u8],
    artifact_kind: impl Into<String>,
    output: &RecordBatch,
) -> NativeArrowSemanticValidationReport {
    validate_native_arrow_semantic_output_inner(bytes, artifact_kind.into(), output)
}

fn verify_native_arrow_semantic_equivalence_for_output(
    bytes: &[u8],
    artifact_kind: String,
    output: &RecordBatch,
) -> NativeArrowSemanticEquivalenceReport {
    let reference = match decode_reference_batch(bytes) {
        Ok(batch) => batch,
        Err(diagnostic) => {
            return NativeArrowSemanticEquivalenceReport {
                backend: NATIVE_ARROW_SEMANTIC_BACKEND.to_string(),
                artifact_kind,
                row_count: output.num_rows() as u64,
                column_count: output.num_columns(),
                equivalent: false,
                diagnostics: vec![diagnostic],
            };
        }
    };

    let equivalent = output == &reference;
    let diagnostics = if equivalent {
        Vec::new()
    } else {
        vec![NativeArrowSemanticDiagnostic::new(
            NativeArrowSemanticDiagnosticCode::NativeOutputMismatch,
            "$.native.output",
            "native Arrow semantic output does not match decoded reference batch",
        )]
    };

    NativeArrowSemanticEquivalenceReport {
        backend: NATIVE_ARROW_SEMANTIC_BACKEND.to_string(),
        artifact_kind,
        row_count: output.num_rows() as u64,
        column_count: output.num_columns(),
        equivalent,
        diagnostics,
    }
}

fn validate_native_arrow_semantic_output_inner(
    bytes: &[u8],
    artifact_kind: String,
    output: &RecordBatch,
) -> NativeArrowSemanticValidationReport {
    let reference = match decode_reference_batch(bytes) {
        Ok(batch) => batch,
        Err(diagnostic) => {
            return NativeArrowSemanticValidationReport::rejected(artifact_kind, output, diagnostic)
        }
    };

    let schema_equivalent = output.schema() == reference.schema();
    let value_equivalent =
        output.num_rows() == reference.num_rows() && output.columns() == reference.columns();
    let reference_batch_fingerprint = output_buffer_fingerprint_for_batch(&reference)
        .unwrap_or_else(|_| "reference-batch=unavailable".to_string());
    let native_batch_fingerprint = output_buffer_fingerprint_for_batch(output)
        .unwrap_or_else(|_| "native-batch=unavailable".to_string());
    let mut diagnostics = Vec::new();
    if !schema_equivalent {
        diagnostics.push(NativeArrowSemanticDiagnostic::new(
            NativeArrowSemanticDiagnosticCode::NativeSchemaMismatch,
            "$.native.output.schema",
            "native Arrow semantic output schema does not match the decoded reference schema",
        ));
    }
    if !value_equivalent {
        diagnostics.push(NativeArrowSemanticDiagnostic::new(
            NativeArrowSemanticDiagnosticCode::NativeOutputMismatch,
            "$.native.output.values",
            "native Arrow semantic output values do not match the decoded reference batch",
        ));
    }

    NativeArrowSemanticValidationReport {
        backend: NATIVE_ARROW_SEMANTIC_BACKEND.to_string(),
        artifact_kind,
        row_count: output.num_rows() as u64,
        column_count: output.num_columns(),
        schema_equivalent,
        value_equivalent,
        reference_batch_fingerprint,
        native_batch_fingerprint,
        diagnostics,
    }
}

pub fn native_arrow_semantic_backend_identity() -> RuntimeBackendIdentity {
    RuntimeBackendIdentity {
        backend: NATIVE_ARROW_SEMANTIC_BACKEND.to_string(),
        backend_version: NATIVE_ARROW_SEMANTIC_VALIDATION_VERSION.to_string(),
        toolchain: "rust-arrow-rs-58.3".to_string(),
        target_triple: "engine-neutral".to_string(),
        cpu_features: Vec::new(),
    }
}

pub fn decide_native_arrow_semantic_runtime(
    execution: &NativeArrowSemanticExecutionReport,
    policy: RuntimeSafetyPolicy,
) -> RuntimePlanDecisionReport {
    let verifier_rejected = execution.first_error().is_some_and(|diagnostic| {
        diagnostic.code == NativeArrowSemanticDiagnosticCode::VerifierRejected
    });
    decide_runtime_execution(&crate::runtime_abi::RuntimeDecisionInput {
        artifact_status: if verifier_rejected {
            ArtifactVerificationStatus::Rejected
        } else {
            ArtifactVerificationStatus::Accepted
        },
        constraints_discharged: false,
        production_lowering_supported: execution.is_supported(),
        reader_support: if verifier_rejected {
            RuntimeReaderSupport::Rejected
        } else {
            RuntimeReaderSupport::Accepted
        },
        emission_disposition: RuntimeEmissionDisposition::SemanticArrow,
        lowering_disposition: if execution.is_supported() {
            RuntimeLoweringDisposition::ProductionLoweringSupported
        } else {
            RuntimeLoweringDisposition::InterpreterOnly
        },
        projection_supported: true,
        predicate_supported: true,
        split_supported: true,
        concurrency_safe: true,
        policy,
    })
}

pub fn decide_validated_native_arrow_semantic_runtime(
    validation: &NativeArrowSemanticValidationReport,
    policy: RuntimeSafetyPolicy,
) -> RuntimePlanDecisionReport {
    let verifier_rejected = validation.first_error().is_some_and(|diagnostic| {
        diagnostic.code == NativeArrowSemanticDiagnosticCode::VerifierRejected
    });
    decide_runtime_execution(&crate::runtime_abi::RuntimeDecisionInput {
        artifact_status: if verifier_rejected {
            ArtifactVerificationStatus::Rejected
        } else {
            ArtifactVerificationStatus::Accepted
        },
        constraints_discharged: false,
        production_lowering_supported: validation.is_validated(),
        reader_support: if verifier_rejected {
            RuntimeReaderSupport::Rejected
        } else {
            RuntimeReaderSupport::Accepted
        },
        emission_disposition: RuntimeEmissionDisposition::SemanticArrow,
        lowering_disposition: if validation.is_validated() {
            RuntimeLoweringDisposition::ProductionLoweringSupported
        } else {
            RuntimeLoweringDisposition::InterpreterOnly
        },
        projection_supported: true,
        predicate_supported: true,
        split_supported: true,
        concurrency_safe: true,
        policy,
    })
}

pub fn native_arrow_semantic_runtime_cache_key(
    bytes: &[u8],
    execution: &NativeArrowSemanticExecutionReport,
    projection: ProjectionSet,
    policy: RuntimeSafetyPolicy,
) -> Result<RuntimeCacheKey, NativeArrowSemanticDiagnostic> {
    let decision = decide_native_arrow_semantic_runtime(execution, policy);
    if decision.decision != RuntimeExecutionDecision::NativeCandidate || !execution.is_supported() {
        let fallback_disabled = decision
            .diagnostics
            .iter()
            .any(|diagnostic| diagnostic.code == RuntimeDiagnosticCode::FallbackDisabled);
        let fallback_note = if fallback_disabled
            && matches!(policy.fallback, RuntimeFallbackPolicy::FailClosedOnly)
        {
            " and interpreter fallback is disabled"
        } else {
            ""
        };
        return Err(NativeArrowSemanticDiagnostic::new(
            NativeArrowSemanticDiagnosticCode::UnsupportedPayload,
            "$.cache.native_arrow_semantic",
            format!(
                "only accepted native Arrow semantic executions may seed runtime cache keys{fallback_note}"
            ),
        ));
    }

    Ok(RuntimeCacheKey::build(&RuntimeCacheKeyInput {
        abi_version: RuntimeAbiVersion::CURRENT,
        artifact_digest: stable_digest("artifact", bytes),
        facts_fingerprint: format!(
            "artifact_kind={};payload_kind={};rows={};columns={}",
            execution.artifact_kind,
            execution.payload_kind,
            execution.row_count,
            execution.column_count
        ),
        verifier_identity: "not-required".to_string(),
        production_lowering_fingerprint: format!(
            "backend={};rows={};columns={}",
            NATIVE_ARROW_SEMANTIC_BACKEND, execution.row_count, execution.column_count
        ),
        backend_identity: native_arrow_semantic_backend_identity(),
        projection,
        predicate: PredicateEnvelope::None,
        split: SplitDescriptor::FullScan {
            row_count: execution.row_count,
        },
        policy,
    }))
}

pub fn validated_native_arrow_semantic_runtime_cache_key(
    bytes: &[u8],
    validation: &NativeArrowSemanticValidationReport,
    projection: ProjectionSet,
    policy: RuntimeSafetyPolicy,
) -> Result<RuntimeCacheKey, NativeArrowSemanticDiagnostic> {
    let decision = decide_validated_native_arrow_semantic_runtime(validation, policy);
    if decision.decision != RuntimeExecutionDecision::NativeCandidate || !validation.is_validated()
    {
        let fallback_disabled = decision
            .diagnostics
            .iter()
            .any(|diagnostic| diagnostic.code == RuntimeDiagnosticCode::FallbackDisabled);
        let fallback_note = if fallback_disabled
            && matches!(policy.fallback, RuntimeFallbackPolicy::FailClosedOnly)
        {
            " and interpreter fallback is disabled"
        } else {
            ""
        };
        return Err(NativeArrowSemanticDiagnostic::new(
            NativeArrowSemanticDiagnosticCode::UnsupportedPayload,
            "$.cache.native_arrow_semantic_validation",
            format!(
                "only successful RecordBatch validation may seed runtime cache keys{fallback_note}"
            ),
        ));
    }

    Ok(RuntimeCacheKey::build(&RuntimeCacheKeyInput {
        abi_version: RuntimeAbiVersion::CURRENT,
        artifact_digest: stable_digest("artifact", bytes),
        facts_fingerprint: format!(
            "artifact_kind={};rows={};columns={};schema_equivalent={};reference={};native={}",
            validation.artifact_kind,
            validation.row_count,
            validation.column_count,
            validation.schema_equivalent,
            validation.reference_batch_fingerprint,
            validation.native_batch_fingerprint
        ),
        verifier_identity: "not-required".to_string(),
        production_lowering_fingerprint: format!(
            "backend={};validation={};rows={};columns={}",
            NATIVE_ARROW_SEMANTIC_BACKEND,
            NATIVE_ARROW_SEMANTIC_VALIDATION_VERSION,
            validation.row_count,
            validation.column_count
        ),
        backend_identity: RuntimeBackendIdentity {
            backend: NATIVE_ARROW_SEMANTIC_BACKEND.to_string(),
            backend_version: NATIVE_ARROW_SEMANTIC_VALIDATION_VERSION.to_string(),
            toolchain: "per-run-record-batch-equivalence".to_string(),
            target_triple: "engine-neutral".to_string(),
            cpu_features: Vec::new(),
        },
        projection,
        predicate: PredicateEnvelope::None,
        split: SplitDescriptor::FullScan {
            row_count: validation.row_count,
        },
        policy,
    }))
}

fn extract_codegen_column_input(
    column_index: usize,
    field: &Field,
    column: &dyn Array,
) -> Result<NativeArrowSemanticCodegenColumnInput, NativeArrowSemanticDiagnostic> {
    if field.data_type() != column.data_type() {
        return Err(NativeArrowSemanticDiagnostic::new(
            NativeArrowSemanticDiagnosticCode::UnsupportedBatchShape,
            format!("$.schema.fields[{column_index}].type"),
            format!(
                "schema field type {:?} does not match column type {:?}",
                field.data_type(),
                column.data_type()
            ),
        ));
    }

    let data = column.to_data();
    let row_count = data.len() as u64;
    let null_count = data.null_count() as u64;
    let validity_buffer = data.nulls().map(|nulls| nulls.validity().to_vec());

    let (value_buffer_kind, value_buffer) = match field.data_type() {
        DataType::Boolean => {
            let Some(values) = column.as_any().downcast_ref::<BooleanArray>() else {
                return Err(downcast_diagnostic(column, column_index));
            };
            (
                NativeArrowSemanticCodegenBufferKind::BooleanValueBitmap,
                BooleanBuffer::collect_bool(data.len(), |row| values.value(row))
                    .sliced()
                    .as_slice()
                    .to_vec(),
            )
        }
        DataType::Int32 => (
            NativeArrowSemanticCodegenBufferKind::FixedWidthValue,
            fixed_width_value_bytes(&data, column_index, 4)?,
        ),
        DataType::Int64 => (
            NativeArrowSemanticCodegenBufferKind::FixedWidthValue,
            fixed_width_value_bytes(&data, column_index, 8)?,
        ),
        DataType::Float32 => (
            NativeArrowSemanticCodegenBufferKind::FixedWidthValue,
            fixed_width_value_bytes(&data, column_index, 4)?,
        ),
        DataType::Float64 => (
            NativeArrowSemanticCodegenBufferKind::FixedWidthValue,
            fixed_width_value_bytes(&data, column_index, 8)?,
        ),
        other => {
            return Err(NativeArrowSemanticDiagnostic::new(
                NativeArrowSemanticDiagnosticCode::UnsupportedType,
                format!("$.schema.fields[{column_index}].type"),
                format!(
                    "unsupported production native codegen type {other:?}; expected Boolean, Int32, Int64, Float32, or Float64"
                ),
            ));
        }
    };

    Ok(NativeArrowSemanticCodegenColumnInput {
        index: column_index,
        name: field.name().clone(),
        data_type: field.data_type().clone(),
        nullable: field.is_nullable(),
        row_count,
        null_count,
        value_buffer_kind,
        value_buffer,
        validity_buffer,
    })
}

fn record_batch_from_codegen_output(
    support: &NativeArrowSemanticCodegenSupportReport,
    output_columns: Vec<NativeArrowSemanticCodegenOutputColumn>,
) -> Result<RecordBatch, NativeArrowSemanticDiagnostic> {
    if output_columns.len() != support.columns.len() {
        return Err(NativeArrowSemanticDiagnostic::new(
            NativeArrowSemanticDiagnosticCode::UnsupportedBatchShape,
            "$.codegen.output.columns",
            format!(
                "production native codegen returned {} column(s), expected {}",
                output_columns.len(),
                support.columns.len()
            ),
        ));
    }

    let mut arrays = Vec::with_capacity(support.columns.len());
    for (expected, output) in support.columns.iter().zip(output_columns) {
        if output.index != expected.index {
            return Err(NativeArrowSemanticDiagnostic::new(
                NativeArrowSemanticDiagnosticCode::UnsupportedBatchShape,
                format!("$.codegen.output.columns[{}].index", expected.index),
                format!(
                    "production native codegen returned column index {}, expected {}",
                    output.index, expected.index
                ),
            ));
        }
        arrays.push(array_from_codegen_column(expected, output)?);
    }

    RecordBatch::try_new(support.schema.clone(), arrays).map_err(|err| {
        NativeArrowSemanticDiagnostic::new(
            NativeArrowSemanticDiagnosticCode::UnsupportedBatchShape,
            "$.codegen.output.record_batch",
            format!("production native codegen output RecordBatch construction failed: {err}"),
        )
    })
}

fn array_from_codegen_column(
    expected: &NativeArrowSemanticCodegenColumnInput,
    output: NativeArrowSemanticCodegenOutputColumn,
) -> Result<ArrayRef, NativeArrowSemanticDiagnostic> {
    if output.value_buffer.len() != expected.value_buffer.len() {
        return Err(NativeArrowSemanticDiagnostic::new(
            NativeArrowSemanticDiagnosticCode::NativeOutputMismatch,
            format!("$.codegen.output.columns[{}].value_buffer", expected.index),
            format!(
                "production native codegen value buffer has {} bytes, expected {}",
                output.value_buffer.len(),
                expected.value_buffer.len()
            ),
        ));
    }

    let expected_validity_len = expected
        .validity_buffer
        .as_ref()
        .map(|buffer| buffer.len())
        .unwrap_or(0);
    let output_validity_len = output
        .validity_buffer
        .as_ref()
        .map(|buffer| buffer.len())
        .unwrap_or(0);
    if output_validity_len != expected_validity_len {
        return Err(NativeArrowSemanticDiagnostic::new(
            NativeArrowSemanticDiagnosticCode::NativeOutputMismatch,
            format!(
                "$.codegen.output.columns[{}].validity_buffer",
                expected.index
            ),
            format!(
                "production native codegen validity buffer has {} bytes, expected {}",
                output_validity_len, expected_validity_len
            ),
        ));
    }

    let nulls = null_buffer_from_codegen_column(expected, output.validity_buffer)?;
    let value_buffer = codegen_value_buffer_for_array(expected, output.value_buffer);
    let data = ArrayData::builder(expected.data_type.clone())
        .len(expected.row_count as usize)
        .add_buffer(value_buffer)
        .nulls(nulls)
        .build()
        .map_err(|err| {
            NativeArrowSemanticDiagnostic::new(
                NativeArrowSemanticDiagnosticCode::UnsupportedBatchShape,
                format!("$.codegen.output.columns[{}]", expected.index),
                format!("production native codegen Arrow array construction failed: {err}"),
            )
        })?;

    match expected.data_type {
        DataType::Boolean => Ok(Arc::new(BooleanArray::from(data)) as ArrayRef),
        DataType::Int32 => Ok(Arc::new(PrimitiveArray::<Int32Type>::from(data)) as ArrayRef),
        DataType::Int64 => Ok(Arc::new(PrimitiveArray::<Int64Type>::from(data)) as ArrayRef),
        DataType::Float32 => Ok(Arc::new(PrimitiveArray::<Float32Type>::from(data)) as ArrayRef),
        DataType::Float64 => Ok(Arc::new(PrimitiveArray::<Float64Type>::from(data)) as ArrayRef),
        _ => Err(NativeArrowSemanticDiagnostic::new(
            NativeArrowSemanticDiagnosticCode::UnsupportedType,
            format!("$.schema.fields[{}].type", expected.index),
            "unsupported production native codegen output type",
        )),
    }
}

fn codegen_value_buffer_for_array(
    expected: &NativeArrowSemanticCodegenColumnInput,
    value_buffer: Vec<u8>,
) -> Buffer {
    if !value_buffer.is_empty() {
        return Buffer::from(value_buffer);
    }

    match expected.data_type {
        DataType::Int32 => Buffer::from_vec(Vec::<i32>::new()),
        DataType::Int64 => Buffer::from_vec(Vec::<i64>::new()),
        DataType::Float32 => Buffer::from_vec(Vec::<f32>::new()),
        DataType::Float64 => Buffer::from_vec(Vec::<f64>::new()),
        _ => Buffer::from(value_buffer),
    }
}

fn null_buffer_from_codegen_column(
    expected: &NativeArrowSemanticCodegenColumnInput,
    validity_buffer: Option<Vec<u8>>,
) -> Result<Option<NullBuffer>, NativeArrowSemanticDiagnostic> {
    let Some(buffer) = validity_buffer else {
        if expected.null_count == 0 {
            return Ok(None);
        }
        return Err(NativeArrowSemanticDiagnostic::new(
            NativeArrowSemanticDiagnosticCode::NativeOutputMismatch,
            format!(
                "$.codegen.output.columns[{}].validity_buffer",
                expected.index
            ),
            "production native codegen omitted a required nullable validity buffer",
        ));
    };

    let nulls = NullBuffer::from_unsliced_buffer(Buffer::from(buffer), expected.row_count as usize);
    if expected.null_count > 0 && nulls.is_none() {
        return Err(NativeArrowSemanticDiagnostic::new(
            NativeArrowSemanticDiagnosticCode::NativeOutputMismatch,
            format!("$.codegen.output.columns[{}].validity_buffer", expected.index),
            "production native codegen validity buffer reported all-valid for a nullable column with nulls",
        ));
    }
    if let Some(nulls) = nulls.as_ref() {
        let actual_null_count = nulls.null_count() as u64;
        if actual_null_count != expected.null_count {
            return Err(NativeArrowSemanticDiagnostic::new(
                NativeArrowSemanticDiagnosticCode::NativeOutputMismatch,
                format!("$.codegen.output.columns[{}].validity_buffer", expected.index),
                format!(
                    "production native codegen validity buffer has null count {actual_null_count}, expected {}",
                    expected.null_count
                ),
            ));
        }
    }
    Ok(nulls)
}

fn fixed_width_value_bytes(
    data: &arrow_data::ArrayData,
    column_index: usize,
    byte_width: usize,
) -> Result<Vec<u8>, NativeArrowSemanticDiagnostic> {
    let Some(buffer) = data.buffers().first() else {
        return Err(NativeArrowSemanticDiagnostic::new(
            NativeArrowSemanticDiagnosticCode::UnsupportedBatchShape,
            format!("$.columns[{column_index}].buffers[0]"),
            "fixed-width Arrow column did not expose a value buffer",
        ));
    };
    let offset = data.offset().saturating_mul(byte_width);
    let len = data.len().saturating_mul(byte_width);
    if offset.saturating_add(len) > buffer.len() {
        return Err(NativeArrowSemanticDiagnostic::new(
            NativeArrowSemanticDiagnosticCode::UnsupportedBatchShape,
            format!("$.columns[{column_index}].buffers[0]"),
            format!(
                "fixed-width value buffer has {} bytes but offset {} plus length {} was requested",
                buffer.len(),
                offset,
                len
            ),
        ));
    }
    Ok(buffer.slice_with_length(offset, len).as_slice().to_vec())
}

fn schema_fingerprint(batch: &RecordBatch) -> String {
    let schema = batch.schema();
    let mut text = format!(
        "version=record-batch-schema-v2;rows={};columns={}",
        batch.num_rows(),
        batch.num_columns()
    );
    append_metadata(&mut text, "schema", schema.metadata());
    for (idx, field) in schema.fields().iter().enumerate() {
        text.push_str(&format!(
            ";field[{idx}]={}:{:?}:nullable={}",
            field.name(),
            field.data_type(),
            field.is_nullable()
        ));
        append_metadata(&mut text, &format!("field[{idx}]"), field.metadata());
    }
    stable_digest("schema", text.as_bytes())
}

fn append_metadata(
    text: &mut String,
    prefix: &str,
    metadata: &std::collections::HashMap<String, String>,
) {
    let mut entries = metadata.iter().collect::<Vec<_>>();
    entries.sort_unstable_by(|(left, _), (right, _)| left.cmp(right));
    for (key, value) in entries {
        text.push_str(&format!(";{prefix}.metadata[{key}]={value}"));
    }
}

fn support_fingerprint(support: &NativeArrowSemanticCodegenSupportReport) -> String {
    if !support.is_supported() {
        return stable_digest("codegen-support", b"unsupported");
    }
    let mut text = format!(
        "backend={};artifact={};payload={};rows={};columns={};schema={}",
        support.backend,
        support.artifact_kind,
        support.payload_kind,
        support.row_count,
        support.column_count,
        support.schema_fingerprint
    );
    for column in support.columns() {
        text.push_str(&format!(
            ";column[{}]={}:{:?}:nullable={}:rows={}:nulls={}:kind={}:value={}:validity={}",
            column.index,
            column.name,
            column.data_type,
            column.nullable,
            column.row_count,
            column.null_count,
            column.value_buffer_kind.as_str(),
            stable_digest("value-buffer", &column.value_buffer),
            column
                .validity_buffer
                .as_ref()
                .map(|buffer| stable_digest("validity-buffer", buffer))
                .unwrap_or_else(|| "none".to_string())
        ));
    }
    stable_digest("codegen-support", text.as_bytes())
}

fn output_buffer_fingerprint_for_execution(
    execution: &NativeArrowSemanticCodegenExecutionReport,
) -> Result<String, NativeArrowSemanticDiagnostic> {
    let Some(output) = execution.output() else {
        return Err(NativeArrowSemanticDiagnostic::new(
            NativeArrowSemanticDiagnosticCode::UnsupportedPayload,
            "$.codegen.replay.output",
            "production native codegen replay evidence requires output buffers",
        ));
    };
    output_buffer_fingerprint_for_batch(output)
}

fn output_buffer_fingerprint_for_batch(
    batch: &RecordBatch,
) -> Result<String, NativeArrowSemanticDiagnostic> {
    let mut text = format!("rows={};columns={}", batch.num_rows(), batch.num_columns());
    for (idx, field) in batch.schema().fields().iter().enumerate() {
        let column = extract_codegen_column_input(idx, field, batch.column(idx).as_ref())?;
        text.push_str(&format!(
            ";column[{}]={}:{:?}:nullable={}:rows={}:nulls={}:kind={}:value={}:validity={}",
            column.index,
            column.name,
            column.data_type,
            column.nullable,
            column.row_count,
            column.null_count,
            column.value_buffer_kind.as_str(),
            stable_digest("value-buffer", &column.value_buffer),
            column
                .validity_buffer
                .as_ref()
                .map(|buffer| stable_digest("validity-buffer", buffer))
                .unwrap_or_else(|| "none".to_string())
        ));
    }
    Ok(stable_digest("codegen-output", text.as_bytes()))
}

fn decode_reference_batch(bytes: &[u8]) -> Result<RecordBatch, NativeArrowSemanticDiagnostic> {
    let payload = if is_arrow_semantic_container(bytes) {
        decode_arrow_semantic_container_payload(bytes)
    } else if is_arrow_semantic_payload(bytes) {
        decode_arrow_semantic_payload(bytes)
    } else {
        return Err(NativeArrowSemanticDiagnostic::new(
            NativeArrowSemanticDiagnosticCode::UnsupportedArtifact,
            "$.artifact",
            "native Arrow semantic execution requires LMC2(LMA1) or direct LMA1 bytes",
        ));
    }
    .map_err(|err| {
        NativeArrowSemanticDiagnostic::new(
            NativeArrowSemanticDiagnosticCode::VerifierRejected,
            "$.payload",
            err.to_string(),
        )
    })?;

    let batches = payload.to_record_batches().map_err(|err| {
        NativeArrowSemanticDiagnostic::new(
            NativeArrowSemanticDiagnosticCode::UnsupportedBatchShape,
            "$.payload.batches",
            err.to_string(),
        )
    })?;
    if batches.len() != 1 {
        return Err(NativeArrowSemanticDiagnostic::new(
            NativeArrowSemanticDiagnosticCode::UnsupportedBatchShape,
            "$.payload.batches",
            format!(
                "native Arrow semantic execution requires exactly one record batch, got {}",
                batches.len()
            ),
        ));
    }
    Ok(batches.into_iter().next().expect("one batch checked"))
}

fn copy_supported_column(
    column: &dyn Array,
    column_index: usize,
) -> Result<ArrayRef, NativeArrowSemanticDiagnostic> {
    match column.data_type() {
        DataType::Boolean => copy_boolean_column(column, column_index),
        DataType::Int32 => copy_primitive_column::<Int32Type>(column, column_index),
        DataType::Int64 => copy_primitive_column::<Int64Type>(column, column_index),
        DataType::Float32 => copy_primitive_column::<Float32Type>(column, column_index),
        DataType::Float64 => copy_primitive_column::<Float64Type>(column, column_index),
        other => Err(NativeArrowSemanticDiagnostic::new(
            NativeArrowSemanticDiagnosticCode::UnsupportedType,
            format!("$.schema.fields[{column_index}].type"),
            format!(
                "unsupported native Arrow semantic type {other:?}; expected Boolean, Int32, Int64, Float32, or Float64"
            ),
        )),
    }
}

// ---------------------------------------------------------------------------
// Traced copy variants — Phase 1: internal trace instrumentation
// ---------------------------------------------------------------------------

fn copy_boolean_column(
    column: &dyn Array,
    column_index: usize,
) -> Result<ArrayRef, NativeArrowSemanticDiagnostic> {
    let Some(values) = column.as_any().downcast_ref::<BooleanArray>() else {
        return Err(downcast_diagnostic(column, column_index));
    };
    let mut builder = OutputBuilder::new(&DataType::Boolean);
    for row in 0..values.len() {
        if values.is_null(row) {
            builder.append_null();
        } else {
            builder.append_bool(values.value(row));
        }
    }
    Ok(arrow_array::make_array(builder.finish()))
}

fn copy_primitive_column<T>(
    column: &dyn Array,
    column_index: usize,
) -> Result<ArrayRef, NativeArrowSemanticDiagnostic>
where
    T: arrow_array::types::ArrowPrimitiveType,
{
    let Some(values) = column.as_any().downcast_ref::<PrimitiveArray<T>>() else {
        return Err(downcast_diagnostic(column, column_index));
    };
    let mut builder = OutputBuilder::new(column.data_type());
    for row in 0..values.len() {
        if values.is_null(row) {
            builder.append_null();
        } else {
            append_primitive_value::<T>(&mut builder, values.value(row));
        }
    }
    Ok(arrow_array::make_array(builder.finish()))
}

fn append_primitive_value<T>(builder: &mut OutputBuilder, value: T::Native)
where
    T: arrow_array::types::ArrowPrimitiveType,
{
    match builder {
        OutputBuilder::Int32(_) => builder.append_i32(value_to_i32::<T>(value)),
        OutputBuilder::Int64(_) => builder.append_i64(value_to_i64::<T>(value)),
        OutputBuilder::Float32(_) => builder.append_f32(value_to_f32::<T>(value)),
        OutputBuilder::Float64(_) => builder.append_f64(value_to_f64::<T>(value)),
        OutputBuilder::Boolean(_) | OutputBuilder::Utf8(_) => {
            panic!("primitive native copy called with non-primitive builder")
        }
    }
}

fn value_to_i32<T>(value: T::Native) -> i32
where
    T: arrow_array::types::ArrowPrimitiveType,
{
    let any = &value as &dyn std::any::Any;
    *any.downcast_ref::<i32>()
        .expect("Int32 builder must receive i32 values")
}

fn value_to_i64<T>(value: T::Native) -> i64
where
    T: arrow_array::types::ArrowPrimitiveType,
{
    let any = &value as &dyn std::any::Any;
    *any.downcast_ref::<i64>()
        .expect("Int64 builder must receive i64 values")
}

fn value_to_f32<T>(value: T::Native) -> f32
where
    T: arrow_array::types::ArrowPrimitiveType,
{
    let any = &value as &dyn std::any::Any;
    *any.downcast_ref::<f32>()
        .expect("Float32 builder must receive f32 values")
}

fn value_to_f64<T>(value: T::Native) -> f64
where
    T: arrow_array::types::ArrowPrimitiveType,
{
    let any = &value as &dyn std::any::Any;
    *any.downcast_ref::<f64>()
        .expect("Float64 builder must receive f64 values")
}

fn downcast_diagnostic(column: &dyn Array, column_index: usize) -> NativeArrowSemanticDiagnostic {
    NativeArrowSemanticDiagnostic::new(
        NativeArrowSemanticDiagnosticCode::UnsupportedType,
        format!("$.columns[{column_index}]"),
        format!(
            "Arrow array data type {:?} did not match expected concrete array",
            column.data_type()
        ),
    )
}

fn stable_digest(label: &str, bytes: &[u8]) -> String {
    let mut hash = 0xcbf29ce484222325u64;
    for byte in bytes {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    format!("{label}:{hash:016x}")
}

#[allow(dead_code)]
fn _assert_record_batch_is_owned(batch: &RecordBatch) -> Vec<ArrayRef> {
    batch.columns().iter().map(Arc::clone).collect()
}
