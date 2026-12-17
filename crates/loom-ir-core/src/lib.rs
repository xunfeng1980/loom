//! `loom-ir-core` — independent Loom decode IR.
//!
//! This crate owns the L2Core program model, Substrait physical extensions, content-hash
//! identity, structural/full verifier, sidecar overlay contract, sidecar
//! routing decision, and host-neutral runtime ABI. It has **zero** Arrow
//! dependencies and **zero** container/packaging dependencies.

#![forbid(unsafe_code)]

pub mod error;
pub mod execution;
pub mod fixed_width;
pub mod full_verifier;
pub mod l2_core;
pub mod sidecar;
pub mod sidecar_routing;
pub mod substrait;

pub mod indexed;
