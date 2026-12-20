//! DuckDB scalar UDFs accept only Substrait ExtendedExpression protobufs.
//! The checked vector program and host-owned scalar buffers cross the C ABI.
use std::panic::catch_unwind;
#[cfg(feature = "jit")]
use std::panic::AssertUnwindSafe;
#[cfg(feature = "jit")]
use substrait_l2core::ScalarProgram;

mod substrait;

pub const LOOM_UDF_MAX_BYTES: usize = 4096;
pub const LOOM_UDF_MAX_OPS: usize = 16;

#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LoomUdfOp {
    LoomUdfAdd,
    LoomUdfSub,
    LoomUdfMul,
    LoomUdfMin,
    LoomUdfMax,
}

/// Operands are 0 for the input, 1..N for earlier results, -1 for the
/// immediate. At least one operand always depends on the input.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LoomUdfStep {
    pub op: LoomUdfOp,
    pub left: i32,
    pub right: i32,
    pub immediate: i64,
}

enum Operand {
    Slot(i32),
    Literal(i64),
}

fn emit(
    op: LoomUdfOp,
    lhs: Operand,
    rhs: Operand,
    steps: &mut Vec<LoomUdfStep>,
) -> Option<Operand> {
    use Operand::*;
    let (left, right, immediate) = match (lhs, rhs) {
        (Slot(l), Slot(r)) => (l, r, 0),
        (Slot(l), Literal(k)) => (l, -1, k),
        (Literal(k), Slot(r)) => (-1, r, k),
        (Literal(_), Literal(_)) => return None,
    };
    if steps.len() >= LOOM_UDF_MAX_OPS {
        return None;
    }
    steps.push(LoomUdfStep {
        op,
        left,
        right,
        immediate,
    });
    Some(Slot(steps.len() as i32))
}

/// Validate a Substrait ExtendedExpression and write its vector program.
/// Returns the instruction count (zero for identity), or -1 on rejection.
///
/// # Safety
/// Supply len readable bytes and space for LOOM_UDF_MAX_OPS output steps.
/// The output must not overlap the input.
#[no_mangle]
pub unsafe extern "C" fn loom_udf_compile(
    bytes: *const u8,
    len: usize,
    out: *mut LoomUdfStep,
) -> i32 {
    if bytes.is_null() || out.is_null() || len > LOOM_UDF_MAX_BYTES {
        return -1;
    }
    let input = unsafe { std::slice::from_raw_parts(bytes, len) };
    match catch_unwind(|| substrait::compile(input)) {
        Ok(Some(steps)) => {
            unsafe { std::ptr::copy_nonoverlapping(steps.as_ptr(), out, steps.len()) };
            steps.len() as i32
        }
        _ => -1,
    }
}

#[cfg(feature = "jit")]
pub struct LoomUdfJitHandle {
    program: ScalarProgram,
}

/// Validate and normalize an ExtendedExpression for the shared L2S1 scalar JIT.
///
/// # Safety
/// Supply len readable bytes. A non-null returned handle must eventually be
/// passed once to `loom_udf_jit_close`.
#[cfg(feature = "jit")]
#[no_mangle]
pub unsafe extern "C" fn loom_udf_jit_load(bytes: *const u8, len: usize) -> *mut LoomUdfJitHandle {
    if bytes.is_null() || len == 0 || len > LOOM_UDF_MAX_BYTES {
        return std::ptr::null_mut();
    }
    let input = unsafe { std::slice::from_raw_parts(bytes, len) };
    catch_unwind(AssertUnwindSafe(|| {
        let plan = substrait::normalize(input)?;
        let program = ScalarProgram::load(&plan).ok()?;
        Some(Box::into_raw(Box::new(LoomUdfJitHandle { program })))
    }))
    .ok()
    .flatten()
    .unwrap_or(std::ptr::null_mut())
}

/// Execute a contiguous non-null BIGINT run through the shared L2S1 JIT.
/// Returns 0 on success, 1 on checked BIGINT overflow, and 2 on any other error.
///
/// # Safety
/// The handle must be live. For nonzero len, src and dst must be aligned,
/// disjoint, and readable/writable respectively for len i64 elements.
#[cfg(feature = "jit")]
#[no_mangle]
pub unsafe extern "C" fn loom_udf_jit_run(
    handle: *const LoomUdfJitHandle,
    src: *const i64,
    dst: *mut i64,
    len: usize,
) -> i32 {
    if len == 0 {
        return 0;
    }
    if handle.is_null()
        || src.is_null()
        || dst.is_null()
        || len > isize::MAX as usize / std::mem::size_of::<i64>()
        || (src as usize) % std::mem::align_of::<i64>() != 0
        || (dst as usize) % std::mem::align_of::<i64>() != 0
    {
        return 2;
    }
    catch_unwind(AssertUnwindSafe(|| {
        let program = unsafe { &(*handle).program };
        let input = unsafe { std::slice::from_raw_parts(src, len) };
        let output = unsafe { std::slice::from_raw_parts_mut(dst, len) };
        match program.run(input, output) {
            Ok(_) => 0,
            Err(error) if error.code() == "bigint_overflow" => 1,
            Err(_) => 2,
        }
    }))
    .unwrap_or(2)
}

/// Release a scalar JIT handle. NULL is a no-op.
///
/// # Safety
/// A non-null handle must be a live token returned by `loom_udf_jit_load` and
/// must not be used after this call.
#[cfg(feature = "jit")]
#[no_mangle]
pub unsafe extern "C" fn loom_udf_jit_close(handle: *mut LoomUdfJitHandle) {
    if handle.is_null() {
        return;
    }
    let _ = catch_unwind(AssertUnwindSafe(|| {
        drop(unsafe { Box::from_raw(handle) });
    }));
}
