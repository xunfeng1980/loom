//! Read-only DuckDB adapter. SQL and bound path literals are local to one
//! lowering, and can never become authorization for a subsequent execution.
use super::{
    compiler,
    policy::{Need, Requirement},
    quote, Result, ValidatedPlan,
};

impl Requirement {
    fn capability(&self) -> Result<()> {
        let why = match &self.need {
            Need::Table(parts) if parts.len() > 3 => "catalog name with more than three parts",
            Need::Table(_) | Need::File(_) | Need::PinnedDecode => return Ok(()),
            Need::FolderOrGlob => "folder or glob",
            Need::Iceberg => "Iceberg metadata",
            Need::Mutation(kind) => kind,
            Need::Exchange => "distributed ExchangeRel",
            Need::Extension(url) => {
                return Err(format!(
                    "relations[{}]: unsupported opaque extension {url}",
                    self.entry
                ));
            }
            Need::MultipleFiles => "multiple file inputs",
            Need::FileSlice => "file slice or partition",
            Need::FileEncoding => "LocalFiles encoding",
            Need::RecordBuffer => "RecordInput requires a bound L2S1 input (use loom verify or loom_run)",
            Need::Buffer => "DecodeInput requires the standalone runtime",
        };
        Err(format!(
            "relations[{}]: unsupported by DuckDB backend: {why}",
            self.entry
        ))
    }
}

pub fn check_capabilities(checked: &ValidatedPlan) -> Result<()> {
    checked
        .facts
        .requirements
        .iter()
        .try_for_each(Requirement::capability)?;
    if checked.output_types().is_empty() {
        return Err("unsupported: DuckDB requires at least one result column".into());
    }
    Ok(())
}

pub fn bind(checked: &ValidatedPlan, tables: &[String], input: Option<&str>) -> Result<String> {
    let capabilities = check_capabilities(checked);
    let authorization = checked.authorize(tables, input);
    if let (Err(a), Err(b)) = (&capabilities, &authorization) {
        return Err(format!("{a}. {b}"));
    }
    capabilities?;
    authorization?;
    let mut renderer = Renderer::default();
    if checked
        .facts
        .requirements
        .iter()
        .any(|r| matches!(r.need, Need::File(_) | Need::PinnedDecode))
    {
        let path = input.ok_or("missing input binding")?;
        compiler::check_len(path.len())?;
        renderer.path = quote(path)?;
        compiler::check_len(renderer.path.len())?;
    }
    compiler::lower(checked, &mut renderer)?;
    renderer.finish(checked.facts.entry)
}

/// Host supplies the decoded anonymous column, never a path or SQL.
/// This narrow adapter cannot bind a catalog, pinned file or another root.
pub fn bind_decoded(checked: &ValidatedPlan, values: &[i32]) -> Result<String> {
    checked.authorize_buffer(true)?;
    if !matches!(
        checked.facts.requirements.as_slice(),
        [Requirement {
            need: Need::Buffer,
            ..
        }]
    ) || checked.plan().relations.len() != 1
        || checked.output_types().is_empty()
    {
        return Err("DuckDB requires a single anonymous input".into());
    }
    if !(1..=MAX_BUFFER_ROWS).contains(&values.len()) {
        return Err("DuckDB decoded input row limit exceeded".into());
    }
    // Explicit casts preserve INTEGER even for i32::MIN. The physical
    // verifier has already checked that this leaf is one required i32.
    let rows = values
        .iter()
        .map(|v| format!("(CAST({v} AS INTEGER))"))
        .collect::<Vec<_>>()
        .join(",");
    let mut renderer = Renderer {
        buffer: Some(format!(
            "(SELECT col0 AS \"value\" FROM (VALUES {rows}) AS src(col0))"
        )),
        ..Default::default()
    };
    compiler::lower(checked, &mut renderer)?;
    renderer.finish(checked.facts.entry)
}
pub const MAX_BUFFER_ROWS: usize = 1024;

// Source compatibility for clients of the original DuckDB-only API.
impl ValidatedPlan {
    pub fn check_capabilities(&self) -> Result<()> {
        check_capabilities(self)
    }
    pub fn bind(&self, tables: &[String], input: Option<&str>) -> Result<String> {
        bind(self, tables, input)
    }
}

#[derive(Default)]
pub(super) struct Renderer {
    path: String,
    pub(super) buffer: Option<String>,
    path_bytes: usize,
    ctes: Vec<String>,
    bytes: usize,
    pub(super) fields: Vec<String>,
}
impl Renderer {
    pub(super) fn path(&mut self) -> Result<&str> {
        self.path_bytes += self.path.len();
        compiler::check_len(self.path_bytes)?;
        Ok(&self.path)
    }

    pub(super) fn entry(&mut self, i: usize, sql: &str) -> Result<String> {
        self.bytes += sql.len();
        compiler::check_len(self.bytes)?;
        self.ctes.push(format!("__loom_rel_{i} AS ({sql})"));
        Ok(format!("SELECT * FROM __loom_rel_{i}"))
    }

    fn finish(self, index: usize) -> Result<String> {
        let sql = format!(
            "WITH {} SELECT {} FROM __loom_rel_{index}",
            self.ctes.join(", "),
            self.fields.join(", ")
        );
        compiler::check_len(sql.len())?;
        Ok(sql)
    }
}
