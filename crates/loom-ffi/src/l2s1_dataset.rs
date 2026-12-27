//! Synchronous dataset transport for hosts that own their filesystem. The
//! runtime requests only metadata until the plan is admitted. No file path,
//! archive offset, or callback survives either call.
use super::{
    arrow_schema_for, batch_with_schema, entry, host_policy, l2s1_carray::export_batch, FfiError,
    LoomRunLimits, LoomStreamOptions, LOOM_L2S1_OK,
};
use arrow_array::ffi::{FFI_ArrowArray, FFI_ArrowSchema};
use arrow_schema::Schema;
use loom_runtime::{dataset::Dataset, HostPolicy, RunLimits, StreamOptions};
use std::ffi::c_void;
use std::io::{self, Read};

type ReadFn = unsafe extern "C" fn(context: *mut c_void, dest: *mut u8, capacity: usize) -> isize;

/// One freshly authorized, unbuffered source, positioned at byte zero.
/// The callback returns bytes copied, zero for EOF, or a negative error.
/// It must not read ahead, unwind, keep pointers, or write outside dest.
/// NULL stream selects buffered JIT. A stream requires a global aggregate.
#[repr(C)]
pub struct LoomDatasetSource {
    pub read:
        Option<unsafe extern "C" fn(context: *mut c_void, dest: *mut u8, capacity: usize) -> isize>,
    pub context: *mut c_void,
    pub limits: LoomRunLimits,
    pub stream: *const LoomStreamOptions,
    pub policy_bytes: *const u8,
    pub policy_len: usize,
}

/// Unauthenticated metadata used to detect changes between binding and
/// execution. The payload digest is checked only on successful execution.
#[repr(C)]
#[derive(Clone, Copy, Default, Eq, PartialEq)]
pub struct LoomDatasetBinding {
    pub plan_blake3: [u8; 32],
    pub input_blake3: [u8; 32],
    pub input_bytes: u64,
}

struct HostReader<'a> {
    read: ReadFn,
    source: &'a LoomDatasetSource,
}

impl Read for HostReader<'_> {
    fn read(&mut self, dest: &mut [u8]) -> io::Result<usize> {
        if dest.is_empty() {
            return Ok(0);
        }
        // SAFETY: open() borrows a synchronous source for this call only.
        // dest is exclusively writable for exactly the advertised length.
        let count = unsafe { (self.read)(self.source.context, dest.as_mut_ptr(), dest.len()) };
        if count < 0 || count as usize > dest.len() {
            return Err(io::Error::other("host dataset read failed"));
        }
        Ok(count as usize)
    }
}

struct Request<'a> {
    data: Dataset<HostReader<'a>>,
    policy: HostPolicy,
    limits: RunLimits,
    stream: Option<StreamOptions>,
    binding: LoomDatasetBinding,
    schema: Schema,
}

// SAFETY: source, its optional pointers and the reader context must be
// valid until the request is consumed or dropped within the same C call.
unsafe fn open<'a>(source: *const LoomDatasetSource) -> Result<Request<'a>, FfiError> {
    let source =
        unsafe { source.as_ref() }.ok_or_else(|| FfiError::invalid("missing dataset source"))?;
    let read = source
        .read
        .ok_or_else(|| FfiError::invalid("missing dataset reader"))?;
    let policy = unsafe { host_policy(source.policy_bytes, source.policy_len) }?;
    let limits = source.limits.into_core()?;
    let stream = unsafe { source.stream.as_ref() }
        .copied()
        .map(LoomStreamOptions::into_core)
        .transpose()?;
    let data = Dataset::open(HostReader { source, read })?;
    let binding = LoomDatasetBinding {
        plan_blake3: *data.plan_digest().as_bytes(),
        input_blake3: *data.input_digest().as_bytes(),
        input_bytes: data.input_size(),
    };
    let schema = arrow_schema_for(data.schema())?;
    Ok(Request {
        data,
        policy,
        limits,
        stream,
        binding,
        schema,
    })
}

/// Preflight metadata and return the Arrow schema without reading data.
/// On success the caller owns out_schema and must invoke its release callback.
///
/// # Safety
/// The source and any referenced policy, stream options and context must
/// be valid for the call. The callback must obey LoomDatasetSource. Outputs
/// must be writable, aligned and disjoint from each other and all inputs.
#[no_mangle]
pub unsafe extern "C" fn loom_l2s1_dataset_schema(
    source: *const LoomDatasetSource,
    out_binding: *mut LoomDatasetBinding,
    out_schema: *mut FFI_ArrowSchema,
) -> i32 {
    entry(|| {
        if !out_binding.is_null() {
            unsafe { out_binding.write(LoomDatasetBinding::default()) };
        }
        if !out_schema.is_null() {
            unsafe { out_schema.write(FFI_ArrowSchema::empty()) };
        }
        if out_binding.is_null() || out_schema.is_null() {
            return Err(FfiError::invalid("missing dataset schema output"));
        }
        let request = unsafe { open(source) }?;
        request
            .data
            .preflight(&request.policy, &request.limits, request.stream)?;
        let schema = FFI_ArrowSchema::try_from(&request.schema)
            .map_err(|e| FfiError::run(format!("Arrow C Data schema export failed: {e}")))?;
        unsafe {
            out_schema.write(schema);
            out_binding.write(request.binding);
        }
        Ok(())
    })
    .map(|_| LOOM_L2S1_OK)
    .unwrap_or_else(|code| code)
}

/// Execute one whole dataset through the JIT, rechecking all grants and
/// any expected binding. On error both Arrow outputs are empty. On success
/// transfer or release both with loom_l2s1_free_carray.
///
/// # Safety
/// As for loom_l2s1_dataset_schema. If supplied, expected must point to a
/// readable binding returned by a previous schema call. All inputs must
/// remain immutable except for state owned by the read callback.
#[no_mangle]
pub unsafe extern "C" fn loom_l2s1_dataset_run_carray(
    source: *const LoomDatasetSource,
    expected: *const LoomDatasetBinding,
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
            return Err(FfiError::invalid("missing dataset batch output"));
        }
        let request = unsafe { open(source) }?;
        if unsafe { expected.as_ref() }.is_some_and(|b| b != &request.binding) {
            return Err(FfiError::run("dataset changed after binding"));
        }
        let rows = request
            .data
            .run(&request.policy, &request.limits, request.stream)?;
        let (array, schema) = export_batch(batch_with_schema(request.schema, &rows)?)?;
        unsafe {
            out_array.write(array);
            out_schema.write(schema);
        }
        Ok(())
    })
    .map(|_| LOOM_L2S1_OK)
    .unwrap_or_else(|code| code)
}
