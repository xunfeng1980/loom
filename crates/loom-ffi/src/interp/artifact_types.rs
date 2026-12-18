//! Production-core artifact verification types.
//!
//! Extracted from `loom-container::artifact_types` — zero dependency on
//! the legacy container packaging layer.

use arrow_schema::DataType;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArtifactOutputSchemaFact {
    pub builder_id: String,
    pub arrow_type: DataType,
    pub nullable: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ArtifactVerificationStage {
    Container,
    Manifest,
    L1Structural,
    Facts,
    LoweringReadiness,
}

impl ArtifactVerificationStage {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Container => "container",
            Self::Manifest => "manifest",
            Self::L1Structural => "l1-structural",
            Self::Facts => "facts",
            Self::LoweringReadiness => "lowering-readiness",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ArtifactVerificationStatus {
    Accepted,
    Rejected,
    Unsupported,
}

impl ArtifactVerificationStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Accepted => "accepted",
            Self::Rejected => "rejected",
            Self::Unsupported => "unsupported",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArtifactVerificationDiagnostic {
    pub stage: ArtifactVerificationStage,
    pub code: String,
    pub path: String,
    pub message: String,
}

impl ArtifactVerificationDiagnostic {
    pub fn new(
        stage: ArtifactVerificationStage,
        code: impl Into<String>,
        path: impl Into<String>,
        message: impl Into<String>,
    ) -> Self {
        Self {
            stage,
            code: code.into(),
            path: path.into(),
            message: message.into(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArtifactLoweringDiagnostic {
    pub code: String,
    pub path: String,
    pub message: String,
}

impl ArtifactLoweringDiagnostic {
    pub fn new(
        code: impl Into<String>,
        path: impl Into<String>,
        message: impl Into<String>,
    ) -> Self {
        Self {
            code: code.into(),
            path: path.into(),
            message: message.into(),
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ArtifactLoweringReadiness {
    pub ready: bool,
    pub backend: Option<String>,
    pub diagnostics: Vec<ArtifactLoweringDiagnostic>,
}

impl ArtifactLoweringReadiness {
    pub fn ready(backend: impl Into<String>) -> Self {
        Self {
            ready: true,
            backend: Some(backend.into()),
            diagnostics: Vec::new(),
        }
    }

    pub fn not_ready(backend: Option<impl Into<String>>) -> Self {
        Self {
            ready: false,
            backend: backend.map(Into::into),
            diagnostics: Vec::new(),
        }
    }

    pub fn with_diagnostic(
        backend: Option<impl Into<String>>,
        diagnostic: ArtifactLoweringDiagnostic,
    ) -> Self {
        Self {
            ready: false,
            backend: backend.map(Into::into),
            diagnostics: vec![diagnostic],
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct ArtifactVerificationFacts {
    pub artifact_kind: String,
    pub container_version: Option<u16>,
    pub required_features: Vec<String>,
    pub optional_features: Vec<String>,
    pub payload_kind: Option<String>,
    pub schema_section_present: bool,
    pub kernel_manifest_section_present: bool,
    pub stats_section_present: bool,
    pub row_count_bound: Option<u64>,
    pub output_schema: Vec<ArtifactOutputSchemaFact>,
    pub constraint_ids: Vec<String>,
    pub proof_obligation_ids: Vec<String>,
    pub constraints_discharged: bool,
    pub lowering_ready: ArtifactLoweringReadiness,

    pub tcb_status: Option<String>,

    /// Production role of the artifact kind, when specified.
    pub artifact_role: Option<String>,
}

impl ArtifactVerificationFacts {
    pub fn new(artifact_kind: impl Into<String>) -> Self {
        Self {
            artifact_kind: artifact_kind.into(),
            container_version: None,
            required_features: Vec::new(),
            optional_features: Vec::new(),
            payload_kind: None,
            schema_section_present: false,
            kernel_manifest_section_present: false,
            stats_section_present: false,
            row_count_bound: None,
            output_schema: Vec::new(),
            constraint_ids: Vec::new(),
            proof_obligation_ids: Vec::new(),
            constraints_discharged: false,
            lowering_ready: ArtifactLoweringReadiness::default(),
            tcb_status: None,
            artifact_role: None,
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ArtifactVerificationOptions {
    pub lowering_backend: Option<String>,
    pub compute_lowering_readiness: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ArtifactVerificationReport {
    status: ArtifactVerificationStatus,
    diagnostics: Vec<ArtifactVerificationDiagnostic>,
    facts: Option<ArtifactVerificationFacts>,
}

impl ArtifactVerificationReport {
    pub fn accepted(facts: ArtifactVerificationFacts) -> Self {
        Self {
            status: ArtifactVerificationStatus::Accepted,
            diagnostics: Vec::new(),
            facts: Some(facts),
        }
    }

    pub fn rejected(diagnostics: Vec<ArtifactVerificationDiagnostic>) -> Self {
        Self {
            status: ArtifactVerificationStatus::Rejected,
            diagnostics,
            facts: None,
        }
    }

    pub fn unsupported(diagnostics: Vec<ArtifactVerificationDiagnostic>) -> Self {
        Self {
            status: ArtifactVerificationStatus::Unsupported,
            diagnostics,
            facts: None,
        }
    }

    pub fn status(&self) -> ArtifactVerificationStatus {
        self.status
    }

    pub fn is_ok(&self) -> bool {
        self.status == ArtifactVerificationStatus::Accepted && self.diagnostics.is_empty()
    }

    pub fn diagnostics(&self) -> &[ArtifactVerificationDiagnostic] {
        &self.diagnostics
    }

    pub fn first_error(&self) -> Option<&ArtifactVerificationDiagnostic> {
        self.diagnostics.first()
    }

    pub fn facts(&self) -> Option<&ArtifactVerificationFacts> {
        match self.status {
            ArtifactVerificationStatus::Accepted => self.facts.as_ref(),
            ArtifactVerificationStatus::Rejected | ArtifactVerificationStatus::Unsupported => None,
        }
    }

    pub fn into_facts(self) -> Option<ArtifactVerificationFacts> {
        match self.status {
            ArtifactVerificationStatus::Accepted => self.facts,
            ArtifactVerificationStatus::Rejected | ArtifactVerificationStatus::Unsupported => None,
        }
    }

    pub fn is_accepted(&self) -> bool {
        self.status == ArtifactVerificationStatus::Accepted
    }

    pub fn is_rejected(&self) -> bool {
        self.status == ArtifactVerificationStatus::Rejected
    }
}

use arrow_array::RecordBatch;
use loom_ir_core::indexed::{Kind, Plan as IndexedPlan};
use loom_ir_core::sidecar::SidecarOverlay;
use loom_ir_core::substrait;
use loom_substrait_scan::record;
use substrait_prost::{r#type as ty, Type};

pub fn verify_artifact(
    bytes: &[u8],
    _registry: &crate::l2_kernel_registry::L2KernelRegistry,
    _options: &ArtifactVerificationOptions,
) -> ArtifactVerificationReport {
    if let Ok(input) = record::verify_input(bytes) {
        let output_schema = match substrait_output_schema(
            input.columns().iter().map(|(name, _)| name.as_str()),
            input.columns().iter().map(|(_, data_type)| data_type),
        ) {
            Ok(schema) => schema,
            Err(diagnostic) => return ArtifactVerificationReport::rejected(vec![diagnostic]),
        };
        return accepted_physical_facts("RecordInput", "RecordInput", output_schema, None);
    }

    if let Ok(projection) = loom_substrait_scan::decode(bytes) {
        let output_schema = indexed_output_schema(&projection.ranges.fields);
        return accepted_physical_facts(
            "Substrait",
            "FixedWidthScan",
            output_schema,
            Some(projection.rows),
        );
    }

    if let Ok(overlay) = SidecarOverlay::decode(bytes) {
        if substrait::is_indexed(&overlay.ir_bytes) {
            return match IndexedPlan::verified(&overlay) {
                Ok((plan, rows)) => accepted_physical_facts(
                    "Indexed",
                    "Indexed",
                    indexed_output_schema(&plan.fields),
                    Some(rows),
                ),
                Err(error) => rejected_artifact("invalid-indexed", "$.indexed", error),
            };
        }
    }

    match loom_substrait_scan::validate_plan(bytes, 0) {
        Ok(plan) => {
            let root = plan.root();
            let output_schema = match substrait_output_schema(
                root.names.iter().map(String::as_str),
                plan.output_types().iter(),
            ) {
                Ok(schema) => schema,
                Err(diagnostic) => return ArtifactVerificationReport::rejected(vec![diagnostic]),
            };
            accepted_physical_facts("Substrait", "Substrait", output_schema, None)
        }
        Err(error) => {
            ArtifactVerificationReport::unsupported(vec![ArtifactVerificationDiagnostic::new(
                ArtifactVerificationStage::Container,
                "unsupported-artifact",
                "$.artifact",
                format!(
                    "expected a supported Substrait, Indexed, or RecordInput artifact: {error}"
                ),
            )])
        }
    }
}

pub fn verify_record_batch(batch: &RecordBatch) -> ArtifactVerificationReport {
    let semantic = match super::arrow_semantic::ArrowSemanticBatch::from_record_batch(batch) {
        Ok(batch) => batch,
        Err(error) => {
            return rejected_artifact("invalid-record-batch", "$.record_batch", error.to_string())
        }
    };
    let verification = super::arrow_semantic_verifier::verify_arrow_semantic_batch(&semantic);
    if !verification.is_ok() {
        return ArtifactVerificationReport::rejected(
            verification
                .diagnostics()
                .iter()
                .map(|diagnostic| {
                    ArtifactVerificationDiagnostic::new(
                        ArtifactVerificationStage::L1Structural,
                        "invalid-record-batch",
                        &diagnostic.path,
                        &diagnostic.message,
                    )
                })
                .collect(),
        );
    }

    let output_schema = batch
        .schema()
        .fields()
        .iter()
        .map(|field| ArtifactOutputSchemaFact {
            builder_id: field.name().clone(),
            arrow_type: field.data_type().clone(),
            nullable: field.is_nullable(),
        })
        .collect();
    accepted_physical_facts(
        "RecordBatch",
        "Arrow RecordBatch",
        output_schema,
        Some(batch.num_rows() as u64),
    )
}

fn accepted_physical_facts(
    artifact_kind: &str,
    payload_kind: &str,
    output_schema: Vec<ArtifactOutputSchemaFact>,
    row_count_bound: Option<u64>,
) -> ArtifactVerificationReport {
    let mut facts = ArtifactVerificationFacts::new(artifact_kind);
    facts.payload_kind = Some(payload_kind.to_string());
    facts.schema_section_present = true;
    facts.row_count_bound = row_count_bound;
    facts.output_schema = output_schema;
    ArtifactVerificationReport::accepted(facts)
}

fn rejected_artifact(code: &str, path: &str, message: String) -> ArtifactVerificationReport {
    ArtifactVerificationReport::rejected(vec![ArtifactVerificationDiagnostic::new(
        ArtifactVerificationStage::L1Structural,
        code,
        path,
        message,
    )])
}

fn indexed_output_schema(fields: &[loom_ir_core::indexed::Field]) -> Vec<ArtifactOutputSchemaFact> {
    fields
        .iter()
        .map(|field| {
            let mut arrow_type = match field.kind {
                Kind::I32 => DataType::Int32,
                Kind::I64 => DataType::Int64,
                Kind::F32 => DataType::Float32,
                Kind::F64 => DataType::Float64,
                Kind::Utf8 => DataType::Utf8,
                Kind::Binary => DataType::Binary,
            };
            if field.dimension != 0 {
                arrow_type = DataType::FixedSizeList(
                    arrow_schema::Field::new("item", arrow_type, false).into(),
                    field.dimension as i32,
                );
            }
            ArtifactOutputSchemaFact {
                builder_id: field.name.clone(),
                arrow_type,
                nullable: field.nullable,
            }
        })
        .collect()
}

fn substrait_output_schema<'a>(
    names: impl IntoIterator<Item = &'a str>,
    types: impl IntoIterator<Item = &'a Type>,
) -> Result<Vec<ArtifactOutputSchemaFact>, ArtifactVerificationDiagnostic> {
    let names = names.into_iter().collect::<Vec<_>>();
    let types = types.into_iter().collect::<Vec<_>>();
    if names.len() != types.len() {
        return Err(ArtifactVerificationDiagnostic::new(
            ArtifactVerificationStage::Facts,
            "invalid-output-schema",
            "$.facts.output_schema",
            "output field names and types have different lengths",
        ));
    }
    names
        .into_iter()
        .zip(types)
        .map(|(name, data_type)| {
            let (arrow_type, nullable) = substrait_arrow_type(data_type).ok_or_else(|| {
                ArtifactVerificationDiagnostic::new(
                    ArtifactVerificationStage::Facts,
                    "unsupported-output-type",
                    "$.facts.output_schema",
                    format!("output field '{name}' has no supported Arrow equivalent"),
                )
            })?;
            Ok(ArtifactOutputSchemaFact {
                builder_id: name.to_string(),
                arrow_type,
                nullable,
            })
        })
        .collect()
}

fn substrait_arrow_type(data_type: &Type) -> Option<(DataType, bool)> {
    let kind = data_type.kind.as_ref()?;
    macro_rules! scalar {
        ($value:expr, $arrow:expr) => {{
            let nullable = $value.nullability() == ty::Nullability::Nullable;
            Some(($arrow, nullable))
        }};
    }
    match kind {
        ty::Kind::Bool(value) => scalar!(value, DataType::Boolean),
        ty::Kind::I32(value) => scalar!(value, DataType::Int32),
        ty::Kind::I64(value) => scalar!(value, DataType::Int64),
        ty::Kind::Fp32(value) => scalar!(value, DataType::Float32),
        ty::Kind::Fp64(value) => scalar!(value, DataType::Float64),
        ty::Kind::String(value) => scalar!(value, DataType::Utf8),
        ty::Kind::Binary(value) => scalar!(value, DataType::Binary),
        _ => None,
    }
}
