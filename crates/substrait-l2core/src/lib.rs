#![forbid(unsafe_code)]

pub mod builder;
mod error;
#[path = "program.rs"]
mod runtime;

pub use error::{Error, Result, Stage};
pub use loom_ir_core::execution::StaticBounds;
pub use loom_sql::{
    distribution::{
        fallibility::{ErrorPolicy, Fallibility, Output, Risk},
        Capability, Requirements,
    },
    Cell,
};
pub use loom_substrait_scan::{program, record};
pub use runtime::{
    BoundProgram, HostCatalog, PhysicalInput, Program, RunLimits, Schema, MAX_PLAN_BYTES,
};
pub use substrait_prost as proto;
