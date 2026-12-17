//! The slice reader drives the same state machine with a known length and
//! EOF already set. Only the current field may need a copy across pushes.
use super::*;

#[derive(Clone, Copy)]
pub(super) enum Span {
    Skip,
    Exact(usize),
    Terminated(u8),
}

#[derive(Default)]
pub(super) struct Fragment {
    pub(super) pending: Option<Span>,
    bytes: Vec<u8>,
}

impl Fragment {
    pub(super) fn clear(&mut self) {
        self.pending = None;
        self.bytes.clear();
    }

    // Search only newly supplied bytes. An unfinished field has not advanced
    // the logical position, so its saved bytes count against the same budget.
    pub(super) fn take<'a, 'b: 'a>(
        &'a mut self,
        span: Span,
        data: &mut &'b [u8],
        budget: usize,
        eof: bool,
    ) -> Result<Option<&'a [u8]>, String> {
        let remaining = budget - self.bytes.len();
        let (n, complete) = match span {
            Span::Skip => (0, true),
            Span::Exact(size) => {
                if size > budget {
                    return Err("record byte budget exceeded".into());
                }
                let need = size - self.bytes.len();
                (need.min(data.len()), need <= data.len())
            }
            Span::Terminated(end) => {
                let available = &data[..remaining.min(data.len())];
                match available.iter().position(|&b| b == end) {
                    Some(i) => (i + 1, true),
                    None if available.len() == remaining => {
                        return Err("record byte budget exceeded".into());
                    }
                    None => (available.len(), false),
                }
            }
        };
        if eof && !complete {
            return Err(match span {
                Span::Terminated(_) => "unterminated record field",
                _ => "truncated record",
            }
            .into());
        }
        let (chunk, rest) = data.split_at(n);
        *data = rest;
        if complete && self.bytes.is_empty() {
            return Ok(Some(chunk));
        }
        let len = self.bytes.len() + n;
        if len > self.bytes.capacity() {
            let target = len.max(self.bytes.capacity() * 2).min(budget);
            self.bytes
                .try_reserve_exact(target - self.bytes.len())
                .map_err(|_| "record fragment allocation failed")?;
        }
        self.bytes.extend_from_slice(chunk);
        self.pending = Some(span);
        Ok(complete.then_some(self.bytes.as_slice()))
    }
}

impl Input {
    /// A stream has no total size. A sized group is a complete substream,
    /// so its children can still use local length and size-to-end.
    pub fn supports_streaming(&self) -> bool {
        let needs_length = |expr: &Prepared| expr.operations().any(|op| op == RecordOp::Length);
        if let Repetition::Count(expr) | Repetition::Until(expr) = &self.checked.repeat {
            if needs_length(expr) {
                return false;
            }
        }
        for mut fields in [&self.checked.prefix[..], &self.checked.row[..]] {
            while let Some((f, rest)) = fields.split_first() {
                if f.size_eos
                    || [&f.when, &f.size, &f.valid, &f.value]
                        .into_iter()
                        .flatten()
                        .any(needs_length)
                {
                    return false;
                }
                fields = if f.size.is_some() {
                    &rest[f.children..]
                } else {
                    rest
                };
            }
        }
        true
    }

    /// Limit the header and each row independently. Text, including repeated
    /// header values and hex expansion, is charged across the entire stream.
    /// The host must meter total input, rows and steps and discard output on error.
    pub fn stream(
        &self,
        max_record_bytes: usize,
        max_text_bytes: usize,
    ) -> Result<RecordStream<'_>, String> {
        if !(1..=MAX_BYTES).contains(&max_record_bytes) {
            return Err("invalid record byte budget".into());
        }
        if !self.supports_streaming() {
            return Err("record stream requires total input length".into());
        }
        // The size is unreachable outside complete sized groups by preflight.
        Ok(RecordStream::new(
            &self.checked,
            0,
            usize::MAX,
            max_record_bytes,
            max_text_bytes,
        ))
    }
}

enum Phase {
    Header,
    BetweenRows,
    Row,
    Done,
    Failed,
}

/// Incremental reader borrowing an already checked record input. Drops all
/// references to the caller's chunk before returning from each push.
pub struct RecordStream<'a> {
    layout: &'a Checked,
    reader: Reader,
    fragment: Fragment,
    phase: Phase,
    max_rows: usize,
    max_record_bytes: usize,
    row_start: usize,
    prefix_values: usize,
    prefix_text: usize,
    rows: Option<usize>,
}

