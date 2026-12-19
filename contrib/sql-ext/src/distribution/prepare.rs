//! Backend checks use only the verified plan. No caller's bytes, policy,
//! limits, machine code or external connection are retained here.
use super::{Decoder, HostPolicy, Program};
use crate::{Backend, Execution, Limits};
use anyhow::{ensure, Result};
use serde::Serialize;
use std::sync::OnceLock;

pub use loom_ir_core::execution::{BackendSupport as BackendCapability, StageError};

fn preflight_error(reason: &str) -> StageError {
    StageError::Preflight(reason.to_owned())
}

fn support_error(support: &BackendCapability) -> Option<StageError> {
    match support {
        BackendCapability::Supported { .. } => None,
        BackendCapability::Disabled { reason } => {
            Some(StageError::Capability((*reason).to_owned()))
        }
        BackendCapability::Unsupported { reason, detail } => Some(StageError::Capability(
            detail.map_or_else(|| reason.clone(), |detail| (*detail).to_owned()),
        )),
        BackendCapability::Error { reason } => Some(preflight_error(reason)),
    }
}

trait BackendCapabilityExt {
    fn require(&self) -> Result<()>;
}

impl BackendCapabilityExt for BackendCapability {
    fn require(&self) -> Result<()> {
        let Some(error) = support_error(self) else {
            return Ok(());
        };
        match self {
            Self::Unsupported {
                reason,
                detail: Some(_),
            } => Err(anyhow::Error::new(error).context(reason.clone())),
            _ => Err(error.into()),
        }
    }
}

fn auto_backend(support: &BackendCapability) -> Result<Backend> {
    match support {
        BackendCapability::Supported { .. } => Ok(Backend::Jit),
        BackendCapability::Disabled { .. } | BackendCapability::Unsupported { .. } => {
            let error = support.require().expect_err("unsupported JIT must fail");
            Err(error.context("backend_unavailable"))
        }
        BackendCapability::Error { reason } => Err(preflight_error(reason).into()),
    }
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct BackendCapabilities {
    pub jit: BackendCapability,
    pub duckdb: BackendCapability,
    #[serde(rename = "duckdb-native")]
    pub duckdb_native: BackendCapability,
}

#[derive(Default)]
pub(super) struct Checks {
    jit: OnceLock<JitCheck>,
    duckdb: OnceLock<BackendCapability>,
    native: OnceLock<NativeCheck>,
}

struct NativeCheck {
    capability: BackendCapability,
    #[cfg(feature = "duckdb-native")]
    plan: Option<crate::duckdb_native::Plan>,
}

#[cfg(feature = "duckdb-native")]
impl Checks {
    pub(super) fn native_plan(&self) -> Option<&crate::duckdb_native::Plan> {
        self.native.get()?.plan.as_ref()
    }
}

struct JitCheck {
    capability: BackendCapability,
    #[cfg(feature = "jit")]
    kernel: Option<crate::jit::Kernel>,
}

#[cfg(feature = "jit")]
impl Checks {
    pub(super) fn kernel(&self) -> Option<&crate::jit::Kernel> {
        self.jit.get()?.kernel.as_ref()
    }
}

impl Program {
    #[cfg(any(feature = "jit", feature = "duckdb", feature = "duckdb-native"))]
    fn supported(&self, backend: Backend) -> BackendCapability {
        BackendCapability::Supported {
            max_input_rows: self.decoder.as_ref().map(|d| row_limit(d, backend)),
        }
    }

    #[cfg(any(feature = "jit", feature = "duckdb", feature = "duckdb-native"))]
    fn unsupported(&self, err: anyhow::Error) -> BackendCapability {
        BackendCapability::Unsupported {
            reason: err.to_string(),
            detail: matches!(self.decoder, Some(Decoder::Record(_)))
                .then_some("This RecordInput plan is unsupported on the selected backend"),
        }
    }

    fn jit(&self) -> &BackendCapability {
        &self
            .checks
            .jit
            .get_or_init(|| {
                #[cfg(feature = "jit")]
                {
                    let (capability, kernel) = match crate::jit::preflight(&self.bind(None)) {
                        Ok(kernel) => (self.supported(Backend::Jit), Some(kernel)),
                        Err(e) if e.is::<crate::jit::Unsupported>() => (self.unsupported(e), None),
                        Err(e) => (
                            BackendCapability::Error {
                                reason: e.to_string(),
                            },
                            None,
                        ),
                    };
                    JitCheck { capability, kernel }
                }
                #[cfg(not(feature = "jit"))]
                JitCheck {
                    capability: BackendCapability::Disabled {
                        reason: "LLVM JIT not enabled",
                    },
                }
            })
            .capability
    }

    fn duckdb(&self) -> &BackendCapability {
        self.checks.duckdb.get_or_init(|| {
            #[cfg(feature = "duckdb")]
            match crate::duckdb::preflight(&self.bind(None)) {
                Ok(()) => self.supported(Backend::DuckDb),
                Err(e) if e.is::<crate::duckdb::Unsupported>() => self.unsupported(e),
                Err(e) => BackendCapability::Error {
                    reason: e.to_string(),
                },
            }
            #[cfg(not(feature = "duckdb"))]
            BackendCapability::Disabled {
                reason: "DuckDB adapter not enabled",
            }
        })
    }

    fn duckdb_native(&self) -> &BackendCapability {
        &self
            .checks
            .native
            .get_or_init(|| {
                #[cfg(feature = "duckdb-native")]
                {
                    let (capability, plan) = match crate::duckdb_native::preflight(&self.bind(None))
                    {
                        Ok(plan) => (self.supported(Backend::DuckDbNative), Some(plan)),
                        Err(e) if e.is::<crate::duckdb_native::Unsupported>() => {
                            (self.unsupported(e), None)
                        }
                        Err(e) => (
                            BackendCapability::Error {
                                reason: e.to_string(),
                            },
                            None,
                        ),
                    };
                    NativeCheck { capability, plan }
                }
                #[cfg(not(feature = "duckdb-native"))]
                NativeCheck {
                    capability: BackendCapability::Disabled {
                        reason: "DuckDB native adapter not enabled",
                    },
                }
            })
            .capability
    }

    /// This build's structural support. Checking does not probe the filesystem,
    /// look up the DuckDB executable, compile LLVM or grant access to data.
    pub fn backend_capabilities(&self) -> BackendCapabilities {
        BackendCapabilities {
            jit: self.jit().clone(),
            duckdb: self.duckdb().clone(),
            duckdb_native: self.duckdb_native().clone(),
        }
    }

    /// Pin a supported backend before binding input. Auto accepts only JIT;
    /// unsupported plans and the compatibility Interpreter tag fail closed.
    pub fn prepare(&self, requested: Backend) -> Result<PreparedProgram<'_>> {
        let backend = match requested {
            Backend::Interpreter => {
                anyhow::bail!("backend_unavailable: Rust Interpreter was removed")
            }
            Backend::Jit => {
                self.jit().require()?;
                Backend::Jit
            }
            Backend::DuckDb => {
                self.duckdb().require()?;
                Backend::DuckDb
            }
            Backend::DuckDbNative => {
                self.duckdb_native().require()?;
                Backend::DuckDbNative
            }
            Backend::Auto => auto_backend(self.jit())?,
        };
        Ok(PreparedProgram {
            program: self,
            backend,
        })
    }
}

