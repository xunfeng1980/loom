//! SQL and Kaitai producers for L2S1. Public hosts execute the emitted
//! plans through `substrait-l2core`.
#[cfg(feature = "frontend")]
mod decode;
pub mod distribution;
#[cfg(feature = "frontend")]
mod expr;
#[cfg(feature = "frontend")]
mod frontend;

// Keep the checked-query API available to existing host-adapter callers.
#[doc(hidden)]
pub use loom_jit::indexed_columns;
pub use loom_jit::{
    Backend, Cell, Execution, Limits, Query, StreamEnd, StreamEvent, StreamOptions, Window,
};
#[cfg(feature = "jit")]
pub use loom_jit::{DecodeKernel, ScalarKernel};
#[cfg(feature = "jit")]
#[doc(hidden)]
pub use loom_jit::{DirectKernel, DirectStream};

#[cfg(feature = "frontend")]
use anyhow::{ensure, Result};
#[cfg(feature = "frontend")]
use prost::Message;

pub const MAX_INPUT: usize = loom_substrait_scan::program::MAX_ROWS as usize + 3;
pub const MAX_SQL: usize = 16 * 1024;

/// Internal checked-plan constructor for host adapters and direct-runtime
/// tests. Public producers should use `distribution` and execute through
/// `substrait-l2core` rather than treating this as a second program profile.
#[doc(hidden)]
#[cfg(feature = "frontend")]
pub fn compile<'a>(sql: &str, input: Option<&'a [u8]>) -> Result<Query<'a>> {
    ensure!(
        input.is_none_or(|data| data.len() <= MAX_INPUT),
        "input exceeds byte budget"
    );
    let plan = frontend::build(sql, decode::Input::Bound(input))?;
    let bytes = plan.encode_to_vec();
    let checked = loom_substrait_scan::validate_plan(&bytes, 0).map_err(anyhow::Error::msg)?;
    ensure!(!checked.has_opaque_extensions(), "unverified extension");
    checked
        .authorize_buffer(input.is_some())
        .map_err(anyhow::Error::msg)?;
    Ok(Query::from_checked(checked.into(), None, input))
}
