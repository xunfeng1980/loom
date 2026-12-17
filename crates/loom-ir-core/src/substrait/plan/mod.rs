//! Check relational plans independently of each execution and its host grants.
use substrait_prost::Type;

type Result<T> = std::result::Result<T, String>;

#[derive(Clone, Debug)]
struct Expr {
    sql: String,
    ty: Type,
}

fn quote(s: &str) -> Result<String> {
    if s.contains('\0') {
        return Err("NUL in string".into());
    }
    Ok(format!("'{}'", s.replace('\'', "''")))
}

fn ident(s: &str) -> Result<String> {
    if s.is_empty() || s.contains('\0') {
        return Err("invalid identifier".into());
    }
    Ok(format!("\"{}\"", s.replace('"', "\"\"")))
}

mod compiler;
pub mod duckdb;
mod expr;
mod policy;
mod wire;

pub use policy::ValidatedPlan;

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

/// Compile an entire bounded, read-only Plan for the DuckDB binder. The
/// caller, never the Plan, grants catalog and file access.
pub fn compile(
    bytes: &[u8],
    tables: &[String],
    input: Option<&str>,
    root: usize,
    verify_leaf: fn(&[u8]) -> Result<()>,
) -> Result<String> {
    duckdb::bind(&validate(bytes, root, verify_leaf)?, tables, input)
}
