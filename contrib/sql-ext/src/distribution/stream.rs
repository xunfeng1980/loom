//! Host-authorized, bounded JIT streams. I/O chunk boundaries have no SQL
//! meaning and results publish only after a successful EOF.
use super::{HostPolicy, Program};
use crate::{Backend, Execution, Limits, Query};
use anyhow::{bail, ensure, Context, Result};
use std::io::{ErrorKind, Read};

const MIB: usize = 1 << 20;

/// Independent bounds for I/O, record reassembly and cumulative input.
/// SQL limits apply across the session.
#[derive(Clone, Copy, Debug)]
pub struct StreamOptions {
    pub chunk_bytes: usize,
    pub max_record_bytes: usize,
    pub max_input_bytes: u64,
    /// Reserved for the versioned stream API. JIT currently supports only
    /// windowless streams, so setting this option fails during preflight.
    pub window_rows: Option<usize>,
}
impl Default for StreamOptions {
    fn default() -> Self {
        Self {
            chunk_bytes: 64 * 1024,
            max_record_bytes: MIB,
            max_input_bytes: 64 * MIB as u64,
            window_rows: None,
        }
    }
}
impl StreamOptions {
    fn check(&self) -> Result<()> {
        ensure!(
            (1..=16 * MIB).contains(&self.chunk_bytes),
            "invalid stream chunk size"
        );
        ensure!(
            (1..=64 * MIB).contains(&self.max_record_bytes),
            "invalid stream record byte limit"
        );
        ensure!(self.window_rows != Some(0), "window size must be positive");
        Ok(())
    }
}

#[derive(Debug)]
pub struct Window {
    pub window_id: u64,
    pub first: u64,
    pub last: u64,
    pub execution: Execution,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct StreamEnd {
    pub window_count: u64,
    pub source_rows: u64,
}

#[derive(Debug)]
pub enum StreamEvent {
    Window(Window),
    End(StreamEnd),
}

/// A single authorized execution. The reader and returned cells belong to
/// the host. Dropping the session cancels any pending, unpublished result.
pub struct InputStream<'a> {
    #[cfg(feature = "jit")]
    engine: Box<crate::jit::Stream<'a>>,
    #[cfg(feature = "jit")]
    query: &'a Query<'static>,
    #[cfg(feature = "jit")]
    limits: Limits,
    options: StreamOptions,
    left: u64,
    #[cfg(feature = "jit")]
    failed: bool,
    #[cfg(not(feature = "jit"))]
    _unavailable: std::marker::PhantomData<&'a Query<'static>>,
}

impl Program {
    /// Validate grants, input binding and JIT support before opening a file or
    /// polling a reader. Auto never falls back to another execution engine.
    #[cfg(feature = "jit")]
    pub fn stream(
        &self,
        backend: Backend,
        limits: &Limits,
        policy: &HostPolicy,
        options: StreamOptions,
    ) -> Result<InputStream<'_>> {
        policy.authorize(self)?;
        self.check_input(true)?;
        options.check()?;
        self.decoder
            .as_ref()
            .context("stream requires a portable input")?;
        let engine = match backend {
            Backend::Interpreter => bail!("backend_unavailable: Rust Interpreter was removed"),
            Backend::Auto | Backend::Jit => {
                self.prepare(backend)?;
                let kernel = self
                    .checks
                    .kernel()
                    .filter(|kernel| {
                        kernel.supports_streaming() && options.window_rows.is_none()
                    })
                    .context(
                        "backend_unavailable: JIT streaming requires a supported record aggregate without windows",
                    )?;
                Box::new(crate::jit::Stream::new(
                    kernel,
                    limits,
                    options.max_record_bytes,
                )?)
            }
            Backend::DuckDb | Backend::DuckDbNative => {
                bail!("DuckDB backends require a complete input buffer")
            }
        };
        Ok(InputStream {
            engine,
            query: &self.query,
            options,
            limits: *limits,
            left: options.max_input_bytes,
            failed: false,
        })
    }

    /// Validate grants and input binding before reporting that this build has
    /// no streaming execution backend.
    #[cfg(not(feature = "jit"))]
    pub fn stream(
        &self,
        backend: Backend,
        _limits: &Limits,
        policy: &HostPolicy,
        options: StreamOptions,
    ) -> Result<InputStream<'_>> {
        policy.authorize(self)?;
        self.check_input(true)?;
        options.check()?;
        self.decoder
            .as_ref()
            .context("stream requires a portable input")?;
        match backend {
            Backend::Interpreter => bail!("backend_unavailable: Rust Interpreter was removed"),
            Backend::Auto | Backend::Jit => match self.prepare(backend) {
                Err(error) => Err(error),
                Ok(_) => bail!("backend_unavailable: LLVM JIT not enabled"),
            },
            Backend::DuckDb | Backend::DuckDbNative => {
                bail!("DuckDB backends require a complete input buffer")
            }
        }
    }

    /// Structural stream support. No grants, input data or runtime limits are
    /// consulted. The CLI reports this separately from whole buffers.
    pub fn supports_streaming(&self, backend: Backend) -> bool {
        if self.decoder.is_none() {
            return false;
        }
        match backend {
            Backend::Interpreter => false,
            Backend::Jit | Backend::Auto => {
                #[cfg(feature = "jit")]
                {
                    self.prepare(Backend::Jit).is_ok()
                        && self.checks.kernel().is_some_and(|k| k.supports_streaming())
                }
                #[cfg(not(feature = "jit"))]
                {
                    false
                }
            }
            Backend::DuckDb | Backend::DuckDbNative => false,
        }
    }
}

