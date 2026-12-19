//! Stable, interpreter-only C ABI for `substrait-l2core/1` programs.

use std::cell::RefCell;
use std::collections::HashMap;
use std::ffi::{c_char, CStr, CString};
use std::panic::{self, AssertUnwindSafe};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};

use arrow_array::{
    ArrayRef, BooleanArray, Float32Array, Float64Array, Int32Array, Int64Array, RecordBatch,
    StringArray,
};
use arrow_ipc::writer::StreamWriter;
use arrow_schema::{DataType, Field, Schema as ArrowSchema};
use substrait_l2core::proto::r#type::{Kind, Nullability};
use substrait_l2core::proto::read_rel::ReadType;
use substrait_l2core::proto::rel::RelType;
use substrait_l2core::proto::{Plan, ReadRel, Rel, RelRoot};
use substrait_l2core::record::{record_field, record_input, RecordField, RecordInput};
use substrait_l2core::{Cell, HostCatalog, PhysicalInput, Program, RunLimits};

pub const LOOM_L2S1_ABI_VERSION: u32 = 1;
pub const LOOM_L2S1_OK: i32 = 0;
pub const LOOM_L2S1_INVALID_ARGUMENT: i32 = 1;
pub const LOOM_L2S1_LOAD_ERROR: i32 = 2;
pub const LOOM_L2S1_RUN_ERROR: i32 = 3;
pub const LOOM_L2S1_INVALID_HANDLE: i32 = 4;
pub const LOOM_L2S1_INVALID_BUFFER: i32 = 5;
pub const LOOM_L2S1_PANIC: i32 = 6;

pub struct LoomL2S1Handle {
    _private: [u8; 0],
}

/// Host-owned execution limits. All fields are required; zero has the same
/// meaning as in `substrait_l2core::RunLimits`.
#[repr(C)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct LoomRunLimits {
    pub max_steps: u64,
    pub max_input_bytes: u64,
    pub max_output_cells: u64,
    pub max_output_bytes: u64,
    pub max_scratch_bytes: u64,
}

impl LoomRunLimits {
    fn into_core(self) -> Result<RunLimits, FfiError> {
        fn convert(name: &str, value: u64) -> Result<usize, FfiError> {
            usize::try_from(value).map_err(|_| {
                FfiError::new(
                    LOOM_L2S1_INVALID_ARGUMENT,
                    format!("{name} does not fit this platform's usize"),
                )
            })
        }
        Ok(RunLimits {
            max_steps: convert("max_steps", self.max_steps)?,
            max_input_bytes: convert("max_input_bytes", self.max_input_bytes)?,
            max_output_cells: convert("max_output_cells", self.max_output_cells)?,
            max_output_bytes: convert("max_output_bytes", self.max_output_bytes)?,
            max_scratch_bytes: convert("max_scratch_bytes", self.max_scratch_bytes)?,
        })
    }
}

impl From<RunLimits> for LoomRunLimits {
    fn from(limits: RunLimits) -> Self {
        Self {
            max_steps: limits.max_steps as u64,
            max_input_bytes: limits.max_input_bytes as u64,
            max_output_cells: limits.max_output_cells as u64,
            max_output_bytes: limits.max_output_bytes as u64,
            max_scratch_bytes: limits.max_scratch_bytes as u64,
        }
    }
}

#[derive(Debug)]
struct FfiError {
    code: i32,
    message: String,
}

impl FfiError {
    fn new(code: i32, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }

    fn invalid(message: impl Into<String>) -> Self {
        Self::new(LOOM_L2S1_INVALID_ARGUMENT, message)
    }

    fn run(message: impl Into<String>) -> Self {
        Self::new(LOOM_L2S1_RUN_ERROR, message)
    }
}

thread_local! {
    static LAST_ERROR: RefCell<CString> = RefCell::new(CString::new("").expect("empty C string"));
}

fn replace_last_error(message: &str) {
    let sanitized = message.replace('\0', "\\0");
    LAST_ERROR.with(|slot| {
        *slot.borrow_mut() = CString::new(sanitized).expect("NUL bytes were replaced");
    });
}

