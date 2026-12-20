//! Zero-copy Arrow C Data export for L2S1 execution.

use std::ffi::c_char;

use arrow_array::ffi::{FFI_ArrowArray, FFI_ArrowSchema};
use arrow_array::{Array, RecordBatch, StructArray};

use super::{
    catalog, entry, lock, optional_input_slice, programs, record_batch, result_schema, FfiError,
    LoomBackend, LoomL2S1Handle, LoomRunLimits, LOOM_L2S1_INVALID_HANDLE, LOOM_L2S1_OK,
    LOOM_L2S1_RUN_ERROR,
};

pub(crate) fn export_batch(
    batch: RecordBatch,
) -> Result<(FFI_ArrowArray, FFI_ArrowSchema), FfiError> {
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

#[allow(clippy::too_many_arguments)]
fn run_carray_impl(
    handle: *const LoomL2S1Handle,
    table_name: *const c_char,
    input_bytes: *const u8,
    input_len: usize,
    backend: LoomBackend,
    limits: *const LoomRunLimits,
    out_array: *mut FFI_ArrowArray,
    out_schema: *mut FFI_ArrowSchema,
    out_backend: *mut LoomBackend,
    out_steps: *mut u64,
    out_output_cells: *mut u64,
    out_output_bytes: *mut u64,
) -> Result<(), FfiError> {
    if !out_array.is_null() {
        unsafe { out_array.write(FFI_ArrowArray::empty()) };
    }
    if !out_schema.is_null() {
        unsafe { out_schema.write(FFI_ArrowSchema::empty()) };
    }
    for output in [out_steps, out_output_cells, out_output_bytes] {
        if !output.is_null() {
            unsafe { output.write(0) };
        }
    }
    if out_array.is_null() || out_schema.is_null() {
        return Err(FfiError::invalid("output pointers must not be NULL"));
    }
    let usage_outputs = [out_steps, out_output_cells, out_output_bytes];
    if usage_outputs.iter().any(|output| !output.is_null())
        && usage_outputs.iter().any(|output| output.is_null())
    {
        return Err(FfiError::invalid(
            "usage output pointers must all be NULL or all be writable",
        ));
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
        .ok_or_else(|| FfiError::new(LOOM_L2S1_INVALID_HANDLE, "handle is closed or invalid"))?;
    super::check_input_budget(input, &limits)?;
    let catalog = catalog(&program, table_name, input)?;
    let bound = program.bind(&catalog)?;
    let execution = bound.run_with_backend(backend.into_core(), &limits)?;
    let actual = LoomBackend::from_core(execution.backend)?;
    let usage = if out_steps.is_null() {
        None
    } else {
        let usage = bound.execution_usage(&execution)?;
        Some((
            u64::try_from(usage.steps).map_err(|_| FfiError::run("step usage does not fit u64"))?,
            u64::try_from(usage.output_cells)
                .map_err(|_| FfiError::run("output cell usage does not fit u64"))?,
            u64::try_from(usage.output_bytes)
                .map_err(|_| FfiError::run("output byte usage does not fit u64"))?,
        ))
    };
    let (array, schema) = export_batch(record_batch(&program, &execution.rows)?)?;
    unsafe {
        out_array.write(array);
        out_schema.write(schema);
        if !out_backend.is_null() {
            out_backend.write(actual);
        }
        if let Some((steps, output_cells, output_bytes)) = usage {
            out_steps.write(steps);
            out_output_cells.write(output_cells);
            out_output_bytes.write(output_bytes);
        }
    }
    Ok(())
}

/// Execute L2S1 with automatic JIT selection and return one Arrow C Data struct
/// array with one child per result column. Plans without JIT support fail with
/// `backend_unavailable`.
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
        run_carray_impl(
            handle,
            table_name,
            input_bytes,
            input_len,
            LoomBackend::LOOM_BACKEND_AUTO,
            limits,
            out_array,
            out_schema,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        )
    })
    .map(|_| LOOM_L2S1_OK)
    .unwrap_or_else(|code| code)
}

