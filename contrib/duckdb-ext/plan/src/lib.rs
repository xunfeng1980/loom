//! Read-only DuckDB adapter. SQL and bound path literals are local to one
//! lowering, and can never become authorization for a subsequent execution.
use loom_ir_core::substrait::plan::{self, Need, Requirement, ValidatedPlan};
use substrait_prost::{
    read_rel::local_files::{file_or_files::FileFormat, FileOrFiles},
    NamedStruct,
};
mod dialect;
mod names;
pub use plan::LOOM_PLAN_MAX_BYTES;
type Result<T> = std::result::Result<T, String>;

fn check_len(n: usize) -> Result<()> {
    if n > 4 << 20 {
        return Err("plan SQL budget exceeded".into());
    }
    Ok(())
}
fn quote(s: &str) -> Result<String> {
    if s.contains('\0') {
        return Err("NUL in string".into());
    }
    Ok(format!("'{}'", s.replace('\'', "''")))
}

/// Check all relational branches, including physical programs in unselected
/// roots. The binder still checks live files and their digests when opened.
pub fn compile_plan(
    bytes: &[u8],
    tables: &[String],
    input: Option<&str>,
    root: usize,
) -> Result<String> {
    bind(
        &loom_substrait_scan::validate_plan(bytes, root)?,
        tables,
        input,
    )
}

fn capability(req: &Requirement) -> Result<()> {
    let why = match &req.need {
        Need::Table(parts) if parts.len() > 3 => "catalog name with more than three parts",
        Need::Table(_) | Need::File(_) | Need::PinnedDecode => return Ok(()),
        Need::FolderOrGlob => "folder or glob",
        Need::Iceberg => "Iceberg metadata",
        Need::Mutation(kind) => kind,
        Need::Exchange => "distributed ExchangeRel",
        Need::Extension(url) => {
            return Err(format!(
                "relations[{}]: unsupported opaque extension {url}",
                req.entry
            ));
        }
        Need::MultipleFiles => "multiple file inputs",
        Need::FileSlice => "file slice or partition",
        Need::FileEncoding => "LocalFiles encoding",
        Need::RecordBuffer => {
            "RecordInput requires a bound L2S1 input (use loom verify or loom_run)"
        }
        Need::Buffer => "DecodeInput requires the standalone runtime",
    };
    Err(format!(
        "relations[{}]: unsupported by DuckDB backend: {why}",
        req.entry
    ))
}

pub fn check_capabilities(checked: &ValidatedPlan) -> Result<()> {
    checked.requirements().iter().try_for_each(capability)?;
    for ty in checked.output_types() {
        dialect::render(plan::Step::Type(ty))?;
    }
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
        .requirements()
        .iter()
        .any(|r| matches!(r.need, Need::File(_) | Need::PinnedDecode))
    {
        let path = input.ok_or("missing input binding")?;
        check_len(path.len())?;
        renderer.path = quote(path)?;
        check_len(renderer.path.len())?;
    }
    plan::lower(checked, &mut renderer)?;
    renderer.finish(checked.result_entry())
}

