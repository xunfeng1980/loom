//! Build a real DecodeScan for the recognized one-byte recurrence.
use crate::LoomSqlResult;
use loom_ffi::decode_program::{LoomDecodeOp, LOOM_DECODE_MAX_OPS};
use loom_substrait_scan::program::{self, Op};
use std::{panic::catch_unwind, slice};

// One four-byte seed followed by one byte per row.
pub const LOOM_SQL_DECODE_MAX_INPUT: usize = 4 * 1024 * 1024 + 3;
const _: () = assert!(LOOM_SQL_DECODE_MAX_INPUT as u64 == program::MAX_ROWS + 3);

/// Return a verified Substrait plan. The caller frees its bytes with loom_free_bytes.
///
/// # Safety
/// input and ops must describe readable arrays of the stated lengths, with
/// valid enum values. out must be writable and disjoint from both inputs.
#[no_mangle]
pub unsafe extern "C" fn loom_duckdb_decode_plan(
    input: *const u8,
    len: usize,
    ops: *const LoomDecodeOp,
    count: usize,
    out: *mut LoomSqlResult,
) -> i32 {
    if out.is_null() {
        return 1;
    }
    out.write(LoomSqlResult::default());
    if input.is_null()
        || ops.is_null()
        || !(4..=LOOM_SQL_DECODE_MAX_INPUT).contains(&len)
        || !(1..=LOOM_DECODE_MAX_OPS).contains(&count)
    {
        return 1;
    }
    catch_unwind(|| {
        use LoomDecodeOp::*;
        let mut next = Vec::with_capacity(count);
        for op in slice::from_raw_parts(ops, count) {
            next.push(match op {
                LoomReadI8 => Op::ReadI8,
                LoomReadU8 => Op::ReadU8,
                LoomPrevious => Op::Previous,
                LoomAddI32 => Op::Add,
                LoomSubI32 => Op::Sub,
                LoomXorI32 => Op::Xor,
                _ => return 3,
            });
        }
        let Ok(bytes) = program::encode(slice::from_raw_parts(input, len), &[Op::ReadI32Le], &next)
        else {
            return 3;
        };
        (*out).len = bytes.len();
        (*out).bytes = Box::into_raw(bytes.into_boxed_slice()).cast();
        0
    })
    .unwrap_or(4)
}
