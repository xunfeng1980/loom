//! Stable C ABI for `substrait-l2core/1` programs and bounded input streams.

#[path = "l2s1_carray.rs"]
pub mod l2s1_carray;

use std::cell::RefCell;
use std::collections::HashMap;
use std::ffi::{c_char, c_void, CStr, CString};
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
use substrait_l2core::{
    Backend as CoreBackend, BoundProgram, Cell, HostCatalog, HostPolicy, InputStream,
    PhysicalInput, Program, PublicationError, PublicationProgress, RunLimits, StreamEvent,
    StreamOptions, SupportComponent, SupportResult, SupportStatus,
};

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

pub struct LoomL2S1StreamHandle {
    _private: [u8; 0],
}

#[allow(non_camel_case_types)]
#[repr(C)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LoomBackend {
    LOOM_BACKEND_INTERP = 0,
    LOOM_BACKEND_JIT = 1,
    LOOM_BACKEND_AUTO = 2,
}

impl LoomBackend {
    fn into_core(self) -> CoreBackend {
        match self {
            Self::LOOM_BACKEND_INTERP => CoreBackend::Interpreter,
            Self::LOOM_BACKEND_JIT => CoreBackend::Jit,
            Self::LOOM_BACKEND_AUTO => CoreBackend::Auto,
        }
    }

    fn from_core(backend: CoreBackend) -> Result<Self, FfiError> {
        match backend {
            CoreBackend::Interpreter => Err(FfiError::run(
                "backend_unavailable: Rust Interpreter was removed",
            )),
            CoreBackend::Jit => Ok(Self::LOOM_BACKEND_JIT),
            CoreBackend::Auto => Err(FfiError::run("L2S1 did not resolve automatic backend")),
        }
    }
}

#[allow(non_camel_case_types)]
#[repr(C)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LoomL2S1SupportStatus {
    LOOM_L2S1_SUPPORT_SUPPORTED = 0,
    LOOM_L2S1_SUPPORT_DISABLED = 1,
    LOOM_L2S1_SUPPORT_UNSUPPORTED = 2,
    LOOM_L2S1_SUPPORT_ERROR = 3,
}

#[allow(non_camel_case_types)]
#[repr(C)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LoomL2S1SupportComponent {
    LOOM_L2S1_SUPPORT_NONE = 0,
    LOOM_L2S1_SUPPORT_CORE = 1,
    LOOM_L2S1_SUPPORT_NORMALIZER = 2,
    LOOM_L2S1_SUPPORT_PHYSICAL_INPUT = 3,
    LOOM_L2S1_SUPPORT_OUTPUT = 4,
}

/// Structured support detail. `backend == LOOM_BACKEND_AUTO` means no concrete
/// backend was selected. On a limited result, `limitation` identifies the first
/// rejected layer and `loom_l2s1_last_error` retains its code and detail.
#[repr(C)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct LoomL2S1SupportResult {
    pub status: LoomL2S1SupportStatus,
    pub backend: LoomBackend,
    pub limitation: LoomL2S1SupportComponent,
}

impl LoomL2S1SupportResult {
    fn from_core(result: &SupportResult) -> Self {
        let status = match result.status() {
            SupportStatus::Supported => LoomL2S1SupportStatus::LOOM_L2S1_SUPPORT_SUPPORTED,
            SupportStatus::Disabled => LoomL2S1SupportStatus::LOOM_L2S1_SUPPORT_DISABLED,
            SupportStatus::Unsupported => LoomL2S1SupportStatus::LOOM_L2S1_SUPPORT_UNSUPPORTED,
            SupportStatus::Error => LoomL2S1SupportStatus::LOOM_L2S1_SUPPORT_ERROR,
            _ => LoomL2S1SupportStatus::LOOM_L2S1_SUPPORT_ERROR,
        };
        let limitation = match result.first_limitation().map(|limit| limit.component) {
            None => LoomL2S1SupportComponent::LOOM_L2S1_SUPPORT_NONE,
            Some(SupportComponent::Core) => LoomL2S1SupportComponent::LOOM_L2S1_SUPPORT_CORE,
            Some(SupportComponent::Normalizer) => {
                LoomL2S1SupportComponent::LOOM_L2S1_SUPPORT_NORMALIZER
            }
            Some(SupportComponent::PhysicalInput) => {
                LoomL2S1SupportComponent::LOOM_L2S1_SUPPORT_PHYSICAL_INPUT
            }
            Some(SupportComponent::Output) => LoomL2S1SupportComponent::LOOM_L2S1_SUPPORT_OUTPUT,
            Some(_) => LoomL2S1SupportComponent::LOOM_L2S1_SUPPORT_CORE,
        };
        Self {
            status,
            backend: result
                .selected_backend()
                .and_then(|backend| LoomBackend::from_core(backend).ok())
                .unwrap_or(LoomBackend::LOOM_BACKEND_AUTO),
            limitation,
        }
    }
}

