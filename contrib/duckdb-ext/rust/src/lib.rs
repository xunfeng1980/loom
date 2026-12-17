//! DuckDB extension ABI. The static library also includes the shared loom-ffi ABI.

mod audit;
mod sql;

use loom_ffi::plan::{validate_plan, LOOM_PLAN_MAX_BYTES};
use std::ffi::{c_char, c_void, CStr, CString};
use std::panic::catch_unwind;

// Match the stable integer return codes of loom-ffi's private LoomSidecarError.
const SUCCESS: i32 = 0;
const NULL_POINTER: i32 = 1;
const DECODE_FAILED: i32 = 3;
const PANICKED: i32 = 4;

pub const LOOM_SQL_MAX_BYTES: usize = 16 * 1024;

#[repr(C)]
pub struct LoomSqlColumn {
    pub name: *const c_char,
    pub type_name: *const c_char,
    pub nullable: bool,
}

/// A host-resolved DuckDB base table. The three identifier parts are
/// passed separately and quoted by the plan compiler.
#[derive(Default)]
#[repr(C)]
pub struct LoomSqlTable {
    pub catalog: *const c_char,
    pub schema: *const c_char,
    pub name: *const c_char,
    pub columns: *const LoomSqlColumn,
    pub count: usize,
}

pub type LoomSqlLookup = unsafe extern "C" fn(
    context: *mut c_void,
    table: *const c_char,
    result: *mut LoomSqlTable,
) -> *const c_char;

#[derive(Default)]
#[repr(C)]
pub struct LoomSqlResult {
    pub bytes: *mut u8,
    pub len: usize,
    pub text: *mut c_char,
}

unsafe fn utf8<'a>(s: *const c_char) -> Result<&'a str, String> {
    if s.is_null() {
        return Err("unexpected null string".into());
    }
    CStr::from_ptr(s)
        .to_str()
        .map_err(|_| "invalid UTF-8".into())
}

unsafe fn grants(tables: *const *const c_char, count: usize) -> Result<Vec<String>, String> {
    (0..count)
        .map(|i| utf8(*tables.add(i)).map(str::to_owned))
        .collect()
}

/// Translate one restricted SELECT. Export returns verified Protobuf bytes.
/// Inline mode returns only the bound SQL produced by the verified plan.
/// On failure text may contain a diagnostic. Free bytes via loom_free_bytes
/// and text via loom_free_cstr when non-null.
///
/// # Safety
/// All strings must be NUL terminated. Tables must contain table_count valid
/// pointers, or may be null for zero. The lookup callback must not unwind
/// and returns NULL on success or a diagnostic on failure. Its strings and
/// column array must live until the next lookup. Context must be valid for
/// the callback. Out must be writable and disjoint from all inputs.
#[no_mangle]
pub unsafe extern "C" fn loom_sql_prepare(
    sql: *const c_char,
    lookup: LoomSqlLookup,
    context: *mut c_void,
    export_plan: bool,
    tables: *const *const c_char,
    table_count: usize,
    out: *mut LoomSqlResult,
) -> i32 {
    if out.is_null() {
        return NULL_POINTER;
    }
    out.write(LoomSqlResult::default());
    if sql.is_null() || (table_count != 0 && tables.is_null()) {
        return NULL_POINTER;
    }
    catch_unwind(|| {
        let prepare = || -> Result<LoomSqlResult, String> {
            let statement = utf8(sql)?;
            if !(1..=LOOM_SQL_MAX_BYTES).contains(&statement.len()) {
                return Err("expected a nonempty SELECT up to 16 KiB".into());
            }
            if table_count > 2048 {
                return Err("too many table grants".into());
            }
            let allowed = grants(tables, table_count)?;
            let mut resolved_grants = Vec::new();
            let bytes = sql::compile(statement, &mut |name| {
                // Check before asking the host even for schema metadata.
                if !export_plan && !allowed.iter().any(|t| t == name) {
                    return Err("denied: named table not granted in tables".into());
                }
                let name = CString::new(name).map_err(|_| "NUL in table name")?;
                let mut table = LoomSqlTable::default();
                let err = lookup(context, name.as_ptr(), &mut table);
                if !err.is_null() {
                    return Err(utf8(err)?.to_owned());
                }
                if table.columns.is_null() || !(1..=1024).contains(&table.count) {
                    return Err("invalid column count for table".into());
                }
                // Keep portable names for export. Inline, pin the exact catalog
                // object chosen by the host so outer CTEs cannot shadow it.
                let resolved = if export_plan {
                    None
                } else {
                    let parts = [
                        utf8(table.catalog)?.to_owned(),
                        utf8(table.schema)?.to_owned(),
                        utf8(table.name)?.to_owned(),
                    ];
                    resolved_grants.push(parts.join("."));
                    Some(parts)
                };
                let columns = std::slice::from_raw_parts(table.columns, table.count)
                    .iter()
                    .map(|c| {
                        Ok((
                            utf8(c.name)?.to_owned(),
                            utf8(c.type_name)?.to_owned(),
                            c.nullable,
                        ))
                    })
                    .collect::<Result<_, String>>()?;
                Ok(sql::Schema { resolved, columns })
            })?;
            let plan = validate_plan(&bytes, 0)?;
            if export_plan {
                plan.check_capabilities()?;
                let len = bytes.len();
                Ok(LoomSqlResult {
                    bytes: Box::into_raw(bytes.into_boxed_slice()).cast(),
                    len,
                    ..Default::default()
                })
            } else {
                let text = CString::new(plan.bind(&resolved_grants, None)?)
                    .map_err(|_| "NUL in generated SQL")?;
                Ok(LoomSqlResult {
                    text: text.into_raw(),
                    ..Default::default()
                })
            }
        };
        match prepare() {
            Ok(value) => {
                out.write(value);
                SUCCESS
            }
            Err(e) => {
                (*out).text = CString::new(e.replace('\0', "\\0")).unwrap().into_raw();
                DECODE_FAILED
            }
        }
    })
    .unwrap_or(PANICKED)
}

