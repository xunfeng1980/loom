//! SQL and Kaitai producers for L2S1. Public hosts execute the emitted
//! plans through `substrait-l2core`.
#![forbid(unsafe_code)]

#[cfg(feature = "frontend")]
mod decode;
pub mod distribution;
#[cfg(feature = "frontend")]
mod expr;
#[cfg(feature = "frontend")]
mod frontend;

pub const MAX_INPUT: usize = loom_substrait_scan::program::MAX_ROWS as usize + 3;
pub const MAX_SQL: usize = 16 * 1024;
