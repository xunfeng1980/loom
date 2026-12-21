//! DuckDB holds a pinned canonical projection and its host grants, never JIT pointers.
use loom_runtime::{HostPolicy, RunLimits, TensorOp, TensorProgram};
use std::panic::{catch_unwind, AssertUnwindSafe};

pub struct LoomTensor {
    program: TensorProgram,
    op: TensorOp,
    policy: HostPolicy,
}

/// # Safety
/// name points to len readable bytes. Close a non-null result once, after all calls.
#[no_mangle]
pub unsafe extern "C" fn loom_tensor_open(
    name: *const u8,
    len: usize,
    scalar: bool,
) -> *mut LoomTensor {
    if name.is_null() || !(1..=32).contains(&len) {
        return std::ptr::null_mut();
    }
    catch_unwind(|| {
        let name = unsafe { std::slice::from_raw_parts(name, len) };
        let op = TensorOp::ALL
            .into_iter()
            .find(|op| op.name().as_bytes() == name && op.scalar() == scalar)?;
        let policy = HostPolicy::only(&["arithmetic"])
            .ok()?
            .with_functions(&[&op.signature()])
            .ok()?;
        let program = TensorProgram::load_authorized(&TensorProgram::encode(op), &policy).ok()?;
        Some(Box::into_raw(Box::new(LoomTensor {
            program,
            op,
            policy,
        })))
    })
    .ok()
    .flatten()
    .unwrap_or(std::ptr::null_mut())
}

/// # Safety
/// h is a live immutable handle. a,b are aligned readable arrays of na,nb
/// doubles. out is disjoint, aligned and initialized for cap doubles.
#[no_mangle]
pub unsafe extern "C" fn loom_tensor_run(
    h: *const LoomTensor,
    a: *const f64,
    na: usize,
    b: *const f64,
    nb: usize,
    out: *mut f64,
    cap: usize,
) -> i32 {
    // SAFETY: the caller supplies double buffers as specified above.
    unsafe {
        run(h, (a, na), (b, nb), (out, cap), |h, x, y, z| {
            h.program
                .run_authorized(x, y, z, &RunLimits::default(), &h.policy)
        })
    }
}

/// # Safety
/// Same as loom_tensor_run with aligned FP32 buffers. The BF16 variant
/// rounds both FP32 operands in the kernel, retaining FP32 accumulation.
#[no_mangle]
pub unsafe extern "C" fn loom_tensor_run_f32(
    h: *const LoomTensor,
    a: *const f32,
    na: usize,
    b: *const f32,
    nb: usize,
    out: *mut f32,
    cap: usize,
) -> i32 {
    // SAFETY: the caller supplies float buffers as specified above.
    unsafe {
        run(h, (a, na), (b, nb), (out, cap), |h, x, y, z| {
            h.program
                .run_f32_authorized(x, y, z, &RunLimits::default(), &h.policy)
        })
    }
}

// Called only by the typed entry points, with their buffer contracts.
unsafe fn run<T>(
    h: *const LoomTensor,
    (a, na): (*const T, usize),
    (b, nb): (*const T, usize),
    (out, cap): (*mut T, usize),
    invoke: impl FnOnce(&LoomTensor, &[T], &[T], &mut [T]) -> loom_runtime::Result<bool>,
) -> i32 {
    if h.is_null()
        || a.is_null()
        || b.is_null()
        || out.is_null()
        || !a.is_aligned()
        || !b.is_aligned()
        || !out.is_aligned()
    {
        return -1;
    }
    catch_unwind(AssertUnwindSafe(|| {
        let h = unsafe { &*h };
        if h.op.uses_f32() != (size_of::<T>() == 4) {
            return -1;
        }
        let Some((_, n, _)) = h.op.shape(na, nb) else {
            return -1;
        };
        if n > cap {
            return -1;
        }
        // Shape validation caps all three lengths before constructing slices.
        let (x, y, z) = unsafe {
            (
                std::slice::from_raw_parts(a, na),
                std::slice::from_raw_parts(b, nb),
                std::slice::from_raw_parts_mut(out, n),
            )
        };
        match invoke(h, x, y, z) {
            Ok(_) => n as i32,
            Err(err) if err.code() == "tensor_execution" => -2,
            Err(_) => -3,
        }
    }))
    .unwrap_or(-3)
}

/// # Safety
/// h must be null or a uniquely owned live result of loom_tensor_open.
#[no_mangle]
pub unsafe extern "C" fn loom_tensor_close(h: *mut LoomTensor) {
    if !h.is_null() {
        unsafe { drop(Box::from_raw(h)) };
    }
}