#[cfg(test)]
mod abi_tests {
    use super::*;
    use loom_ffi::ffi::{loom_free_bytes, loom_free_cstr};
    use loom_ffi::plan::compile_plan;
    use std::ptr;

    struct Catalog {
        calls: usize,
        field: LoomSqlColumn,
    }

    unsafe extern "C" fn lookup(
        context: *mut c_void,
        table: *const c_char,
        result: *mut LoomSqlTable,
    ) -> *const c_char {
        let catalog = &mut *context.cast::<Catalog>();
        catalog.calls += 1;
        if CStr::from_ptr(table) != c"orders" {
            return c"unknown table".as_ptr();
        }
        result.write(LoomSqlTable {
            catalog: c"temp".as_ptr(),
            schema: c"main".as_ptr(),
            name: table,
            columns: &catalog.field,
            count: 1,
        });
        ptr::null()
    }

    #[test]
    fn sql_authorization_precedes_metadata_and_export_does_not_convey_grants() {
        let mut catalog = Catalog {
            calls: 0,
            field: LoomSqlColumn {
                name: c"amount".as_ptr(),
                type_name: c"INTEGER".as_ptr(),
                nullable: true,
            },
        };
        let ctx = ptr::addr_of_mut!(catalog).cast();
        let mut out = LoomSqlResult::default();
        let sql = c"SELECT * FROM orders".as_ptr();
        let grant = c"orders".as_ptr();
        unsafe {
            assert_eq!(
                loom_sql_prepare(sql, lookup, ctx, false, ptr::null(), 1, &mut out),
                NULL_POINTER
            );
            assert_eq!(
                loom_sql_prepare(sql, lookup, ctx, false, ptr::null(), 0, &mut out),
                DECODE_FAILED
            );
            assert_eq!(catalog.calls, 0);
            assert!(out.bytes.is_null() && utf8(out.text).unwrap().contains("denied"));
            loom_free_cstr(out.text);

            assert_eq!(
                loom_sql_prepare(sql, lookup, ctx, true, ptr::null(), 0, &mut out),
                0
            );
            assert!(out.text.is_null() && !out.bytes.is_null() && out.len > 0);
            let bytes = std::slice::from_raw_parts(out.bytes, out.len);
            assert!(compile_plan(bytes, &[], None, 0).is_err());
            let expected = compile_plan(bytes, &["orders".into()], None, 0).unwrap();
            loom_free_bytes(out.bytes, out.len);

            assert_eq!(
                loom_sql_prepare(sql, lookup, ctx, false, &grant, 1, &mut out),
                0
            );
            assert_eq!(catalog.calls, 2);
            assert!(out.bytes.is_null() && out.len == 0);
            assert_eq!(
                utf8(out.text).unwrap(),
                expected.replace(r#""orders""#, r#""temp"."main"."orders""#)
            );
            loom_free_cstr(out.text);
        }
    }

    #[test]
    fn sql_reports_catalog_errors_without_returning_bytes() {
        let mut catalog = Catalog {
            calls: 0,
            field: LoomSqlColumn {
                name: ptr::null(),
                type_name: ptr::null(),
                nullable: false,
            },
        };
        for (sql, message) in [
            (c"SELECT * FROM missing", "unknown table"),
            (c"SELECT * FROM orders", "null string"),
        ] {
            let mut out = LoomSqlResult::default();
            unsafe {
                let rc = loom_sql_prepare(
                    sql.as_ptr(),
                    lookup,
                    ptr::addr_of_mut!(catalog).cast(),
                    true,
                    ptr::null(),
                    0,
                    &mut out,
                );
                assert_eq!(rc, DECODE_FAILED);
                assert!(out.bytes.is_null() && out.len == 0);
                assert!(utf8(out.text).unwrap().contains(message));
                loom_free_cstr(out.text);
            }
        }
    }
}
