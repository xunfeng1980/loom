//! Resumable global record aggregates. Retain at most one unfinished
//! header/row and, for visible header strings, a bounded prefix copy.
use super::*;
use variable::{Budget, Progress};

pub(crate) struct Stream<'a> {
    kernel: &'a Kernel,
    limits: Limits,
    out: Vec<i64>,
    budget: Budget,
    rows: usize,
    steps: usize,
    row_steps: usize,
    resume: variable::Resume,
    pending: Vec<u8>,
    peak_pending: usize,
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
            && match &self.layout {
                Layout::Records(_) | Layout::TypedRecords(_) => true,
                Layout::Variable(layout) => layout.streamable,
                _ => false,
            }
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
        let (min_stride, steps, header_steps) = match &kernel.layout {
            Layout::Records(f) => (f.stride, f.row_steps, 0),
            Layout::TypedRecords(f) => (f.stride, f.row_steps, 0),
            Layout::Variable(v) => (v.min_stride, v.decode_row_steps, v.header_steps),
            _ => return Err(Unsupported.into()),
        };
        ensure!(steps != 0, "invalid record step cost");
        ensure!(header_steps <= limits.max_steps, "step budget exceeded");
        ensure!(
            min_stride != 0 && min_stride <= max_record_bytes,
            "record byte budget exceeded"
        );
        let scratch = kernel
            .initial
            .len()
            .checked_mul(8)
            .context("materialization size overflow")?;
        limits.check_output(1, kernel.width, scratch)?;
        // (2^32 - 1) i32s cannot overflow i64 or collide with the NULL
        // sentinel. AVG carries its own ordered binary64 sum.
        let ceiling = u32::MAX as usize;
        let budget_rows = match &kernel.layout {
            Layout::Records(_) | Layout::TypedRecords(_) => ceiling.min(limits.max_steps / steps),
            Layout::Variable(_) => limits.max_steps,
            _ => unreachable!(),
        };
        Ok(Self {
            kernel,
            limits: *limits,
            out: kernel.initial.clone(),
            budget: Budget {
                rows: budget_rows,
                cap: max_record_bytes,
                text: limits.max_bytes,
            },
            rows: 0,
            steps: header_steps,
            row_steps: steps,
            resume: variable::Resume::default(),
            pending: Vec::new(),
            peak_pending: 0,
            need: 0,
            field: 0,
            hit: true,
            failed: false,
        })
    }

    fn process(&mut self, chunk: &[u8]) -> Result<usize> {
        let p = match &self.kernel.layout {
            Layout::Variable(_) => {
                ensure!(
                    self.resume.repeat() != Some(self.rows),
                    "trailing bytes after last record"
                );
                self.kernel.consume(
                    chunk,
                    &mut self.out,
                    self.rows,
                    &mut self.budget,
                    &mut self.resume,
                )?
            }
            Layout::Records(_) | Layout::TypedRecords(_) => {
                let stride = match &self.kernel.layout {
                    Layout::Records(f) => f.stride,
                    Layout::TypedRecords(f) => f.stride,
                    _ => unreachable!(),
                };
                let rows = chunk.len() / stride;
                let used = rows
                    .checked_mul(stride)
                    .context("record input size overflow")?;
                let remaining = self
                    .budget
                    .rows
                    .checked_sub(self.rows)
                    .context("record row budget underflow")?;
                ensure!(rows <= remaining, "record row or step budget exceeded");
                if let Layout::TypedRecords(layout) = &self.kernel.layout {
                    self.budget.text = rows
                        .checked_mul(layout.text_bytes)
                        .and_then(|cost| self.budget.text.checked_sub(cost))
                        .context("record text budget exceeded")?;
                }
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
                    need: if used == chunk.len() { 0 } else { stride },
                    field: 0,
                    repeat: None,
                    hit,
                }
            }
            _ => return Err(Unsupported.into()),
        };
        let total_rows = self
            .rows
            .checked_add(p.rows)
            .context("stream row count overflow")?;
        if let Some(repeat) = p.repeat {
            ensure!(repeat <= u32::MAX as usize, "record row budget exceeded");
            ensure!(
                total_rows < repeat || (total_rows == repeat && p.used == chunk.len()),
                "trailing bytes after last record"
            );
            if total_rows == repeat {
                self.resume.header.clear();
            }
        }
        let steps = p
            .rows
            .checked_mul(self.row_steps)
            .context("stream step count overflow")?;
        self.steps = self
            .steps
            .checked_add(steps)
            .context("stream step count overflow")?;
        self.rows = total_rows;
        ensure!(self.steps <= self.limits.max_steps, "step budget exceeded");
        self.hit &= p.hit;
        self.need = p.need;
        self.field = p.field;
        Ok(p.used)
    }

    fn retain(&mut self, bytes: &[u8]) -> Result<()> {
        let len = self
            .pending
            .len()
            .checked_add(bytes.len())
            .context("retained record size overflow")?;
        ensure!(len <= self.budget.cap, "record byte budget exceeded");
        if len > self.pending.capacity() {
            let target = len.max(self.pending.capacity() * 2).min(self.budget.cap);
            self.pending
                .try_reserve_exact(target - self.pending.len())?;
        }
        self.pending.extend_from_slice(bytes);
        self.peak_pending = self.peak_pending.max(self.retained_bytes());
        Ok(())
    }

    pub(crate) fn push(&mut self, mut chunk: &[u8]) -> Result<()> {
        ensure!(!self.failed, "failed JIT stream");
        self.failed = true;
        while !self.pending.is_empty() && !chunk.is_empty() {
            // Do not rescan an unbounded prefix on tiny reads. Wait for
            // the exact end of the next missing field (at most 128 fields).
            let missing = self
                .need
                .checked_sub(self.pending.len())
                .context("invalid record boundary")?;
            let n = chunk.len().min(missing);
            self.retain(&chunk[..n])?;
            chunk = &chunk[n..];
            if self.pending.len() == self.need {
                let mut row = std::mem::take(&mut self.pending);
                let used = self.process(&row)?;
                if used != 0 {
                    ensure!(
                        used == row.len(),
                        "invalid record boundary: consumed {used} of {} buffered bytes, next need {}",
                        row.len(),
                        self.need
                    );
                    row.clear();
                } else {
                    // A retried decode must either consume the buffered row or
                    // advance the absolute end of the next missing field.
                    ensure!(self.need > row.len(), "record decoder made no progress");
                }
                self.pending = row;
            }
        }
        while !chunk.is_empty() {
            let initialized = self.resume.initialized();
            let used = self.process(chunk)?;
            chunk = &chunk[used..];
            // A complete prefix (possibly zero-width) is committed in a
            // separate native call. Feed its unconsumed tail as row data.
            if !initialized
                && self.resume.initialized()
                && self.rows == 0
                && matches!(&self.kernel.layout, Layout::Variable(v) if v.prefix)
            {
                self.peak_pending = self.peak_pending.max(self.retained_bytes());
                continue;
            }
            self.retain(chunk)?;
            break;
        }
        self.failed = false;
        Ok(())
    }

    pub(crate) fn source_rows(&self) -> u64 {
        self.rows as u64
    }

    pub(crate) fn retained_bytes(&self) -> usize {
        self.pending.len() + self.resume.header.len()
    }

    pub(crate) fn peak_retained_bytes(&self) -> usize {
        self.peak_pending
    }

    pub(crate) fn finish(self) -> Result<Execution> {
        ensure!(!self.failed, "failed JIT stream");
        if self.need != 0 || !self.pending.is_empty() {
            if let Layout::Variable(layout) = &self.kernel.layout {
                return Err(layout.truncated(self.rows, self.field));
            }
            bail!("truncated record");
        }
        ensure!(
            self.rows > 0 || self.resume.repeat() == Some(0),
            "incomplete input row"
        );
        let scratch = self
            .out
            .len()
            .checked_mul(8)
            .context("materialization size overflow")?;
        finish_with_rows(
            self.kernel,
            &self.limits,
            scratch,
            &self.out,
            self.hit,
            None,
        )
    }
}

#[doc(hidden)]
pub struct DirectStream<'a> {
    engine: Box<Stream<'a>>,
    query: Query<'a>,
    limits: Limits,
    options: crate::StreamOptions,
    input_bytes: u64,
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
            input_bytes: 0,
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
        let count = u64::try_from(bytes.len()).context("stream input length overflow")?;
        let total = self
            .input_bytes
            .checked_add(count)
            .context("stream input byte count overflow")?;
        ensure!(count <= self.left, "stream input byte limit exceeded");
        self.input_bytes = total;
        self.left = self
            .left
            .checked_sub(count)
            .context("stream input byte count underflow")?;
        let _ = &mut emit;
        for chunk in bytes.chunks(self.options.chunk_bytes) {
            self.engine.push(chunk)?;
        }
        self.failed = false;
        Ok(())
    }

    pub fn retained_bytes(&self) -> usize {
        self.engine.retained_bytes()
    }

    pub fn peak_retained_bytes(&self) -> usize {
        self.engine.peak_retained_bytes()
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