impl Default for LoomL2S1SupportResult {
    fn default() -> Self {
        Self {
            status: LoomL2S1SupportStatus::LOOM_L2S1_SUPPORT_ERROR,
            backend: LoomBackend::LOOM_BACKEND_AUTO,
            limitation: LoomL2S1SupportComponent::LOOM_L2S1_SUPPORT_CORE,
        }
    }
}

/// Published counts survive failures. Boolean flags distinguish an exact
/// current-window count from one that could not be obtained safely.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct LoomPublicationProgress {
    pub published_input_rows: u64,
    pub published_output_rows: u64,
    pub current_window_input_rows: u64,
    pub current_window_output_rows: u64,
    pub current_window_input_known: bool,
    pub current_window_output_known: bool,
}

impl From<PublicationProgress> for LoomPublicationProgress {
    fn from(progress: PublicationProgress) -> Self {
        Self {
            published_input_rows: progress.published_input_rows,
            published_output_rows: progress.published_output_rows,
            current_window_input_rows: progress.current_window_input_rows.unwrap_or(0),
            current_window_output_rows: progress.current_window_output_rows.unwrap_or(0),
            current_window_input_known: progress.current_window_input_rows.is_some(),
            current_window_output_known: progress.current_window_output_rows.is_some(),
        }
    }
}

/// Record successful or partial publication in a C progress sink.
///
/// # Safety
/// A non-null output must be aligned and writable for one progress value.
pub unsafe fn write_publication(out: *mut LoomPublicationProgress, progress: PublicationProgress) {
    if !out.is_null() {
        unsafe { out.write(progress.into()) };
    }
}

fn publication_error(error: FfiError, progress: PublicationProgress) -> FfiError {
    let message = PublicationError::new(error.message, progress).to_string();
    FfiError::new(error.code, message)
}

/// Host-owned stream limits. `window_rows == 0` disables early windows.
#[repr(C)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct LoomStreamOptions {
    pub chunk_bytes: u64,
    pub max_record_bytes: u64,
    pub max_input_bytes: u64,
    pub window_rows: u64,
}

impl LoomStreamOptions {
    fn into_core(self) -> Result<StreamOptions, FfiError> {
        fn convert(name: &str, value: u64) -> Result<usize, FfiError> {
            usize::try_from(value).map_err(|_| {
                FfiError::invalid(format!("{name} does not fit this platform's usize"))
            })
        }
        Ok(StreamOptions {
            chunk_bytes: convert("chunk_bytes", self.chunk_bytes)?,
            max_record_bytes: convert("max_record_bytes", self.max_record_bytes)?,
            max_input_bytes: self.max_input_bytes,
            window_rows: if self.window_rows == 0 {
                None
            } else {
                Some(convert("window_rows", self.window_rows)?)
            },
        })
    }
}

impl From<StreamOptions> for LoomStreamOptions {
    fn from(options: StreamOptions) -> Self {
        Self {
            chunk_bytes: options.chunk_bytes as u64,
            max_record_bytes: options.max_record_bytes as u64,
            max_input_bytes: options.max_input_bytes,
            window_rows: options.window_rows.unwrap_or(0) as u64,
        }
    }
}

#[allow(non_camel_case_types)]
#[repr(C)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LoomStreamEventKind {
    LOOM_STREAM_WINDOW = 0,
    LOOM_STREAM_END = 1,
}

/// One synchronous stream event. Window IPC is borrowed until the callback
/// returns. End events have NULL IPC and zero `ipc_len`.
#[repr(C)]
pub struct LoomStreamEvent {
    pub kind: LoomStreamEventKind,
    pub backend: LoomBackend,
    pub ipc_bytes: *const u8,
    pub ipc_len: usize,
    pub window_id: u64,
    pub first: u64,
    pub last: u64,
    pub window_count: u64,
    pub source_rows: u64,
}

pub type LoomStreamEmit =
    Option<unsafe extern "C" fn(context: *mut c_void, event: *const LoomStreamEvent) -> i32>;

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
    pub fn into_core(self) -> Result<RunLimits, FfiError> {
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
pub struct FfiError {
    code: i32,
    message: String,
    unsupported_layout: bool,
}

impl FfiError {
    fn new(code: i32, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            unsupported_layout: false,
        }
    }

    fn invalid(message: impl Into<String>) -> Self {
        Self::new(LOOM_L2S1_INVALID_ARGUMENT, message)
    }

    fn unsupported_layout(message: &str) -> Self {
        Self {
            unsupported_layout: true,
            ..Self::invalid(message)
        }
    }

    fn run(message: impl Into<String>) -> Self {
        Self::new(LOOM_L2S1_RUN_ERROR, message)
    }
}

