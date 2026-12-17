//! Host-neutral execution control-plane types.

use std::fmt;

/// Structural backend support derived without input access or authorization.
#[derive(Debug, Clone, serde::Serialize, PartialEq, Eq)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum BackendSupport {
    Supported {
        /// Limit on supplied decoder rows. Host budgets can be tighter.
        #[serde(skip_serializing_if = "Option::is_none")]
        max_input_rows: Option<usize>,
    },
    Disabled {
        reason: &'static str,
    },
    Unsupported {
        reason: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        detail: Option<&'static str>,
    },
    /// An unexpected preflight failure must never select another backend.
    Error {
        reason: String,
    },
}

impl BackendSupport {
    pub fn supported(&self) -> bool {
        matches!(self, Self::Supported { .. })
    }
}

/// An execution failure with a stable stage code and adapter-owned detail.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StageError {
    Validate(String),
    Capability(String),
    Authorize(String),
    BindInput(String),
    Preflight(String),
    Execute(String),
    Release(String),
    ResourceLimit(String),
}

impl StageError {
    pub const fn code(&self) -> &'static str {
        match self {
            Self::Validate(_) => "validate",
            Self::Capability(_) => "capability",
            Self::Authorize(_) => "authorize",
            Self::BindInput(_) => "bind_input",
            Self::Preflight(_) => "preflight",
            Self::Execute(_) => "execute",
            Self::Release(_) => "release",
            Self::ResourceLimit(_) => "resource_limit",
        }
    }

    pub fn detail(&self) -> &str {
        match self {
            Self::Validate(detail)
            | Self::Capability(detail)
            | Self::Authorize(detail)
            | Self::BindInput(detail)
            | Self::Preflight(detail)
            | Self::Execute(detail)
            | Self::Release(detail)
            | Self::ResourceLimit(detail) => detail,
        }
    }

    pub fn into_detail(self) -> String {
        match self {
            Self::Validate(detail)
            | Self::Capability(detail)
            | Self::Authorize(detail)
            | Self::BindInput(detail)
            | Self::Preflight(detail)
            | Self::Execute(detail)
            | Self::Release(detail)
            | Self::ResourceLimit(detail) => detail,
        }
    }
}

impl fmt::Display for StageError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.detail())
    }
}

impl std::error::Error for StageError {}

/// Optional static upper bounds derived from a validated program.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct StaticBounds {
    pub max_steps: Option<usize>,
    pub max_input_bytes: Option<usize>,
    pub max_output_cells: Option<usize>,
    pub max_output_bytes: Option<usize>,
    pub max_scratch_bytes: Option<usize>,
}

/// Host-owned limits supplied afresh for each execution.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RunLimits {
    pub max_steps: usize,
    pub max_input_bytes: usize,
    pub max_output_cells: usize,
    pub max_output_bytes: usize,
    pub max_scratch_bytes: usize,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn support_distinguishes_disabled_unsupported_and_error() {
        assert!(BackendSupport::Supported {
            max_input_rows: None
        }
        .supported());
        for support in [
            BackendSupport::Disabled { reason: "off" },
            BackendSupport::Unsupported {
                reason: "shape".into(),
                detail: None,
            },
            BackendSupport::Error {
                reason: "failed".into(),
            },
        ] {
            assert!(!support.supported());
        }
    }

    #[test]
    fn stage_errors_have_stable_codes_and_unchanged_detail() {
        let errors = [
            (StageError::Validate("detail".into()), "validate"),
            (StageError::Capability("detail".into()), "capability"),
            (StageError::Authorize("detail".into()), "authorize"),
            (StageError::BindInput("detail".into()), "bind_input"),
            (StageError::Preflight("detail".into()), "preflight"),
            (StageError::Execute("detail".into()), "execute"),
            (StageError::Release("detail".into()), "release"),
            (StageError::ResourceLimit("detail".into()), "resource_limit"),
        ];
        for (error, code) in errors {
            assert_eq!(error.code(), code);
            assert_eq!(error.detail(), "detail");
            assert_eq!(error.to_string(), "detail");
            assert_eq!(error.into_detail(), "detail");
        }
    }
}
