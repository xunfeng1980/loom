//! Host-authorized, bounded streams. I/O chunk boundaries have no SQL
//! meaning. Only an explicitly requested row window publishes results early.
use super::{Decoder, HostPolicy, Program};
use crate::{runtime::streaming::Interpreter, Backend, Execution, Limits, Query};
use anyhow::{bail, ensure, Context, Result};
use std::io::{ErrorKind, Read};

const MIB: usize = 1 << 20;

/// Independent bounds for I/O, record reassembly and cumulative input.
/// SQL limits apply across all windows of one session.
#[derive(Clone, Copy, Debug)]
pub struct StreamOptions {
    pub chunk_bytes: usize,
    pub max_record_bytes: usize,
    pub max_input_bytes: u64,
    /// Publish independent SQL results every N decoded source rows. Without
    /// windows a single result is committed only after a successful EOF.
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

enum Engine<'a> {
    Interpreter(Box<Interpreter<'a>>),
    #[cfg(feature = "jit")]
    Jit(Box<crate::jit::Stream<'a>>),
}

/// A single authorized execution. The reader and returned cells belong to
/// the host. Dropping the session cancels any pending, unpublished result.
pub struct InputStream<'a> {
    engine: Engine<'a>,
    query: &'a Query<'static>,
    options: StreamOptions,
    limits: Limits,
    left: u64,
    failed: bool,
}

impl Program {
    /// Validate grants, input binding and execution mode before opening a file
    /// or polling a reader. The plan has no ability to set transport limits.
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
        let decoder = self
            .decoder
            .as_ref()
            .context("stream requires a portable input")?;
        let engine = match backend {
            Backend::Interpreter => self.interpreter_stream(decoder, limits, &options)?,
            Backend::Auto | Backend::Jit => {
                let chosen = self.prepare(backend)?.backend();
                #[cfg(feature = "jit")]
                let kernel = self
                    .checks
                    .kernel()
                    .filter(|k| k.supports_streaming() && options.window_rows.is_none());
                #[cfg(feature = "jit")]
                if let (Backend::Jit, Some(kernel)) = (chosen, kernel) {
                    Engine::Jit(Box::new(crate::jit::Stream::new(
                        kernel,
                        limits,
                        options.max_record_bytes,
                    )?))
                } else {
                    ensure!(
                        backend == Backend::Auto,
                        "JIT streaming requires a supported record aggregate without windows"
                    );
                    self.interpreter_stream(decoder, limits, &options)?
                }
                #[cfg(not(feature = "jit"))]
                {
                    ensure!(chosen == Backend::Interpreter, "LLVM JIT not enabled");
                    self.interpreter_stream(decoder, limits, &options)?
                }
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

    fn interpreter_stream<'a>(
        &'a self,
        d: &'a Decoder,
        limits: &Limits,
        o: &StreamOptions,
    ) -> Result<Engine<'a>> {
        Ok(Engine::Interpreter(Box::new(Interpreter::new(
            &self.query,
            d,
            limits,
            o,
        )?)))
    }

    /// Structural stream support. No grants, input data or runtime limits
    /// are consulted. The CLI reports this separately from whole buffers.
    pub fn supports_streaming(&self, backend: Backend) -> bool {
        let Some(decoder) = self.decoder.as_ref() else {
            return false;
        };
        match backend {
            Backend::Interpreter => Interpreter::supported(&self.query, decoder),
            Backend::Jit => {
                #[cfg(feature = "jit")]
                {
                    self.prepare(backend).is_ok()
                        && self.checks.kernel().is_some_and(|k| k.supports_streaming())
                }
                #[cfg(not(feature = "jit"))]
                {
                    false
                }
            }
            Backend::Auto => {
                self.supports_streaming(Backend::Jit)
                    || self.supports_streaming(Backend::Interpreter)
            }
            Backend::DuckDb | Backend::DuckDbNative => false,
        }
    }
}

impl InputStream<'_> {
    pub fn backend(&self) -> Backend {
        match self.engine {
            Engine::Interpreter(_) => Backend::Interpreter,
            #[cfg(feature = "jit")]
            Engine::Jit(_) => Backend::Jit,
        }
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
    pub fn push_events(
        &mut self,
        bytes: &[u8],
        mut emit: impl FnMut(StreamEvent) -> Result<()>,
    ) -> Result<()> {
        ensure!(!self.failed, "stream is poisoned");
        self.failed = true;
        // Commit only complete windows within the grant, independent of
        // whether the first excess byte shares a read with the last window.
        let allowed = self.left.min(bytes.len() as u64) as usize;
        self.left -= allowed as u64;
        for chunk in bytes[..allowed].chunks(self.options.chunk_bytes) {
            match &mut self.engine {
                Engine::Interpreter(i) => i.push(chunk, &mut |window| {
                    self.query.check_rows(&window.rows, &self.limits)?;
                    emit(StreamEvent::Window(Window {
                        window_id: window.window_id,
                        first: window.first,
                        last: window.last,
                        execution: Execution {
                            rows: window.rows,
                            backend: Backend::Interpreter,
                            cache_hit: None,
                        },
                    }))
                })?,
                #[cfg(feature = "jit")]
                Engine::Jit(j) => j.push(chunk)?,
            }
        }
        ensure!(allowed == bytes.len(), "stream input byte limit exceeded");
        self.failed = false;
        Ok(())
    }

    /// Require a clean boundary and discard the independent EOF event.
    pub fn finish(self, mut emit: impl FnMut(Execution) -> Result<()>) -> Result<()> {
        self.finish_events(|event| match event {
            StreamEvent::Window(window) => emit(window.execution),
            StreamEvent::End(_) => Ok(()),
        })
    }

    /// Require a clean boundary. An incomplete final record is always an error.
    pub fn finish_events(self, mut emit: impl FnMut(StreamEvent) -> Result<()>) -> Result<()> {
        ensure!(!self.failed, "stream is poisoned");
        let end = match self.engine {
            Engine::Interpreter(i) => i.finish(&mut |window| {
                self.query.check_rows(&window.rows, &self.limits)?;
                emit(StreamEvent::Window(Window {
                    window_id: window.window_id,
                    first: window.first,
                    last: window.last,
                    execution: Execution {
                        rows: window.rows,
                        backend: Backend::Interpreter,
                        cache_hit: None,
                    },
                }))
            })?,
            #[cfg(feature = "jit")]
            Engine::Jit(j) => {
                let source_rows = j.source_rows();
                let result = j.finish()?;
                ensure!(result.backend == Backend::Jit, "unexpected backend change");
                self.query.check_rows(&result.rows, &self.limits)?;
                emit(StreamEvent::Window(Window {
                    window_id: 0,
                    first: 0,
                    last: source_rows,
                    execution: result,
                }))?;
                StreamEnd {
                    window_count: 1,
                    source_rows,
                }
            }
        };
        emit(StreamEvent::End(end))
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
