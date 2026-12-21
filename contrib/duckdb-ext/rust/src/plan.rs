//! Compile one root of an untrusted binary Plan for the DuckDB binder.

use crate::ffi::LoomSidecarError as Status;
pub use loom_duckdb_plan::{compile_plan, DuckDbPlan};
pub use loom_ir_core::substrait::plan::NUMERIC_URN;
pub use loom_substrait_scan::validate_plan;
use std::ffi::{c_char, CStr, CString};
use std::panic::catch_unwind;

// cbindgen needs a literal for the C header. Guard it against the wire limit.
pub const LOOM_PLAN_MAX_BYTES: usize = 1048576;
const _: () = assert!(LOOM_PLAN_MAX_BYTES == loom_duckdb_plan::LOOM_PLAN_MAX_BYTES);

/// Compile a Substrait Plan with host-granted table names and optional input.
/// Returns 0 with one SELECT, 3 with a diagnostic, 1 on null arguments or
/// 4 on panic. Free any non-null output with loom_free_cstr.
///
/// # Safety
/// bytes must be readable for len bytes. tables must point to table_count
/// C string pointers (may be null for zero tables). Non-null strings must be
/// NUL-terminated. out must be writable and disjoint from all inputs.
#[no_mangle]
pub unsafe extern "C" fn loom_plan_compile(
    bytes: *const u8,
    len: usize,
    tables: *const *const c_char,
    table_count: usize,
    input: *const c_char,
    root: usize,
    out: *mut *mut c_char,
) -> i32 {
    if out.is_null() {
        return Status::NullPointer.code();
    }
    out.write(std::ptr::null_mut());
    if bytes.is_null() || (table_count != 0 && tables.is_null()) {
        return Status::NullPointer.code();
    }
    catch_unwind(|| {
        let compile = || -> Result<CString, String> {
            if !(1..=LOOM_PLAN_MAX_BYTES).contains(&len) {
                return Err("empty plan or plan exceeds 1 MiB".into());
            }
            let mut grants = Vec::new();
            for i in 0..table_count {
                let name = *tables.add(i);
                if name.is_null() {
                    return Err("null table name".into());
                }
                grants.push(
                    CStr::from_ptr(name)
                        .to_str()
                        .map_err(|_| "invalid UTF-8 table name")?
                        .to_owned(),
                );
            }
            let input = if input.is_null() {
                None
            } else {
                Some(
                    CStr::from_ptr(input)
                        .to_str()
                        .map_err(|_| "invalid UTF-8 input path")?,
                )
            };
            let sql = compile_plan(std::slice::from_raw_parts(bytes, len), &grants, input, root)?;
            CString::new(sql).map_err(|_| "NUL in generated SQL".into())
        };
        let (status, text) = match compile() {
            Ok(sql) => (Status::Success, sql),
            Err(error) => (
                Status::DecodeFailed,
                CString::new(error.replace('\0', "\\0")).unwrap(),
            ),
        };
        out.write(text.into_raw());
        status.code()
    })
    .unwrap_or(Status::Panicked.code())
}