impl<'a> RecordStream<'a> {
    pub(super) fn new(
        layout: &'a Checked,
        size: usize,
        max_rows: usize,
        max_record_bytes: usize,
        max_text_bytes: usize,
    ) -> Self {
        Self {
            layout,
            reader: Reader {
                size,
                pos: 0,
                byte: 0,
                bits_left: 0,
                little: false,
                progressed: false,
                index: 0,
                slots: Vec::with_capacity(layout.prefix.len() + layout.row.len()),
                values: Vec::with_capacity(layout.columns.len()),
                text_left: max_text_bytes,
            },
            fragment: Fragment::default(),
            phase: Phase::Header,
            max_rows,
            max_record_bytes,
            row_start: 0,
            prefix_values: 0,
            prefix_text: max_text_bytes,
            rows: None,
        }
    }

    /// Emit complete rows immediately. Any decode or callback error is terminal.
    pub fn push(
        &mut self,
        bytes: &[u8],
        mut emit: impl FnMut(&[Value]) -> Result<(), String>,
    ) -> Result<(), String> {
        self.drive(bytes, false, &mut emit)
            .inspect_err(|_| self.phase = Phase::Failed)
    }

    /// Require a complete header, row boundary and satisfied repetition rule.
    pub fn finish(
        mut self,
        mut emit: impl FnMut(&[Value]) -> Result<(), String>,
    ) -> Result<(), String> {
        self.drive(&[], true, &mut emit)
    }

    pub(super) fn drive(
        &mut self,
        mut data: &[u8],
        eof: bool,
        emit: &mut impl FnMut(&[Value]) -> Result<(), String>,
    ) -> Result<(), String> {
        let reader = &mut self.reader;
        let layout = self.layout;
        loop {
            match self.phase {
                Phase::Failed => return Err("record stream is poisoned".into()),
                Phase::Done => {
                    return if data.is_empty() {
                        Ok(())
                    } else {
                        Err("trailing bytes after last record".into())
                    }
                }
                Phase::Header => {
                    let fields = &layout.prefix[reader.slots.len()..];
                    if !reader.fields(
                        fields,
                        &mut data,
                        &mut self.fragment,
                        self.max_record_bytes - reader.pos,
                        eof,
                    )? {
                        return Ok(());
                    }
                    self.prefix_values = reader.values.len();
                    self.prefix_text -= reader.text_left;
                    self.rows = match &layout.repeat {
                        Repetition::Once => Some(1),
                        Repetition::Count(count) => Some(
                            usize::try_from(reader.expr(count, None)?)
                                .map_err(|_| "invalid record count")?,
                        ),
                        _ => None,
                    };
                    if self.rows.is_some_and(|n| n > self.max_rows) {
                        return Err("record row budget exceeded".into());
                    }
                    self.phase = Phase::BetweenRows;
                }
                Phase::BetweenRows => {
                    if self.rows == Some(reader.index) {
                        self.phase = Phase::Done;
                        continue;
                    }
                    if let Repetition::Eos { aligned } = layout.repeat {
                        if data.is_empty() && (reader.bits_left == 0 || aligned) {
                            if eof && reader.index == 0 {
                                return Err("incomplete input row".into());
                            }
                            return Ok(());
                        }
                    }
                    if reader.index >= self.max_rows {
                        return Err("record row budget exceeded".into());
                    }
                    if reader.index != 0 {
                        reader.charge(self.prefix_text)?;
                    }
                    reader.progressed = false;
                    self.row_start = reader.pos;
                    self.phase = Phase::Row;
                }
                Phase::Row => {
                    let fields = &layout.row[reader.slots.len() - layout.prefix.len()..];
                    let remaining = self.max_record_bytes - (reader.pos - self.row_start);
                    if !reader.fields(fields, &mut data, &mut self.fragment, remaining, eof)? {
                        return Ok(());
                    }
                    if !reader.progressed {
                        return Err("record row made no progress".into());
                    }
                    // KSC increments the counter before testing repeat-until.
                    reader.index += 1;
                    let done = match &layout.repeat {
                        Repetition::Until(expr) => reader.expr(expr, None)? != 0,
                        _ => false,
                    };
                    // Do not allow a caught callback panic to replay a row.
                    self.phase = Phase::Failed;
                    emit(&reader.values)?;
                    reader.slots.truncate(layout.prefix.len());
                    reader.values.truncate(self.prefix_values);
                    self.phase = if done {
                        Phase::Done
                    } else {
                        Phase::BetweenRows
                    };
                }
            }
        }
    }
}
