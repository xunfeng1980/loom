use crate::{Backend, BoundProgram, Error, HostCatalog, Program, Stage};
use std::fmt;

/// The execution layer that rejected an otherwise valid request.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum SupportComponent {
    /// The common L2S1 validator or selected execution backend.
    Core,
    /// An adapter's conversion into canonical L2S1 Substrait.
    Normalizer,
    /// A typed physical input, layout or host input binding.
    PhysicalInput,
    /// Result schema, encoding or host output representation.
    Output,
}

impl SupportComponent {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Core => "core",
            Self::Normalizer => "normalizer",
            Self::PhysicalInput => "physical_input",
            Self::Output => "output",
        }
    }
}

/// Structural support, independently of host authorization and runtime limits.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum SupportStatus {
    Supported,
    Disabled,
    Unsupported,
    Error,
}

impl SupportStatus {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Supported => "supported",
            Self::Disabled => "disabled",
            Self::Unsupported => "unsupported",
            Self::Error => "error",
        }
    }
}

impl Backend {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Interpreter => "interpreter",
            Self::Jit => "jit",
            Self::Auto => "auto",
        }
    }
}

/// One component-specific reason that a request cannot run as selected.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SupportLimitation {
    pub status: SupportStatus,
    pub component: SupportComponent,
    pub code: String,
    pub detail: String,
}

impl SupportLimitation {
    pub fn new(
        status: SupportStatus,
        component: SupportComponent,
        code: impl Into<String>,
        detail: impl Into<String>,
    ) -> Self {
        Self {
            status,
            component,
            code: code.into(),
            detail: detail.into(),
        }
    }

    pub fn unsupported(
        component: SupportComponent,
        code: impl Into<String>,
        detail: impl Into<String>,
    ) -> Self {
        Self::new(SupportStatus::Unsupported, component, code, detail)
    }

    pub fn disabled(
        component: SupportComponent,
        code: impl Into<String>,
        detail: impl Into<String>,
    ) -> Self {
        Self::new(SupportStatus::Disabled, component, code, detail)
    }

    pub fn error(
        component: SupportComponent,
        code: impl Into<String>,
        detail: impl Into<String>,
    ) -> Self {
        Self::new(SupportStatus::Error, component, code, detail)
    }
}

impl fmt::Display for SupportLimitation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{}/{}: {}",
            self.component.as_str(),
            self.code,
            self.detail
        )
    }
}

/// Reusable support diagnostics for L2S1 and its host adapters.
///
/// A supported result contains the concrete selected backend. A limited result
/// has no selected backend and retains every reported component limitation.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SupportResult {
    selected_backend: Option<Backend>,
    limitations: Vec<SupportLimitation>,
}

impl SupportResult {
    pub fn supported(selected_backend: Backend) -> Self {
        Self {
            selected_backend: Some(selected_backend),
            limitations: Vec::new(),
        }
    }

    pub fn limited(limitation: SupportLimitation) -> Self {
        Self {
            selected_backend: None,
            limitations: vec![limitation],
        }
    }

    pub fn unsupported(
        component: SupportComponent,
        code: impl Into<String>,
        detail: impl Into<String>,
    ) -> Self {
        Self::limited(SupportLimitation::unsupported(component, code, detail))
    }

    pub fn disabled(
        component: SupportComponent,
        code: impl Into<String>,
        detail: impl Into<String>,
    ) -> Self {
        Self::limited(SupportLimitation::disabled(component, code, detail))
    }

    pub fn error(
        component: SupportComponent,
        code: impl Into<String>,
        detail: impl Into<String>,
    ) -> Self {
        Self::limited(SupportLimitation::error(component, code, detail))
    }

    pub fn is_supported(&self) -> bool {
        self.limitations.is_empty() && self.selected_backend.is_some()
    }

    pub fn status(&self) -> SupportStatus {
        if self.is_supported() {
            return SupportStatus::Supported;
        }
        if self
            .limitations
            .iter()
            .any(|limit| limit.status == SupportStatus::Error)
        {
            SupportStatus::Error
        } else if self
            .limitations
            .iter()
            .any(|limit| limit.status == SupportStatus::Unsupported)
        {
            SupportStatus::Unsupported
        } else {
            SupportStatus::Disabled
        }
    }

    pub const fn selected_backend(&self) -> Option<Backend> {
        self.selected_backend
    }

    pub fn limitations(&self) -> &[SupportLimitation] {
        &self.limitations
    }

    pub fn first_limitation(&self) -> Option<&SupportLimitation> {
        self.limitations.first()
    }