impl InputStream<'_> {
    pub fn backend(&self) -> Backend {
        #[cfg(feature = "jit")]
        {
            Backend::Jit
        }
        #[cfg(not(feature = "jit"))]
        unreachable!("a stream cannot be constructed without JIT")
    }

    /// Accept arbitrary fragments and discard window metadata for legacy callers.
    pub fn push(
        &mut self,
        bytes: &[u8],
        mut emit: impl FnMut(Execution) -> Result<()>,
    ) -> Result<()> {
        self.push_events(bytes, |event| match event {
            StreamEvent::Window(window) => emit(window.execution),
            StreamEvent::End(_) => Ok(()),
        })
    }

    /// Accept arbitrary fragments. A failing consumer or invalid input makes
    /// the session terminal, including if the caller catches a panic.
    #[cfg(feature = "jit")]
    pub fn push_events(
        &mut self,
        bytes: &[u8],
        mut emit: impl FnMut(StreamEvent) -> Result<()>,
    ) -> Result<()> {
        ensure!(!self.failed, "stream is poisoned");
        self.failed = true;
        let allowed = self.left.min(bytes.len() as u64) as usize;
        self.left -= allowed as u64;
        let _ = &mut emit;
        for chunk in bytes[..allowed].chunks(self.options.chunk_bytes) {
            self.engine.push(chunk)?;
        }
        ensure!(allowed == bytes.len(), "stream input byte limit exceeded");
        self.failed = false;
        Ok(())
    }

    #[cfg(not(feature = "jit"))]
    pub fn push_events(
        &mut self,
        _bytes: &[u8],
        _emit: impl FnMut(StreamEvent) -> Result<()>,
    ) -> Result<()> {
        unreachable!("a stream cannot be constructed without JIT")
    }

    /// Require a clean boundary and discard the independent EOF event.
    pub fn finish(self, mut emit: impl FnMut(Execution) -> Result<()>) -> Result<()> {
        self.finish_events(|event| match event {
            StreamEvent::Window(window) => emit(window.execution),
            StreamEvent::End(_) => Ok(()),
        })
    }

    /// Require a clean boundary. An incomplete final record is always an error.
    #[cfg(feature = "jit")]
    pub fn finish_events(self, mut emit: impl FnMut(StreamEvent) -> Result<()>) -> Result<()> {
        ensure!(!self.failed, "stream is poisoned");
        let source_rows = self.engine.source_rows();
        let result = self.engine.finish()?;
        ensure!(result.backend == Backend::Jit, "unexpected backend change");
        self.query.check_rows(&result.rows, &self.limits)?;
        emit(StreamEvent::Window(Window {
            window_id: 0,
            first: 0,
            last: source_rows,
            execution: result,
        }))?;
        emit(StreamEvent::End(StreamEnd {
            window_count: 1,
            source_rows,
        }))
    }

    #[cfg(not(feature = "jit"))]
    pub fn finish_events(self, _emit: impl FnMut(StreamEvent) -> Result<()>) -> Result<()> {
        unreachable!("a stream cannot be constructed without JIT")
    }

    /// Drain a reader and discard window metadata and the EOF event.
    pub fn read_from(
        self,
        reader: impl Read,
        mut emit: impl FnMut(Execution) -> Result<()>,
    ) -> Result<()> {
        self.read_from_events(reader, |event| match event {
            StreamEvent::Window(window) => emit(window.execution),
            StreamEvent::End(_) => Ok(()),
        })
    }

    /// Drain a file, pipe or socket using a single fixed-size read buffer.
    /// After consuming the byte allowance read at most one EOF probe byte.
    pub fn read_from_events(
        self,
        mut reader: impl Read,
        mut emit: impl FnMut(StreamEvent) -> Result<()>,
    ) -> Result<()> {
        let mut stream = self;
        let mut buffer = vec![0; stream.options.chunk_bytes];
        loop {
            let cap = stream.left.max(1).min(buffer.len() as u64) as usize;
            let n = match reader.read(&mut buffer[..cap]) {
                Ok(0) => break,
                Ok(n) => n,
                Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                Err(e) => return Err(e.into()),
            };
            ensure!(n <= cap, "reader exceeded requested length");
            stream.push_events(&buffer[..n], &mut emit)?;
        }
        stream.finish_events(emit)
    }
}