fn clear_last_error() {
    replace_last_error("");
}

fn panic_message(payload: Box<dyn std::any::Any + Send>) -> String {
    if let Some(message) = payload.downcast_ref::<&str>() {
        format!("Rust panic: {message}")
    } else if let Some(message) = payload.downcast_ref::<String>() {
        format!("Rust panic: {message}")
    } else {
        "Rust panic with a non-string payload".into()
    }
}

fn entry<T>(f: impl FnOnce() -> Result<T, FfiError>) -> Result<T, i32> {
    clear_last_error();
    match panic::catch_unwind(AssertUnwindSafe(f)) {
        Ok(Ok(value)) => Ok(value),
        Ok(Err(error)) => {
            replace_last_error(&error.message);
            Err(error.code)
        }
        Err(payload) => {
            replace_last_error(&panic_message(payload));
            Err(LOOM_L2S1_PANIC)
        }
    }
}

fn programs() -> &'static Mutex<HashMap<usize, Arc<Program>>> {
    static PROGRAMS: OnceLock<Mutex<HashMap<usize, Arc<Program>>>> = OnceLock::new();
    PROGRAMS.get_or_init(|| Mutex::new(HashMap::new()))
}

fn buffers() -> &'static Mutex<HashMap<usize, usize>> {
    static BUFFERS: OnceLock<Mutex<HashMap<usize, usize>>> = OnceLock::new();
    BUFFERS.get_or_init(|| Mutex::new(HashMap::new()))
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

unsafe fn input_slice<'a>(bytes: *const u8, len: usize, name: &str) -> Result<&'a [u8], FfiError> {
    if bytes.is_null() {
        return Err(FfiError::invalid(format!("{name} is NULL")));
    }
    if len > isize::MAX as usize {
        return Err(FfiError::invalid(format!(
            "{name} length exceeds isize::MAX"
        )));
    }
    Ok(unsafe { std::slice::from_raw_parts(bytes, len) })
}

unsafe fn optional_input_slice<'a>(
    bytes: *const u8,
    len: usize,
) -> Result<Option<&'a [u8]>, FfiError> {
    if bytes.is_null() {
        if len == 0 {
            return Ok(None);
        }
        return Err(FfiError::invalid(
            "input_bytes is NULL but input_len is nonzero",
        ));
    }
    unsafe { input_slice(bytes, len, "input_bytes") }.map(Some)
}

/// Return the stable L2S1 C ABI version.
#[no_mangle]
pub extern "C" fn loom_l2s1_abi_version() -> u32 {
    panic::catch_unwind(AssertUnwindSafe(|| LOOM_L2S1_ABI_VERSION)).unwrap_or(0)
}

/// Validate and own an L2S1 program. The returned opaque token is process-local.
///
/// # Safety
/// `plan_bytes` must be readable for `plan_len` bytes. The returned handle must
/// eventually be passed to `loom_l2s1_close`.
#[no_mangle]
pub unsafe extern "C" fn loom_l2s1_load(
    plan_bytes: *const u8,
    plan_len: usize,
) -> *mut LoomL2S1Handle {
    entry(|| {
        let bytes = unsafe { input_slice(plan_bytes, plan_len, "plan_bytes") }?;
        let program = Program::load(bytes)
            .map_err(|error| FfiError::new(LOOM_L2S1_LOAD_ERROR, error.to_string()))?;
        static NEXT_HANDLE: AtomicUsize = AtomicUsize::new(1);
        let token = NEXT_HANDLE.fetch_add(1, Ordering::Relaxed);
        if token == 0 {
            return Err(FfiError::new(
                LOOM_L2S1_LOAD_ERROR,
                "handle space exhausted",
            ));
        }
        let mut programs = lock(programs());
        if programs.contains_key(&token) {
            return Err(FfiError::new(
                LOOM_L2S1_LOAD_ERROR,
                "handle space exhausted",
            ));
        }
        programs.insert(token, Arc::new(program));
        Ok(token as *mut LoomL2S1Handle)
    })
    .unwrap_or(std::ptr::null_mut())
}

