//! Checked DecodeScan lowering shared by whole-input and row-window execution.
use super::*;
use std::{mem::offset_of, ptr};

pub(super) struct Layout {
    pub head: usize,
    pub stride: usize,
    pub phis: String,
}

struct Row {
    value: String,
    width: usize,
    block: String,
}

fn row(e: &mut Emitter, name: &str, ops: &[Op]) -> Result<Row> {
    let mut block = format!("decode_{name}");
    e.body.push_str(&format!("{block}:\n"));
    let mut stack = Vec::new();
    let mut width = 0;
    for (index, op) in ops.iter().enumerate() {
        let value = match op {
            Op::ReadI8 | Op::ReadU8 | Op::ReadI16Le | Op::ReadI32Le => {
                let bytes = match op {
                    Op::ReadI16Le => 2,
                    Op::ReadI32Le => 4,
                    _ => 1,
                };
                let offset = if width == 0 {
                    "%cursor".to_owned()
                } else {
                    e.temp(format!("add i64 %cursor, {width}"))
                };
                let address = e.temp(format!("getelementptr i8, ptr %data, i64 {offset}"));
                let ty = format!("i{}", bytes * 8);
                let raw = e.temp(format!("load {ty}, ptr {address}, align 1"));
                let extend = if *op == Op::ReadU8 { "zext" } else { "sext" };
                width += bytes;
                e.temp(format!("{extend} {ty} {raw} to i64"))
            }
            Op::Previous => "%prev".to_owned(),
            Op::Add | Op::Sub | Op::Xor => {
                let rhs = stack.pop().context("missing right operand")?;
                let lhs = stack.pop().context("missing left operand")?;
                if *op == Op::Xor {
                    e.temp(format!("xor i64 {lhs}, {rhs}"))
                } else {
                    let operation = if *op == Op::Add { "add" } else { "sub" };
                    let wide = e.temp(format!("{operation} i64 {lhs}, {rhs}"));
                    let narrow = e.temp(format!("trunc i64 {wide} to i32"));
                    let roundtrip = e.temp(format!("sext i32 {narrow} to i64"));
                    let bad = e.test("ne", &wide, &roundtrip);
                    let next = format!("decode_{name}_{index}");
                    e.body.push_str(&format!(
                        "  br i1 {bad}, label %overflow, label %{next}\n{next}:\n"
                    ));
                    block = next;
                    wide
                }
            }
            Op::Invalid => bail!("invalid decoder operation"),
        };
        stack.push(value);
    }
    let [value] = stack.as_slice() else {
        bail!("invalid decoder stack")
    };
    ensure!(width != 0, "decoder row consumes no input");
    e.body.push_str("  br label %decode_done\n");
    Ok(Row {
        value: value.clone(),
        width,
        block,
    })
}

pub(super) fn scan(
    first_ops: &[Op],
    next_ops: &[Op],
    e: &mut Emitter,
    window_first: Option<&str>,
) -> Result<(Layout, Slot)> {
    if cfg!(target_endian = "big") {
        return Err(Unsupported.into());
    }
    let row_zero = e.test("eq", "%i", "0");
    let first = window_first.map_or(row_zero.clone(), |window| {
        e.temp(format!("and i1 {window}, {row_zero}"))
    });
    e.body.push_str(&format!(
        "  br i1 {first}, label %decode_first, label %decode_next\n"
    ));
    let first = row(e, "first", first_ops)?;
    let next = row(e, "next", next_ops)?;
    e.body.push_str(&format!(
        "decode_done:\n  %decode_value = phi i64 [ {}, %{} ], [ {}, %{} ]\n  %cursor_step = phi i64 [ {}, %{} ], [ {}, %{} ]\n  %cursor_next = add i64 %cursor, %cursor_step\n",
        first.value,
        first.block,
        next.value,
        next.block,
        first.width,
        first.block,
        next.width,
        next.block,
    ));
    let layout = Layout {
        head: first.width,
        stride: next.width,
        phis: "  %prev = phi i64 [ 0, %entry ], [ %decode_value, %latch ]\n  %cursor = phi i64 [ 0, %entry ], [ %cursor_next, %latch ]\n"
            .into(),
    };
    Ok((layout, Slot::int("%decode_value".into())))
}

