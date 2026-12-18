//! Development-only oracle for the retired L2Core implementation.
//!
//! This independent crate preserves the old program model, Kernel codec,
//! verifier, interpreter, copy JIT, and formal comparison assets. Production
//! crates do not depend on it.

#![forbid(unsafe_code)]

pub mod fixed_width;
pub mod full_verifier;
pub mod indexed;
pub mod interp;
pub mod jit;
pub mod l2_core;
pub mod sidecar;
pub mod substrait;

pub use interp::{arrow_builder_output, kloom_harness, l2core_interp, native_lowering};
