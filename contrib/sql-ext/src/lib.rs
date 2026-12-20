//! SQL/Kaitai producers and internal L2S1 JIT lowering. Public execution is
//! owned by `substrait-l2core`; this crate contains no separate program profile.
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
#[cfg(feature = "jit")]
#[doc(hidden)]
pub use jit::{DirectKernel, DirectStream};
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
    decoder: Option<&'a loom_substrait_scan::PortableInput>,
    indexed: Option<&'a loom_ir_core::indexed::Plan>,
    #[cfg(feature = "jit")]
    kernel: Option<&'a jit::Kernel>,
    #[cfg(feature = "duckdb-native")]
    native: Option<&'a duckdb_native::Plan>,
    input: Option<&'a [u8]>,
}

impl<'a> Query<'a> {
    #[doc(hidden)]
    pub fn from_checked(
        checked: std::sync::Arc<loom_substrait_scan::ValidatedPlan>,
        decoder: Option<&'a loom_substrait_scan::PortableInput>,
        input: Option<&'a [u8]>,
    ) -> Self {
        Self {
            checked,
            decoder,
            indexed: None,
            #[cfg(feature = "jit")]
            kernel: None,
            #[cfg(feature = "duckdb-native")]
            native: None,
            input,
        }
    }

    #[cfg(feature = "jit")]
    #[doc(hidden)]
    pub fn with_indexed(mut self, indexed: Option<&'a loom_ir_core::indexed::Plan>) -> Self {
        self.indexed = indexed;
        self
    }

    #[cfg(feature = "jit")]
    #[doc(hidden)]
    pub fn with_kernel(mut self, kernel: Option<&'a DirectKernel>) -> Self {
        self.kernel = kernel.map(|kernel| &kernel.inner);
        self
    }

    #[cfg(feature = "jit")]
    #[doc(hidden)]
    pub fn prepare_jit(&self) -> Result<Option<DirectKernel>> {
        match jit::preflight(self) {
            Ok(kernel) => Ok(Some(DirectKernel { inner: kernel })),
            Err(error) if error.is::<jit::Unsupported>() => {
                jit::preflight_fixed_sum(self)?;
                Ok(None)
            }
            Err(error) => Err(error),
        }
    }
}