fn root(plan: &Plan) -> Result<&RelRoot, FfiError> {
    match plan.relations.as_slice() {
        [relation] => match &relation.rel_type {
            Some(substrait_l2core::proto::plan_rel::RelType::Root(root)) => Ok(root),
            _ => Err(FfiError::run("loaded program has no relation root")),
        },
        _ => Err(FfiError::run("loaded program has no unique relation root")),
    }
}

fn read_rel(rel: Option<&Rel>) -> Result<&ReadRel, FfiError> {
    let mut current = rel.ok_or_else(|| FfiError::run("loaded program has no root input"))?;
    loop {
        match current.rel_type.as_ref() {
            Some(RelType::Read(read)) => return Ok(read),
            Some(RelType::Filter(filter)) => {
                current = filter
                    .input
                    .as_deref()
                    .ok_or_else(|| FfiError::run("loaded filter has no input"))?;
            }
            Some(RelType::Project(project)) => {
                current = project
                    .input
                    .as_deref()
                    .ok_or_else(|| FfiError::run("loaded projection has no input"))?;
            }
            _ => return Err(FfiError::run("loaded program has an unsupported read path")),
        }
    }
}

fn named_record_layout(program: &Program) -> Result<RecordInput, FfiError> {
    let read = read_rel(root(program.plan())?.input.as_ref())?;
    if !matches!(read.read_type, Some(ReadType::NamedTable(_))) {
        return Err(FfiError::invalid(
            "table_name requires a program whose source is NamedTable",
        ));
    }
    let schema = read
        .base_schema
        .as_ref()
        .ok_or_else(|| FfiError::run("NamedTable has no base schema"))?;
    let structure = schema
        .r#struct
        .as_ref()
        .ok_or_else(|| FfiError::run("NamedTable has no struct schema"))?;
    if schema.names.len() != structure.types.len() || structure.types.is_empty() {
        return Err(FfiError::run("NamedTable schema is empty or ragged"));
    }
    let mut row = Vec::with_capacity(structure.types.len());
    for (name, ty) in schema.names.iter().zip(&structure.types) {
        let (kind, nullability) =
            match ty.kind.as_ref() {
                Some(Kind::Bool(ty)) => (record_field::Kind::U1, ty.nullability),
                Some(Kind::I32(ty)) => (record_field::Kind::S4le, ty.nullability),
                Some(Kind::I64(ty)) => (record_field::Kind::S8le, ty.nullability),
                Some(Kind::Fp32(ty)) => (record_field::Kind::F4le, ty.nullability),
                Some(Kind::Fp64(ty)) => (record_field::Kind::F8le, ty.nullability),
                _ => return Err(FfiError::invalid(
                    "NamedTable direct input supports only Bool/I32/I64/Fp32/Fp64 scalar fields",
                )),
            };
        if nullability != Nullability::Required as i32 {
            return Err(FfiError::invalid(
                "NamedTable direct input does not define a nullable wire representation",
            ));
        }
        row.push(RecordField {
            name: name.clone(),
            kind: kind as i32,
            ..Default::default()
        });
    }
    Ok(RecordInput {
        row,
        repeat: record_input::Repeat::Eos as i32,
        ..Default::default()
    })
}

fn catalog(
    program: &Program,
    table_name: *const c_char,
    input: Option<&[u8]>,
) -> Result<HostCatalog, FfiError> {
    if table_name.is_null() {
        return Ok(match input {
            Some(bytes) => HostCatalog::new().with_input(bytes.to_vec()),
            None => HostCatalog::new(),
        });
    }
    let name = unsafe { CStr::from_ptr(table_name) }
        .to_str()
        .map_err(|_| FfiError::invalid("table_name is not valid UTF-8"))?;
    let names: Vec<String> = name.split('.').map(str::to_owned).collect();
    if names.iter().any(|part| part.is_empty()) {
        return Err(FfiError::invalid(
            "table_name must contain non-empty dot-separated UTF-8 name parts",
        ));
    }
    let layout = named_record_layout(program)?;
    let physical = PhysicalInput::record(&layout, input.unwrap_or_default().to_vec())
        .map_err(|error| FfiError::invalid(format!("invalid NamedTable input: {error}")))?;
    let mut catalog = HostCatalog::new();
    catalog.insert_named(names, physical);
    Ok(catalog)
}

