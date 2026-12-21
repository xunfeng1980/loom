use anyhow::{bail, Context, Result};
use loom_substrait_scan::program;
use prost::Message;
use substrait_prost::{plan_rel, rel::RelType as R, Plan, PlanRel, Rel, RelRoot};

/// Verify a single anonymous decoder independently of the surrounding query.
pub fn read(plan: &Plan, rel: &Rel) -> Result<program::Input> {
    let Some(R::Read(read)) = &rel.rel_type else {
        bail!("not a read")
    };
    let root = RelRoot {
        input: Some(rel.clone()),
        names: read
            .base_schema
            .as_ref()
            .context("missing schema")?
            .names
            .clone(),
    };
    let leaf = Plan {
        version: plan.version.clone(),
        expected_type_urls: plan.expected_type_urls.clone(),
        relations: vec![PlanRel {
            rel_type: Some(plan_rel::RelType::Root(root)),
            ..Default::default()
        }],
        ..Default::default()
    };
    program::verify_input(&leaf.encode_to_vec()).map_err(anyhow::Error::msg)
}
