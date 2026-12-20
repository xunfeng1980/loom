//! Shared checked-plan lowering and decoder evaluation for native backends.

#[cfg(feature = "duckdb")]
use crate::Cell;
use crate::Query;
#[cfg(any(feature = "jit", feature = "duckdb"))]
use anyhow::Context;
#[cfg(any(feature = "jit", feature = "duckdb"))]
use anyhow::{bail, ensure, Result};
#[cfg(any(feature = "jit", feature = "duckdb"))]
use loom_substrait_scan::program;
#[cfg(feature = "duckdb")]
use loom_substrait_scan::program::Op;
#[cfg(feature = "duckdb")]
use loom_substrait_scan::PortableInput as Decoder;
#[cfg(any(feature = "jit", feature = "duckdb"))]
use prost::Message;
#[cfg(feature = "jit")]
use substrait_prost::{self as pb, rel_common::EmitKind};
#[cfg(any(feature = "jit", feature = "duckdb"))]
use substrait_prost::{plan_rel, rel::RelType as R, Plan, PlanRel, Rel, RelRoot};

#[cfg(feature = "duckdb")]
type Sink<'a> = dyn FnMut(&[Cell]) -> Result<()> + 'a;

#[cfg(feature = "jit")]
pub(crate) fn mapping(a: &pb::AggregateRel) -> Result<&[i32]> {
    let Some(EmitKind::Emit(e)) = a.common.as_ref().and_then(|c| c.emit_kind.as_ref()) else {
        bail!("missing aggregate mapping")
    };
    Ok(&e.output_mapping)
}

impl Query<'_> {
    #[cfg(any(feature = "jit", feature = "duckdb"))]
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

    #[cfg(feature = "duckdb")]
    pub(crate) fn program(&self, rel: &Rel) -> Result<program::Program> {
        let input = self.input.context("missing input")?;
        if let Some(Decoder::Fold(decoder)) = self.decoder {
            return decoder.bind(input).map_err(anyhow::Error::msg);
        }
        let p = program::verify(&self.leaf(rel)).map_err(anyhow::Error::msg)?;
        self.check_pinned(&p)?;
        Ok(p)
    }

    #[cfg(any(feature = "jit", feature = "duckdb"))]
    pub(crate) fn check_pinned(&self, p: &program::Program) -> Result<()> {
        let input = self.input.context("missing input")?;
        ensure!(
            input.len() as u64 == p.size && blake3::hash(input) == p.hash,
            "DecodeScan input digest mismatch"
        );
        Ok(())
    }
}

#[cfg(feature = "duckdb")]
pub(crate) fn decode(p: &program::Program, mut input: &[u8], emit: &mut Sink<'_>) -> Result<()> {
    let mut prev = 0;
    let mut stack = Vec::with_capacity(program::MAX_OPS);
    for i in 0..p.rows {
        stack.clear();
        prev = decode_value(
            if i == 0 { &p.first } else { &p.next },
            &mut input,
            prev,
            &mut stack,
        )?;
        emit(&[Cell::Int(i64::from(prev))])?;
    }
    ensure!(input.is_empty(), "trailing input bytes");
    Ok(())
}

#[cfg(feature = "duckdb")]
fn decode_value(ops: &[Op], input: &mut &[u8], prev: i32, stack: &mut Vec<i32>) -> Result<i32> {
    for op in ops {
        let value = match op {
            Op::Previous => prev,
            Op::ReadI32Le => {
                i32::from_le_bytes(input.split_off(..4).context("truncated seed")?.try_into()?)
            }
            Op::ReadU8 => i32::from(*input.split_off_first().context("missing byte")?),
            Op::ReadI16Le => i32::from(i16::from_le_bytes(
                input.split_off(..2).context("truncated word")?.try_into()?,
            )),
            Op::ReadI8 => i32::from(*input.split_off_first().context("missing byte")? as i8),
            Op::Add | Op::Sub | Op::Xor => {
                let rhs = stack.pop().context("missing right operand")?;
                let lhs: i32 = stack.pop().context("missing left operand")?;
                if *op == Op::Add {
                    lhs.checked_add(rhs)
                } else if *op == Op::Sub {
                    lhs.checked_sub(rhs)
                } else {
                    Some(lhs ^ rhs)
                }
                .context("decoder INTEGER overflow")?
            }
            _ => bail!("unsupported decoder instruction"),
        };
        stack.push(value);
    }
    stack.pop().context("missing decoded value")
}
