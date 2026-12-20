//! Prefix-free EOS records. All cursor advances and loads are guarded in the
//! generated loop. A short buffer suspends at the *start* of its last row,
//! before committing that row's SQL state, step count or text charge.
use super::*;
use loom_substrait_scan::record::{
    record_field::Kind, record_input::Repeat, record_term::Kind as Term, Input, RecordTerm,
};
use std::{mem::offset_of, ptr};

pub(super) struct Cursor {
    pub min_stride: usize,
    pub row_steps: usize,
    pub max_bytes: usize,
    names: Vec<String>,
}

// Status 1 and +/- (2 + index) have the same meaning as in fixed records.
// A verified row has at most 128 fields.
const BAD_SIZE: i32 = 256;
const TEXT_LIMIT: i32 = 512;
const ROW_LIMIT: i32 = 768;
const RECORD_LIMIT: i32 = 1024;

pub(super) fn scan(input: &Input, e: &mut Emitter) -> Result<(Layout, Vec<Slot>)> {
    let layout = input.layout();
    if !layout.prefix.is_empty() || layout.repeat() != Repeat::Eos {
        return Err(Unsupported.into());
    }
    let mut fields = Vec::new();
    let mut slots = vec![None; layout.row.len()];
    let mut min_stride = 0;
    let mut pos = "%cursor".to_owned();
    let mut text = "%text".to_owned();
    let over = e.test("uge", "%i", "%rowlimit");
    record::guard(e, &over, ROW_LIMIT);
    for (i, f) in layout.row.iter().enumerate() {
        if f.when.is_some() || f.size_eos {
            return Err(Unsupported.into());
        }
        let index = i32::try_from(i)?;
        if f.kind() == Kind::Group && f.size.is_none() {
            // Inline group markers occupy a slot but consume no bytes.
            continue;
        }
        if let Some(field) = input.integer_field(i) {
            min_stride += field.width;
            let next = advance(e, &pos, &field.width.to_string(), index);
            let value = record::integer(e, &field, &pos, index + 2);
            pos = next;
            slots[i] = Some(value.clone());
            if !f.hidden {
                let ty = if field.wide {
                    SlotType::RequiredBigInt
                } else {
                    SlotType::Integer
                };
                fields.push(Slot {
                    value,
                    ty,
                    required: true,
                });
            }
            continue;
        }
        // Even an unreferenced field must satisfy *all* its decoder checks.
        // No encoding, trimming, magic or predicate may be silently elided.
        if f.kind() != Kind::Bytes
            || !f.contents.is_empty()
            || f.valid.is_some()
            || f.terminator.is_some()
            || f.pad_right.is_some()
        {
            return Err(Unsupported.into());
        }
        let [RecordTerm { kind: Some(term) }] =
            f.size.as_ref().ok_or(Unsupported)?.terms.as_slice()
        else {
            return Err(Unsupported.into());
        };
        let len = match term {
            Term::Integer(n) if *n >= 0 => n.to_string(),
            Term::Field(n) => slots
                .get(*n as usize)
                .and_then(Clone::clone)
                .ok_or(Unsupported)?,
            _ => return Err(Unsupported.into()),
        };
        let negative = e.test("slt", &len, "0");
        record::guard(e, &negative, BAD_SIZE + index);
        pos = advance(e, &pos, &len, index);
        if !f.hidden {
            // Bytes is exposed as lower-case hex by the checked reader. The
            // guarded span is <= 64 MiB, so doubling its size cannot wrap.
            let charge = e.temp(format!("mul i64 {len}, 2"));
            let over = e.test("ugt", &charge, &text);
            record::guard(e, &over, TEXT_LIMIT + index);
            text = e.temp(format!("sub i64 {text}, {charge}"));
            // Keep the SQL column position, but disallow reading the slot.
            fields.push(Slot {
                value: String::new(),
                ty: SlotType::SkippedBytes,
                required: false,
            });
        }
    }
    // Every successful iteration advances at least one integer read.
    if min_stride == 0 {
        return Err(Unsupported.into());
    }
    e.body.push_str(&format!(
        "  %cursor_next = add i64 {pos}, 0\n  %text_next = add i64 {text}, 0\n"
    ));
    let cursor = Cursor {
        min_stride,
        row_steps: input.step_cost().1,
        max_bytes: input.max_bytes(),
        names: layout.row.iter().map(|f| f.name.clone()).collect(),
    };
    Ok((Layout::Variable(cursor), fields))
}

fn advance(e: &mut Emitter, pos: &str, len: &str, index: i32) -> String {
    // Invariants: cursor <= pos <= n, pos - cursor <= cap. Check by
    // subtraction before forming the end or any address derived from it.
    let used = e.temp(format!("sub i64 {pos}, %cursor"));
    let left = e.temp(format!("sub i64 %cap, {used}"));
    let over = e.test("ugt", len, &left);
    record::guard(e, &over, RECORD_LIMIT + index);
    let needed = e.temp(format!("add i64 {used}, {len}"));
    let avail = e.temp(format!("sub i64 %n, {pos}"));
    let short = e.test("ugt", len, &avail);
    e.body.push_str(&format!(
        "  br i1 {short}, label %short{index}, label %read{index}\n\
         short{index}:\n  store i64 {needed}, ptr %p_need, align 8\n\
           store i64 {index}, ptr %p_field, align 8\n  br label %stop\n\
         read{index}:\n"
    ));
    e.temp(format!("add i64 {pos}, {len}"))
}

