//! `loom-ir` — independent Loom decode IR.
//!
//! This crate owns Indexed Substrait physical reads, content-hash identity,
//! the sidecar overlay contract, and host-neutral runtime ABI types. It has
//! **zero** Arrow dependencies and **zero** container/packaging dependencies.

#![forbid(unsafe_code)]

pub mod error;
pub mod execution;
pub mod indexed;
pub mod sidecar;
pub mod substrait;
pub mod tensor;
