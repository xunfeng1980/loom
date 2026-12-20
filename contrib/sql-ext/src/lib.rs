//! SQL compilation is optional. Distributed programs pass a second, closed runtime profile.
#[cfg(feature = "frontend")]
mod decode;
pub mod distribution;
#[cfg(feature = "duckdb")]
mod duckdb;
#[cfg(feature = "duckdb-native")]
mod duckdb_native;
#[cfg(feature = "frontend")]
mod expr;
#[cfg(feature = "frontend")]
mod frontend;
#[cfg(feature = "jit")]
mod jit;
#[cfg(feature = "jit")]
pub use jit::{DecodeKernel, ScalarKernel};
mod runtime;
mod value;
pub use value::Cell;

use anyhow::{bail, ensure, Context, Result};
use prost::Message;
use substrait_prost::rel::RelType;

pub const MAX_INPUT: usize = loom_substrait_scan::program::MAX_ROWS as usize + 3;
pub const MAX_SQL: usize = 16 * 1024;

#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub enum Backend {
    Interpreter,
    Auto,
    Jit,
    DuckDb,
    DuckDbNative,
}

impl Backend {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Interpreter => "interp",
            Self::Auto => "auto",
            Self::Jit => "jit",
            Self::DuckDb => "duckdb",
            Self::DuckDbNative => "duckdb-native",
        }
    }
}

#[derive(Debug)]
pub struct Execution {
    pub rows: Vec<Vec<Cell>>,
    pub backend: Backend,
    pub cache_hit: Option<bool>,
}

pub struct Query<'a> {
    checked: std::sync::Arc<loom_substrait_scan::ValidatedPlan>,
    // Only portable programs have a pre-verified anonymous input.
    decoder: Option<&'a distribution::Decoder>,
    #[cfg(feature = "jit")]
    kernel: Option<&'a jit::Kernel>,
    #[cfg(feature = "duckdb-native")]
    native: Option<&'a duckdb_native::Plan>,
    input: Option<&'a [u8]>,
}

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
    Ok(Query {
        checked: checked.into(),
        decoder: None,
        #[cfg(feature = "jit")]
        kernel: None,
        #[cfg(feature = "duckdb-native")]
        native: None,
        input,
    })
}

