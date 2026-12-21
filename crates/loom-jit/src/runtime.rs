//! Checked source binding for LLVM kernels.
#![cfg(feature = "jit")]
use crate::Query;
use anyhow::{bail, ensure, Context, Result};
use loom_substrait_scan::program;
use prost::Message;
use substrait_prost::{
    self as pb, plan_rel, rel::RelType as R, rel_common::EmitKind, Plan, PlanRel, Rel, RelRoot,
};

pub(crate) fn mapping(a: &pb::AggregateRel) -> Result<&[i32]> {
    let Some(EmitKind::Emit(e)) = a.common.as_ref().and_then(|c| c.emit_kind.as_ref()) else {
        bail!("missing aggregate mapping")
    };
    Ok(&e.output_mapping)
}

impl Query<'_> {
    pub(crate) fn leaf(&self, rel: &Rel) -> Vec<u8> {
        let root = RelRoot {
            input: Some(rel.clone()),
            names: match &rel.rel_type {
                Some(R::Read(r)) => r
                    .base_schema
                    .as_ref()
                    .map(|s| s.names.clone())
                    .unwrap_or_default(),
                _ => vec![],
            },
        };
        let leaf = Plan {
            version: self.checked.plan().version.clone(),
            expected_type_urls: self.checked.plan().expected_type_urls.clone(),
            relations: vec![PlanRel {
                rel_type: Some(plan_rel::RelType::Root(root)),
                ..Default::default()
            }],
            ..Default::default()
        };
        leaf.encode_to_vec()
    }

    pub(crate) fn check_pinned(&self, p: &program::Program) -> Result<()> {
        let input = self.input.context("missing input")?;
        ensure!(
            input.len() as u64 == p.size && blake3::hash(input) == p.hash,
            "DecodeScan input digest mismatch"
        );
        Ok(())
    }
}
