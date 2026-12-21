//! DuckDB extension ABI. The static library also includes the shared loom-ffi ABI.

mod audit;
mod decode;
mod jit;
mod sql;

use std::ffi::c_char;

pub const LOOM_SQL_MAX_BYTES: usize = 16 * 1024;

#[derive(Default)]
#[repr(C)]
pub struct LoomSqlResult {
    pub bytes: *mut u8,
    pub len: usize,
    pub text: *mut c_char,
}
pub mod decode_program;
pub mod ffi;
pub mod http;
pub mod indexed_scan;
pub mod plan;
pub mod scan;
#[cfg(feature = "jit")]
mod tensor;
pub mod udf;
