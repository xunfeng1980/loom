#![forbid(unsafe_code)]

mod analysis;
pub mod builder;
#[cfg(feature = "dataset")]
pub mod dataset;
mod error;
mod file;
pub use file::FileProgram;
pub mod indexed;
mod packed;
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
pub use loom_decode::{program, record};
pub use loom_ir::execution::StaticBounds;
pub use loom_jit::Cell;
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

#[cfg(feature = "jit")]
mod decode;
#[cfg(feature = "jit")]
pub use decode::DecodeProgram;
#[cfg(feature = "jit")]
mod tensor;
#[cfg(feature = "jit")]
pub use tensor::{TensorOp, TensorProgram};

#[cfg(feature = "jit")]
mod transition;
#[cfg(feature = "jit")]
pub use transition::{
    TransitionOutput, TransitionProgram, TransitionSession, MAX_TRANSITION_EVENTS,
};

#[cfg(feature = "jit")]
mod qwen;
#[cfg(feature = "jit")]
pub use qwen::QwenProgram;
