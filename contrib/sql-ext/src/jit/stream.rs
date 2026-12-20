//! Resumable, global record aggregates. The only retained data bytes belong
//! to one unfinished row. The host supplies and counts input chunks.
use super::*;
use variable::{Budget, Progress};

pub(crate) struct Stream<'a> {
    kernel: &'a Kernel,
    limits: Limits,
    out: Vec<i64>,
    budget: Budget,
    rows: usize,
    pending: Vec<u8>,
    need: usize,
    field: usize,
    hit: bool,
    failed: bool,
}

impl Kernel {
    pub(crate) fn supports_streaming(&self) -> bool {
        self.aggregate
            && !self.post
            && self.group_keys == 0
            && matches!(self.layout, Layout::Records(_) | Layout::Variable(_))
    }
}

impl<'a> Stream<'a> {
    pub(crate) fn new(
        kernel: &'a Kernel,
        limits: &Limits,
        max_record_bytes: usize,
    ) -> Result<Self> {
        ensure!(
            kernel.supports_streaming(),
            "streaming JIT requires a global record aggregate"
        );
        ensure!(
            (1..=64 << 20).contains(&max_record_bytes),
            "invalid record byte budget"
        );
        let (min_stride, steps) = match &kernel.layout {
            Layout::Records(f) => (f.stride, f.row_steps),
            Layout::Variable(v) => (v.min_stride, v.row_steps),
            _ => return Err(Unsupported.into()),
        };
        ensure!(
            min_stride <= max_record_bytes,
            "record byte budget exceeded"
        );
        limits.check_output(1, kernel.width, kernel.initial.len() * 8)?;
        // (2^32 - 1) i32s cannot overflow i64 or collide with the NULL
        // sentinel. AVG carries its own ordered binary64 sum.
        let ceiling = u32::MAX as usize;
        Ok(Self {
            kernel,
            limits: *limits,
            out: kernel.initial.clone(),
            budget: Budget {
                rows: ceiling.min(limits.max_steps / steps),
                cap: max_record_bytes,
                text: limits.max_bytes,
            },
            rows: 0,
            pending: Vec::new(),
            need: 0,
            field: 0,
            hit: true,
            failed: false,
        })
    }

    fn process(&mut self, chunk: &[u8]) -> Result<usize> {
        let p = match &self.kernel.layout {
            Layout::Variable(_) => {
                self.kernel
                    .consume(chunk, &mut self.out, self.rows, &mut self.budget)?
            }
            Layout::Records(f) => {
                let rows = chunk.len() / f.stride;
                let used = rows * f.stride;
                ensure!(
                    rows <= self.budget.rows - self.rows,
                    "record row or step budget exceeded"
                );
                let hit = if rows == 0 {
                    true
                } else {
                    engine::invoke(
                        self.kernel,
                        &Source::Bytes(&chunk[..used]),
                        rows,
                        &mut self.out,
                        self.rows,
                    )?
                };
                Progress {
                    used,
                    rows,
                    need: if used == chunk.len() { 0 } else { f.stride },
                    field: 0,
                    hit,
                }
            }
            _ => return Err(Unsupported.into()),
        };
        self.rows += p.rows;
        self.hit &= p.hit;
        self.need = p.need;
        self.field = p.field;
        Ok(p.used)
    }

    pub(crate) fn push(&mut self, mut chunk: &[u8]) -> Result<()> {
        ensure!(!self.failed, "failed JIT stream");
        self.failed = true;
        while !self.pending.is_empty() && !chunk.is_empty() {
            // Do not rescan an unbounded prefix on tiny reads. Wait for
            // the exact end of the next missing field (at most 128 fields).
            let n = chunk.len().min(self.need - self.pending.len());
            self.pending.extend_from_slice(&chunk[..n]);
            chunk = &chunk[n..];
            if self.pending.len() == self.need {
                let mut row = std::mem::take(&mut self.pending);
                let used = self.process(&row)?;
                if used != 0 {
                    ensure!(used == row.len(), "invalid record boundary");
                    row.clear();
                }
                self.pending = row;
            }
        }
        if !chunk.is_empty() {
            let used = self.process(chunk)?;
            self.pending.extend_from_slice(&chunk[used..]);
        }
        self.failed = false;
        Ok(())
    }

    pub(crate) fn source_rows(&self) -> u64 {
        self.rows as u64
    }

    pub(crate) fn finish(self) -> Result<Execution> {
        ensure!(!self.failed, "failed JIT stream");
        if !self.pending.is_empty() {
            if let Layout::Variable(layout) = &self.kernel.layout {
                return Err(layout.truncated(self.rows, self.field));
            }
            bail!("truncated record");
        }
        ensure!(self.rows > 0, "incomplete input row");
        finish(
            self.kernel,
            &self.limits,
            self.out.len() * 8,
            &self.out,
            self.hit,
        )
    }
}

#[doc(hidden)]
pub struct DirectStream<'a> {
    engine: Box<Stream<'a>>,
    query: Query<'a>,
    limits: Limits,
    options: crate::StreamOptions,
    left: u64,
    failed: bool,
}

impl<'a> DirectStream<'a> {
    pub fn new(
        query: Query<'a>,
        kernel: &'a DirectKernel,
        limits: &Limits,
        options: crate::StreamOptions,
    ) -> Result<Self> {
        options.check()?;
        ensure!(
            options.window_rows.is_none() && kernel.inner.supports_streaming(),
            "backend_unavailable: JIT streaming requires a supported record aggregate without windows"
        );
        Ok(Self {
            engine: Box::new(Stream::new(
                &kernel.inner,
                limits,
                options.max_record_bytes,
            )?),
            query,
            limits: *limits,
            left: options.max_input_bytes,
            options,
            failed: false,
        })
    }

    pub fn push_events(
        &mut self,
        bytes: &[u8],
        mut emit: impl FnMut(crate::StreamEvent) -> Result<()>,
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

    pub fn finish_events(
        self,
        mut emit: impl FnMut(crate::StreamEvent) -> Result<()>,
    ) -> Result<()> {
        ensure!(!self.failed, "stream is poisoned");
        let source_rows = self.engine.source_rows();
        let result = self.engine.finish()?;
        self.query.check_rows(&result.rows, &self.limits)?;
        emit(crate::StreamEvent::Window(crate::Window {
            window_id: 0,
            first: 0,
            last: source_rows,
            execution: result,
        }))?;
        emit(crate::StreamEvent::End(crate::StreamEnd {
            window_count: 1,
            source_rows,
        }))
    }

    pub fn read_from_events(
        self,
        mut reader: impl std::io::Read,
        mut emit: impl FnMut(crate::StreamEvent) -> Result<()>,
    ) -> Result<()> {
        let mut stream = self;
        let mut buffer = vec![0; stream.options.chunk_bytes];
        loop {
            let cap = stream.left.max(1).min(buffer.len() as u64) as usize;
            let count = match reader.read(&mut buffer[..cap]) {
                Ok(0) => break,
                Ok(count) => count,
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(error) => return Err(error.into()),
            };
            ensure!(count <= cap, "reader exceeded requested length");
            stream.push_events(&buffer[..count], &mut emit)?;
        }
        stream.finish_events(emit)
    }
}
