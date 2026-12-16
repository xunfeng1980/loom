//! Verified fixed-width scans over one pinned local file descriptor. Bind
//! checks every binding, even for COUNT(*). Execution reads only projected
//! windows, with no shared seek position or file-sized allocation.
use crate::ffi::LoomSidecarError::{self as Error, *};
use arrow::ffi::FFI_ArrowSchema;
use arrow_schema::{Field, Schema};
use loom_ir_core::{
    fixed_width,
    full_verifier::verify_l2_core,
    l2core_codec::decode_l2core_program,
    sidecar::{physical_ranges, SidecarOverlay, PHYSICAL_FEATURE},
};
use std::{
    ffi::{c_char, c_void, CStr},
    fs::{File, Metadata},
    io::{BufReader, Read},
    panic::{catch_unwind, AssertUnwindSafe},
    path::Path,
};

type Result<T> = std::result::Result<T, Error>;

struct Window {
    start_row: u64,
    offset: u64,
    rows: u64,
}

struct Column {
    width: u64,
    windows: Vec<Window>,
}

pub struct LoomScanPlan {
    file: File,
    snapshot: Metadata,
    rows: u64,
    columns: Vec<Column>,
}

impl LoomScanPlan {
    fn open(path: &Path, bytes: &[u8]) -> Result<Option<(Self, Schema)>> {
        let overlay = SidecarOverlay::decode(bytes).map_err(|_| DecodeFailed)?;
        let program = decode_l2core_program(&overlay.ir_bytes).map_err(|_| DecodeFailed)?;
        if !program
            .required_features
            .iter()
            .any(|s| s == PHYSICAL_FEATURE)
        {
            return Ok(None);
        }
        if verify_l2_core(&program).first_error().is_some() {
            return Err(VerificationFailed);
        }
        let layout = fixed_width::recognize(&program).ok_or(VerificationFailed)?;
        let file = File::open(path).map_err(|_| IoError)?;
        let snapshot = file.metadata().map_err(|_| IoError)?;
        if !snapshot.is_file() {
            return Err(IoError);
        }
        let identity = program.content_hash();
        let ranges = physical_ranges(&program, snapshot.len()).map_err(|_| VerificationFailed)?;
        if ranges.len() != overlay.bindings.len() {
            return Err(VerificationFailed);
        }
        // physical_ranges is the full file partition in increasing byte order.
        let mut reader = BufReader::with_capacity(64 * 1024, &file);
        for ((id, range), b) in ranges.into_iter().zip(overlay.bindings) {
            let len = range.end - range.start;
            if b.granule_id != id
                || b.host_data_range != (range.start, len)
                || b.ir_identity != identity
            {
                return Err(VerificationFailed);
            }
            let mut hasher = blake3::Hasher::new();
            let read =
                std::io::copy(&mut reader.by_ref().take(len), &mut hasher).map_err(|_| IoError)?;
            if read != len || b.content_hash != format!("blake3:{}", hasher.finalize()) {
                return Err(VerificationFailed);
            }
        }
        let mut columns = Vec::new();
        let mut fields = Vec::new();
        for c in layout {
            let width = c.width().map_err(|_| VerificationFailed)?;
            fields.push(Field::new(c.name, crate::l2_to_arrow(&c.ty), false));
            let mut start_row = 0;
            let windows = c
                .spans
                .into_iter()
                .map(|(offset, rows)| {
                    let window = Window {
                        start_row,
                        offset,
                        rows,
                    };
                    start_row += rows;
                    window
                })
                .collect();
            columns.push(Column { width, windows });
        }
        let plan = Self {
            file,
            snapshot,
            columns,
            rows: program.resource_budget.max_rows,
        };
        plan.check_snapshot()?;
        Ok(Some((plan, Schema::new(fields))))
    }

    // Detect in-place writes, including between PREPARE and EXECUTE. Renames
    // can never redirect reads to another inode because the descriptor is held.
    fn check_snapshot(&self) -> Result<()> {
        let now = self.file.metadata().map_err(|_| IoError)?;
        if now.len() != self.snapshot.len()
            || now.modified().map_err(|_| IoError)?
                != self.snapshot.modified().map_err(|_| IoError)?
        {
            return Err(VerificationFailed);
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            if (now.ctime(), now.ctime_nsec())
                != (self.snapshot.ctime(), self.snapshot.ctime_nsec())
            {
                return Err(VerificationFailed);
            }
        }
        Ok(())
    }

