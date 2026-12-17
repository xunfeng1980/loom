//! SQL is a producer. Only this frontend's validated Substrait tree can enter the local executor.
mod decode;
mod expr;
mod frontend;
mod runtime;

use anyhow::{bail, ensure, Context, Result};
use prost::Message;
use substrait_prost::{plan_rel, rel::RelType, Plan, RelRoot};

pub const MAX_INPUT: usize = loom_substrait_scan::program::MAX_ROWS as usize + 3;
pub const MAX_SQL: usize = 16 * 1024;

pub struct Query<'a> {
    plan: Plan,
    input: Option<&'a [u8]>,
}

pub fn compile<'a>(sql: &str, input: Option<&'a [u8]>) -> Result<Query<'a>> {
    ensure!(
        input.is_none_or(|data| data.len() <= MAX_INPUT),
        "input exceeds byte budget"
    );
    let plan = frontend::build(sql, input)?;
    let bytes = plan.encode_to_vec();
    let checked = loom_substrait_scan::validate_plan(&bytes, 0).map_err(anyhow::Error::msg)?;
    ensure!(!checked.has_opaque_extensions(), "unverified extension");
    // An in-memory grant carries bytes, never a SQL-controlled path.
    checked
        .authorize(&[], input.map(|_| "source_bytes"))
        .map_err(anyhow::Error::msg)?;
    ensure!(
        input.is_some() != plan.expected_type_urls.is_empty(),
        "unused --input"
    );
    Ok(Query { plan, input })
}

impl Query<'_> {
    fn root(&self) -> Result<&RelRoot> {
        let Some(plan_rel::RelType::Root(root)) = self
            .plan
            .relations
            .first()
            .and_then(|r| r.rel_type.as_ref())
        else {
            bail!("missing query root")
        };
        Ok(root)
    }

    pub fn to_substrait(&self) -> Vec<u8> {
        self.plan.encode_to_vec()
    }

    pub fn columns(&self) -> Result<&[String]> {
        Ok(&self.root()?.names)
    }

    pub fn explain(&self) -> Result<String> {
        let mut stages = Vec::new();
        let mut node = self.root()?.input.as_ref();
        loop {
            node = match node
                .and_then(|r| r.rel_type.as_ref())
                .context("missing relation")?
            {
                RelType::Aggregate(x) => {
                    stages.push("SUM");
                    x.input.as_deref()
                }
                RelType::Filter(x) => {
                    stages.push("Filter");
                    x.input.as_deref()
                }
                RelType::Project(x) => {
                    stages.push("Project");
                    x.input.as_deref()
                }
                RelType::Read(_) => {
                    stages.push(if self.input.is_some() {
                        "DecodeScan"
                    } else {
                        "Values"
                    });
                    break;
                }
                _ => bail!("unsupported relation"),
            };
        }
        stages.reverse();
        Ok(stages.join(" -> "))
    }
}