/// Execute with an explicit backend or automatic selection and return Arrow C
/// Data. Explicit JIT failures are returned without a backend fallback.
/// `out_backend` is optional and receives the executor that produced the rows
/// on success.
///
/// # Safety
/// The same pointer requirements as `loom_l2s1_run_carray` apply. `out_backend`
/// must be NULL or writable and disjoint from the other outputs.
#[no_mangle]
pub unsafe extern "C" fn loom_l2s1_run_carray_backend(
    handle: *const LoomL2S1Handle,
    table_name: *const c_char,
    input_bytes: *const u8,
    input_len: usize,
    backend: LoomBackend,
    limits: *const LoomRunLimits,
    out_array: *mut FFI_ArrowArray,
    out_schema: *mut FFI_ArrowSchema,
    out_backend: *mut LoomBackend,
) -> i32 {
    entry(|| {
        run_carray_impl(
            handle,
            table_name,
            input_bytes,
            input_len,
            backend,
            limits,
            out_array,
            out_schema,
            out_backend,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        )
    })
    .map(|_| LOOM_L2S1_OK)
    .unwrap_or_else(|code| code)
}

/// Return the fixed-record JIT budget upper bound for this exact input. Steps
/// are the runtime's input charge; output cells and bytes assume every row is
/// accepted. No plan operators are executed.
///
/// # Safety
/// Handle and input follow `loom_l2s1_run_carray`. All three usage outputs must
/// be writable and disjoint from the input and each other.
#[no_mangle]
pub unsafe extern "C" fn loom_l2s1_usage_upper(
    handle: *const LoomL2S1Handle,
    table_name: *const c_char,
    input_bytes: *const u8,
    input_len: usize,
    backend: LoomBackend,
    out_steps: *mut u64,
    out_output_cells: *mut u64,
    out_output_bytes: *mut u64,
) -> i32 {
    entry(|| {
        for output in [out_steps, out_output_cells, out_output_bytes] {
            if !output.is_null() {
                unsafe { output.write(0) };
            }
        }
        if out_steps.is_null() || out_output_cells.is_null() || out_output_bytes.is_null() {
            return Err(FfiError::invalid("usage output pointers must not be NULL"));
        }
        if handle.is_null() {
            return Err(FfiError::new(LOOM_L2S1_INVALID_HANDLE, "handle is NULL"));
        }
        let input = unsafe { optional_input_slice(input_bytes, input_len) }?;
        let program = lock(programs())
            .get(&(handle as usize))
            .cloned()
            .ok_or_else(|| {
                FfiError::new(LOOM_L2S1_INVALID_HANDLE, "handle is closed or invalid")
            })?;
        let catalog = catalog(&program, table_name, input)?;
        let usage = program.bind(&catalog)?.usage_upper(backend.into_core())?;
        unsafe {
            out_steps.write(
                u64::try_from(usage.steps)
                    .map_err(|_| FfiError::run("step usage does not fit u64"))?,
            );
            out_output_cells.write(
                u64::try_from(usage.output_cells)
                    .map_err(|_| FfiError::run("output cell usage does not fit u64"))?,
            );
            out_output_bytes.write(
                u64::try_from(usage.output_bytes)
                    .map_err(|_| FfiError::run("output byte usage does not fit u64"))?,
            );
        }
        Ok(())
    })
    .map(|_| LOOM_L2S1_OK)
    .unwrap_or_else(|code| code)
}

/// Execute with an explicit backend and return Arrow C Data plus the runtime's
/// actual step, output-cell and output-byte budget charges.
///
/// # Safety
/// The same requirements as `loom_l2s1_run_carray_backend` apply. All three
/// usage outputs must be writable and disjoint from every other argument.
#[no_mangle]
pub unsafe extern "C" fn loom_l2s1_run_carray_backend_usage(
    handle: *const LoomL2S1Handle,
    table_name: *const c_char,
    input_bytes: *const u8,
    input_len: usize,
    backend: LoomBackend,
    limits: *const LoomRunLimits,
    out_array: *mut FFI_ArrowArray,
    out_schema: *mut FFI_ArrowSchema,
    out_backend: *mut LoomBackend,
    out_steps: *mut u64,
    out_output_cells: *mut u64,
    out_output_bytes: *mut u64,
) -> i32 {
    entry(|| {
        run_carray_impl(
            handle,
            table_name,
            input_bytes,
            input_len,
            backend,
            limits,
            out_array,
            out_schema,
            out_backend,
            out_steps,
            out_output_cells,
            out_output_bytes,
        )
    })
    .map(|_| LOOM_L2S1_OK)
    .unwrap_or_else(|code| code)
}