/// A reusable view of an immutable, verified program with a concrete backend.
/// Preparing a program never authorizes it. Every run receives fresh grants,
/// limits and an optional input buffer.
#[derive(Clone, Copy)]
pub struct PreparedProgram<'a> {
    program: &'a Program,
    backend: Backend,
}

impl std::fmt::Debug for PreparedProgram<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PreparedProgram")
            .field("backend", &self.backend)
            .finish_non_exhaustive()
    }
}

impl PreparedProgram<'_> {
    pub fn backend(&self) -> Backend {
        self.backend
    }

    pub fn run(&self, input: Option<&[u8]>, limits: &Limits) -> Result<Execution> {
        self.run_authorized(input, limits, &HostPolicy::portable())
    }

    pub fn run_authorized(
        &self,
        input: Option<&[u8]>,
        limits: &Limits,
        policy: &HostPolicy,
    ) -> Result<Execution> {
        policy.authorize(self.program)?;
        self.execute(input, limits)
    }

    pub(super) fn execute(&self, input: Option<&[u8]>, limits: &Limits) -> Result<Execution> {
        self.program.bind(input).run(self.backend, limits)
    }
}

fn row_limit(d: &Decoder, backend: Backend) -> usize {
    if let Decoder::Record(record) = d {
        if let Some(layout) = record.fixed_layout() {
            return layout.max_rows();
        }
    }
    if backend == Backend::DuckDb {
        d.max_rows()
            .min(loom_substrait_scan::duckdb::MAX_BUFFER_ROWS)
    } else {
        d.max_rows()
    }
}

/// Static byte/row checks are also applied to the actual buffer after the
/// CLI's metadata check. Variable record lengths are checked during decode.
pub(crate) fn check_len(
    decoder: &Decoder,
    len: usize,
    backend: Backend,
    limits: &Limits,
) -> Result<()> {
    match decoder {
        Decoder::Fold(d) => {
            let rows = d.rows_for_len(len).map_err(anyhow::Error::msg)?;
            ensure!(rows <= limits.max_steps, "step budget exceeded");
            ensure!(
                rows <= row_limit(decoder, backend),
                "DuckDB decoded input row limit exceeded"
            );
        }
        Decoder::Record(d) => {
            ensure!(len <= d.max_bytes(), "record input exceeds byte budget");
            let (header, _) = d.step_cost();
            ensure!(header <= limits.max_steps, "step budget exceeded");
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unexpected_support_error_is_preflight_for_explicit_and_auto() {
        let support = BackendCapability::Error {
            reason: "internal preflight failure".into(),
        };
        assert_eq!(
            support_error(&support),
            Some(StageError::Preflight("internal preflight failure".into()))
        );

        let explicit = support.require().unwrap_err();
        let automatic = auto_backend(&support).unwrap_err();
        for error in [&explicit, &automatic] {
            let stage = error.downcast_ref::<StageError>().unwrap();
            assert_eq!(stage.code(), "preflight");
            assert_eq!(stage.detail(), "internal preflight failure");
            assert_eq!(error.to_string(), "internal preflight failure");
            assert_eq!(format!("{error:#}"), "internal preflight failure");
        }
        assert_eq!(explicit.to_string(), automatic.to_string());
        assert_eq!(format!("{explicit:#}"), format!("{automatic:#}"));
    }
}
