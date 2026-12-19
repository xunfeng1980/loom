//! Zero-copy Arrow C Data export for the L2S1 interpreter.

use std::ffi::c_char;

use arrow_array::ffi::{FFI_ArrowArray, FFI_ArrowSchema};
use arrow_array::{Array, RecordBatch, StructArray};

use super::{
    catalog, entry, lock, optional_input_slice, programs, record_batch, FfiError, LoomL2S1Handle,
    LoomRunLimits, LOOM_L2S1_INVALID_HANDLE, LOOM_L2S1_OK, LOOM_L2S1_RUN_ERROR,
};

fn export_batch(batch: RecordBatch) -> Result<(FFI_ArrowArray, FFI_ArrowSchema), FfiError> {
    let schema = FFI_ArrowSchema::try_from(batch.schema().as_ref()).map_err(|error| {
        FfiError::new(
            LOOM_L2S1_RUN_ERROR,
            format!("Arrow C Data schema export failed: {error}"),
        )
    })?;
    let root = StructArray::from(batch);
    let array = FFI_ArrowArray::new(&root.to_data());
    Ok((array, schema))
}

fn release_array(array: *mut FFI_ArrowArray) {
    if array.is_null() {
        return;
    }
    let release = unsafe { (*array).release.take() };
    if let Some(release) = release {
        unsafe { release(array) };
    }
}

fn release_schema(schema: *mut FFI_ArrowSchema) {
    if schema.is_null() {
        return;
    }
    let release = unsafe { (*schema).release.take() };
    if let Some(release) = release {
        unsafe { release(schema) };
    }
}

/// Execute L2S1 and return one Arrow C Data struct array with one child per
/// result column. Array buffers are shared with the interpreter's RecordBatch.
///
/// On failure both outputs are initialized to released/empty values. On success
/// the caller owns both roots and must release them with
/// `loom_l2s1_free_carray`, or move them to an Arrow consumer and release the
/// moved values according to the Arrow C Data Interface. Releasing either root
/// recursively releases its children.
///
/// # Safety
/// Handle must be a live token returned by `loom_l2s1_load`. Input strings and
/// buffers must be readable for their stated extents. Limits and output slots
/// must be valid, disjoint from each other and all inputs, and must not contain
/// live Arrow values. No other thread may access the outputs during this call.
#[no_mangle]
pub unsafe extern "C" fn loom_l2s1_run_carray(
    handle: *const LoomL2S1Handle,
    table_name: *const c_char,
    input_bytes: *const u8,
    input_len: usize,
    limits: *const LoomRunLimits,
    out_array: *mut FFI_ArrowArray,
    out_schema: *mut FFI_ArrowSchema,
) -> i32 {
    entry(|| {
        if !out_array.is_null() {
            unsafe { out_array.write(FFI_ArrowArray::empty()) };
        }
        if !out_schema.is_null() {
            unsafe { out_schema.write(FFI_ArrowSchema::empty()) };
        }
        if out_array.is_null() || out_schema.is_null() {
            return Err(FfiError::invalid("output pointers must not be NULL"));
        }
        if handle.is_null() {
            return Err(FfiError::new(LOOM_L2S1_INVALID_HANDLE, "handle is NULL"));
        }
        if limits.is_null() {
            return Err(FfiError::invalid("limits is NULL"));
        }
        let limits = unsafe { *limits }.into_core()?;
        let input = unsafe { optional_input_slice(input_bytes, input_len) }?;
        let program = lock(programs())
            .get(&(handle as usize))
            .cloned()
            .ok_or_else(|| {
                FfiError::new(LOOM_L2S1_INVALID_HANDLE, "handle is closed or invalid")
            })?;
        let catalog = catalog(&program, table_name, input)?;
        let rows = program
            .run(&catalog, &limits)
            .map_err(|error| FfiError::run(error.to_string()))?;
        let (array, schema) = export_batch(record_batch(&program, &rows)?)?;
        unsafe {
            out_array.write(array);
            out_schema.write(schema);
        }
        Ok(())
    })
    .map(|_| LOOM_L2S1_OK)
    .unwrap_or_else(|code| code)
}

/// Release Arrow C Data roots returned by `loom_l2s1_run_carray`.
///
/// Each root's Arrow release callback recursively releases its children and
/// owned buffers. NULL roots and roots already released or moved are no-ops, so
/// repeated calls are safe. The roots must not be accessed concurrently.
///
/// # Safety
/// Each non-NULL pointer must point to a valid Arrow C Data root initialized by
/// `loom_l2s1_run_carray`, or to a root whose ownership was moved by an Arrow
/// consumer. Passing any other pointer is invalid.
#[no_mangle]
pub unsafe extern "C" fn loom_l2s1_free_carray(
    array: *mut FFI_ArrowArray,
    schema: *mut FFI_ArrowSchema,
) -> i32 {
    entry(|| {
        release_array(array);
        release_schema(schema);
        Ok(())
    })
    .map(|_| LOOM_L2S1_OK)
    .unwrap_or_else(|code| code)
}