/// Export the result schema without binding or executing input. On failure the
/// output is initialized to a released/empty value. On success release it with
/// `loom_l2s1_free_carray(NULL, out_schema)` or move it to an Arrow consumer.
///
/// # Safety
/// Handle must be a live token returned by `loom_l2s1_load`. `out_schema` must
/// be writable and must not contain a live Arrow value.
#[no_mangle]
pub unsafe extern "C" fn loom_l2s1_export_schema(
    handle: *const LoomL2S1Handle,
    out_schema: *mut FFI_ArrowSchema,
) -> i32 {
    entry(|| {
        if !out_schema.is_null() {
            unsafe { out_schema.write(FFI_ArrowSchema::empty()) };
        }
        if out_schema.is_null() {
            return Err(FfiError::invalid("out_schema must not be NULL"));
        }
        if handle.is_null() {
            return Err(FfiError::new(LOOM_L2S1_INVALID_HANDLE, "handle is NULL"));
        }
        let program = lock(programs())
            .get(&(handle as usize))
            .cloned()
            .ok_or_else(|| {
                FfiError::new(LOOM_L2S1_INVALID_HANDLE, "handle is closed or invalid")
            })?;
        let schema = FFI_ArrowSchema::try_from(&result_schema(&program)?).map_err(|error| {
            FfiError::new(
                LOOM_L2S1_RUN_ERROR,
                format!("Arrow C Data schema export failed: {error}"),
            )
        })?;
        unsafe { out_schema.write(schema) };
        Ok(())
    })
    .map(|_| LOOM_L2S1_OK)
    .unwrap_or_else(|code| code)
}

/// Release Arrow C Data roots returned by the L2S1 C Data APIs.
///
/// Each root's Arrow release callback recursively releases its children and
/// owned buffers. NULL roots and roots already released or moved are no-ops, so
/// repeated calls are safe. The roots must not be accessed concurrently.
///
/// # Safety
/// Each non-NULL pointer must point to a valid Arrow C Data root initialized by
/// `loom_l2s1_run_carray`, `loom_l2s1_run_carray_backend` or
/// `loom_l2s1_export_schema`, or to a root whose ownership was moved by an
/// Arrow consumer. Passing any other pointer is invalid.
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

/// Consume a global aggregate stream at EOF. Export its single final batch
/// only after the entire stream has succeeded. The token is consumed on error.
///
/// # Safety
/// Both outputs must be writable, uninitialized and disjoint. Import or free
/// both Arrow roots after success. Never use a consumed stream again.
#[no_mangle]
pub unsafe extern "C" fn loom_l2s1_stream_finish_carray(
    handle: *mut super::LoomL2S1StreamHandle,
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
        let session = lock(super::streams())
            .remove(&(handle as usize))
            .ok_or_else(|| {
                FfiError::new(
                    LOOM_L2S1_INVALID_HANDLE,
                    "stream handle is closed or invalid",
                )
            })?;
        if out_array.is_null() || out_schema.is_null() {
            return Err(FfiError::invalid("output pointers must not be NULL"));
        }
        let mut session = lock(&session);
        if session.poisoned {
            return Err(FfiError::run("stream is poisoned"));
        }
        let program = session.owners.program();
        let stream = session
            .stream
            .take()
            .ok_or_else(|| FfiError::run("stream already consumed"))?;
        let mut rows = None;
        stream.finish(|execution| {
            if rows.replace(execution.rows).is_some() {
                return Err(std::io::Error::other("expected one final aggregate"));
            }
            Ok(())
        })?;
        let rows = rows.ok_or_else(|| FfiError::run("missing final aggregate"))?;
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
