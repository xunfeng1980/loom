//! Only bounded and verified row programs reach the native code generator.
use loom_substrait_scan::program::{self, Op};
use std::panic::catch_unwind;

pub const LOOM_DECODE_MAX_OPS: usize = 16;
const _: () = assert!(LOOM_DECODE_MAX_OPS == program::MAX_OPS);

#[repr(C)]
#[derive(Copy, Clone)]
pub enum LoomDecodeOp {
    LoomDecodeEnd,
    LoomReadI8,
    LoomReadU8,
    LoomReadI16LE,
    LoomReadI32LE,
    LoomPrevious,
    LoomAddI32,
    LoomSubI32,
    LoomXorI32,
}

#[repr(C)]
pub struct LoomDecodeProgram {
    rows: u64,
    size: u64,
    digest: [u8; 32],
    first: [LoomDecodeOp; LOOM_DECODE_MAX_OPS],
    next: [LoomDecodeOp; LOOM_DECODE_MAX_OPS],
}

fn lower(ops: Vec<Op>) -> [LoomDecodeOp; LOOM_DECODE_MAX_OPS] {
    use LoomDecodeOp::*;
    let mut result = [LoomDecodeEnd; LOOM_DECODE_MAX_OPS];
    for (i, op) in ops.into_iter().enumerate() {
        result[i] = match op {
            Op::Invalid => unreachable!("verified opcode"),
            Op::ReadI8 => LoomReadI8,
            Op::ReadU8 => LoomReadU8,
            Op::ReadI16Le => LoomReadI16LE,
            Op::ReadI32Le => LoomReadI32LE,
            Op::Previous => LoomPrevious,
            Op::Add => LoomAddI32,
            Op::Sub => LoomSubI32,
            Op::Xor => LoomXorI32,
        };
    }
    result
}

/// Verify a Substrait integer stream, returning zero on success.
/// # Safety
/// Provide len readable bytes and one disjoint writable output.
#[no_mangle]
pub unsafe extern "C" fn loom_decode_verify(
    bytes: *const u8,
    len: usize,
    out: *mut LoomDecodeProgram,
) -> i32 {
    if bytes.is_null() || out.is_null() || len > loom_substrait_scan::MAX_BYTES {
        return 1;
    }
    catch_unwind(|| {
        let Ok(p) = program::verify(std::slice::from_raw_parts(bytes, len)) else {
            return 3;
        };
        out.write(LoomDecodeProgram {
            rows: p.rows,
            size: p.size,
            digest: *p.hash.as_bytes(),
            first: lower(p.first),
            next: lower(p.next),
        });
        0
    })
    .unwrap_or(4)
}

/// Check the pinned compressed bytes before JIT compilation.
/// # Safety
/// Supply a verified program and len bytes readable for this call.
#[no_mangle]
pub unsafe extern "C" fn loom_decode_matches(
    p: *const LoomDecodeProgram,
    bytes: *const u8,
    len: usize,
) -> bool {
    if p.is_null() || bytes.is_null() || (*p).size != len as u64 {
        return false;
    }
    catch_unwind(|| *blake3::hash(std::slice::from_raw_parts(bytes, len)).as_bytes() == (*p).digest)
        .unwrap_or(false)
}