fn arrow_type(ty: &substrait_l2core::proto::Type) -> Result<(DataType, bool), FfiError> {
    let (data_type, nullability) = match ty.kind.as_ref() {
        Some(Kind::Bool(ty)) => (DataType::Boolean, ty.nullability),
        Some(Kind::I32(ty)) => (DataType::Int32, ty.nullability),
        Some(Kind::I64(ty)) => (DataType::Int64, ty.nullability),
        Some(Kind::Fp32(ty)) => (DataType::Float32, ty.nullability),
        Some(Kind::Fp64(ty)) => (DataType::Float64, ty.nullability),
        Some(Kind::String(ty)) => (DataType::Utf8, ty.nullability),
        _ => {
            return Err(FfiError::run(
                "L2S1 result contains an unsupported Arrow type",
            ))
        }
    };
    let nullable = match nullability {
        value if value == Nullability::Required as i32 => false,
        value if value == Nullability::Nullable as i32 => true,
        _ => return Err(FfiError::run("L2S1 result has unknown nullability")),
    };
    Ok((data_type, nullable))
}

fn column_values<'a>(
    rows: &'a [Vec<Cell>],
    column: usize,
    width: usize,
) -> Result<impl Iterator<Item = &'a Cell>, FfiError> {
    if rows.iter().any(|row| row.len() != width) {
        return Err(FfiError::run("interpreter returned a ragged result"));
    }
    Ok(rows.iter().map(move |row| &row[column]))
}

fn record_batch(program: &Program, rows: &[Vec<Cell>]) -> Result<RecordBatch, FfiError> {
    let schema = program.schema();
    if schema.names.len() != schema.types.len() {
        return Err(FfiError::run("program result schema is ragged"));
    }
    let mut fields = Vec::with_capacity(schema.types.len());
    let mut columns: Vec<ArrayRef> = Vec::with_capacity(schema.types.len());
    for (column, (name, ty)) in schema.names.iter().zip(&schema.types).enumerate() {
        let (data_type, nullable) = arrow_type(ty)?;
        fields.push(Field::new(name, data_type.clone(), nullable));
        let values = column_values(rows, column, schema.types.len())?;
        let array: ArrayRef = match data_type {
            DataType::Boolean => Arc::new(BooleanArray::from(
                values
                    .map(|cell| match cell {
                        Cell::Bool(value) => Ok(Some(*value)),
                        Cell::Null if nullable => Ok(None),
                        _ => Err(FfiError::run("Boolean column contains a mismatched cell")),
                    })
                    .collect::<Result<Vec<_>, _>>()?,
            )),
            DataType::Int32 => Arc::new(Int32Array::from(
                values
                    .map(|cell| match cell {
                        Cell::Int(value) => Ok(Some(i32::try_from(*value).map_err(|_| {
                            FfiError::run("Int32 column contains an out-of-range cell")
                        })?)),
                        Cell::Null if nullable => Ok(None),
                        _ => Err(FfiError::run("Int32 column contains a mismatched cell")),
                    })
                    .collect::<Result<Vec<_>, _>>()?,
            )),
            DataType::Int64 => Arc::new(Int64Array::from(
                values
                    .map(|cell| match cell {
                        Cell::Int(value) => Ok(Some(*value)),
                        Cell::Null if nullable => Ok(None),
                        _ => Err(FfiError::run("Int64 column contains a mismatched cell")),
                    })
                    .collect::<Result<Vec<_>, _>>()?,
            )),
            DataType::Float32 => Arc::new(Float32Array::from(
                values
                    .map(|cell| match cell {
                        Cell::Float(value) => Ok(Some(value.get())),
                        Cell::Null if nullable => Ok(None),
                        _ => Err(FfiError::run("Float32 column contains a mismatched cell")),
                    })
                    .collect::<Result<Vec<_>, _>>()?,
            )),
            DataType::Float64 => Arc::new(Float64Array::from(
                values
                    .map(|cell| match cell {
                        Cell::Double(value) => Ok(Some(value.get())),
                        Cell::Null if nullable => Ok(None),
                        _ => Err(FfiError::run("Float64 column contains a mismatched cell")),
                    })
                    .collect::<Result<Vec<_>, _>>()?,
            )),
            DataType::Utf8 => Arc::new(StringArray::from(
                values
                    .map(|cell| match cell {
                        Cell::Text(value) => Ok(Some(value.as_ref())),
                        Cell::Null if nullable => Ok(None),
                        _ => Err(FfiError::run("Utf8 column contains a mismatched cell")),
                    })
                    .collect::<Result<Vec<_>, _>>()?,
            )),
            _ => return Err(FfiError::run("unsupported Arrow result type")),
        };
        columns.push(array);
    }
    RecordBatch::try_new(Arc::new(ArrowSchema::new(fields)), columns)
        .map_err(|error| FfiError::run(format!("Arrow RecordBatch construction failed: {error}")))
}

