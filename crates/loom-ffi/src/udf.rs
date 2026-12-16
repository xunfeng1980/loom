//! A signed, checked BIGINT scalar profile. Decode once and lower only the
//! allowlisted expression tree. DuckDB executes one vector kernel per instruction.
use loom_ir_core::{
    full_verifier::verify_l2_core,
    l2_core::{Capability, L2CoreStmt, L2DataType, ScalarExpr, ScalarType, ScalarValue},
    l2core_codec::{decode_l2core_program_with_depth_limit, encode_l2core_program},
};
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

fn lower(expr: &ScalarExpr, input: &str, steps: &mut Vec<LoomUdfStep>) -> Option<Operand> {
    use LoomUdfOp::*;
    use Operand::*;
    use ScalarExpr::*;
    let (op, lhs, rhs) = match expr {
        Var(name) if name == input => return Some(Slot(0)),
        Const(ScalarValue::Int64(n)) => return Some(Literal(*n)),
        Add(a, b) => (LoomUdfAdd, a, b),
        Sub(a, b) => (LoomUdfSub, a, b),
        Mul(a, b) => (LoomUdfMul, a, b),
        Min(a, b) => (LoomUdfMin, a, b),
        Max(a, b) => (LoomUdfMax, a, b),
        _ => return None,
    };
    let left = lower(lhs, input, steps)?;
    let right = lower(rhs, input, steps)?;
    emit(op, left, right, steps)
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

fn compile(bytes: &[u8]) -> Option<Vec<LoomUdfStep>> {
    use ScalarExpr::{Bitcast, Const, Var};
    use ScalarValue::UInt64;
    if bytes.len() > LOOM_UDF_MAX_BYTES {
        return None;
    }
    if !bytes.starts_with(b"L2IR") {
        return substrait::compile(bytes);
    }
    let p = decode_l2core_program_with_depth_limit(bytes, LOOM_UDF_MAX_OPS + 2).ok()?;
    if p.artifact_version != 1
        || p.required_features != ["loom.udf.i64.v1"]
        || !p.optional_features.is_empty()
        || encode_l2core_program(&p) != bytes
        || p.resource_budget.max_rows != 1
        || p.resource_budget.max_input_bytes_read < 8
        || p.resource_budget.max_builder_events != 1
    {
        return None;
    }
    let [Capability::InputSlice(arg), Capability::OutputBuilder(out)] = &p.capabilities[..] else {
        return None;
    };
    let [L2CoreStmt::ReadInput {
        capability,
        offset: Const(UInt64(0)),
        width: Const(UInt64(8)),
        bind,
    }, L2CoreStmt::LetScalar {
        name,
        expr: Bitcast {
            target: ScalarType::Int64,
            value: raw,
        },
    }, L2CoreStmt::AppendValue { builder, value }] = &p.body[..]
    else {
        return None;
    };
    if arg.id != *capability
        || arg.offset != 0
        || arg.length != 8
        || !matches!(raw.as_ref(), Var(id) if id == bind)
        || bind == name
        || out.id != *builder
        || out.arrow_type != L2DataType::Int64
        || out.nullable
        || out.max_events != 1
        || !verify_l2_core(&p).is_ok()
    {
        return None;
    }
    let mut steps = Vec::new();
    if !matches!(lower(value, name, &mut steps)?, Operand::Slot(_)) {
        return None;
    }
    Some(steps)
}

/// Validate a scalar L2IR or Substrait ExtendedExpression and write its vector program.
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
    match catch_unwind(|| compile(input)) {
        Ok(Some(steps)) => {
            unsafe { std::ptr::copy_nonoverlapping(steps.as_ptr(), out, steps.len()) };
            steps.len() as i32
        }
        _ => -1,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use loom_ir_core::l2_core::L2CoreProgram;

    const DOUBLE: &[u8] = include_bytes!("../../../assets/udf/double.l2ir");

    fn fixture() -> L2CoreProgram {
        ron::from_str(include_str!("../../../assets/udf/double.ron")).unwrap()
    }

    #[test]
    fn compile_reproducible_artifacts() {
        assert_eq!(encode_l2core_program(&fixture()), DOUBLE);
        let steps = compile(DOUBLE).unwrap();
        assert_eq!(steps.len(), 1);
        assert!(matches!(steps[0].op, LoomUdfOp::LoomUdfMul));
        assert_eq!(
            (steps[0].left, steps[0].right, steps[0].immediate),
            (0, -1, 2)
        );
        let clip = include_bytes!("../../../assets/udf/clip.l2ir");
        let program = ron::from_str(include_str!("../../../assets/udf/clip.ron")).unwrap();
        assert_eq!(&encode_l2core_program(&program), clip);
        let steps = compile(clip).unwrap();
        assert_eq!(steps.len(), 4);
        assert_eq!(steps[3].left, 3);
    }

    #[test]
    fn reject_malformed_wire_data() {
        for n in 0..DOUBLE.len() {
            assert!(compile(&DOUBLE[..n]).is_none());
        }
        let mut bytes = DOUBLE.to_vec();
        bytes.push(0);
        assert!(compile(&bytes).is_none());
        bytes[8..12].copy_from_slice(&u32::MAX.to_le_bytes());
        assert!(compile(&bytes).is_none());
        assert!(compile(&[0; LOOM_UDF_MAX_BYTES + 1]).is_none());
    }

    #[test]
    fn require_both_profile_and_full_verification() {
        let mut p = fixture();
        p.resource_budget.max_steps = 2;
        assert!(compile(&encode_l2core_program(&p)).is_none());
        let mut p = fixture();
        p.required_features.clear();
        assert!(compile(&encode_l2core_program(&p)).is_none());
        let mut p = fixture();
        p.resource_budget.max_input_bytes_read = 7;
        assert!(compile(&encode_l2core_program(&p)).is_none());
        let mut p = fixture();
        if let Capability::InputSlice(arg) = &mut p.capabilities[0] {
            arg.offset = 1;
        }
        assert!(compile(&encode_l2core_program(&p)).is_none());
        let mut p = fixture();
        if let L2CoreStmt::AppendValue {
            value: ScalarExpr::Mul(_, rhs),
            ..
        } = &mut p.body[2]
        {
            **rhs = ScalarExpr::Const(ScalarValue::UInt64(2));
        }
        assert!(compile(&encode_l2core_program(&p)).is_none());
    }

    #[test]
    fn bound_depth_and_instruction_count_independently() {
        use ScalarExpr::{Add, Var};
        let mut p = fixture();
        p.resource_budget.max_constraint_count = 1024;
        let mut expr = Var("x".into());
        for n in 1..=LOOM_UDF_MAX_OPS + 1 {
            expr = Add(Box::new(expr), Box::new(Var("x".into())));
            p.body[2] = L2CoreStmt::AppendValue {
                builder: "out".into(),
                value: expr.clone(),
            };
            assert_eq!(
                compile(&encode_l2core_program(&p)).is_some(),
                n <= LOOM_UDF_MAX_OPS
            );
        }
        let deep = encode_l2core_program(&p);
        assert!(decode_l2core_program_with_depth_limit(&deep, LOOM_UDF_MAX_OPS + 2).is_err());
        let mut tree = Var("x".into());
        for _ in 0..5 {
            tree = Add(Box::new(tree.clone()), Box::new(tree));
        }
        p.body[2] = L2CoreStmt::AppendValue {
            builder: "out".into(),
            value: tree,
        };
        let wide = encode_l2core_program(&p);
        assert!(decode_l2core_program_with_depth_limit(&wide, LOOM_UDF_MAX_OPS + 2).is_ok());
        assert!(compile(&wide).is_none());
    }
}