// The third argument of a variable loop points to this call-local frame.
// No native pointer is placed in the module or retained by the cache.
#[repr(C, align(8))]
struct Frame {
    out: *mut i64,
    rowlimit: u64,
    cap: u64,
    text: u64,
    used: u64,
    rows: u64,
    need: u64,
    field: u64,
}

pub(super) fn loop_ir(start: &str, phis: &str, body: &str, end: &str) -> String {
    format!(
        r#"{intrinsics}define i32 @loom_sql_loop(ptr %data, i64 %n, ptr %frame) {{
entry:
  %out = load ptr, ptr %frame, align 1
  %p_limit = getelementptr i8, ptr %frame, i64 {limit}
  %p_cap = getelementptr i8, ptr %frame, i64 {cap}
  %p_text = getelementptr i8, ptr %frame, i64 {text}
  %p_used = getelementptr i8, ptr %frame, i64 {used}
  %p_rows = getelementptr i8, ptr %frame, i64 {rows}
  %p_need = getelementptr i8, ptr %frame, i64 {need}
  %p_field = getelementptr i8, ptr %frame, i64 {field}
  %rowlimit = load i64, ptr %p_limit, align 8
  %cap = load i64, ptr %p_cap, align 8
  %text_start = load i64, ptr %p_text, align 8
{start}  br label %loop
loop:
  %i = phi i64 [ 0, %entry ], [ %next, %latch ]
  %cursor = phi i64 [ 0, %entry ], [ %cursor_next, %latch ]
  %text = phi i64 [ %text_start, %entry ], [ %text_next, %latch ]
{phis}  %done = icmp eq i64 %cursor, %n
  br i1 %done, label %stop, label %decode
decode:
{body}  br label %latch
latch:
  %next = add i64 %i, 1
  br label %loop
stop:
  store i64 %cursor, ptr %p_used, align 8
  store i64 %i, ptr %p_rows, align 8
  store i64 %text, ptr %p_text, align 8
{end}  ret i32 0
overflow:
  ret i32 1
}}
"#,
        intrinsics = record::INTRINSICS,
        limit = offset_of!(Frame, rowlimit),
        cap = offset_of!(Frame, cap),
        text = offset_of!(Frame, text),
        used = offset_of!(Frame, used),
        rows = offset_of!(Frame, rows),
        need = offset_of!(Frame, need),
        field = offset_of!(Frame, field),
    )
}

pub(super) struct Progress {
    pub used: usize,
    pub rows: usize,
    pub need: usize,
    pub field: usize,
    pub hit: bool,
}

pub(super) struct Budget {
    pub rows: usize,
    pub cap: usize,
    pub text: usize,
}

impl Cursor {
    pub fn truncated(&self, row: usize, index: usize) -> anyhow::Error {
        anyhow::anyhow!("record {row} field {}: truncated record", self.names[index])
    }
}

impl Kernel {
    pub(super) fn consume(
        &self,
        data: &[u8],
        out: &mut [i64],
        offset: usize,
        budget: &mut Budget,
    ) -> Result<Progress> {
        let Layout::Variable(layout) = &self.layout else {
            bail!("expected a cursor kernel")
        };
        let rows = budget.rows.saturating_sub(offset);
        let words = if self.aggregate {
            self.initial.len()
        } else {
            // A successful row consumes at least min_stride. An incomplete
            // or invalid first row still needs a slot for diagnostics.
            rows.min(data.len() / layout.min_stride)
                .checked_mul(self.width + 1)
                .context("output size overflow")?
                .max(1)
        };
        ensure!(
            out.len() >= words && budget.cap <= layout.max_bytes,
            "invalid cursor buffers"
        );
        let mut frame = Frame {
            out: out.as_mut_ptr(),
            rowlimit: rows as u64,
            cap: budget.cap as u64,
            text: budget.text as u64,
            used: 0,
            rows: 0,
            need: 0,
            field: 0,
        };
        // SAFETY: a verified variable loop uses the byte length as %n. Each
        // read is dominated by a remaining-byte check. All output stores fit
        // the proven bound above, and the stack frame lives through the call.
        let (code, hit) = unsafe {
            engine::call(
                &self.ir,
                &Source::Bytes(data),
                data.len(),
                ptr::from_mut(&mut frame).cast(),
            )?
        };
        if code == 1 {
            bail!("JIT INTEGER overflow");
        }
        if code == ROW_LIMIT {
            bail!("record row or step budget exceeded");
        }
        if code != 0 {
            let row = offset + usize::try_from(out[0])?;
            let (base, reason) = match code {
                ..0 => (2, "unsigned value exceeds i64"),
                2..BAD_SIZE => (2, "record validation failed"),
                BAD_SIZE..TEXT_LIMIT => (BAD_SIZE, "invalid field size"),
                TEXT_LIMIT..ROW_LIMIT => (TEXT_LIMIT, "record text budget exceeded"),
                RECORD_LIMIT.. => (RECORD_LIMIT, "record byte budget exceeded"),
                _ => bail!("invalid JIT status"),
            };
            let index = (code.abs() - base) as usize;
            let name = layout.names.get(index).context("invalid JIT status")?;
            bail!("record {row} field {name}: {reason}");
        }
        budget.text = frame.text as usize;
        Ok(Progress {
            used: frame.used as usize,
            rows: frame.rows as usize,
            need: frame.need as usize,
            field: frame.field as usize,
            hit,
        })
    }
}