fn ipc_stream(program: &Program, rows: &[Vec<Cell>]) -> Result<Vec<u8>, FfiError> {
    let batch = record_batch(program, rows)?;
    let mut bytes = Vec::new();
    let mut writer =
        StreamWriter::try_new(&mut bytes, batch.schema().as_ref()).map_err(|error| {
            FfiError::run(format!("Arrow IPC schema serialization failed: {error}"))
        })?;
    writer
        .write(&batch)
        .map_err(|error| FfiError::run(format!("Arrow IPC batch serialization failed: {error}")))?;
    writer
        .finish()
        .map_err(|error| FfiError::run(format!("Arrow IPC stream finalization failed: {error}")))?;
    drop(writer);
    Ok(bytes)
}

fn publish_bytes(
    bytes: Vec<u8>,
    out_bytes: *mut *mut u8,
    out_len: *mut usize,
) -> Result<(), FfiError> {
    let boxed = bytes.into_boxed_slice();
    let len = boxed.len();
    let ptr = Box::into_raw(boxed) as *mut u8;
    let key = ptr as usize;
    {
        let mut buffers = lock(buffers());
        if buffers.contains_key(&key) {
            drop(buffers);
            unsafe {
                drop(Box::from_raw(std::ptr::slice_from_raw_parts_mut(ptr, len)));
            }
            return Err(FfiError::run("output buffer address collision"));
        }
        buffers.insert(key, len);
    }
    unsafe {
        std::ptr::write(out_bytes, ptr);
        std::ptr::write(out_len, len);
    }
    Ok(())
}

