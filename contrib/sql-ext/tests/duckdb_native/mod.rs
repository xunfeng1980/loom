//! Synchronous DuckDB table scan over a borrowed decoder. Only the dynamically
//! loaded API is shared between queries. The database, registration and scan
//! are all private to one invocation of execute.
mod ffi;

use anyhow::{anyhow, ensure, Context, Result};
use ffi::{api, Api, Handle, QueryResult, API, BIGINT, DOUBLE, INTEGER};
use loom_jit::Cell;
use std::{
    ffi::{c_char, CString},
    panic::{catch_unwind, AssertUnwindSafe},
    ptr::{from_ref, null, null_mut},
    slice,
    sync::Mutex,
};

pub(crate) enum Vector<'a> {
    I32(&'a mut [i32]),
    I64(&'a mut [i64]),
}

pub(super) fn vector_size() -> Result<usize> {
    let n = usize::try_from(unsafe { (api()?.vector_size)() })?;
    ensure!(
        n > 0 && n <= isize::MAX as usize / 8,
        "invalid DuckDB vector size"
    );
    Ok(n)
}

// The paired C destructor takes the address of the handle and clears it.
// Initialize each out parameter before use, including on failure paths.
struct Owned<T>(T, unsafe extern "C" fn(*mut T));
impl<T> Drop for Owned<T> {
    fn drop(&mut self) {
        unsafe { (self.1)(&mut self.0) }
    }
}

type Fill<'a> = dyn FnMut(usize, &mut [Vector<'_>]) -> Result<()> + Send + 'a;
struct Source<'a> {
    wide: &'a [bool],
    rows: usize,
    offset: usize,
    batch: usize,
    fill: &'a mut Fill<'a>,
    status: std::thread::Result<Result<()>>,
}

impl Source<'_> {
    unsafe fn bind(&self, api: &Api, info: Handle) -> Result<()> {
        for (i, &wide) in self.wide.iter().enumerate() {
            let name = CString::new(format!("c{i}"))?;
            let ty = Owned(
                (api.create_logical_type)(if wide { BIGINT } else { INTEGER }),
                api.destroy_logical_type,
            );
            ensure!(!ty.0.is_null(), "could not create DuckDB input type");
            (api.bind_add_result_column)(info, name.as_ptr(), ty.0);
        }
        // Never supply exact statistics. Even COUNT(*) has to visit every
        // record so a malformed field cannot escape validation.
        Ok(())
    }

    unsafe fn next(&mut self, api: &Api, chunk: Handle) -> Result<()> {
        let n = self.batch.min(self.rows - self.offset);
        if n > 0 {
            ensure!(
                (api.data_chunk_get_column_count)(chunk) == self.wide.len() as u64,
                "unexpected DuckDB input schema"
            );
            let mut vectors = Vec::with_capacity(self.wide.len());
            for (i, &wide) in self.wide.iter().enumerate() {
                let vector = (api.data_chunk_get_vector)(chunk, i as u64);
                ensure!(!vector.is_null(), "missing DuckDB input vector");
                let data = (api.vector_get_data)(vector);
                ensure!(!data.is_null(), "missing DuckDB input data");
                // SAFETY: projection pushdown is off. Each column has distinct,
                // aligned, writable storage for vector_size() values of its
                // bound type. Initialize before creating any Rust references.
                vectors.push(if wide {
                    data.cast::<i64>().write_bytes(0, n);
                    Vector::I64(slice::from_raw_parts_mut(data.cast(), n))
                } else {
                    data.cast::<i32>().write_bytes(0, n);
                    Vector::I32(slice::from_raw_parts_mut(data.cast(), n))
                });
            }
            (self.fill)(self.offset, &mut vectors)?;
            self.offset += n;
        }
        (api.data_chunk_set_size)(chunk, n as u64);
        Ok(())
    }
}

// DuckDB gets a shared pointer to a live Mutex<Source> for this query only.
// Keep errors and panic payloads in the caller, including their destructors.
// Only a constant NUL-terminated diagnostic goes through the C ABI.
unsafe fn callback(
    info: Handle,
    extra: Handle,
    fail: unsafe extern "C" fn(Handle, *const c_char),
    work: impl FnOnce(&mut Source<'_>) -> Result<()>,
) {
    if let Some(source) = extra.cast::<Mutex<Source<'_>>>().as_ref() {
        if let Ok(mut source) = source.lock() {
            if matches!(source.status, Ok(Ok(()))) {
                source.status = catch_unwind(AssertUnwindSafe(|| work(&mut source)));
                if matches!(source.status, Ok(Ok(()))) {
                    return;
                }
            }
        }
    }
    fail(info, c"Loom input scan failed".as_ptr());
}

unsafe extern "C" fn bind(info: Handle) {
    if let Some(api) = API.get() {
        callback(
            info,
            (api.bind_get_extra_info)(info),
            api.bind_set_error,
            |s| s.bind(api, info),
        );
    }
}

unsafe extern "C" fn init(info: Handle) {
    if let Some(api) = API.get() {
        (api.init_set_max_threads)(info, 1);
    }
}

unsafe extern "C" fn scan(info: Handle, chunk: Handle) {
    if let Some(api) = API.get() {
        callback(
            info,
            (api.function_get_extra_info)(info),
            api.function_set_error,
            |s| s.next(api, chunk),
        );
    }
}