    pub fn add_limitation(&mut self, limitation: SupportLimitation) {
        self.selected_backend = None;
        self.limitations.push(limitation);
    }

    /// Combine independent layer checks without erasing their original causes.
    pub fn merge(&mut self, other: Self) {
        if !other.limitations.is_empty() {
            self.selected_backend = None;
        }
        self.limitations.extend(other.limitations);
    }

    fn preflight(result: crate::Result<Backend>, physical_input: bool) -> Self {
        match result {
            Ok(backend) => Self::supported(backend),
            Err(error) => Self::from_error(error, physical_input),
        }
    }

    fn from_error(error: Error, physical_input: bool) -> Self {
        let component = if physical_input && error.stage() == Stage::BindInput {
            SupportComponent::PhysicalInput
        } else {
            SupportComponent::Core
        };
        let status = if component == SupportComponent::Core
            && error.code() == "backend_unavailable"
            && !cfg!(feature = "jit")
        {
            SupportStatus::Disabled
        } else if error.code() == "backend_unavailable" {
            SupportStatus::Unsupported
        } else {
            SupportStatus::Error
        };
        Self::limited(SupportLimitation::new(
            status,
            component,
            error.code(),
            error.to_string(),
        ))
    }
}

impl Program {
    /// Report structural support without executing input or reading local files.
    /// Binding failures are attributed to `PhysicalInput`; JIT rejection stays
    /// in `Core`. Authorization and runtime resource limits are separate checks.
    pub fn support(&self, catalog: &HostCatalog, backend: Backend) -> SupportResult {
        SupportResult::preflight(self.preflight(catalog, backend), true)
    }
}

impl BoundProgram<'_> {
    /// Report structural support for an already bound physical input.
    pub fn support(&self, backend: Backend) -> SupportResult {
        SupportResult::preflight(self.preflight(backend), false)
    }
}

/// When independently completed results become visible to the host.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum PublicationMode {
    /// Execution and output encoding must all succeed before any row is returned.
    WholeInput,
    /// Every successful window is independent and cannot be retracted by a later error.
    RowWindow,
    /// Pushes emit no rows; clean EOF and final checks precede the sole result window.
    RecordStream,
}

/// Counts whose handoff to the host completed before an operation failed.
///
/// Input rows count completed windows, including windows with zero output rows.
/// Current-window fields are optional because decoding or execution may fail
/// before an exact count is available.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct PublicationProgress {
    pub published_input_rows: u64,
    pub published_output_rows: u64,
    pub current_window_input_rows: Option<u64>,
    pub current_window_output_rows: Option<u64>,
}

impl PublicationProgress {
    pub fn set_current_window(&mut self, input_rows: Option<u64>, output_rows: Option<u64>) {
        self.current_window_input_rows = input_rows;
        self.current_window_output_rows = output_rows;
    }

    pub fn clear_current_window(&mut self) {
        self.set_current_window(None, None);
    }

    /// Record a completed host handoff. Earlier publications are never removed.
    pub fn publish(&mut self, input_rows: u64, output_rows: u64) {
        self.published_input_rows = self.published_input_rows.saturating_add(input_rows);
        self.published_output_rows = self.published_output_rows.saturating_add(output_rows);
        self.clear_current_window();
    }
}

/// An operation error together with publications that the host must retain.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PublicationError<E> {
    error: E,
    progress: PublicationProgress,
}

impl<E> PublicationError<E> {
    pub fn new(error: E, progress: PublicationProgress) -> Self {
        Self { error, progress }
    }

    pub const fn error(&self) -> &E {
        &self.error
    }

    pub const fn progress(&self) -> &PublicationProgress {
        &self.progress
    }

    pub fn into_parts(self) -> (E, PublicationProgress) {
        (self.error, self.progress)
    }
}

impl<E: fmt::Display> fmt::Display for PublicationError<E> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{}; published_input_rows={}, published_output_rows={}",
            self.error, self.progress.published_input_rows, self.progress.published_output_rows
        )?;
        if let Some(rows) = self.progress.current_window_input_rows {
            write!(f, ", current_window_input_rows={rows}")?;
        }
        if let Some(rows) = self.progress.current_window_output_rows {
            write!(f, ", current_window_output_rows={rows}")?;
        }
        Ok(())
    }
}