impl Query<'_> {
    pub fn to_substrait(&self) -> Vec<u8> {
        self.checked.plan().encode_to_vec()
    }

    pub fn columns(&self) -> Result<&[String]> {
        Ok(&self.checked.root().names)
    }

    pub fn explain(&self) -> Result<String> {
        fn stages(q: &Query, rel: Option<&substrait_prost::Rel>) -> Result<String> {
            let (input, label) = match rel
                .and_then(|r| r.rel_type.as_ref())
                .context("missing relation")?
            {
                RelType::Aggregate(a) => {
                    let label = if a.grouping_expressions.is_empty() && a.measures.len() == 1 {
                        let f = a.measures[0].measure.as_ref().context("missing measure")?;
                        q.op(f.function_reference)?.to_ascii_uppercase()
                    } else if a.grouping_expressions.is_empty() {
                        "Aggregate".into()
                    } else {
                        "GroupBy".into()
                    };
                    (a.input.as_deref(), label)
                }
                RelType::Filter(x) => (x.input.as_deref(), "Filter".into()),
                RelType::Project(x) => (x.input.as_deref(), "Project".into()),
                RelType::Sort(x) => (x.input.as_deref(), "Sort".into()),
                RelType::Fetch(x) => (x.input.as_deref(), "Limit".into()),
                RelType::Join(x) => {
                    return Ok(format!(
                        "HashJoin[{:?}]({}, {})",
                        x.r#type(),
                        stages(q, x.left.as_deref())?,
                        stages(q, x.right.as_deref())?
                    ))
                }
                RelType::Read(x) => {
                    return Ok(if matches!(
                        x.read_type,
                        Some(substrait_prost::read_rel::ReadType::ExtensionTable(_))
                    ) {
                        "DecodeScan"
                    } else {
                        "Values"
                    }
                    .into())
                }
                _ => bail!("unsupported relation"),
            };
            Ok(format!("{} -> {label}", stages(q, input)?))
        }
        stages(self, self.checked.root().input.as_ref())
    }

    /// Compatibility adapter for callers using only integer projections.
    pub fn execute(&self) -> Result<Vec<Vec<Option<i64>>>> {
        self.execute_with(&Limits::default())?
            .into_iter()
            .map(|row| {
                row.into_iter()
                    .map(|x| match x {
                        Cell::Null => Ok(None),
                        Cell::Int(i) => Ok(Some(i)),
                        _ => bail!("use execute_with for non-integer results"),
                    })
                    .collect()
            })
            .collect()
    }
    /// Automatic selection accepts only a supported JIT plan. Interpreter
    /// requests and unsupported automatic execution fail without a fallback.
    pub fn run(&self, backend: Backend, limits: &Limits) -> Result<Execution> {
        self.checked
            .authorize_buffer(self.input.is_some())
            .map_err(anyhow::Error::msg)?;
        if let (Some(decoder), Some(data)) = (self.decoder, self.input) {
            distribution::check_len(decoder, data.len(), backend, limits)?;
        }
        let result = self.dispatch(backend, limits)?;
        ensure!(
            backend == Backend::Auto || result.backend == backend,
            "unexpected backend change"
        );
        self.check_rows(&result.rows, limits)?;
        Ok(result)
    }

    pub(crate) fn check_rows(&self, rows: &[Vec<Cell>], limits: &Limits) -> Result<()> {
        let types = self.checked.output_types();
        limits.check_output(rows.len(), types.len(), 0)?;
        for row in rows {
            ensure!(
                row.len() == types.len() && row.iter().zip(types).all(|(c, t)| c.matches(t)),
                "backend result violates the verified schema"
            );
        }
        Ok(())
    }

    fn dispatch(&self, backend: Backend, limits: &Limits) -> Result<Execution> {
        match backend {
            Backend::Interpreter => bail!("backend_unavailable: Rust Interpreter was removed"),
            Backend::DuckDbNative => {
                #[cfg(feature = "duckdb-native")]
                return duckdb_native::run(self, limits);
                #[cfg(not(feature = "duckdb-native"))]
                bail!("DuckDB native adapter not enabled");
            }
            Backend::DuckDb => {
                #[cfg(feature = "duckdb")]
                return duckdb::run(self, limits);
                #[cfg(not(feature = "duckdb"))]
                bail!("DuckDB adapter not enabled");
            }
            Backend::Jit | Backend::Auto => {}
        }
        #[cfg(feature = "jit")]
        match jit::run(self, limits) {
            Err(error) if backend == Backend::Auto && error.is::<jit::Unsupported>() => {
                bail!("backend_unavailable: {error:#}")
            }
            result => result,
        }
        #[cfg(not(feature = "jit"))]
        {
            let _ = limits;
            bail!("backend_unavailable: rebuild loom-sql with --features jit")
        }
    }

    pub fn execute_with(&self, limits: &Limits) -> Result<Vec<Vec<Cell>>> {
        Ok(self.run(Backend::Auto, limits)?.rows)
    }
}

/// Per execution, shared across both sides of joins and nested CTEs.
#[derive(Debug, Clone, Copy)]
pub struct Limits {
    pub max_steps: usize,
    pub max_groups: usize,
    pub max_build_rows: usize,
    pub max_sort_rows: usize,
    pub max_cells: usize,
    pub max_bytes: usize,
    pub max_scratch_bytes: usize,
}
impl Limits {
    /// Minimum storage for fixed cells. Text and operators with retained
    /// state additionally charge their variable-sized data while running.
    fn check_output(&self, rows: usize, width: usize, scratch: usize) -> Result<()> {
        ensure!(
            width != 0 && rows <= self.max_cells / width,
            "result cell budget exceeded"
        );
        let row_bytes = 64 + width * std::mem::size_of::<Cell>();
        ensure!(
            scratch <= self.max_bytes && rows <= (self.max_bytes - scratch) / row_bytes,
            "materialization byte budget exceeded"
        );
        Ok(())
    }
}
impl Default for Limits {
    fn default() -> Self {
        Self {
            max_steps: 8_388_608,
            max_groups: 65_536,
            max_build_rows: 65_536,
            max_sort_rows: 262_144,
            max_cells: 1 << 20,
            max_bytes: 128 << 20,
            max_scratch_bytes: 128 << 20,
        }
    }
}