unsafe fn aggregate(api: &Api, result: &mut QueryResult, floats: &[bool]) -> Result<Vec<Cell>> {
    ensure!(
        (api.column_count)(result) == floats.len() as u64,
        "unexpected DuckDB result width"
    );
    let chunk = Owned((api.fetch_chunk)(*result), api.destroy_data_chunk);
    ensure!(
        !chunk.0.is_null()
            && (api.data_chunk_get_size)(chunk.0) == 1
            && (api.data_chunk_get_column_count)(chunk.0) == floats.len() as u64,
        "expected one DuckDB aggregate row"
    );
    let mut row = Vec::with_capacity(floats.len());
    for (i, &float) in floats.iter().enumerate() {
        ensure!(
            (api.column_type)(result, i as u64) == if float { DOUBLE } else { BIGINT },
            "unexpected DuckDB result type"
        );
        let vector = (api.data_chunk_get_vector)(chunk.0, i as u64);
        ensure!(!vector.is_null(), "missing DuckDB result vector");
        let validity = (api.vector_get_validity)(vector);
        // Bit zero represents row zero. A null validity pointer means all valid.
        if !validity.is_null() && *validity & 1 == 0 {
            row.push(Cell::Null);
            continue;
        }
        let data = (api.vector_get_data)(vector);
        ensure!(!data.is_null(), "missing DuckDB result data");
        row.push(if float {
            Cell::double(*data.cast::<f64>())?
        } else {
            Cell::Int(*data.cast::<i64>())
        });
    }
    let more = Owned((api.fetch_chunk)(*result), api.destroy_data_chunk);
    ensure!(
        more.0.is_null() && (api.result_error)(result).is_null(),
        "expected one DuckDB aggregate row"
    );
    Ok(row)
}

fn query(api: &Api, source: &Mutex<Source<'_>>, sql: &str, floats: &[bool]) -> Result<Vec<Cell>> {
    let sql = CString::new(sql)?;
    // SAFETY: every handle is created by this API and dropped in reverse
    // dependency order. duckdb_query is synchronous and materializes only the
    // generated aggregate row. Even on failure, closing this private database
    // removes the registration before the borrow of source ends.
    unsafe {
        let mut config = Owned(null_mut(), api.destroy_config);
        ensure!(
            (api.create_config)(&mut config.0) == 0,
            "DuckDB config failed"
        );
        for (name, value) in [
            (c"threads", c"1"),
            (c"autoload_known_extensions", c"false"),
            (c"autoinstall_known_extensions", c"false"),
            // Disabling external access also locks the temporary directory.
            (c"temp_directory", c""),
            (c"enable_external_access", c"false"),
        ] {
            ensure!(
                (api.set_config)(config.0, name.as_ptr(), value.as_ptr()) == 0,
                "DuckDB rejected {name:?}"
            );
        }
        let mut db = Owned(null_mut(), api.close);
        ensure!(
            (api.open_ext)(null(), &mut db.0, config.0, null_mut()) == 0,
            "DuckDB open failed"
        );
        let mut conn = Owned(null_mut(), api.disconnect);
        ensure!(
            (api.connect)(db.0, &mut conn.0) == 0,
            "DuckDB connect failed"
        );
        // Constant folding and contradictory predicates could otherwise
        // remove the source entirely, bypassing field validation.
        let mut pragma = Owned(QueryResult::default(), api.destroy_result);
        ensure!(
            (api.query)(conn.0, c"PRAGMA disable_optimizer".as_ptr(), &mut pragma.0) == 0,
            "DuckDB optimizer configuration failed"
        );
        drop(pragma);
        let table = Owned((api.create_table_function)(), api.destroy_table_function);
        ensure!(
            !table.0.is_null(),
            "DuckDB table function allocation failed"
        );
        (api.table_function_set_name)(table.0, c"loom_input".as_ptr());
        (api.table_function_set_extra_info)(table.0, from_ref(source).cast_mut().cast(), None);
        (api.table_function_set_bind)(table.0, bind);
        (api.table_function_set_init)(table.0, init);
        (api.table_function_set_function)(table.0, scan);
        ensure!(
            (api.register_table_function)(conn.0, table.0) == 0,
            "DuckDB table registration failed"
        );
        let mut result = Owned(QueryResult::default(), api.destroy_result);
        ensure!(
            (api.query)(conn.0, sql.as_ptr(), &mut result.0) == 0,
            "DuckDB rejected the verified query"
        );
        aggregate(api, &mut result.0, floats)
    }
}

pub(super) fn execute(
    sql: &str,
    wide: &[bool],
    rows: usize,
    output_float: &[bool],
    mut fill: impl FnMut(usize, &mut [Vector<'_>]) -> Result<()> + Send,
) -> Result<Vec<Vec<Cell>>> {
    ensure!(
        !wide.is_empty() && !output_float.is_empty(),
        "empty DuckDB schema"
    );
    let source = Mutex::new(Source {
        wide,
        rows,
        offset: 0,
        batch: vector_size()?,
        fill: &mut fill,
        status: Ok(Ok(())),
    });
    let row = query(api()?, &source, sql, output_float);
    let source = source
        .into_inner()
        .ok()
        .context("DuckDB input scan failed")?;
    source
        .status
        .map_err(|_| anyhow!("panic in DuckDB input scan"))??;
    let row = row?;
    ensure!(
        source.offset == rows,
        "DuckDB did not consume all input rows"
    );
    Ok(vec![row])
}

#[cfg(test)]
mod tests;
