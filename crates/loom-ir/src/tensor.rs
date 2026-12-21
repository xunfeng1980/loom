//! Closed set of required floating-point list tensor functions.
//! Dimensions are checked before either pointer can reach generated code.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TensorOp {
    MatVec,
    MatVecF32,
    MatVecBf16,
    Rms,
    SwiGlu,
    Rope,
    Attention,
    Delta,
    Conv,
}

impl TensorOp {
    pub const ALL: [Self; 9] = [
        Self::MatVec,
        Self::MatVecF32,
        Self::MatVecBf16,
        Self::Rms,
        Self::SwiGlu,
        Self::Rope,
        Self::Attention,
        Self::Delta,
        Self::Conv,
    ];
    pub const URN: &'static str = "extension:loom:functions_tensor_v1";
    pub fn name(self) -> &'static str {
        match self {
            Self::MatVec => "loom_matvec",
            Self::MatVecF32 => "loom_matvec_f32",
            Self::MatVecBf16 => "loom_matvec_bf16",
            Self::Rms => "loom_rms",
            Self::SwiGlu => "loom_swiglu",
            Self::Rope => "loom_rope",
            Self::Attention => "loom_attention",
            Self::Delta => "loom_delta",
            Self::Conv => "loom_conv",
        }
    }
    pub fn signature(self) -> String {
        format!("{}:list_list", self.name())
    }
    /// Both low-precision operators exchange FP32 lists. BF16 rounds
    /// both operands in registers and accumulates into FP32.
    pub fn uses_f32(self) -> bool {
        matches!(self, Self::MatVecF32 | Self::MatVecBf16)
    }
    pub fn scalar(self) -> bool {
        matches!(self, Self::Conv)
    }

    /// Returns (LLVM loop trip count, output elements, bounded work units).
    pub fn shape(self, a: usize, b: usize) -> Option<(usize, usize, usize)> {
        match self {
            Self::MatVec | Self::MatVecF32 | Self::MatVecBf16
                if (1..=4096).contains(&b) && a > 0 && a <= 32 * b && a.is_multiple_of(b) =>
            {
                let cost = if self == Self::MatVecBf16 { 16 } else { 4 };
                Some((b, a / b, cost * a))
            }
            Self::Rms | Self::SwiGlu if a == b && (1..=4096).contains(&a) => Some((a, a, 16 * a)),
            Self::Rope if a == 256 && b == 257 => Some((256, 256, 16384)),
            Self::Conv if a == 4 && (1..=4).contains(&b) => Some((b, 1, 32)),
            Self::Attention
                if a == 512 && (512..=64 * 512).contains(&b) && b.is_multiple_of(512) =>
            {
                Some((b / 512, 256, 16 * b))
            }
            Self::Delta if a == 644 && (257..=64 * 257).contains(&b) && b.is_multiple_of(257) => {
                Some((b / 257, 385, 16 * b + 16384))
            }
            _ => None,
        }
    }
}
