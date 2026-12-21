//! C ABI entry points for typed Loom sidecars.
//!
//! Every public entry point contains panics at the C boundary. Execution is
//! provided by the typed Indexed/FixedWidth readers and bounded DecodeScan;
//! alternate physical verification, routing and interpreter fallback are retired.
//!
//! # Error codes
//!
//! | Code | Name               | Meaning                                      |
//! |------|--------------------|----------------------------------------------|
//! | 0    | Success            | Operation completed successfully             |
//! | 1    | NullPointer        | A required pointer argument is null          |
//! | 2    | IoError            | File I/O or path resolution failed           |
//! | 3    | DecodeFailed       | Malformed or unsupported sidecar data        |
//! | 4    | Panicked           | A Rust panic was caught at the FFI boundary  |
//! | 5    | NoSidecar          | No Loom sidecar found in the host file       |
//! | 6    | VerificationFailed | Typed plan or host binding validation failed |
//! | 7    | BackendUnavailable | Explicit JIT adapter or backend is unsupported |
//! | 8    | ExecutionFailed    | Explicit JIT execution or result export failed |

use std::ffi::{c_char, CStr, CString};
use std::panic::{self, AssertUnwindSafe};
use std::path::Path;

use loom_ir_core::sidecar::SidecarOverlay;
use loom_parquet_ingress::sidecar_parquet::extract_sidecar_from_parquet_metadata;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(i32)]
pub(crate) enum LoomSidecarError {
    Success = 0,
    NullPointer = 1,
    IoError = 2,
    DecodeFailed = 3,
    Panicked = 4,
    NoSidecar = 5,
    VerificationFailed = 6,
    BackendUnavailable = 7,
    ExecutionFailed = 8,
}

impl LoomSidecarError {
    pub(crate) fn code(self) -> i32 {
        self as i32
    }
}

/// Extract a typed Indexed sidecar from an adjacent file or Parquet metadata.
///
/// On success, the encoded sidecar bytes are returned through
/// `out_bytes`/`out_len`. Release them with [`loom_free_bytes`].
///
/// # Safety
///
/// The path must be a valid C string. Both output pointers must be writable
/// and disjoint.
#[no_mangle]
pub unsafe extern "C" fn loom_extract(
    file_path: *const c_char,
    out_bytes: *mut *mut u8,
    out_len: *mut usize,
) -> i32 {
    if file_path.is_null() || out_bytes.is_null() || out_len.is_null() {
        return LoomSidecarError::NullPointer.code();
    }

    let result = panic::catch_unwind(AssertUnwindSafe(|| {
        let path_str = CStr::from_ptr(file_path).to_string_lossy();
        let path = Path::new(path_str.as_ref());
        let external_path = format!("{}.substrait", path.display());
        let external = Path::new(&external_path);
        if external.exists() {
            let raw = std::fs::read(external).map_err(|_| LoomSidecarError::IoError)?;
            SidecarOverlay::decode(&raw).map_err(|_| LoomSidecarError::DecodeFailed)?;
            return Ok(raw);
        }

        let file = std::fs::File::open(path).map_err(|_| LoomSidecarError::IoError)?;
        let builder = parquet::arrow::arrow_reader::ParquetRecordBatchReaderBuilder::try_new(file)
            .map_err(|_| LoomSidecarError::IoError)?;
        let overlay = extract_sidecar_from_parquet_metadata(builder.metadata())
            .map_err(|_| LoomSidecarError::DecodeFailed)?
            .ok_or(LoomSidecarError::NoSidecar)?;
        overlay.encode().map_err(|_| LoomSidecarError::DecodeFailed)
    }));

    match result {
        Ok(Ok(encoded)) => {
            let boxed = encoded.into_boxed_slice();
            let (ptr, len) = (boxed.as_ptr(), boxed.len());
            std::mem::forget(boxed);
            unsafe {
                std::ptr::write(out_bytes, ptr as *mut u8);
                std::ptr::write(out_len, len);
            }
            LoomSidecarError::Success.code()
        }
        Ok(Err(error)) => error.code(),
        Err(_) => LoomSidecarError::Panicked.code(),
    }
}

/// Free a byte buffer returned by [`loom_extract`] or another Loom C API.
///
/// # Safety
///
/// A non-null pointer and length must identify a live allocation returned by
/// Loom. Free it exactly once.
#[no_mangle]
pub unsafe extern "C" fn loom_free_bytes(ptr: *mut u8, len: usize) -> i32 {
    if ptr.is_null() {
        return LoomSidecarError::NullPointer.code();
    }
    panic::catch_unwind(AssertUnwindSafe(|| unsafe {
        let _ = Vec::from_raw_parts(ptr, len, len);
    }))
    .map(|_| LoomSidecarError::Success.code())
    .unwrap_or_else(|_| LoomSidecarError::Panicked.code())
}

/// Free a C string returned by a Loom C API.
///
/// # Safety
///
/// A non-null pointer must identify a live C string returned by Loom. Free it
/// exactly once.
#[no_mangle]
pub unsafe extern "C" fn loom_free_cstr(ptr: *mut c_char) -> i32 {
    if ptr.is_null() {
        return LoomSidecarError::NullPointer.code();
    }
    panic::catch_unwind(AssertUnwindSafe(|| unsafe {
        let _ = CString::from_raw(ptr);
    }))
    .map(|_| LoomSidecarError::Success.code())
    .unwrap_or_else(|_| LoomSidecarError::Panicked.code())
}
