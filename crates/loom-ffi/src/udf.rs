//! DuckDB scalar UDFs accept only Substrait ExtendedExpression protobufs.
//! Only the validated instruction sequence crosses the C ABI.
use std::panic::catch_unwind;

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
