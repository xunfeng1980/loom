//! Single-threaded DuckDB C table function. Engines are thread-affine and
//! live in the owning scan. A callback on any other thread fails closed.
use crate::{native::word, scan::Scan};
use anyhow::{anyhow, ensure, Result};
use libduckdb_sys::*;
use std::{
    cell::RefCell,
    ffi::{CStr, CString},
    ptr,
    rc::Rc,
    time::Instant,
};

type Handle = Rc<RefCell<Scan>>;
thread_local! {static ACTIVE:RefCell<Option<Handle>>=const {RefCell::new(None)};}

unsafe extern "C" fn bind(info: duckdb_bind_info) {
    for (name, kind) in [
        (c"day_no", DUCKDB_TYPE_DUCKDB_TYPE_INTEGER),
        (c"late", DUCKDB_TYPE_DUCKDB_TYPE_BOOLEAN),
        (c"carrier", DUCKDB_TYPE_DUCKDB_TYPE_VARCHAR),
        (c"origin", DUCKDB_TYPE_DUCKDB_TYPE_VARCHAR),
        (c"dest", DUCKDB_TYPE_DUCKDB_TYPE_VARCHAR),
    ] {
        let mut ty = duckdb_create_logical_type(kind);
        duckdb_bind_add_result_column(info, name.as_ptr(), ty);
        duckdb_destroy_logical_type(&mut ty);
    }
}
unsafe extern "C" fn init(info: duckdb_init_info) {
    duckdb_init_set_max_threads(info, 1);
}

unsafe extern "C" fn scan(info: duckdb_function_info, out: duckdb_data_chunk) {
    let outcome = std::panic::catch_unwind(|| {
        ACTIVE.with(|cell| -> Result<()> {
            let active = cell.borrow();
            let handle = active
                .as_ref()
                .ok_or_else(|| anyhow!("inactive flight scan"))?;
            let mut state = handle.try_borrow_mut()?;
            let Some((batch, buffers, start)) = state.current()? else {
                duckdb_data_chunk_set_size(out, 0);
                return Ok(());
            };
            let t = Instant::now();
            let n = (batch.rows - start).min(duckdb_vector_size() as usize);
            // DuckDB provides flat vectors of at least vector_size() elements,
            // according to the five types declared in bind(). Strings are copied.
            let days = duckdb_vector_get_data(duckdb_data_chunk_get_vector(out, 0)).cast::<u8>();
            let flags = duckdb_vector_get_data(duckdb_data_chunk_get_vector(out, 1)).cast::<bool>();
            let day_bytes = &buffers[0][4 * start..4 * (start + n)];
            ptr::copy_nonoverlapping(day_bytes.as_ptr(), days, day_bytes.len());
            for (i, &flag) in buffers[1][start..start + n].iter().enumerate() {
                ensure!(matches!(flag, b'O' | b'F'), "invalid status");
                flags.add(i).write(flag == b'F');
            }
            let strings = &buffers[2];
            for (c, layout) in batch.strings.iter().enumerate() {
                let vector = duckdb_data_chunk_get_vector(out, 2 + c as u64);
                let data = &strings[layout.payload..layout.payload + layout.len];
                for i in 0..n {
                    let row = start + i;
                    ensure!(
                        strings[layout.valid + row / 8] & (1 << (row % 8)) != 0,
                        "unexpected NULL"
                    );
                    let loc = layout.offsets + 4 * row;
                    let s = &data[word(strings, loc)..word(strings, loc + 4)];
                    duckdb_vector_assign_string_element_len(
                        vector,
                        i as u64,
                        s.as_ptr().cast(),
                        s.len() as u64,
                    );
                }
            }
            duckdb_data_chunk_set_size(out, n as u64);
            state.pos += n;
            state.times.bridge += t.elapsed().as_nanos();
            Ok(())
        })
    });
    let error = match outcome {
        Ok(Ok(())) => return,
        Ok(Err(e)) => e.to_string(),
        Err(_) => "flight scan panicked".into(),
    };
    let msg = CString::new(error).unwrap_or_default();
    duckdb_function_set_error(info, msg.as_ptr());
}

pub struct Database {
    db: duckdb_database,
    con: duckdb_connection,
}
struct ResultSet(duckdb_result);
impl Drop for ResultSet {
    fn drop(&mut self) {
        unsafe {
            duckdb_destroy_result(&mut self.0);
        }
    }
}
impl Drop for Database {
    fn drop(&mut self) {
        unsafe {
            if !self.con.is_null() {
                duckdb_disconnect(&mut self.con);
            }
            if !self.db.is_null() {
                duckdb_close(&mut self.db);
            }
        }
    }
}

impl Database {
    pub fn open() -> Result<Self> {
        let mut d = Self {
            db: ptr::null_mut(),
            con: ptr::null_mut(),
        };
        // The C API copies function definitions into the connection catalog.
        unsafe {
            ensure!(
                CStr::from_ptr(duckdb_library_version()) == c"v1.5.3",
                "expected DuckDB 1.5.3"
            );
            ensure!(
                duckdb_open(ptr::null(), &mut d.db) == duckdb_state_DuckDBSuccess,
                "open failed"
            );
            ensure!(
                duckdb_connect(d.db, &mut d.con) == duckdb_state_DuckDBSuccess,
                "connect failed"
            );
            let mut f = duckdb_create_table_function();
            duckdb_table_function_set_name(f, c"flight_scan".as_ptr());
            duckdb_table_function_set_bind(f, Some(bind));
            duckdb_table_function_set_init(f, Some(init));
            duckdb_table_function_set_function(f, Some(scan));
            let status = duckdb_register_table_function(d.con, f);
            duckdb_destroy_table_function(&mut f);
            ensure!(status == duckdb_state_DuckDBSuccess, "registration failed");
        }
        d.query("SET threads=1", None)?;
        Ok(d)
    }

    pub fn query(&self, sql: &str, handle: Option<&Handle>) -> Result<Vec<Vec<String>>> {
        let text = CString::new(sql)?;
        // Keep the scan active only for the synchronous materialized query.
        // ResultSet owns all returned objects through conversion and errors.
        unsafe {
            let mut result = ResultSet(std::mem::zeroed());
            let r = &mut result.0;
            ACTIVE.with(|cell| cell.replace(handle.cloned()));
            let rc = duckdb_query(self.con, text.as_ptr(), r);
            ACTIVE.with(|cell| cell.take());
            if rc != duckdb_state_DuckDBSuccess {
                let p = duckdb_result_error(r);
                ensure!(!p.is_null(), "DuckDB query failed");
                return Err(anyhow!("{}", CStr::from_ptr(p).to_string_lossy()));
            }
            let mut rows = Vec::new();
            for i in 0..duckdb_row_count(r) {
                let mut row = Vec::new();
                for j in 0..duckdb_column_count(r) {
                    let p = duckdb_value_varchar(r, j, i);
                    ensure!(!p.is_null(), "unexpected NULL in result");
                    row.push(CStr::from_ptr(p).to_string_lossy().into_owned());
                    duckdb_free(p.cast());
                }
                rows.push(row);
            }
            Ok(rows)
        }
    }
}
