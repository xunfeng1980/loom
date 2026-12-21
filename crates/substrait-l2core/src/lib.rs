#![forbid(unsafe_code)]

mod analysis;
pub mod builder;
mod error;
pub mod indexed;
#[path = "program.rs"]
mod runtime;
#[cfg(feature = "jit")]
mod scalar;
pub mod support;

pub use analysis::{
    Capability, ErrorPolicy, Fallibility, HostPolicy, Output, PolicyDenial, ReadRequirement,
    Requirements, Risk,
};
pub use error::{Error, Result, Stage};
pub use indexed::{IndexedInput, IndexedSource};
pub use loom_ir_core::execution::StaticBounds;
pub use loom_jit::Cell;
pub use loom_substrait_scan::{program, record};
pub use runtime::{
    Backend, BoundProgram, Execution, ExecutionUsage, HostCatalog, IndexedWindow,
    IndexedWindowSession, InputStream, LocalFile, PhysicalInput, Program, RunLimits, Schema,
    StreamEnd, StreamEvent, StreamOptions, Window, MAX_PLAN_BYTES,
};
#[cfg(feature = "jit")]
pub use scalar::ScalarProgram;
pub use substrait_prost as proto;
pub use support::{
    PublicationError, PublicationMode, PublicationProgress, SupportComponent, SupportLimitation,
    SupportResult, SupportStatus,
};

/// Input-pinned DecodeScan with a checked, ordered window interface.
#[cfg(feature = "jit")]
pub struct DecodeProgram(loom_jit::DecodeKernel);

#[cfg(feature = "jit")]
impl DecodeProgram {
    pub fn bind(plan: &[u8], input: &[u8]) -> anyhow::Result<Self> {
        loom_jit::DecodeKernel::lower(plan, input).map(Self)
    }

    pub fn read(&self, row: u64, previous: i32, output: &mut [i32]) -> anyhow::Result<bool> {
        self.0.read(row, previous, output)
    }
}