/// Execute through `substrait_l2core::Program::run` and return one complete
/// Arrow IPC stream. No JIT entry point is used or exposed.
///
/// `table_name == NULL` selects anonymous/virtual input. Otherwise it is a
/// dot-separated logical NamedTable name and `input_bytes` contains packed,
/// required, fixed-width little-endian rows in base-schema order. NamedTable
/// text and nullable inputs have no defined direct wire representation and are
/// rejected. A non-null input pointer with length zero represents present but
/// empty input; NULL with length zero represents no input.
///
/// On failure, `*out_bytes == NULL` and `*out_len == 0`. On success, release the
/// buffer with `loom_l2s1_free_bytes`.
///
/// # Safety
/// Handle must be a live token returned by `loom_l2s1_load`. Input strings and
/// buffers must be readable for their stated extents. Limits and output slots
/// must be valid, and output slots must be disjoint from all inputs.
#[no_mangle]
pub unsafe extern "C" fn loom_l2s1_run(
    handle: *const LoomL2S1Handle,
    table_name: *const c_char,
    input_bytes: *const u8,
    input_len: usize,
    limits: *const LoomRunLimits,
    out_bytes: *mut *mut u8,
    out_len: *mut usize,
) -> i32 {
    entry(|| {
        if !out_bytes.is_null() {
            unsafe {
                std::ptr::write(out_bytes, std::ptr::null_mut());
            }
        }
        if !out_len.is_null() {
            unsafe {
                std::ptr::write(out_len, 0);
            }
        }
        if out_bytes.is_null() || out_len.is_null() {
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
        let bytes = ipc_stream(&program, &rows)?;
        publish_bytes(bytes, out_bytes, out_len)?;
        Ok(())
    })
    .map(|_| LOOM_L2S1_OK)
    .unwrap_or_else(|code| code)
}

/// Release the caller's ownership of a program handle. NULL is a no-op.
/// Repeated or foreign tokens are rejected through `loom_l2s1_last_error`
/// without dereferencing them. Runs already in progress retain their program
/// until they finish.
#[no_mangle]
pub extern "C" fn loom_l2s1_close(handle: *mut LoomL2S1Handle) {
    let _ = entry(|| {
        if handle.is_null() {
            return Ok(());
        }
        let removed = lock(programs()).remove(&(handle as usize));
        if removed.is_none() {
            return Err(FfiError::new(
                LOOM_L2S1_INVALID_HANDLE,
                "handle is closed or invalid",
            ));
        }
        Ok(())
    });
}

/// Return the calling thread's most recent L2S1 error, or an empty string after
/// a successful call. The borrowed NUL-terminated string remains valid until
/// the next L2S1 call on this thread.
#[no_mangle]
pub extern "C" fn loom_l2s1_last_error() -> *const c_char {
    panic::catch_unwind(AssertUnwindSafe(|| {
        LAST_ERROR.with(|slot| slot.borrow().as_ptr())
    }))
    .unwrap_or(std::ptr::null())
}

/// Release an Arrow IPC buffer. NULL is a no-op. A repeated free, foreign
/// pointer, or mismatched length returns `LOOM_L2S1_INVALID_BUFFER` and never
/// attempts to deallocate the pointer.
#[no_mangle]
pub extern "C" fn loom_l2s1_free_bytes(ptr: *mut u8, len: usize) -> i32 {
    entry(|| {
        if ptr.is_null() {
            if len == 0 {
                return Ok(());
            }
            return Err(FfiError::new(
                LOOM_L2S1_INVALID_BUFFER,
                "buffer is NULL but length is nonzero",
            ));
        }
        let expected = lock(buffers()).remove(&(ptr as usize));
        match expected {
            Some(expected) if expected == len => {
                unsafe {
                    drop(Box::from_raw(std::ptr::slice_from_raw_parts_mut(ptr, len)));
                }
                Ok(())
            }
            Some(expected) => {
                lock(buffers()).insert(ptr as usize, expected);
                Err(FfiError::new(
                    LOOM_L2S1_INVALID_BUFFER,
                    format!("buffer length mismatch: expected {expected}, got {len}"),
                ))
            }
            None => Err(FfiError::new(
                LOOM_L2S1_INVALID_BUFFER,
                "buffer is already freed or was not returned by loom_l2s1_run",
            )),
        }
    })
    .map(|_| LOOM_L2S1_OK)
    .unwrap_or_else(|code| code)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn panic_entry_is_contained_and_reported() {
        let code = entry::<()>(|| panic!("l2s1 smoke panic")).unwrap_err();
        assert_eq!(code, LOOM_L2S1_PANIC);
        let message = LAST_ERROR.with(|slot| slot.borrow().to_string_lossy().into_owned());
        assert!(message.contains("l2s1 smoke panic"));
    }

    #[test]
    fn limits_roundtrip() {
        let limits = RunLimits::default();
        assert_eq!(LoomRunLimits::from(limits).into_core().unwrap(), limits);
    }
}
