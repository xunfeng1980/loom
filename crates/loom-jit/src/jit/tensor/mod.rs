//! Closed LLVM templates, never accepting LLVM text, function pointers or
//! memory addresses from a plan. Each plan selects exactly one input/output element width.
use super::{engine, Source};
use anyhow::{ensure, Result};
use loom_ir::tensor::TensorOp;

pub struct TensorKernel {
    op: TensorOp,
    ir: String,
}
extern "C" fn exp(x: f64) -> f64 {
    x.exp()
}
extern "C" fn log1p(x: f64) -> f64 {
    x.ln_1p()
}
extern "C" fn sin(x: f64) -> f64 {
    x.sin()
}
extern "C" fn cos(x: f64) -> f64 {
    x.cos()
}

impl TensorKernel {
    pub fn lower(op: TensorOp) -> Self {
        let matrix;
        let body = match op {
            TensorOp::MatVecF32 | TensorOp::MatVecBf16 => {
                let product = if op == TensorOp::MatVecBf16 {
                    let round = include_str!("bf16.ll");
                    format!(
                        "{}{}  %prod = fmul <4 x float> %bf_x, %bf_y",
                        round.replace("TAG", "x"),
                        round.replace("TAG", "y")
                    )
                } else {
                    "%prod = fmul <4 x float> %x, %y".to_string()
                };
                matrix = include_str!("matvec_f32.ll").replace("; MATVEC_PRODUCT", &product);
                &matrix
            }
            TensorOp::MatVec => include_str!("matvec.ll"),
            TensorOp::Rms => include_str!("rms.ll"),
            TensorOp::SwiGlu => include_str!("swiglu.ll"),
            TensorOp::Conv => include_str!("conv.ll"),
            TensorOp::Attention => include_str!("attention.ll"),
            TensorOp::Delta => include_str!("delta.ll"),
            TensorOp::Rope => include_str!("rope.ll"),
        };
        Self {
            op,
            ir: format!("{}{}\nret i32 0\n}}\n", include_str!("common.ll"), body),
        }
    }
    pub fn run_f32(&self, a: &[f32], b: &[f32], out: &mut [f32]) -> Result<bool> {
        ensure!(self.op.uses_f32(), "expected FP32 list ABI");
        self.execute(a, b, out)
    }

    pub fn run(&self, a: &[f64], b: &[f64], out: &mut [f64]) -> Result<bool> {
        ensure!(!self.op.uses_f32(), "expected FP64 list ABI");
        self.execute(a, b, out)
    }

    // Only the two typed entry points can select the corresponding module.
    fn execute<T: Copy + Default + Into<f64>>(
        &self,
        a: &[T],
        b: &[T],
        out: &mut [T],
    ) -> Result<bool> {
        let Some((n, len, _)) = self.op.shape(a.len(), b.len()) else {
            anyhow::bail!("invalid tensor shape")
        };
        ensure!(len == out.len(), "invalid tensor output");
        ensure!(
            a.iter().all(|v| (*v).into().abs() <= 1e12)
                && b.iter().all(|v| (*v).into().abs() <= 1e12),
            "non-finite or out-of-domain tensor input"
        );
        // Bound exp(A_log) and require chronological, non-increasing log
        // decay, so no history factor can overflow even for hostile inputs.
        if self.op == TensorOp::Delta {
            ensure!(a[643].into().abs() <= 80.0, "invalid log rate");
            let mut previous = 0.0;
            for frame in b.chunks_exact(257) {
                ensure!(frame[256].into() <= previous, "invalid decay history");
                previous = frame[256].into();
            }
        }
        if self.op == TensorOp::Rope {
            ensure!(
                (0.0..64.0).contains(&b[256].into()) && b[256].into().fract() == 0.0,
                "invalid position"
            );
        }
        // Only trusted libm wrappers are exposed. ORC process lookup stays off.
        let rows = len as u64;
        let args = [
            a.as_ptr().cast(),
            b.as_ptr().cast(),
            exp as *const (),
            log1p as *const (),
            sin as *const (),
            cos as *const (),
            std::ptr::from_ref(&rows).cast(),
        ];
        let mut staged = vec![T::default(); len];
        // SAFETY: shape fixes every loop bound and result length for this
        // immutable module. The descriptor and slices live through this call,
        // output cannot alias either input, and no pointer escapes.
        let (status, hit) = unsafe {
            engine::call(
                &self.ir,
                &Source::Tensor(&args),
                n,
                staged.as_mut_ptr().cast(),
            )?
        };
        ensure!(
            status == 0 && staged.iter().all(|x| (*x).into().is_finite()),
            "non-finite tensor result"
        );
        out.copy_from_slice(&staged);
        Ok(hit)
    }
}
