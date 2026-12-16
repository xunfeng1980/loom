//! Validate a complete relational Plan before DuckDB binds its result.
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
mod expr;
mod wire;

/// Compile an entire bounded, read-only Plan for the DuckDB binder. The
/// caller, never the Plan, grants catalog and file access.
pub fn compile(
    bytes: &[u8],
    tables: &[String],
    input: Option<&str>,
    root: usize,
    verify_leaf: fn(&[u8]) -> Result<()>,
) -> Result<String> {
    compiler::compile(bytes, tables, input, root, verify_leaf)
}
