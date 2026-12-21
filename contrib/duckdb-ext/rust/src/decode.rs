//! Build a real DecodeScan for the recognized one-byte recurrence.
use crate::decode_program::{LoomDecodeOp, LOOM_DECODE_MAX_OPS};
use crate::LoomSqlResult;
use loom_decode::program::{self, Op};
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

#[cfg(feature = "jit")]
use loom_runtime::{DecodeProgram, HostPolicy, RunLimits};

#[cfg(feature = "jit")]
pub struct LoomDuckdbDecode(DecodeProgram);

/// Bind an immutable input to the common Substrait/L2S1 decode kernel.
/// Returns 0 on success, 3 for a rejected plan or source identity, and 4 on
/// an internal error. The caller owns a successful handle.
///
/// # Safety
/// plan and input must be readable for their stated lengths. out must be
/// writable and disjoint from both inputs.
#[cfg(feature = "jit")]
#[no_mangle]
pub unsafe extern "C" fn loom_duckdb_decode_open(
    plan: *const u8,
    plan_len: usize,
    input: *const u8,
    input_len: usize,
    out: *mut *mut LoomDuckdbDecode,
) -> i32 {
    if out.is_null() {
        return 4;
    }
    out.write(std::ptr::null_mut());
    if plan.is_null()
        || input.is_null()
        || input_len > RunLimits::default().max_input_bytes
        || !(1..=loom_decode::MAX_BYTES).contains(&plan_len)
    {
        return 3;
    }
    catch_unwind(|| {
        let Ok(policy) = HostPolicy::only(&["decode", "arithmetic"]) else {
            return 4;
        };
        // Preserve the host's existing verified DecodeScan row ceiling.
        let limits = RunLimits {
            max_output_cells: program::MAX_ROWS as usize,
            ..RunLimits::default()
        };
        let kernel = DecodeProgram::bind_authorized(
            slice::from_raw_parts(plan, plan_len),
            slice::from_raw_parts(input, input_len),
            &limits,
            &policy,
        );
        match kernel {
            Ok(kernel) => {
                out.write(Box::into_raw(Box::new(LoomDuckdbDecode(kernel))));
                0
            }
            Err(_) => 3,
        }
    })
    .unwrap_or(4)
}

/// Release a handle returned by loom_duckdb_decode_open.
///
/// # Safety
/// handle must be null or a live handle returned exactly once by open.
#[cfg(feature = "jit")]
#[no_mangle]
pub unsafe extern "C" fn loom_duckdb_decode_close(handle: *mut LoomDuckdbDecode) {
    if !handle.is_null() {
        let _ = catch_unwind(|| drop(Box::from_raw(handle)));
    }
}

/// Execute one ordered row window. Status 1 is checked INTEGER overflow;
/// status 2 is an invalid window or native execution error. There is no
/// native retry for either failure.
///
/// # Safety
/// handle must be live and output must be writable for count i32 values.
/// Calls sharing a handle must be externally serialized.
#[cfg(feature = "jit")]
#[no_mangle]
pub unsafe extern "C" fn loom_duckdb_decode_read(
    handle: *const LoomDuckdbDecode,
    row: u64,
    count: usize,
    previous: i32,
    output: *mut i32,
) -> i32 {
    if handle.is_null()
        || output.is_null()
        || !output.is_aligned()
        || !(1..=program::MAX_ROWS as usize).contains(&count)
    {
        return 2;
    }
    catch_unwind(|| {
        match (*handle)
            .0
            .read(row, previous, slice::from_raw_parts_mut(output, count))
        {
            Ok(_) => 0,
            Err(error) if error.code() == "integer_overflow" => 1,
            Err(_) => 2,
        }
    })
    .unwrap_or(2)
}