impl From<substrait_l2core::Error> for FfiError {
    fn from(error: substrait_l2core::Error) -> Self {
        Self::run(error.to_string())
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

// Per-handle restrictions are separate from the compiled kernel cache.
struct LoadedProgram {
    program: Program,
    policy: HostPolicy,
}
impl std::ops::Deref for LoadedProgram {
    type Target = Program;
    fn deref(&self) -> &Program {
        &self.program
    }
}
impl LoadedProgram {
    fn catalog(&self) -> HostCatalog {
        HostCatalog::new().with_policy(self.policy.clone())
    }
}

fn programs() -> &'static Mutex<HashMap<usize, Arc<LoadedProgram>>> {
    static PROGRAMS: OnceLock<Mutex<HashMap<usize, Arc<LoadedProgram>>>> = OnceLock::new();
    PROGRAMS.get_or_init(|| Mutex::new(HashMap::new()))
}

fn buffers() -> &'static Mutex<HashMap<usize, usize>> {
    static BUFFERS: OnceLock<Mutex<HashMap<usize, usize>>> = OnceLock::new();
    BUFFERS.get_or_init(|| Mutex::new(HashMap::new()))
}

struct StreamOwners {
    bound: *mut BoundProgram<'static>,
    catalog: *mut HostCatalog,
    program: *mut Arc<LoadedProgram>,
}

impl StreamOwners {
    fn new(program: Arc<LoadedProgram>, catalog: HostCatalog) -> Self {
        Self {
            bound: std::ptr::null_mut(),
            catalog: Box::into_raw(Box::new(catalog)),
            program: Box::into_raw(Box::new(program)),
        }
    }

    fn program(&self) -> Arc<LoadedProgram> {
        unsafe { (&*self.program).clone() }
    }

    fn bind(&mut self) -> Result<(), FfiError> {
        let bound = unsafe { (&*self.program).bind(&*self.catalog) }?;
        self.bound = Box::into_raw(Box::new(bound));
        Ok(())
    }

    fn stream(
        &self,
        backend: CoreBackend,
        limits: &RunLimits,
        options: StreamOptions,
    ) -> Result<InputStream<'static>, FfiError> {
        unsafe { (&*self.bound).stream(backend, limits, options) }.map_err(FfiError::from)
    }
}

impl Drop for StreamOwners {
    fn drop(&mut self) {
        unsafe {
            if !self.bound.is_null() {
                drop(Box::from_raw(self.bound));
            }
            drop(Box::from_raw(self.catalog));
            drop(Box::from_raw(self.program));
        }
    }
}

struct StreamSession {
    stream: Option<InputStream<'static>>,
    owners: StreamOwners,
    poisoned: bool,
    publication: PublicationProgress,
}

impl Drop for StreamSession {
    fn drop(&mut self) {
        self.stream.take();
    }
}

// The borrowed program, catalog and bound plan have stable heap addresses.
// Their owners outlive `stream`, and the session mutex serializes every access.
unsafe impl Send for StreamSession {}

fn streams() -> &'static Mutex<HashMap<usize, Arc<Mutex<StreamSession>>>> {
    static STREAMS: OnceLock<Mutex<HashMap<usize, Arc<Mutex<StreamSession>>>>> = OnceLock::new();
    STREAMS.get_or_init(|| Mutex::new(HashMap::new()))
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
    unsafe { loom_l2s1_load_with_policy(plan_bytes, plan_len, std::ptr::null(), 0) }
}

/// Load a fresh handle with optional UTF-8 JSON host restrictions. The host
/// controls the policy. Missing lists use portable defaults, empty lists deny.
/// This never grants access to an input. Close the handle when grants change.
///
/// # Safety
/// Both slices must be readable for their lengths. A NULL policy requires
/// zero policy length. Close the returned handle with loom_l2s1_close.
#[no_mangle]
pub unsafe extern "C" fn loom_l2s1_load_with_policy(
    plan_bytes: *const u8,
    plan_len: usize,
    policy_bytes: *const u8,
    policy_len: usize,
) -> *mut LoomL2S1Handle {
    entry(|| {
        let policy = if policy_bytes.is_null() && policy_len == 0 {
            HostPolicy::portable()
        } else {
            if policy_len == 0 || policy_len > 65536 {
                return Err(FfiError::invalid("expected 1..65536 host policy bytes"));
            }
            let data = unsafe { input_slice(policy_bytes, policy_len, "policy_bytes") }?;
            parse_policy(data)?
        };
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
        policy
            .authorize(&program)
            .map_err(|e| FfiError::run(format!("bind_input/policy_denied: {e}")))?;
        programs.insert(token, Arc::new(LoadedProgram { program, policy }));
        Ok(token as *mut LoomL2S1Handle)
    })
    .unwrap_or(std::ptr::null_mut())
}