    fn read(&self, column: usize, mut row: u64, count: u64, out: &mut [u8]) -> Result<()> {
        let col = self.columns.get(column).ok_or(VerificationFailed)?;
        let end = row
            .checked_add(count)
            .filter(|&r| r <= self.rows)
            .ok_or(VerificationFailed)?;
        if count.checked_mul(col.width) != Some(out.len() as u64) {
            return Err(VerificationFailed);
        }
        let first = col.windows.partition_point(|w| w.start_row + w.rows <= row);
        let mut written = 0;
        for w in &col.windows[first..] {
            if row == end {
                break;
            }
            let stop = end.min(w.start_row + w.rows);
            let offset = w.offset + (row - w.start_row) * col.width;
            let size = ((stop - row) * col.width) as usize;
            let buf = &mut out[written..written + size];
            #[cfg(unix)]
            {
                use std::os::unix::fs::FileExt;
                self.file.read_exact_at(buf, offset).map_err(|_| IoError)?;
            }
            #[cfg(windows)]
            {
                use std::os::windows::fs::FileExt;
                let mut done = 0;
                while done < size {
                    let n = self
                        .file
                        .seek_read(&mut buf[done..], offset + done as u64)
                        .map_err(|_| IoError)?;
                    if n == 0 {
                        return Err(IoError);
                    }
                    done += n;
                }
            }
            #[cfg(target_endian = "big")]
            for value in buf.chunks_exact_mut(col.width as usize) {
                value.reverse();
            }
            written += size;
            row = stop;
        }
        if written != out.len() {
            return Err(VerificationFailed);
        }
        self.check_snapshot()
    }
}

fn status(f: impl FnOnce() -> Result<()>) -> i32 {
    catch_unwind(AssertUnwindSafe(f))
        .unwrap_or(Err(Panicked))
        .err()
        .unwrap_or(Success)
        .code()
}

/// Return an immutable physical plan, row count and Arrow C schema. Success
/// with a null plan requests the legacy interpreter for nonphysical programs.
/// # Safety
/// Supply a valid C path, readable overlay and disjoint writable outputs.
/// Release a returned schema and plan independently after use.
#[no_mangle]
pub unsafe extern "C" fn loom_scan_open(
    path: *const c_char,
    bytes: *const u8,
    len: usize,
    plan: *mut *mut LoomScanPlan,
    rows: *mut u64,
    schema: *mut c_void,
) -> i32 {
    status(|| {
        if path.is_null() || bytes.is_null() || plan.is_null() || rows.is_null() || schema.is_null()
        {
            return Err(NullPointer);
        }
        plan.write(std::ptr::null_mut());
        let path = Path::new(CStr::from_ptr(path).to_str().map_err(|_| IoError)?);
        if let Some((scan, fields)) =
            LoomScanPlan::open(path, std::slice::from_raw_parts(bytes, len))?
        {
            let arrow = FFI_ArrowSchema::try_from(&fields).map_err(|_| DecodeFailed)?;
            schema.cast::<FFI_ArrowSchema>().write(arrow);
            rows.write(scan.rows);
            plan.write(Box::into_raw(Box::new(scan)));
        }
        Ok(())
    })
}

/// Fill one non-null fixed-width vector. Concurrent reads may share a plan.
/// # Safety
/// The plan must remain live. Output must contain exactly len writable bytes
/// and must not alias the plan or any other active vector.
#[no_mangle]
pub unsafe extern "C" fn loom_scan_read(
    plan: *const LoomScanPlan,
    column: usize,
    row: u64,
    count: u64,
    out: *mut u8,
    len: usize,
) -> i32 {
    status(|| {
        if plan.is_null() || out.is_null() {
            return Err(NullPointer);
        }
        if len > isize::MAX as usize {
            return Err(VerificationFailed);
        }
        // DuckDB's vector storage may be uninitialized before the first read.
        out.write_bytes(0, len);
        (*plan).read(column, row, count, std::slice::from_raw_parts_mut(out, len))
    })
}

/// # Safety
/// Pass null or the unique plan from loom_scan_open after all readers finish.
#[no_mangle]
pub unsafe extern "C" fn loom_scan_close(plan: *mut LoomScanPlan) {
    if !plan.is_null() {
        let _ = catch_unwind(AssertUnwindSafe(|| drop(Box::from_raw(plan))));
    }
}
