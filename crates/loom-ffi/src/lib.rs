//! Rust runtime and C ABI for Loom.
//! The CLI and sensor worker use the interpreter directly. DuckDB links the
//! static library without the optional Rust MLIR/LLVM backend.

use std::alloc::System;

#[global_allocator]
static GLOBAL: System = System;

// --- Internal modules ---
pub mod interp;
#[cfg(feature = "jit")]
pub mod jit;

// --- Re-export interp modules at crate root ---
pub use interp::alp_params;
pub use interp::arrow_buffer_lowering;
pub use interp::arrow_builder_output;
pub use interp::arrow_semantic;
pub use interp::arrow_semantic_codec;
pub use interp::arrow_semantic_verifier;
pub use interp::artifact_types;
pub use interp::decode_dialect;
pub use interp::fsst_params;
pub use interp::l1_model;
pub use interp::l2_kernel_registry;
pub use interp::native_arrow_semantic;
pub use interp::production_native_lowering;
pub use interp::runtime_abi;
pub use interp::verify_layout_types;

// --- Re-export jit modules at crate root (jit feature only) ---
#[cfg(feature = "jit")]
pub use jit::backend;
#[cfg(feature = "jit")]
pub use jit::decode_dialect_manifest;
#[cfg(feature = "jit")]
pub use jit::pipeline;
#[cfg(feature = "jit")]
pub use jit::report;
#[cfg(feature = "jit")]
pub use jit::toolchain;

// --- C ABI surface ---
pub mod decode_program;
pub mod ffi;
pub mod http;
pub mod indexed_scan;
pub mod plan;
pub mod scan;
pub mod udf;

// --- Re-export loom-ir-core modules ---
pub use loom_ir_core::error;
pub use loom_ir_core::sidecar;
pub use loom_ir_core::substrait;

// --- Re-export key dependencies ---
pub use arrow;
pub use arrow_array;
pub use arrow_buffer;
pub use arrow_data;
pub use arrow_ipc;
pub use arrow_schema;
pub use fnv;
pub use loom_parquet_ingress;
pub use parquet;
pub use ron;
pub use serde;
