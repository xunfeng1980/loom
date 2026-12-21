//! Closed LLVM templates, never accepting LLVM text, function pointers or
//! memory addresses from a plan. All offsets are in native FP64 elements.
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
        let body = match op {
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
    pub fn run(&self, a: &[f64], b: &[f64], out: &mut [f64]) -> Result<bool> {
        let Some((n, len, _)) = self.op.shape(a.len(), b.len()) else {
            anyhow::bail!("invalid tensor shape")
        };
        ensure!(len == out.len(), "invalid tensor output");
        ensure!(
            a.iter().all(|v| v.abs() <= 1e12) && b.iter().all(|v| v.abs() <= 1e12),
            "non-finite or out-of-domain tensor input"
        );
        // Bound exp(A_log) and require chronological, non-increasing log
        // decay, so no history factor can overflow even for hostile inputs.
        if self.op == TensorOp::Delta {
            ensure!(a[643].abs() <= 80.0, "invalid log rate");
            let mut previous = 0.0;
            for frame in b.chunks_exact(257) {
                ensure!(frame[256] <= previous, "invalid decay history");
                previous = frame[256];
            }
        }
        if self.op == TensorOp::Rope {
            ensure!(
                (0.0..64.0).contains(&b[256]) && b[256].fract() == 0.0,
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
        let mut staged = vec![0.0; len];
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
            status == 0 && staged.iter().all(|x: &f64| x.is_finite()),
            "non-finite tensor result"
        );
        out.copy_from_slice(&staged);
        Ok(hit)
    }
}