fn parse_policy(data: &[u8]) -> Result<HostPolicy, FfiError> {
    #[derive(serde::Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Restrictions {
        #[serde(default, deserialize_with = "list")]
        capabilities: Option<Vec<String>>,
        #[serde(default, deserialize_with = "list")]
        functions: Option<Vec<String>>,
        #[serde(default, deserialize_with = "list")]
        columns: Option<Vec<String>>,
    }
    // Explicit JSON null is invalid, never the same as an omitted restriction.
    fn list<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<Vec<String>>, D::Error> {
        serde::Deserialize::deserialize(d).map(Some)
    }
    fn names(v: &[String]) -> Vec<&str> {
        v.iter().map(String::as_str).collect()
    }
    let r: Restrictions =
        serde_json::from_slice(data).map_err(|e| FfiError::invalid(e.to_string()))?;
    let mut policy = match r.capabilities {
        None => HostPolicy::portable(),
        Some(v) => HostPolicy::only(&names(&v)).map_err(|e| FfiError::invalid(e.to_string()))?,
    };
    if let Some(v) = r.functions {
        policy = policy
            .with_functions(&names(&v))
            .map_err(|e| FfiError::invalid(e.to_string()))?;
    }
    if let Some(v) = r.columns {
        policy = policy
            .with_columns(&names(&v))
            .map_err(|e| FfiError::invalid(e.to_string()))?;
    }
    Ok(policy)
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
            Some(RelType::Aggregate(aggregate)) => {
                current = aggregate
                    .input
                    .as_deref()
                    .ok_or_else(|| FfiError::run("loaded aggregate has no input"))?;
            }
            Some(RelType::Sort(sort)) => {
                current = sort
                    .input
                    .as_deref()
                    .ok_or_else(|| FfiError::run("loaded sort has no input"))?;
            }
            Some(RelType::Fetch(fetch)) => {
                current = fetch
                    .input
                    .as_deref()
                    .ok_or_else(|| FfiError::run("loaded fetch has no input"))?;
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
                _ => return Err(FfiError::unsupported_layout(
                    "NamedTable direct input supports only Bool/I32/I64/Fp32/Fp64 scalar fields",
                )),
            };
        if nullability != Nullability::Required as i32 {
            return Err(FfiError::unsupported_layout(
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

fn check_input_budget(input: Option<&[u8]>, limits: &RunLimits) -> Result<(), FfiError> {
    if input.is_some_and(|bytes| bytes.len() > limits.max_input_bytes) {
        return Err(FfiError::run(
            "resource_limit/input_budget: input exceeds RunLimits.max_input_bytes",
        ));
    }
    Ok(())
}

fn catalog(
    program: &LoadedProgram,
    table_name: *const c_char,
    input: Option<&[u8]>,
) -> Result<HostCatalog, FfiError> {
    if table_name.is_null() {
        return Ok(match input {
            Some(bytes) => program.catalog().with_input(bytes.to_vec()),
            None => program.catalog(),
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
    let mut catalog = program.catalog();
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

fn column_values(
    rows: &[Vec<Cell>],
    column: usize,
    width: usize,
) -> Result<impl Iterator<Item = &Cell>, FfiError> {
    if rows.iter().any(|row| row.len() != width) {
        return Err(FfiError::run("execution returned a ragged result"));
    }
    Ok(rows.iter().map(move |row| &row[column]))
}

pub fn result_schema(program: &Program) -> Result<ArrowSchema, FfiError> {
    let schema = program.schema();
    if schema.names.len() != schema.types.len() {
        return Err(FfiError::run("program result schema is ragged"));
    }
    let mut fields = Vec::with_capacity(schema.types.len());
    for (name, ty) in schema.names.iter().zip(&schema.types) {
        let (data_type, nullable) = arrow_type(ty)?;
        fields.push(Field::new(name, data_type, nullable));
    }
    Ok(ArrowSchema::new(fields))
}

pub fn record_batch(program: &Program, rows: &[Vec<Cell>]) -> Result<RecordBatch, FfiError> {
    let schema = result_schema(program)?;
    let mut columns: Vec<ArrayRef> = Vec::with_capacity(schema.fields().len());
    for (column, field) in schema.fields().iter().enumerate() {
        let data_type = field.data_type();
        let nullable = field.is_nullable();
        let values = column_values(rows, column, schema.fields().len())?;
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
    RecordBatch::try_new(Arc::new(schema), columns)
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

#[allow(clippy::too_many_arguments)]
fn run_impl(
    handle: *const LoomL2S1Handle,
    table_name: *const c_char,
    input_bytes: *const u8,
    input_len: usize,
    backend: LoomBackend,
    limits: *const LoomRunLimits,
    out_bytes: *mut *mut u8,
    out_len: *mut usize,
    out_backend: *mut LoomBackend,
) -> Result<(), FfiError> {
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
        .ok_or_else(|| FfiError::new(LOOM_L2S1_INVALID_HANDLE, "handle is closed or invalid"))?;
    check_input_budget(input, &limits)?;
    let catalog = catalog(&program, table_name, input)?;
    let execution = program
        .bind(&catalog)?
        .run_with_backend(backend.into_core(), &limits)?;
    let actual = LoomBackend::from_core(execution.backend)?;
    let bytes = ipc_stream(&program, &execution.rows)?;
    publish_bytes(bytes, out_bytes, out_len)?;
    if !out_backend.is_null() {
        unsafe {
            std::ptr::write(out_backend, actual);
        }
    }
    Ok(())
}

/// Execute with automatic JIT selection and return one complete Arrow IPC stream.
/// Plans without JIT support fail with `backend_unavailable`.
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
        run_impl(
            handle,
            table_name,
            input_bytes,
            input_len,
            LoomBackend::LOOM_BACKEND_AUTO,
            limits,
            out_bytes,
            out_len,
            std::ptr::null_mut(),
        )
    })
    .map(|_| LOOM_L2S1_OK)
    .unwrap_or_else(|code| code)
}

/// Execute with an explicit backend or automatic JIT selection. Explicit JIT
/// failures are returned without a backend fallback. `out_backend` is
/// optional and receives the executor that produced the rows on success.
///
/// # Safety
/// The same pointer requirements as `loom_l2s1_run` apply. `out_backend` must
/// be NULL or writable and disjoint from the other outputs.
#[no_mangle]
pub unsafe extern "C" fn loom_l2s1_run_backend(
    handle: *const LoomL2S1Handle,
    table_name: *const c_char,
    input_bytes: *const u8,
    input_len: usize,
    backend: LoomBackend,
    limits: *const LoomRunLimits,
    out_bytes: *mut *mut u8,
    out_len: *mut usize,
    out_backend: *mut LoomBackend,
) -> i32 {
    entry(|| {
        run_impl(
            handle,
            table_name,
            input_bytes,
            input_len,
            backend,
            limits,
            out_bytes,
            out_len,
            out_backend,
        )
    })
    .map(|_| LOOM_L2S1_OK)
    .unwrap_or_else(|code| code)
}

/// Require an anonymous byte input, JIT support and an Arrow-compatible
/// result before opening a host file. Apply the smaller of the returned
/// buffered ceiling and the host limit. Execution rechecks the actual bytes.
///
/// # Safety
/// Use a live token from `loom_l2s1_load` and a writable, aligned output.
/// The output is zeroed on failure.
#[no_mangle]
pub unsafe extern "C" fn loom_l2s1_preflight_buffer(
    handle: *const LoomL2S1Handle,
    out_max_input_bytes: *mut u64,
) -> i32 {
    entry(|| {
        if out_max_input_bytes.is_null() {
            return Err(FfiError::invalid("out_max_input_bytes must not be NULL"));
        }
        // SAFETY: the caller supplies an exclusive writable u64 for this call.
        unsafe { out_max_input_bytes.write(0) };
        let program = lock(programs())
            .get(&(handle as usize))
            .cloned()
            .ok_or_else(|| {
                FfiError::new(LOOM_L2S1_INVALID_HANDLE, "handle is closed or invalid")
            })?;
        let catalog = program.catalog().with_input(Vec::new());
        let bound = program.bind(&catalog)?;
        bound.preflight(CoreBackend::Jit)?;
        result_schema(&program)?;
        let ceiling = bound
            .static_bounds()
            .max_input_bytes
            .ok_or_else(|| FfiError::run("missing buffered input bound"))?
            .min(RunLimits::default().max_input_bytes);
        // SAFETY: the same output remains exclusively owned until return.
        unsafe { out_max_input_bytes.write(ceiling as u64) };
        Ok(())
    })
    .map(|_| LOOM_L2S1_OK)
    .unwrap_or_else(|code| code)
}

/// Check structural backend support without executing input. Auto resolves to
/// the concrete selected backend. NamedTable input is represented by an empty
/// buffer because capability checking depends only on its verified layout.
///
/// # Safety
/// Handle must be a live token returned by `loom_l2s1_load`. `table_name` must
/// be NULL or a valid C string. `out_backend` must be NULL or writable.
#[no_mangle]
pub unsafe extern "C" fn loom_l2s1_preflight(
    handle: *const LoomL2S1Handle,
    table_name: *const c_char,
    backend: LoomBackend,
    out_backend: *mut LoomBackend,
) -> i32 {
    entry(|| {
        if handle.is_null() {
            return Err(FfiError::new(LOOM_L2S1_INVALID_HANDLE, "handle is NULL"));
        }
        let program = lock(programs())
            .get(&(handle as usize))
            .cloned()
            .ok_or_else(|| {
                FfiError::new(LOOM_L2S1_INVALID_HANDLE, "handle is closed or invalid")
            })?;
        let input = if table_name.is_null()
            && matches!(
                read_rel(root(program.plan())?.input.as_ref())?.read_type,
                Some(ReadType::ExtensionTable(_))
            ) {
            Some(&[][..])
        } else {
            None
        };
        let catalog = catalog(
            &program,
            table_name,
            if table_name.is_null() {
                input
            } else {
                Some(&[])
            },
        )?;
        let selected = program.preflight(&catalog, backend.into_core())?;
        if !out_backend.is_null() {
            unsafe { out_backend.write(LoomBackend::from_core(selected)?) };
        }
        Ok(())
    })
    .map(|_| LOOM_L2S1_OK)
    .unwrap_or_else(|code| code)
}

fn support_impl(
    handle: *const LoomL2S1Handle,
    table_name: *const c_char,
    backend: LoomBackend,
) -> Result<SupportResult, FfiError> {
    if handle.is_null() {
        return Err(FfiError::new(LOOM_L2S1_INVALID_HANDLE, "handle is NULL"));
    }
    let program = lock(programs())
        .get(&(handle as usize))
        .cloned()
        .ok_or_else(|| FfiError::new(LOOM_L2S1_INVALID_HANDLE, "handle is closed or invalid"))?;
    let input = if table_name.is_null()
        && matches!(
            read_rel(root(program.plan())?.input.as_ref())?.read_type,
            Some(ReadType::ExtensionTable(_))
        ) {
        Some(&[][..])
    } else {
        None
    };
    let catalog = match catalog(
        &program,
        table_name,
        if table_name.is_null() {
            input
        } else {
            Some(&[])
        },
    ) {
        Ok(catalog) => catalog,
        Err(error) if !error.unsupported_layout => {
            return Ok(SupportResult::limited(
                substrait_l2core::SupportLimitation::error(
                    SupportComponent::PhysicalInput,
                    "invalid_binding",
                    error.message,
                ),
            ))
        }
        Err(error) => {
            return Ok(SupportResult::unsupported(
                SupportComponent::PhysicalInput,
                "invalid_physical_input",
                error.message,
            ))
        }
    };
    let mut support = program.support(&catalog, backend.into_core());
    if support.is_supported() {
        if let Err(error) = result_schema(&program) {
            support.add_limitation(substrait_l2core::SupportLimitation::unsupported(
                SupportComponent::Output,
                "unsupported_output",
                error.message,
            ));
        }
    }
    Ok(support)
}

/// Check L2S1, physical-input and Arrow-output support and return a structured
/// result. A supported request returns `LOOM_L2S1_OK`. A limited request fills
/// `out_support`, returns `LOOM_L2S1_RUN_ERROR`, and preserves the first reason
/// in `loom_l2s1_last_error`. Normalizer diagnostics use the same Rust types in
/// adapters that convert another plan representation into L2S1.
///
/// # Safety
/// Handle and `table_name` follow `loom_l2s1_preflight`. `out_support` must be
/// writable and disjoint from the other inputs.
#[no_mangle]
pub unsafe extern "C" fn loom_l2s1_support(
    handle: *const LoomL2S1Handle,
    table_name: *const c_char,
    backend: LoomBackend,
    out_support: *mut LoomL2S1SupportResult,
) -> i32 {
    entry(|| {
        if out_support.is_null() {
            return Err(FfiError::invalid("out_support must not be NULL"));
        }
        unsafe { out_support.write(LoomL2S1SupportResult::default()) };
        let support = support_impl(handle, table_name, backend)?;
        unsafe { out_support.write(LoomL2S1SupportResult::from_core(&support)) };
        if let Some(limitation) = support.first_limitation() {
            return Err(FfiError::run(limitation.to_string()));
        }
        Ok(())
    })
    .map(|_| LOOM_L2S1_OK)
    .unwrap_or_else(|code| code)
}

fn stream_session(
    handle: *const LoomL2S1StreamHandle,
) -> Result<Arc<Mutex<StreamSession>>, FfiError> {
    if handle.is_null() {
        return Err(FfiError::new(
            LOOM_L2S1_INVALID_HANDLE,
            "stream handle is NULL",
        ));
    }
    lock(streams())
        .get(&(handle as usize))
        .cloned()
        .ok_or_else(|| {
            FfiError::new(
                LOOM_L2S1_INVALID_HANDLE,
                "stream handle is closed or invalid",
            )
        })
}

fn emit_stream_event(
    program: &Program,
    selected: LoomBackend,
    event: StreamEvent,
    emit: unsafe extern "C" fn(*mut c_void, *const LoomStreamEvent) -> i32,
    context: *mut c_void,
) -> Result<Option<(u64, u64)>, FfiError> {
    let (kind, backend, ipc, window_id, first, last, window_count, source_rows, published) =
        match event {
            StreamEvent::Window(window) => {
                let input_rows = window.last.saturating_sub(window.first);
                let output_rows = window.execution.rows.len() as u64;
                (
                    LoomStreamEventKind::LOOM_STREAM_WINDOW,
                    LoomBackend::from_core(window.execution.backend)?,
                    ipc_stream(program, &window.execution.rows)?,
                    window.window_id,
                    window.first,
                    window.last,
                    0,
                    0,
                    Some((input_rows, output_rows)),
                )
            }
            StreamEvent::End(end) => (
                LoomStreamEventKind::LOOM_STREAM_END,
                selected,
                Vec::new(),
                0,
                0,
                0,
                end.window_count,
                end.source_rows,
                None,
            ),
        };
    let event = LoomStreamEvent {
        kind,
        backend,
        ipc_bytes: if ipc.is_empty() {
            std::ptr::null()
        } else {
            ipc.as_ptr()
        },
        ipc_len: ipc.len(),
        window_id,
        first,
        last,
        window_count,
        source_rows,
    };
    let status = unsafe { emit(context, &event) };
    if status != LOOM_L2S1_OK {
        return Err(FfiError::run(format!(
            "stream event consumer failed with status {status}"
        )));
    }
    Ok(published)
}

/// Open a bounded incremental input session. The input starts empty and is
/// supplied through `loom_l2s1_stream_push`. Explicit JIT support is checked
/// before a handle is returned; there is no fallback for explicit JIT.
///
/// # Safety
/// `handle` must be live, strings and option pointers must be valid, and
/// `out_handle` must be writable. The returned token must be finished or closed.
#[no_mangle]
pub unsafe extern "C" fn loom_l2s1_stream_open(
    handle: *const LoomL2S1Handle,
    table_name: *const c_char,
    limits: *const LoomRunLimits,
    options: *const LoomStreamOptions,
    backend: LoomBackend,
    out_handle: *mut *mut LoomL2S1StreamHandle,
) -> i32 {
    entry(|| {
        if !out_handle.is_null() {
            unsafe {
                std::ptr::write(out_handle, std::ptr::null_mut());
            }
        }
        if out_handle.is_null() {
            return Err(FfiError::invalid("out_handle must not be NULL"));
        }
        if handle.is_null() {
            return Err(FfiError::new(LOOM_L2S1_INVALID_HANDLE, "handle is NULL"));
        }
        if limits.is_null() || options.is_null() {
            return Err(FfiError::invalid("limits and options must not be NULL"));
        }
        let limits = unsafe { *limits }.into_core()?;
        let options = unsafe { *options }.into_core()?;
        let program = lock(programs())
            .get(&(handle as usize))
            .cloned()
            .ok_or_else(|| {
                FfiError::new(LOOM_L2S1_INVALID_HANDLE, "handle is closed or invalid")
            })?;
        let catalog = catalog(&program, table_name, Some(&[]))?;
        let mut owners = StreamOwners::new(program, catalog);
        owners.bind()?;
        let stream = owners.stream(backend.into_core(), &limits, options)?;
        let session = Arc::new(Mutex::new(StreamSession {
            stream: Some(stream),
            owners,
            poisoned: false,
            publication: PublicationProgress::default(),
        }));
        static NEXT_STREAM: AtomicUsize = AtomicUsize::new(1);
        let token = NEXT_STREAM.fetch_add(1, Ordering::Relaxed);
        if token == 0 {
            return Err(FfiError::run("stream handle space exhausted"));
        }
        let mut streams = lock(streams());
        if streams.contains_key(&token) {
            return Err(FfiError::run("stream handle space exhausted"));
        }
        streams.insert(token, session);
        unsafe {
            std::ptr::write(out_handle, token as *mut LoomL2S1StreamHandle);
        }
        Ok(())
    })
    .map(|_| LOOM_L2S1_OK)
    .unwrap_or_else(|code| code)
}

unsafe fn stream_push_impl(
    handle: *const LoomL2S1StreamHandle,
    input_bytes: *const u8,
    input_len: usize,
    emit: LoomStreamEmit,
    context: *mut c_void,
    out_progress: *mut LoomPublicationProgress,
) -> Result<(), FfiError> {
    unsafe { write_publication(out_progress, PublicationProgress::default()) };
    let session = stream_session(handle)?;
    let mut session = lock(&session);
    let result = (|| {
        if session.poisoned {
            return Err(FfiError::run("stream is poisoned"));
        }
        session.poisoned = true;
        let input = unsafe { optional_input_slice(input_bytes, input_len) }?.unwrap_or_default();
        let emit = emit.ok_or_else(|| FfiError::invalid("stream callback must not be NULL"))?;
        let program = session.owners.program();
        let StreamSession {
            stream,
            publication,
            ..
        } = &mut *session;
        let selected = LoomBackend::from_core(
            stream
                .as_ref()
                .ok_or_else(|| FfiError::new(LOOM_L2S1_INVALID_HANDLE, "stream is finishing"))?
                .backend(),
        )?;
        let result = stream
            .as_mut()
            .expect("stream presence was checked")
            .push_events(input, |event| {
                let published = emit_stream_event(&program, selected, event, emit, context)
                    .map_err(|error| std::io::Error::other(error.message))?;
                if let Some((input_rows, output_rows)) = published {
                    publication.publish(input_rows, output_rows);
                }
                Ok(())
            });
        match result {
            Ok(()) => {
                session.poisoned = false;
                Ok(())
            }
            Err(error) => Err(FfiError::run(error.to_string())),
        }
    })();
    unsafe { write_publication(out_progress, session.publication) };
    result.map_err(|error| publication_error(error, session.publication))
}

/// Push an arbitrary input fragment and synchronously emit every completed
/// window. The callback returns `LOOM_L2S1_OK` to continue. Its IPC pointer is
/// borrowed and must be copied if retained. Any push or callback error poisons
/// the session; only close is valid afterwards. Error text retains published
/// input/output counts; earlier successful windows cannot be retracted.
///
/// # Safety
/// The stream handle must be live, input must be readable for `input_len`
/// bytes (NULL is allowed only for an empty fragment), and the callback must be
/// valid for synchronous invocation with `context`.
#[no_mangle]
pub unsafe extern "C" fn loom_l2s1_stream_push(
    handle: *const LoomL2S1StreamHandle,
    input_bytes: *const u8,
    input_len: usize,
    emit: LoomStreamEmit,
    context: *mut c_void,
) -> i32 {
    entry(|| unsafe {
        stream_push_impl(
            handle,
            input_bytes,
            input_len,
            emit,
            context,
            std::ptr::null_mut(),
        )
    })
    .map(|_| LOOM_L2S1_OK)
    .unwrap_or_else(|code| code)
}

/// Push with structured publication counts on both success and failure.
///
/// # Safety
/// The same requirements as `loom_l2s1_stream_push` apply. `out_progress` must
/// be writable and disjoint from the input.
#[no_mangle]
pub unsafe extern "C" fn loom_l2s1_stream_push_progress(
    handle: *const LoomL2S1StreamHandle,
    input_bytes: *const u8,
    input_len: usize,
    emit: LoomStreamEmit,
    context: *mut c_void,
    out_progress: *mut LoomPublicationProgress,
) -> i32 {
    entry(|| {
        if out_progress.is_null() {
            return Err(FfiError::invalid("out_progress must not be NULL"));
        }
        unsafe { stream_push_impl(handle, input_bytes, input_len, emit, context, out_progress) }
    })
    .map(|_| LOOM_L2S1_OK)
    .unwrap_or_else(|code| code)
}

unsafe fn stream_finish_impl(
    handle: *mut LoomL2S1StreamHandle,
    emit: LoomStreamEmit,
    context: *mut c_void,
    out_progress: *mut LoomPublicationProgress,
) -> Result<(), FfiError> {
    unsafe { write_publication(out_progress, PublicationProgress::default()) };
    if handle.is_null() {
        return Err(FfiError::new(
            LOOM_L2S1_INVALID_HANDLE,
            "stream handle is NULL",
        ));
    }
    let session = lock(streams()).remove(&(handle as usize)).ok_or_else(|| {
        FfiError::new(
            LOOM_L2S1_INVALID_HANDLE,
            "stream handle is closed or invalid",
        )
    })?;
    let mut session = lock(&session);
    let result = (|| {
        let emit = emit.ok_or_else(|| FfiError::invalid("stream callback must not be NULL"))?;
        session.poisoned = true;
        let program = session.owners.program();
        let stream = session
            .stream
            .take()
            .ok_or_else(|| FfiError::new(LOOM_L2S1_INVALID_HANDLE, "stream is finishing"))?;
        let selected = LoomBackend::from_core(stream.backend())?;
        let publication = &mut session.publication;
        stream
            .finish_events(|event| {
                let published = emit_stream_event(&program, selected, event, emit, context)
                    .map_err(|error| std::io::Error::other(error.message))?;
                if let Some((input_rows, output_rows)) = published {
                    publication.publish(input_rows, output_rows);
                }
                Ok(())
            })
            .map_err(|error| FfiError::run(error.to_string()))
    })();
    unsafe { write_publication(out_progress, session.publication) };
    result.map_err(|error| publication_error(error, session.publication))
}

/// Finish at EOF, emit the final result window after all decoding, execution
/// and limit checks succeed, then one End event. Pushes never emit rows. This
/// consumes the handle on both success and failure. No End event is emitted
/// when decoding, execution, limits, IPC serialization or the callback fails.
/// If the final window was accepted but a later callback fails, its counts and
/// rows remain published. Error text retains those counts.
///
/// # Safety
/// The stream handle must be live and the callback must be valid for
/// synchronous invocation with `context`.
#[no_mangle]
pub unsafe extern "C" fn loom_l2s1_stream_finish(
    handle: *mut LoomL2S1StreamHandle,
    emit: LoomStreamEmit,
    context: *mut c_void,
) -> i32 {
    entry(|| unsafe { stream_finish_impl(handle, emit, context, std::ptr::null_mut()) })
        .map(|_| LOOM_L2S1_OK)
        .unwrap_or_else(|code| code)
}

/// Finish with structured publication counts on both success and failure.
///
/// # Safety
/// The same requirements as `loom_l2s1_stream_finish` apply. `out_progress`
/// must be writable.
#[no_mangle]
pub unsafe extern "C" fn loom_l2s1_stream_finish_progress(
    handle: *mut LoomL2S1StreamHandle,
    emit: LoomStreamEmit,
    context: *mut c_void,
    out_progress: *mut LoomPublicationProgress,
) -> i32 {
    entry(|| {
        if out_progress.is_null() {
            return Err(FfiError::invalid("out_progress must not be NULL"));
        }
        unsafe { stream_finish_impl(handle, emit, context, out_progress) }
    })
    .map(|_| LOOM_L2S1_OK)
    .unwrap_or_else(|code| code)
}

/// Close a stream and discard pending output. NULL is a no-op. A repeated,
/// finished, or foreign handle is rejected through `loom_l2s1_last_error`.
#[no_mangle]
pub extern "C" fn loom_l2s1_stream_close(handle: *mut LoomL2S1StreamHandle) {
    let _ = entry(|| {
        if handle.is_null() {
            return Ok(());
        }
        let removed = lock(streams()).remove(&(handle as usize));
        if removed.is_none() {
            return Err(FfiError::new(
                LOOM_L2S1_INVALID_HANDLE,
                "stream handle is closed or invalid",
            ));
        }
        Ok(())
    });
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