impl<E: std::error::Error + 'static> std::error::Error for PublicationError<E> {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.error)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        builder::{self, literal, PlanBuilder},
        proto::{expression::literal::LiteralType, r#type, r#type::Nullability, Type},
        record::{record_field, record_input, RecordField, RecordInput},
    };
    use prost::Message;

    fn names(items: &[&str]) -> Vec<String> {
        items.iter().map(|name| (*name).into()).collect()
    }

    fn integer32() -> Type {
        Type {
            kind: Some(r#type::Kind::I32(r#type::I32 {
                nullability: Nullability::Required as i32,
                ..Default::default()
            })),
        }
    }

    fn virtual_program() -> Program {
        let plan = PlanBuilder::new().root(
            builder::values(
                builder::schema(names(&["n"]), vec![integer32()]),
                vec![vec![literal(LiteralType::I32(7))]],
            ),
            names(&["n"]),
        );
        Program::load(&plan.encode_to_vec()).unwrap()
    }

    fn record_program() -> Program {
        let layout = RecordInput {
            row: vec![RecordField {
                name: "n".into(),
                kind: record_field::Kind::S4le as i32,
                ..Default::default()
            }],
            repeat: record_input::Repeat::Eos as i32,
            ..Default::default()
        };
        let plan = PlanBuilder::new().root(builder::record(&layout).unwrap(), names(&["n"]));
        Program::load(&plan.encode_to_vec()).unwrap()
    }

    #[test]
    fn support_preserves_component_status_and_concrete_backend() {
        let program = virtual_program();
        let support = program.support(&HostCatalog::new(), Backend::Auto);
        #[cfg(feature = "jit")]
        {
            assert_eq!(support.status(), SupportStatus::Supported);
            assert_eq!(support.status().as_str(), "supported");
            assert_eq!(support.selected_backend(), Some(Backend::Jit));
            assert_eq!(support.selected_backend().unwrap().as_str(), "jit");
            assert!(support.limitations().is_empty());
        }
        #[cfg(not(feature = "jit"))]
        {
            assert_eq!(support.status(), SupportStatus::Disabled);
            assert_eq!(support.status().as_str(), "disabled");
            assert_eq!(Backend::Auto.as_str(), "auto");
            assert_eq!(support.selected_backend(), None);
            let limit = support.first_limitation().unwrap();
            assert_eq!(limit.component, SupportComponent::Core);
            assert_eq!(limit.code, "backend_unavailable");
        }

        let missing = record_program().support(&HostCatalog::new(), Backend::Jit);
        let limit = missing.first_limitation().unwrap();
        assert_eq!(limit.component, SupportComponent::PhysicalInput);
        assert_eq!(limit.code, "missing_input");
    }

    #[test]
    fn adapter_limitations_survive_merging_without_changing_backend_identity() {
        let mut result = SupportResult::supported(Backend::Jit);
        result.merge(SupportResult::unsupported(
            SupportComponent::Normalizer,
            "unsupported_mapping",
            "expression cannot be normalized",
        ));
        result.add_limitation(SupportLimitation::error(
            SupportComponent::Output,
            "unsupported_output",
            "host cannot represent the result",
        ));
        assert_eq!(result.status(), SupportStatus::Error);
        assert_eq!(result.selected_backend(), None);
        assert_eq!(result.limitations().len(), 2);
        assert_eq!(
            result.limitations()[0].component,
            SupportComponent::Normalizer
        );
        assert_eq!(result.limitations()[1].component, SupportComponent::Output);
    }

    #[test]
    fn row_window_errors_retain_publications_and_optional_current_counts() {
        let mut progress = PublicationProgress::default();
        progress.set_current_window(Some(2), None);
        progress.publish(2, 1);
        progress.set_current_window(Some(2), None);
        let error = PublicationError::new("overflow", progress);
        assert_eq!(error.progress().published_input_rows, 2);
        assert_eq!(error.progress().published_output_rows, 1);
        assert_eq!(error.progress().current_window_input_rows, Some(2));
        assert_eq!(error.progress().current_window_output_rows, None);
        assert_eq!(
            error.to_string(),
            "overflow; published_input_rows=2, published_output_rows=1, current_window_input_rows=2"
        );
        let (source, _) = error.into_parts();
        assert_eq!(source, "overflow");
    }

    #[test]
    fn publication_modes_cover_whole_input_windows_and_eof_streams() {
        assert_ne!(PublicationMode::WholeInput, PublicationMode::RowWindow);
        assert_ne!(PublicationMode::RowWindow, PublicationMode::RecordStream);
        let mut final_only = PublicationProgress::default();
        final_only.publish(3, 1);
        assert_eq!(final_only.published_input_rows, 3);
        assert_eq!(final_only.published_output_rows, 1);
        assert_eq!(final_only.current_window_input_rows, None);
    }
}
