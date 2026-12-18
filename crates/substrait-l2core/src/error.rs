use std::fmt;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum Stage {
    Load,
    Validate,
    BindInput,
    Execute,
    ResourceLimit,
}

impl Stage {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Load => "load",
            Self::Validate => "validate",
            Self::BindInput => "bind_input",
            Self::Execute => "execute",
            Self::ResourceLimit => "resource_limit",
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Error {
    stage: Stage,
    code: &'static str,
    detail: String,
}

impl Error {
    pub(crate) fn new(stage: Stage, code: &'static str, detail: impl Into<String>) -> Self {
        Self {
            stage,
            code,
            detail: detail.into(),
        }
    }

    pub(crate) fn load(code: &'static str, detail: impl Into<String>) -> Self {
        Self::new(Stage::Load, code, detail)
    }

    pub(crate) fn validate(code: &'static str, detail: impl Into<String>) -> Self {
        Self::new(Stage::Validate, code, detail)
    }

    pub(crate) fn bind(code: &'static str, detail: impl Into<String>) -> Self {
        Self::new(Stage::BindInput, code, detail)
    }

    pub const fn stage(&self) -> Stage {
        self.stage
    }

    pub const fn code(&self) -> &'static str {
        self.code
    }

    pub fn detail(&self) -> &str {
        &self.detail
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}/{}: {}", self.stage.as_str(), self.code, self.detail)
    }
}

impl std::error::Error for Error {}

pub type Result<T> = std::result::Result<T, Error>;
