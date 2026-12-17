//! Portable, revalidated Substrait programs. A program can request a byte
//! buffer. It cannot choose a file name or open a data source.
mod cli;
pub mod fallibility;
#[cfg(feature = "frontend")]
pub mod kaitai;
mod policy;
mod prepare;
mod profile;
mod stream;
#[cfg(feature = "frontend")]
pub use cli::{compile_cli, COMPILE_USAGE};
pub use cli::{inspect_cli, run_cli, run_cli_with_io, INSPECT_USAGE, USAGE};
pub use policy::{Capability, HostPolicy, PolicyDenial, Requirements};
pub use prepare::{BackendCapabilities, BackendCapability, PreparedProgram};
pub use stream::{InputStream, StreamEnd, StreamEvent, StreamOptions, Window};

use crate::{Backend, Cell, Execution, Limits, Query};
use anyhow::{ensure, Context, Result};
pub(crate) use loom_substrait_scan::PortableInput as Decoder;
pub(crate) use prepare::check_len;
use prost::Message;

const PRODUCER: &str = "loom-program/1";
pub const MAX_PROGRAM: usize = 64 * 1024;
#[cfg(feature = "frontend")]
pub fn compile(sql: &str) -> Result<Vec<u8>> {
    finish(crate::frontend::build(sql, crate::decode::Input::Deferred)?)
}

/// Compile one schema as an anonymous read. The SQL table is named by
/// meta.id, while the caller supplies fresh bytes at execution time.
#[cfg(feature = "frontend")]
pub fn compile_with_schema(sql: &str, ksy: &str) -> Result<Vec<u8>> {
    finish(crate::frontend::build_with_schema(
        sql,
        kaitai::schema(ksy)?,
    )?)
}

/// Both frontends produce the same versioned, revalidated wire format.
#[cfg(feature = "frontend")]
fn finish(mut plan: substrait_prost::Plan) -> Result<Vec<u8>> {
    plan.version.as_mut().context("missing version")?.producer = PRODUCER.into();
    let bytes = plan.encode_to_vec();
    Program::load(&bytes)?;
    Ok(bytes)
}

/// The caller chooses the backend and grants a fresh buffer on every run.
/// Plans cannot request a backend, a larger budget or a host operation.
pub struct Program {
    query: Query<'static>,
    needs: Requirements,
    decoder: Option<Decoder>,
    checks: prepare::Checks,
}

impl Program {
    pub fn load(bytes: &[u8]) -> Result<Self> {
        ensure!(
            !bytes.is_empty() && bytes.len() <= MAX_PROGRAM,
            "invalid program size"
        );
        let (checked, decoder) = loom_substrait_scan::validate_portable_plan(bytes)
            .map_err(anyhow::Error::msg)
            .context("invalid Substrait program")?;
        ensure!(
            checked.plan().encode_to_vec() == bytes,
            "noncanonical program"
        );
        ensure!(!checked.has_opaque_extensions(), "unverified extension");
        let query = Query {
            checked: checked.into(),
            decoder: None,
            #[cfg(feature = "jit")]
            kernel: None,
            #[cfg(feature = "duckdb-native")]
            native: None,
            input: None,
        };
        let mut needs = Requirements::default();
        profile::check(&query, decoder.as_ref(), &mut needs)?;
        Ok(Self {
            query,
            decoder,
            needs,
            checks: prepare::Checks::default(),
        })
    }
    pub fn requirements(&self) -> &Requirements {
        &self.needs
    }
    pub fn columns(&self) -> Result<&[String]> {
        self.query.columns()
    }
    pub fn run(&self, input: Option<&[u8]>, limits: &Limits) -> Result<Vec<Vec<Cell>>> {
        Ok(self
            .run_with_backend(input, Backend::Interpreter, limits)?
            .rows)
    }

    pub fn run_with_backend(
        &self,
        input: Option<&[u8]>,
        backend: Backend,
        limits: &Limits,
    ) -> Result<Execution> {
        self.run_authorized(input, backend, limits, &HostPolicy::portable())
    }

    /// Check the caller's current grants before touching the buffer or backend.
    pub fn run_authorized(
        &self,
        input: Option<&[u8]>,
        backend: Backend,
        limits: &Limits,
        policy: &HostPolicy,
    ) -> Result<Execution> {
        policy.authorize(self)?;
        self.check_input(input.is_some())?;
        self.prepare(backend)?.execute(input, limits)
    }

    fn bind<'a>(&'a self, input: Option<&'a [u8]>) -> Query<'a> {
        Query {
            checked: self.query.checked.clone(),
            decoder: self.decoder.as_ref(),
            #[cfg(feature = "jit")]
            kernel: self.checks.kernel(),
            #[cfg(feature = "duckdb-native")]
            native: self.checks.native_plan(),
            input,
        }
    }

    fn check_input(&self, supplied: bool) -> Result<()> {
        self.query
            .checked
            .authorize_buffer(supplied)
            .map_err(anyhow::Error::msg)
    }
}
