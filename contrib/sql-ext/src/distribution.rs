//! SQL and Kaitai producers for the canonical L2S1 representation.
#[cfg(feature = "frontend")]
pub mod kaitai;

#[cfg(feature = "frontend")]
use anyhow::Context;
#[cfg(feature = "frontend")]
use prost::Message;

#[cfg(feature = "frontend")]
const PRODUCER: &str = "substrait-l2core/1";

#[cfg(feature = "frontend")]
pub fn compile(sql: &str) -> anyhow::Result<Vec<u8>> {
    finish(crate::frontend::build(sql, crate::decode::Input::Deferred)?)
}

/// Compile one schema as an anonymous read. The SQL table is named by
/// meta.id, while the caller supplies fresh bytes at execution time.
#[cfg(feature = "frontend")]
pub fn compile_with_schema(sql: &str, ksy: &str) -> anyhow::Result<Vec<u8>> {
    finish(crate::frontend::build_with_schema(
        sql,
        kaitai::schema(ksy)?,
    )?)
}

#[cfg(feature = "frontend")]
fn finish(mut plan: substrait_prost::Plan) -> anyhow::Result<Vec<u8>> {
    plan.version.as_mut().context("missing version")?.producer = PRODUCER.into();
    Ok(plan.encode_to_vec())
}