#[doc(hidden)]
pub fn indexed_columns(checked: &loom_substrait_scan::ValidatedPlan) -> Result<Vec<usize>> {
    fn expression(
        expr: &substrait_prost::Expression,
        columns: &[Option<usize>],
        required: &mut [bool],
    ) -> Result<()> {
        use substrait_prost::expression::RexType;
        match expr.rex_type.as_ref().context("missing expression")? {
            RexType::Literal(_) => Ok(()),
            RexType::Selection(_) => {
                let field = value::index(expr)?;
                if let Some(source) = columns.get(field).copied().flatten() {
                    *required
                        .get_mut(source)
                        .context("Indexed field out of range")? = true;
                }
                Ok(())
            }
            RexType::Cast(cast) => expression(
                cast.input.as_deref().context("missing cast input")?,
                columns,
                required,
            ),
            RexType::IfThen(if_then) => {
                expression(
                    if_then.r#else.as_deref().context("missing ELSE")?,
                    columns,
                    required,
                )?;
                for branch in &if_then.ifs {
                    expression(
                        branch.r#if.as_ref().context("missing IF")?,
                        columns,
                        required,
                    )?;
                    expression(
                        branch.then.as_ref().context("missing THEN")?,
                        columns,
                        required,
                    )?;
                }
                Ok(())
            }
            RexType::ScalarFunction(function) => {
                for argument in &function.arguments {
                    expression(value::argument(argument)?, columns, required)?;
                }
                Ok(())
            }
            _ => bail!("unsupported Indexed expression"),
        }
    }

    fn relation(
        rel: &substrait_prost::Rel,
        required: &mut Vec<bool>,
    ) -> Result<Vec<Option<usize>>> {
        match rel.rel_type.as_ref().context("missing Indexed relation")? {
            RelType::Read(read) => {
                let width = read
                    .base_schema
                    .as_ref()
                    .and_then(|schema| schema.r#struct.as_ref())
                    .context("missing Indexed schema")?
                    .types
                    .len();
                if required.is_empty() {
                    *required = vec![false; width];
                }
                ensure!(required.len() == width, "Indexed schema width changed");
                Ok((0..width).map(Some).collect())
            }
            RelType::Filter(filter) => {
                let columns = relation(
                    filter.input.as_deref().context("missing filter input")?,
                    required,
                )?;
                expression(
                    filter
                        .condition
                        .as_deref()
                        .context("missing filter condition")?,
                    &columns,
                    required,
                )?;
                Ok(columns)
            }
            RelType::Project(project) => {
                let columns = relation(
                    project.input.as_deref().context("missing project input")?,
                    required,
                )?;
                let input_width = i32::try_from(columns.len())?;
                let expression_count = i32::try_from(project.expressions.len())?;
                let end = input_width
                    .checked_add(expression_count)
                    .context("project width overflow")?;
                let Some(substrait_prost::rel_common::EmitKind::Emit(emit)) = project
                    .common
                    .as_ref()
                    .and_then(|common| common.emit_kind.as_ref())
                else {
                    bail!("Indexed projection requires an explicit outputMapping")
                };
                ensure!(
                    emit.output_mapping.iter().copied().eq(input_width..end),
                    "unsupported Indexed projection mapping"
                );
                for expr in &project.expressions {
                    expression(expr, &columns, required)?;
                }
                Ok(vec![None; project.expressions.len()])
            }
            _ => bail!("Indexed JIT supports only ReadRel, FilterRel and ProjectRel"),
        }
    }

    let mut required = vec![];
    let output = relation(
        checked
            .root()
            .input
            .as_ref()
            .context("missing Indexed root")?,
        &mut required,
    )?;
    for source in output.into_iter().flatten() {
        *required
            .get_mut(source)
            .context("Indexed field out of range")? = true;
    }
    Ok(required
        .into_iter()
        .enumerate()
        .filter_map(|(field, required)| required.then_some(field))
        .collect())
}

#[derive(Clone, Copy, Debug)]
pub struct StreamOptions {
    pub chunk_bytes: usize,
    pub max_record_bytes: usize,
    pub max_input_bytes: u64,
    /// Reserved for the versioned stream API. JIT currently supports only
    /// windowless streams, so setting this option fails during preflight.
    pub window_rows: Option<usize>,
}

impl Default for StreamOptions {
    fn default() -> Self {
        Self {
            chunk_bytes: 64 * 1024,
            max_record_bytes: 1 << 20,
            max_input_bytes: 64 << 20,
            window_rows: None,
        }
    }
}

impl StreamOptions {
    #[cfg(feature = "jit")]
    fn check(&self) -> Result<()> {
        ensure!(
            (1..=16 << 20).contains(&self.chunk_bytes),
            "invalid stream chunk size"
        );
        ensure!(
            (1..=64 << 20).contains(&self.max_record_bytes),
            "invalid stream record byte limit"
        );
        ensure!(self.window_rows != Some(0), "window size must be positive");
        Ok(())
    }
}

#[derive(Debug)]
pub struct Window {
    pub window_id: u64,
    pub first: u64,
    pub last: u64,
    pub execution: Execution,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct StreamEnd {
    pub window_count: u64,
    pub source_rows: u64,
}

#[derive(Debug)]
pub enum StreamEvent {
    Window(Window),
    End(StreamEnd),
}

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
    Ok(Query {
        checked: checked.into(),
        decoder: None,
        indexed: None,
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
        if self.indexed.is_none() {
            self.checked
                .authorize_buffer(self.input.is_some())
                .map_err(anyhow::Error::msg)?;
        }
        if let (Some(decoder), Some(data)) = (self.decoder, self.input) {
            check_input_len(decoder, data.len(), backend, limits)?;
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

fn check_input_len(
    decoder: &loom_substrait_scan::PortableInput,
    len: usize,
    backend: Backend,
    limits: &Limits,
) -> Result<()> {
    use loom_substrait_scan::PortableInput;
    let row_limit = match decoder {
        PortableInput::Record(record) => record
            .fixed_layout()
            .map_or_else(|| decoder.max_rows(), |layout| layout.max_rows()),
        PortableInput::Fold(_) => decoder.max_rows(),
    };
    let row_limit = if backend == Backend::DuckDb {
        row_limit.min(loom_substrait_scan::duckdb::MAX_BUFFER_ROWS)
    } else {
        row_limit
    };
    match decoder {
        PortableInput::Fold(input) => {
            let rows = input.rows_for_len(len).map_err(anyhow::Error::msg)?;
            ensure!(rows <= limits.max_steps, "step budget exceeded");
            ensure!(rows <= row_limit, "decoded input row limit exceeded");
        }
        PortableInput::Record(input) => {
            ensure!(len <= input.max_bytes(), "record input exceeds byte budget");
            ensure!(
                input.step_cost().0 <= limits.max_steps,
                "step budget exceeded"
            );
        }
    }
    Ok(())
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
