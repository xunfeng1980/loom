//! DuckDB scalar UDFs accept ExtendedExpression files or checked SQL expressions.
//! The adapter normalizes both to an L2S1 Plan for the
//! shared scalar JIT; host-owned scalar buffers cross the C ABI.
#[cfg(feature = "jit")]
use loom_runtime::{HostPolicy, ScalarProgram};
#[cfg(feature = "jit")]
use std::panic::{catch_unwind, AssertUnwindSafe};

#[cfg_attr(not(feature = "jit"), allow(dead_code))]
mod substrait;

pub const LOOM_UDF_MAX_BYTES: usize = 4096;
pub const LOOM_UDF_MAX_ARGS: usize = 16;
#[cfg_attr(not(feature = "jit"), allow(dead_code))]
const LOOM_UDF_MAX_OPS: usize = 16;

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
    unsafe { load(bytes, len, &["arithmetic", "compare"], substrait::normalize) }
}

/// Compile a private, bounded DuckDB expression for CREATE FUNCTION USING LOOM.
/// float_bits is 0 for BIGINT, 32 for FLOAT or 64 for DOUBLE.
///
/// # Safety
/// Supply len readable bytes. Release a successful result exactly once with
/// loom_udf_jit_close after all calls have finished.
#[cfg(feature = "jit")]
#[no_mangle]
pub unsafe extern "C" fn loom_udf_sql_load(
    bytes: *const u8,
    len: usize,
    arity: usize,
    float_bits: u8,
) -> *mut LoomUdfJitHandle {
    unsafe {
        load(bytes, len, &["arithmetic", "compare", "boolean"], |input| {
            substrait::from_duckdb(input, arity, float_bits)
        })
    }
}

#[cfg(feature = "jit")]
unsafe fn load(
    bytes: *const u8,
    len: usize,
    grants: &[&str],
    normalize: impl FnOnce(&[u8]) -> Option<Vec<u8>>,
) -> *mut LoomUdfJitHandle {
    if bytes.is_null() || len == 0 || len > LOOM_UDF_MAX_BYTES {
        return std::ptr::null_mut();
    }
    let input = unsafe { std::slice::from_raw_parts(bytes, len) };
    catch_unwind(AssertUnwindSafe(|| {
        let plan = normalize(input)?;
        let policy = HostPolicy::only(grants).ok()?;
        let program = ScalarProgram::load_authorized(&plan, &policy).ok()?;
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
    unsafe { loom_udf_sql_run(handle, src, len, dst, len) }
}

/// Run packed numeric words in declaration order. Returns 1 for integer
/// overflow, 3 for a non-finite value, 2 for other failures, 0 on success.
///
/// # Safety
/// The live handle owns the validated layout. src and dst must be aligned,
/// non-overlapping and valid for input_words readable and len writable i64s.
/// FLOAT uses zero-extended IEEE bits and DOUBLE uses all 64 bits.
#[cfg(feature = "jit")]
#[no_mangle]
pub unsafe extern "C" fn loom_udf_sql_run(
    handle: *const LoomUdfJitHandle,
    src: *const i64,
    input_words: usize,
    dst: *mut i64,
    len: usize,
) -> i32 {
    if len == 0 && input_words == 0 {
        return 0;
    }
    if handle.is_null()
        || src.is_null()
        || dst.is_null()
        || input_words > isize::MAX as usize / std::mem::size_of::<i64>()
        || len > isize::MAX as usize / std::mem::size_of::<i64>()
        || !src.is_aligned()
        || !dst.is_aligned()
    {
        return 2;
    }
    catch_unwind(AssertUnwindSafe(|| {
        let program = unsafe { &(*handle).program };
        if len.checked_mul(program.arity()) != Some(input_words) {
            return 2;
        }
        let input = unsafe { std::slice::from_raw_parts(src, input_words) };
        let output = unsafe { std::slice::from_raw_parts_mut(dst, len) };
        match program.run(input, output) {
            Ok(_) => 0,
            Err(error) if error.code() == "bigint_overflow" => 1,
            Err(error) if error.code() == "non_finite" => 3,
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
