//! The producer returns only bytes. Pin input in the decoder tests so the
//! execution host also verifies file identity on every bind.
mod decoder;
use anyhow::{bail, ensure, Context, Result};
use loom_jit::Query;
use loom_sql::distribution;
use prost::Message;
use substrait_prost::{plan_rel, rel::RelType as R, Plan};

pub fn compile<'a>(sql: &str, input: Option<&'a [u8]>) -> Result<Query<'a>> {
    let bytes = match input {
        Some(data) => pinned(sql, data)?,
        None => distribution::compile(sql)?,
    };
    let checked = loom_substrait_scan::validate_plan(&bytes, 0).map_err(anyhow::Error::msg)?;
    ensure!(!checked.has_opaque_extensions(), "unverified extension");
    checked
        .authorize_buffer(input.is_some())
        .map_err(anyhow::Error::msg)?;
    Ok(Query::from_checked(checked.into(), None, input))
}

/// Build a file-specific fixture without adding pinned input to the SQL API.
fn pinned(sql: &str, data: &[u8]) -> Result<Vec<u8>> {
    let mut plan = Plan::decode(distribution::compile(sql)?.as_slice())?;
    let mut relation = plan.relations.pop().context("missing plan root")?;
    let Some(plan_rel::RelType::Root(root)) = relation.rel_type.as_mut() else {
        bail!("expected root")
    };
    let mut rel = root.input.as_mut().context("missing input")?;
    while !matches!(rel.rel_type, Some(R::Read(_))) {
        rel = match rel.rel_type.as_mut() {
            Some(R::Project(p)) => p.input.as_deref_mut(),
            Some(R::Aggregate(a)) => a.input.as_deref_mut(),
            Some(R::Filter(f)) => f.input.as_deref_mut(),
            _ => bail!("unexpected decoder pipeline"),
        }
        .context("missing input")?;
    }
    let decoder = decoder::read(&plan, rel)?;
    let (first, next) = decoder.instructions();
    let bound =
        loom_substrait_scan::program::encode(data, first, next).map_err(anyhow::Error::msg)?;
    let mut leaf = Plan::decode(bound.as_slice())?;
    let Some(plan_rel::RelType::Root(scan)) = leaf.relations.pop().and_then(|r| r.rel_type) else {
        bail!("expected pinned read")
    };
    *rel = scan.input.context("missing pinned read")?;
    plan.expected_type_urls = leaf.expected_type_urls;
    plan.relations.push(relation);
    Ok(plan.encode_to_vec())
}