/// Host supplies the decoded anonymous column, never a path or SQL.
/// This narrow adapter cannot bind a catalog, pinned file or another root.
pub fn bind_decoded(checked: &ValidatedPlan, values: &[i32]) -> Result<String> {
    checked.authorize_buffer(true)?;
    if !matches!(
        checked.requirements(),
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
    plan::lower(checked, &mut renderer)?;
    renderer.finish(checked.result_entry())
}
pub const MAX_BUFFER_ROWS: usize = 1024;

// Source compatibility for clients of the original DuckDB-only API.
pub trait DuckDbPlan {
    fn check_capabilities(&self) -> Result<()>;
    fn bind(&self, tables: &[String], input: Option<&str>) -> Result<String>;
}
impl DuckDbPlan for ValidatedPlan {
    fn check_capabilities(&self) -> Result<()> {
        check_capabilities(self)
    }
    fn bind(&self, tables: &[String], input: Option<&str>) -> Result<String> {
        bind(self, tables, input)
    }
}

#[derive(Default)]
struct Renderer {
    path: String,
    buffer: Option<String>,
    path_bytes: usize,
    ctes: Vec<String>,
    bytes: usize,
    fields: Vec<String>,
}
impl Renderer {
    fn path(&mut self) -> Result<&str> {
        self.path_bytes += self.path.len();
        check_len(self.path_bytes)?;
        Ok(&self.path)
    }

    fn finish(self, index: usize) -> Result<String> {
        let sql = format!(
            "WITH {} SELECT {} FROM __loom_rel_{index}",
            self.ctes.join(", "),
            self.fields.join(", ")
        );
        check_len(sql.len())?;
        Ok(sql)
    }
}

impl plan::Renderer for Renderer {
    fn emitter(&self) -> plan::Emit {
        dialect::render
    }
    fn project(
        &self,
        types: &[substrait_prost::Type],
        names: &[String],
        alias: Option<&str>,
    ) -> Result<Vec<String>> {
        names::project(types, names, alias)
    }
    fn table(&self, names: &[String]) -> Result<String> {
        Ok(names
            .iter()
            .map(|n| names::ident(n))
            .collect::<Result<Vec<_>>>()?
            .join("."))
    }
    fn rows(&self, input: &str, alias: &str, op: plan::RowOp) -> String {
        use plan::RowOp;
        let bound = |expr: Option<String>, default: i64| match expr {
            Some(sql) => format!("coalesce(({sql})::BIGINT,{default})"),
            None => default.to_string(),
        };
        let query = format!("SELECT * FROM ({input}) {alias}");
        match op {
            RowOp::Filter(predicate) => format!("{query} WHERE {predicate}"),
            RowOp::Sort(sorts) => format!("{query} ORDER BY {sorts}"),
            RowOp::Fetch { count, offset } => format!(
                "{query} LIMIT {} OFFSET {}",
                bound(count, i64::MAX),
                bound(offset, 0)
            ),
            RowOp::TopN {
                sorts,
                count,
                offset,
                with_ties,
            } => {
                let count = bound(count, i64::MAX);
                let offset = bound(offset, 0);
                if with_ties {
                    format!("{query} QUALIFY {count} > 0 AND rank() OVER (ORDER BY {sorts}) <= ({offset})::HUGEINT + ({count}) ORDER BY {sorts} OFFSET {offset}")
                } else {
                    format!("{query} ORDER BY {sorts} LIMIT {count} OFFSET {offset}")
                }
            }
        }
    }

    fn fields(&mut self, fields: Vec<String>) {
        self.fields = fields;
    }
    fn source(&self, field: &str, expected: &str, nullable: bool) -> String {
        let check = if nullable {
            String::new()
        } else {
            format!(" OR {field} IS NULL")
        };
        format!("CASE WHEN typeof({field}) <> typeof(NULL::{expected}){check} THEN error('Substrait source schema mismatch') ELSE {field} END")
    }
    fn physical(&mut self, url: &str, bytes: &[u8]) -> Result<String> {
        match url {
            plan::DECODE_INPUT => {
                return self
                    .buffer
                    .take()
                    .ok_or_else(|| "missing decoded input".into())
            }
            plan::RECORD_INPUT => return Err("RecordInput requires loom_run".into()),
            _ => (),
        }
        let path = self.path()?;
        let hex = bytes.iter().fold(String::new(), |mut out, b| {
            use std::fmt::Write;
            write!(out, "{b:02x}").unwrap();
            out
        });
        Ok(format!(
            "system.main.loom_scan({path},substrait_bytes := system.main.from_hex('{hex}'))"
        ))
    }
    fn entry(&mut self, i: usize, sql: &str) -> Result<String> {
        self.bytes += sql.len();
        check_len(self.bytes)?;
        self.ctes.push(format!("__loom_rel_{i} AS ({sql})"));
        Ok(format!("SELECT * FROM __loom_rel_{i}"))
    }

    fn local(&mut self, file: &FileOrFiles, schema: &NamedStruct) -> Result<String> {
        let path = self.path()?;
        match &file.file_format {
            Some(FileFormat::Parquet(_)) => {
                Ok(format!("read_parquet({path},hive_partitioning=false)"))
            }
            Some(FileFormat::Text(t)) => {
                let columns = schema
                    .names
                    .iter()
                    .map(|n| Ok(format!("{}:'VARCHAR'", quote(n)?)))
                    .collect::<Result<Vec<_>>>()?
                    .join(",");
                let nulls = match &t.value_treated_as_null {
                    Some(s) => format!("nullstr={}", quote(s)?),
                    None => format!(
                        "force_not_null=[{}]",
                        schema
                            .names
                            .iter()
                            .map(|n| quote(n))
                            .collect::<Result<Vec<_>>>()?
                            .join(",")
                    ),
                };
                let max_line_size = if t.max_line_size == 0 {
                    2_000_000
                } else {
                    t.max_line_size
                };
                Ok(format!(
                    "read_csv({path},columns={{{columns}}},auto_detect=false,header=false,\
                     delim={},quote={},escape={},skip={},max_line_size={max_line_size},{nulls})",
                    quote(&t.field_delimiter)?,
                    quote(&t.quote)?,
                    quote(&t.escape)?,
                    t.header_lines_to_skip
                ))
            }
            _ => Ok(String::new()), // capability recorded above
        }
    }
}

pub const LOOM_PLAN_MAX_BYTES: usize = 1048576;
