//! The subset of the DuckDB 1.x C ABI used by the private table scan.
//! All handles except duckdb_result are opaque pointers. idx_t is uint64_t.
use anyhow::{ensure, Context, Result};
use libloading::Library;
use std::{
    ffi::{c_char, c_void, CStr},
    path::PathBuf,
    sync::OnceLock,
};

pub(super) type Handle = *mut c_void;
type Str = *const c_char;
type Callback = unsafe extern "C" fn(Handle);
type Delete = Option<unsafe extern "C" fn(Handle)>;
type Scan = unsafe extern "C" fn(Handle, Handle);

pub(super) const INTEGER: u32 = 4;
pub(super) const BIGINT: u32 = 5;
pub(super) const DOUBLE: u32 = 11;

// duckdb_fetch_chunk takes this by value. Only the original is destroyed.
#[derive(Default, Clone, Copy)]
#[repr(C)]
pub(super) struct QueryResult {
    deprecated_counts: [u64; 3],
    deprecated_columns: Handle,
    deprecated_error_message: *mut c_char,
    internal_data: Handle,
}

macro_rules! duckdb_api {
    ($($name:ident($($arg:ty),*) $(-> $ret:ty)?;)*) => {
        pub(super) struct Api {
            $(pub(super) $name: unsafe extern "C" fn($($arg),*) $(-> $ret)?,)*
            path: PathBuf,
            _library: Library,
        }

        impl Api {
            unsafe fn load(path: PathBuf) -> Result<Self> {
                // SAFETY: the host explicitly selects a trusted libduckdb.
                // The library must outlive every copied function pointer.
                let library = unsafe { Library::new(&path) }.context("load DUCKDB_LIBRARY")?;
                let api = Self {
                    $($name: unsafe { *library.get(concat!("duckdb_", stringify!($name), "\0").as_bytes())? },)*
                    path,
                    _library: library,
                };
                let version = unsafe { (api.library_version)() };
                ensure!(
                    !version.is_null() && unsafe { CStr::from_ptr(version) }.to_bytes().starts_with(b"v1."),
                    "expected a DuckDB 1.x shared library"
                );
                Ok(api)
            }
        }
    };
}

duckdb_api! {
    library_version() -> Str;
    vector_size() -> u64;
    create_config(*mut Handle) -> u32;
    set_config(Handle, Str, Str) -> u32;
    destroy_config(*mut Handle);
    open_ext(Str, *mut Handle, Handle, *mut *mut c_char) -> u32;
    close(*mut Handle);
    connect(Handle, *mut Handle) -> u32;
    disconnect(*mut Handle);
    create_table_function() -> Handle;
    destroy_table_function(*mut Handle);
    table_function_set_name(Handle, Str);
    table_function_set_extra_info(Handle, Handle, Delete);
    table_function_set_bind(Handle, Callback);
    table_function_set_init(Handle, Callback);
    table_function_set_function(Handle, Scan);
    register_table_function(Handle, Handle) -> u32;
    bind_get_extra_info(Handle) -> Handle;
    bind_add_result_column(Handle, Str, Handle);
    bind_set_error(Handle, Str);
    create_logical_type(u32) -> Handle;
    destroy_logical_type(*mut Handle);
    init_set_max_threads(Handle, u64);
    function_get_extra_info(Handle) -> Handle;
    function_set_error(Handle, Str);
    data_chunk_get_column_count(Handle) -> u64;
    data_chunk_get_vector(Handle, u64) -> Handle;
    data_chunk_get_size(Handle) -> u64;
    data_chunk_set_size(Handle, u64);
    vector_get_data(Handle) -> Handle;
    vector_get_validity(Handle) -> *mut u64;
    query(Handle, Str, *mut QueryResult) -> u32;
    destroy_result(*mut QueryResult);
    column_type(*mut QueryResult, u64) -> u32;
    column_count(*mut QueryResult) -> u64;
    fetch_chunk(QueryResult) -> Handle;
    destroy_data_chunk(*mut Handle);
    result_error(*mut QueryResult) -> Str;
}

// Keep the first successfully loaded library resident. Callbacks have to use
// that same library to recover their extra_info from DuckDB's opaque handles.
pub(super) static API: OnceLock<Api> = OnceLock::new();

pub(super) fn api() -> Result<&'static Api> {
    let path = PathBuf::from(
        std::env::var_os("DUCKDB_LIBRARY")
            .context("set DUCKDB_LIBRARY to a trusted absolute path")?,
    );
    ensure!(
        path.is_absolute(),
        "DUCKDB_LIBRARY must be an absolute path"
    );
    let api = if let Some(api) = API.get() {
        api
    } else {
        let loaded = unsafe { Api::load(path.clone()) }?;
        API.get_or_init(|| loaded)
    };
    ensure!(
        api.path == path,
        "DUCKDB_LIBRARY changed after initialization"
    );
    Ok(api)
}
