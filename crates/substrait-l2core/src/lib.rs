#![forbid(unsafe_code)]

pub mod builder;
mod error;
#[path = "program.rs"]
mod runtime;
#[cfg(feature = "jit")]
mod scalar;
pub mod support;

pub use error::{Error, Result, Stage};
pub use loom_ir_core::execution::StaticBounds;
pub use loom_sql::{
    distribution::{
        fallibility::{ErrorPolicy, Fallibility, Output, Risk},
        Capability, HostPolicy, Requirements,
    },
    Cell,
};
pub use loom_substrait_scan::{program, record};
pub use runtime::{
    Backend, BoundProgram, Execution, HostCatalog, InputStream, LocalFile, PhysicalInput, Program,
    RunLimits, Schema, StreamEnd, StreamEvent, StreamOptions, Window, MAX_PLAN_BYTES,
};
#[cfg(feature = "jit")]
pub use scalar::ScalarProgram;
pub use substrait_prost as proto;
pub use support::{
    PublicationError, PublicationMode, PublicationProgress, SupportComponent, SupportLimitation,
    SupportResult, SupportStatus,
};
