//! Check relational plans independently of each execution and its host grants.
use substrait_prost::Type;

type Result<T> = std::result::Result<T, String>;

#[derive(Clone, Debug)]
pub struct Expr {
    pub fragment: String,
    pub ty: Type,
}

pub const LOOM_PLAN_MAX_BYTES: usize = 1 << 20;
mod fragments;
pub use fragments::{Aggregate, Emit, FrameEndpoint, OffsetCheck, Step};

fn ident(s: &str) -> Result<()> {
    if s.is_empty() || s.contains('\0') {
        return Err("invalid identifier".into());
    }
    Ok(())
}

mod compiler;
pub use compiler::lower;
mod expr;
mod policy;
mod wire;

pub use policy::{Need, Requirement, ValidatedPlan};

/// Row-preserving schema operations passed to the backend after type checks.
pub enum RowOp {
    Filter(String),
    Sort(String),
    Fetch {
        count: Option<String>,
        offset: Option<String>,
    },
    TopN {
        sorts: String,
        count: Option<String>,
        offset: Option<String>,
        with_ties: bool,
    },
}

/// A host adapter for a second walk of a checked tree. Validation never
/// has access to a renderer, bound path, backend catalog or executable backend code.
pub trait Renderer {
    fn emitter(&self) -> Emit;
    fn project(&self, types: &[Type], names: &[String], alias: Option<&str>)
        -> Result<Vec<String>>;
    fn table(&self, names: &[String]) -> Result<String>;
    fn rows(&self, input: &str, alias: &str, op: RowOp) -> String;
    fn entry(&mut self, index: usize, relation: &str) -> Result<String>;
    fn fields(&mut self, fields: Vec<String>);
    fn local(
        &mut self,
        file: &substrait_prost::read_rel::local_files::FileOrFiles,
        schema: &substrait_prost::NamedStruct,
    ) -> Result<String>;
    fn physical(&mut self, url: &str, bytes: &[u8]) -> Result<String>;
    fn source(&self, field: &str, expected: &str, nullable: bool) -> String;
}

/// The portable runtime supplies a buffer after validation. DuckDB requires
/// a file-bound scan and must never turn this into a generic file grant.
pub const RECORD_INPUT: &str = "type.googleapis.com/loom.scan.v1.RecordInput";
pub const DECODE_INPUT: &str = "type.googleapis.com/loom.scan.v1.DecodeInput";

/// Explicit overloads for numeric results outside the standard function profile.
pub const NUMERIC_URN: &str = "extension:io.loom:numeric";

/// Validate a complete Plan using the pinned Substrait schema and Loom's
/// typed expression profile. No database, file or execution grant is needed.
pub fn validate(
    bytes: &[u8],
    root: usize,
    verify_leaf: impl FnMut(&[u8]) -> Result<()>,
) -> Result<ValidatedPlan> {
    let invalid = |e| format!("invalid plan: {e}");
    let plan = wire::decode(bytes).map_err(invalid)?;
    let facts = match compiler::analyze(&plan, root, verify_leaf).map_err(invalid)? {
        compiler::Analysis::Checked(facts) => facts,
        compiler::Analysis::Incomplete(reason) => {
            return Err(format!("incomplete validation: {reason}"))
        }
    };
    Ok(ValidatedPlan { plan, root, facts })
}