#[repr(C, align(8))]
struct Window {
    previous: i64,
    first: i64,
    output: *mut i32,
}

/// An immutable, digest-bound DecodeScan and its common native row kernel.
pub struct DecodeKernel {
    program: program::Program,
    head: usize,
    stride: usize,
    input: Vec<u8>,
    ir: String,
}

impl DecodeKernel {
    pub fn lower(plan: &[u8], input: &[u8]) -> Result<Self> {
        let checked = loom_substrait_scan::validate_plan(plan, 0).map_err(anyhow::Error::msg)?;
        checked.authorize_buffer(true).map_err(anyhow::Error::msg)?;
        let program = program::verify(plan).map_err(anyhow::Error::msg)?;
        ensure!(
            input.len() as u64 == program.size && blake3::hash(input) == program.hash,
            "DecodeScan input digest mismatch"
        );
        let mut e = Emitter::default();
        let mut start = format!(
            "  %p_previous = getelementptr i8, ptr %out, i64 {previous}\n  %window_previous = load i64, ptr %p_previous, align 8\n  %p_first = getelementptr i8, ptr %out, i64 {first}\n  %first_word = load i64, ptr %p_first, align 8\n  %window_first = icmp ne i64 %first_word, 0\n  %p_values = getelementptr i8, ptr %out, i64 {output}\n  %values = load ptr, ptr %p_values, align 8\n",
            previous = offset_of!(Window, previous),
            first = offset_of!(Window, first),
            output = offset_of!(Window, output),
        );
        let (layout, field) = scan(&program.first, &program.next, &mut e, Some("%window_first"))?;
        start.push_str("  %decode_initial = add i64 %window_previous, 0\n");
        let phis = layout.phis.replace(
            "[ 0, %entry ], [ %decode_value, %latch ]",
            "[ %decode_initial, %entry ], [ %decode_value, %latch ]",
        );
        ensure!(phis != layout.phis, "failed to bind window previous");
        let value = e.temp(format!("trunc i64 {} to i32", field.value));
        let address = e.temp("getelementptr i32, ptr %values, i64 %i".to_string());
        e.body
            .push_str(&format!("  store i32 {value}, ptr {address}, align 4\n"));
        Ok(Self {
            program,
            head: layout.head,
            stride: layout.stride,
            input: input.to_vec(),
            ir: loop_ir("", &start, &phis, &e.body, ""),
        })
    }

    pub fn rows(&self) -> u64 {
        self.program.rows
    }

    pub fn read(&self, row: u64, previous: i32, output: &mut [i32]) -> Result<bool> {
        let count = output.len() as u64;
        ensure!(
            count != 0 && row < self.program.rows && count <= self.program.rows - row,
            "invalid stream window"
        );
        let offset = if row == 0 {
            0
        } else {
            self.head + (row as usize - 1) * self.stride
        };
        let mut window = Window {
            previous: i64::from(previous),
            first: i64::from(row == 0),
            output: output.as_mut_ptr(),
        };
        // SAFETY: lower() proves the exact whole-input extents. The selected
        // window starts at a verified row boundary, every store fits output,
        // and the call-local frame remains alive until native code returns.
        let (code, hit) = unsafe {
            engine::call(
                &self.ir,
                &Source::Bytes(&self.input[offset..]),
                output.len(),
                ptr::from_mut(&mut window).cast(),
            )?
        };
        match code {
            0 => Ok(hit),
            1 => bail!("JIT INTEGER overflow"),
            _ => bail!("invalid JIT status"),
        }
    }
}
