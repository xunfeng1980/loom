//! Rust runtime and C ABI for Loom.
//! DuckDB links the static library without the optional Rust JIT backend.

use std::alloc::System;

#[global_allocator]
static GLOBAL: System = System;

// --- C ABI surface ---
pub mod decode_program;
pub mod ffi;
pub mod http;
pub mod indexed_scan;
pub mod l2s1;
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
pub use loom_parquet_ingress;
pub use parquet;
pub use serde;
