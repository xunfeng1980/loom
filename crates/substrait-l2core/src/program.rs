#[cfg(feature = "jit")]
use crate::scalar;
use crate::{builder::PORTABLE_PRODUCER, Error, Result, Stage};
use loom_ir_core::execution::StaticBounds;
pub use loom_sql::distribution::{StreamEnd, StreamOptions};
use loom_sql::{
    distribution::{
        fallibility::Fallibility, HostPolicy, InputStream as PortableInputStream,
        Program as PortableProgram, Requirements, StreamEvent as PortableStreamEvent,
    },
    Backend as PortableBackend, Cell, Limits,
};
use loom_substrait_scan::{
    program::{self, Op},
    record::{self, RecordInput},
    PortableInput,
};
use prost::Message;
use std::{collections::BTreeMap, fs::File, io::Read, path::PathBuf};
use substrait_prost::{
    plan_rel,
    r#type::Kind,
    read_rel::{
        local_files::file_or_files::{FileFormat, PathType},
        ExtensionTable, ReadType,
    },
    rel::RelType,
    rel_common::EmitKind,
    ExecutionBehavior, NamedStruct, Plan, Rel, RelRoot, Type, Version,
};

pub const MAX_PLAN_BYTES: usize = 64 * 1024;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Backend {
    Interpreter,
    Jit,
    Auto,
}

impl Backend {
    fn portable(self) -> PortableBackend {
        match self {
            Self::Interpreter => PortableBackend::Interpreter,
            Self::Jit => PortableBackend::Jit,
            Self::Auto => PortableBackend::Auto,
        }
    }

    fn from_portable(backend: PortableBackend) -> Self {
        match backend {
            PortableBackend::Interpreter => Self::Interpreter,
            PortableBackend::Jit => Self::Jit,
            PortableBackend::Auto => Self::Auto,
            _ => unreachable!("L2S1 does not select external database backends"),
        }
    }
}

#[derive(Debug)]
pub struct Execution {
    pub rows: Vec<Vec<Cell>>,
    pub backend: Backend,
    pub cache_hit: Option<bool>,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct ExecutionUsage {
    pub steps: usize,
    pub output_cells: usize,
    pub output_bytes: usize,
}

#[derive(Debug)]
pub struct Window {
    pub window_id: u64,
    pub first: u64,
    pub last: u64,
    pub execution: Execution,
}

#[derive(Debug)]
pub enum StreamEvent {
    Window(Window),
    End(StreamEnd),
}

pub struct InputStream<'a> {
    inner: PortableInputStream<'a>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Schema {
    pub names: Vec<String>,
    pub types: Vec<Type>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct RunLimits {
    pub max_steps: usize,
    pub max_input_bytes: usize,
    pub max_output_cells: usize,
    pub max_output_bytes: usize,
    pub max_scratch_bytes: usize,
}

impl Default for RunLimits {
    fn default() -> Self {
        let limits = Limits::default();
        Self {
            max_steps: limits.max_steps,
            max_input_bytes: 64 << 20,
            max_output_cells: limits.max_cells,
            max_output_bytes: limits.max_bytes,
            max_scratch_bytes: limits.max_scratch_bytes,
        }
    }
}

impl RunLimits {
    fn portable(self) -> Limits {
        Limits {
            max_steps: self.max_steps,
            max_groups: self.max_output_cells,
            max_build_rows: 0,
            max_sort_rows: self.max_output_cells,
            max_cells: self.max_output_cells,
            max_bytes: self.max_output_bytes,
            max_scratch_bytes: self.max_scratch_bytes,
        }
    }
}

#[derive(Clone, Copy, Debug)]
struct InputStats {
    max_bytes: usize,
    max_rows: usize,
    header_steps: usize,
    row_steps: usize,
}

impl InputStats {
    fn portable(input: &PortableInput) -> Self {
        match input {
            PortableInput::Fold(input) => Self {
                max_bytes: input.max_bytes(),
                max_rows: input.max_rows(),
                header_steps: 0,
                row_steps: 1,
            },
            PortableInput::Record(input) => {
                let (header_steps, row_steps) = input.step_cost();
                Self {
                    max_bytes: input.max_bytes(),
                    max_rows: if input.layout().repeat() == record::record_input::Repeat::Once {
                        1
                    } else {
                        program::MAX_ROWS as usize
                    },
                    header_steps,
                    row_steps,
                }
            }
        }
    }

    fn values(rows: usize) -> Self {
        Self {
            max_bytes: 0,
            max_rows: rows,
            header_steps: 0,
            row_steps: 1,
        }
    }
}

#[derive(Clone, Debug)]
pub struct PhysicalInput {
    read_type: ReadType,
    schema: NamedStruct,
    url: String,
    bytes: Vec<u8>,
}

impl PhysicalInput {
    pub fn record(layout: &RecordInput, bytes: impl Into<Vec<u8>>) -> Result<Self> {
        let rel = crate::builder::record(layout)?;
        Self::new(rel, bytes.into(), "invalid_record_input")
    }

    pub fn decode(first: &[Op], next: &[Op], bytes: impl Into<Vec<u8>>) -> Result<Self> {
        let rel = crate::builder::decode(first, next)?;
        Self::new(rel, bytes.into(), "invalid_decode_input")
    }

    fn new(rel: Rel, bytes: Vec<u8>, code: &'static str) -> Result<Self> {
        let Some(RelType::Read(read)) = rel.rel_type else {
            return Err(Error::validate(code, "physical input is not a read"));
        };
        let schema = read
            .base_schema
            .ok_or_else(|| Error::validate(code, "physical input is missing its schema"))?;
        let read_type = read
            .read_type
            .ok_or_else(|| Error::validate(code, "physical input is missing its read type"))?;
        let url = match &read_type {
            ReadType::ExtensionTable(table) => table
                .detail
                .as_ref()
                .map(|d| d.type_url.clone())
                .ok_or_else(|| Error::validate(code, "physical input is missing its detail"))?,
            _ => {
                return Err(Error::validate(
                    code,
                    "physical input must be an extension table",
                ))
            }
        };
        Ok(Self {
            read_type,
            schema,
            url,
            bytes,
        })
    }
}

#[derive(Clone, Debug)]
pub struct LocalFile {
    path: PathBuf,
    len: u64,
    digest: blake3::Hash,
    input: PhysicalInput,
}

impl LocalFile {
    pub fn new(
        path: impl Into<PathBuf>,
        len: u64,
        digest: blake3::Hash,
        mut input: PhysicalInput,
    ) -> Self {
        input.bytes.clear();
        Self {
            path: path.into(),
            len,
            digest,
            input,
        }
    }

    pub fn path(&self) -> &std::path::Path {
        &self.path
    }

    pub const fn len(&self) -> u64 {
        self.len
    }

    pub const fn is_empty(&self) -> bool {
        self.len == 0
    }

    pub const fn digest(&self) -> &blake3::Hash {
        &self.digest
    }

    fn read(&self, max_bytes: usize) -> Result<Vec<u8>> {
        if self.len > max_bytes as u64 {
            return Err(input_budget(
                "authorized local file exceeds the input byte budget",
            ));
        }
        let file = File::open(&self.path).map_err(|error| {
            Error::bind(
                "local_file_open",
                format!("unable to open authorized local file: {error}"),
            )
        })?;
        let metadata = file.metadata().map_err(|error| {
            Error::bind(
                "local_file_metadata",
                format!("unable to inspect authorized local file: {error}"),
            )
        })?;
        if !metadata.is_file() {
            return Err(Error::bind(
                "local_file_not_regular",
                "authorized local path is not a regular file",
            ));
        }
        if metadata.len() != self.len {
            return Err(Error::bind(
                "local_file_length",
                "authorized local file length changed",
            ));
        }
        let mut bytes = Vec::with_capacity(self.len as usize);
        let mut take = file.take(self.len.saturating_add(1));
        take.read_to_end(&mut bytes).map_err(|error| {
            Error::bind(
                "local_file_read",
                format!("unable to read authorized local file: {error}"),
            )
        })?;
        if bytes.len() as u64 != self.len {
            return Err(Error::bind(
                "local_file_length",
                "authorized local file length changed while reading",
            ));
        }
        if blake3::hash(&bytes) != self.digest {
            return Err(Error::bind(
                "local_file_digest",
                "authorized local file digest mismatch",
            ));
        }
        Ok(bytes)
    }
}

fn input_budget(detail: &'static str) -> Error {
    Error::new(Stage::ResourceLimit, "input_budget", detail)
}

#[derive(Clone, Debug, Default)]
pub struct HostCatalog {
    anonymous: Option<Vec<u8>>,
    tables: BTreeMap<Vec<String>, PhysicalInput>,
    local_files: BTreeMap<String, LocalFile>,
}

impl HostCatalog {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_input(mut self, bytes: impl Into<Vec<u8>>) -> Self {
        self.anonymous = Some(bytes.into());
        self
    }

    pub fn set_input(&mut self, bytes: impl Into<Vec<u8>>) {
        self.anonymous = Some(bytes.into());
    }

    pub fn clear_input(&mut self) {
        self.anonymous = None;
    }

    pub fn insert(
        &mut self,
        name: impl Into<String>,
        input: PhysicalInput,
    ) -> Option<PhysicalInput> {
        self.tables.insert(vec![name.into()], input)
    }

    pub fn insert_named(
        &mut self,
        names: Vec<String>,
        input: PhysicalInput,
    ) -> Option<PhysicalInput> {
        self.tables.insert(names, input)
    }

    pub fn with_table(mut self, name: impl Into<String>, input: PhysicalInput) -> Self {
        self.insert(name, input);
        self
    }

    pub fn insert_local_file(
        &mut self,
        uri: impl Into<String>,
        file: LocalFile,
    ) -> Option<LocalFile> {
        self.local_files.insert(uri.into(), file)
    }

    pub fn with_local_file(mut self, uri: impl Into<String>, file: LocalFile) -> Self {
        self.insert_local_file(uri, file);
        self
    }
}

#[derive(Clone, Debug)]
enum Source {
    Values(InputStats),
    Anonymous,
    Named(Vec<String>),
    LocalFile(String),
}

pub struct Program {
    plan: Plan,
    encoded: Vec<u8>,
    hash: blake3::Hash,
    schema: Schema,
    source: Source,
    analysis: PortableProgram,
}

impl Program {
    pub fn load(bytes: &[u8]) -> Result<Self> {
        if bytes.is_empty() || bytes.len() > MAX_PLAN_BYTES {
            return Err(Error::load(
                "invalid_plan_size",
                format!("plan must contain 1..={MAX_PLAN_BYTES} bytes"),
            ));
        }
        let plan =
            Plan::decode(bytes).map_err(|e| Error::load("invalid_protobuf", e.to_string()))?;
        if plan.encode_to_vec() != bytes {
            return Err(Error::load(
                "noncanonical_plan",
                "protobuf is not in canonical encoding",
            ));
        }
        check_envelope(&plan)?;
        let root = root(&plan)?;
        let source = inspect_relation(root.input.as_ref())?;
        let analysis_plan = portable_plan(&plan, None)?;
        let analysis_bytes = analysis_plan.encode_to_vec();
        let analysis =
            PortableProgram::load(&analysis_bytes).map_err(|e| profile_error(&format!("{e:#}")))?;
        let checked = loom_substrait_scan::validate_plan(bytes, 0)
            .map_err(|e| Error::validate("invalid_plan", e))?;
        let schema = Schema {
            names: checked.root().names.clone(),
            types: checked.output_types().to_vec(),
        };
        Ok(Self {
            plan,
            encoded: bytes.to_vec(),
            hash: blake3::hash(bytes),
            schema,
            source,
            analysis,
        })
    }

    pub fn plan(&self) -> &Plan {
        &self.plan
    }

    pub fn encoded(&self) -> &[u8] {
        &self.encoded
    }

    pub const fn hash(&self) -> &blake3::Hash {
        &self.hash
    }

    pub const fn schema(&self) -> &Schema {
        &self.schema
    }

    pub fn requirements(&self) -> &Requirements {
        self.analysis.requirements()
    }

    pub fn fallibility(&self) -> Fallibility {
        self.analysis.fallibility()
    }

    pub fn static_bounds(&self) -> StaticBounds {
        match &self.source {
            Source::Named(_) => StaticBounds {
                max_steps: None,
                max_input_bytes: None,
                max_output_cells: None,
                max_output_bytes: None,
                max_scratch_bytes: (!root(&self.plan)
                    .ok()
                    .and_then(|root| retained_state(root.input.as_ref()))
                    .unwrap_or(false))
                .then_some(0),
            },
            Source::Values(stats) => static_bounds(&self.plan, &self.schema, *stats),
            Source::Anonymous | Source::LocalFile(_) => portable_plan(&self.plan, None)
                .ok()
                .and_then(|plan| portable_stats(&plan))
                .map(|stats| static_bounds(&self.plan, &self.schema, stats))
                .unwrap_or_default(),
        }
    }

    pub fn bind<'a>(&'a self, catalog: &'a HostCatalog) -> Result<BoundProgram<'a>> {
        let (plan, input, local_file) = match &self.source {
            Source::Values(_) => {
                if catalog.anonymous.is_some() {
                    return Err(Error::bind(
                        "unexpected_input",
                        "VirtualTable does not consume an anonymous input",
                    ));
                }
                (portable_plan(&self.plan, None)?, None, None)
            }
            Source::Anonymous => {
                let input = catalog.anonymous.as_deref().ok_or_else(|| {
                    Error::bind(
                        "missing_input",
                        "ExtensionTable requires an anonymous input",
                    )
                })?;
                (portable_plan(&self.plan, None)?, Some(input), None)
            }
            Source::Named(names) => {
                if catalog.anonymous.is_some() {
                    return Err(Error::bind(
                        "unexpected_input",
                        "NamedTable uses its catalog entry, not an anonymous input",
                    ));
                }
                let physical = catalog.tables.get(names).ok_or_else(|| {
                    Error::bind(
                        "missing_table",
                        format!("catalog table {:?} is not bound", names),
                    )
                })?;
                let plan = portable_plan(&self.plan, Some(physical))?;
                (plan, Some(physical.bytes.as_slice()), None)
            }
            Source::LocalFile(uri) => {
                if catalog.anonymous.is_some() {
                    return Err(Error::bind(
                        "unexpected_input",
                        "LocalFiles uses its catalog entry, not an anonymous input",
                    ));
                }
                let file = catalog.local_files.get(uri).ok_or_else(|| {
                    Error::bind(
                        "missing_local_file",
                        format!("local file {uri:?} is not bound"),
                    )
                })?;
                let plan = portable_plan(&self.plan, Some(&file.input))?;
                (plan, None, Some(file))
            }
        };
        let stats = match self.source {
            Source::Values(stats) => stats,
            Source::Anonymous | Source::Named(_) | Source::LocalFile(_) => portable_stats(&plan)
                .ok_or_else(|| {
                    Error::bind("invalid_physical_input", "unable to inspect physical input")
                })?,
        };
        if input.is_some_and(|bytes| bytes.len() > stats.max_bytes) {
            return Err(input_budget(
                "input exceeds the physical reader's byte bound",
            ));
        }
        let bytes = plan.encode_to_vec();
        let runtime = PortableProgram::load(&bytes)
            .map_err(|e| Error::bind("invalid_bound_plan", e.to_string()))?;
        let bounds = static_bounds(&plan, &self.schema, stats);
        Ok(BoundProgram {
            plan,
            encoded: bytes,
            runtime,
            input,
            local_file,
            schema: &self.schema,
            bounds,
        })
    }

    pub fn run(&self, catalog: &HostCatalog, limits: &RunLimits) -> Result<Vec<Vec<Cell>>> {
        self.bind(catalog)?.run(limits)
    }

    pub fn run_with_backend(
        &self,
        catalog: &HostCatalog,
        backend: Backend,
        limits: &RunLimits,
    ) -> Result<Execution> {
        self.bind(catalog)?.run_with_backend(backend, limits)
    }

    /// Resolve backend support without executing input or reading local files.
    /// Auto returns the concrete backend that execution would select.
    pub fn preflight(&self, catalog: &HostCatalog, backend: Backend) -> Result<Backend> {
        self.bind(catalog)?.preflight(backend)
    }

    pub fn run_authorized(
        &self,
        catalog: &HostCatalog,
        backend: Backend,
        limits: &RunLimits,
        policy: &HostPolicy,
    ) -> Result<Execution> {
        self.bind(catalog)?.run_authorized(backend, limits, policy)
    }
}

pub struct BoundProgram<'a> {
    plan: Plan,
    encoded: Vec<u8>,
    runtime: PortableProgram,
    input: Option<&'a [u8]>,
    local_file: Option<&'a LocalFile>,
    schema: &'a Schema,
    bounds: StaticBounds,
}

impl std::fmt::Debug for BoundProgram<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BoundProgram")
            .field("schema", self.schema)
            .field("bounds", &self.bounds)
            .finish_non_exhaustive()
    }
}

impl BoundProgram<'_> {
    pub fn plan(&self) -> &Plan {
        &self.plan
    }

    pub fn encoded(&self) -> &[u8] {
        &self.encoded
    }

    pub const fn schema(&self) -> &Schema {
        self.schema
    }

    pub fn requirements(&self) -> &Requirements {
        self.runtime.requirements()
    }

    pub fn fallibility(&self) -> Fallibility {
        self.runtime.fallibility()
    }

    pub const fn static_bounds(&self) -> &StaticBounds {
        &self.bounds
    }

    fn budget_usage(&self, accepted: Option<usize>, backend: Backend) -> Result<ExecutionUsage> {
        if backend != Backend::Jit {
            return Err(Error::new(
                Stage::Execute,
                "usage_unavailable",
                "execution usage is currently available for explicit JIT only",
            ));
        }
        let root = root(&self.plan)?;
        if retained_state(root.input.as_ref()) != Some(false) {
            return Err(Error::new(
                Stage::Execute,
                "usage_unavailable",
                "execution usage requires a fixed RecordInput Filter/Project",
            ));
        }
        let (_, physical) = loom_substrait_scan::validate_portable_plan(&self.encoded)
            .map_err(|error| Error::new(Stage::Execute, "usage_unavailable", error))?;
        let Some(PortableInput::Record(record)) = physical else {
            return Err(Error::new(
                Stage::Execute,
                "usage_unavailable",
                "execution usage requires a fixed RecordInput Filter/Project",
            ));
        };
        let layout = record.fixed_layout().ok_or_else(|| {
            Error::new(
                Stage::Execute,
                "usage_unavailable",
                "execution usage requires a fixed RecordInput Filter/Project",
            )
        })?;
        let input = self.input.ok_or_else(|| {
            Error::new(
                Stage::BindInput,
                "missing_input",
                "missing RecordInput bytes",
            )
        })?;
        let rows = if input.is_empty() {
            0
        } else {
            layout
                .rows(input.len(), usize::MAX)
                .map_err(|error| Error::new(Stage::Execute, "usage_unavailable", error))?
        };
        let accepted = accepted.unwrap_or(rows);
        if accepted > rows {
            return Err(Error::new(
                Stage::Execute,
                "invalid_usage",
                "Filter/Project produced more rows than its input",
            ));
        }
        let width = self.schema.types.len();
        let steps = rows
            .checked_mul(record.step_cost().1)
            .ok_or_else(|| Error::new(Stage::Execute, "usage_overflow", "step usage overflow"))?;
        let output_cells = accepted.checked_mul(width).ok_or_else(|| {
            Error::new(
                Stage::Execute,
                "usage_overflow",
                "output cell usage overflow",
            )
        })?;
        // Match the fixed-record JIT allocation and finish() budget charge.
        let intermediate = rows
            .checked_mul(width + 1)
            .and_then(|size| size.max(1).checked_mul(8))
            .ok_or_else(|| {
                Error::new(
                    Stage::Execute,
                    "usage_overflow",
                    "output byte usage overflow",
                )
            })?;
        let row_bytes = 64 + width * std::mem::size_of::<Cell>();
        let output_bytes = accepted
            .checked_mul(row_bytes)
            .and_then(|bytes| bytes.checked_add(intermediate))
            .ok_or_else(|| {
                Error::new(
                    Stage::Execute,
                    "usage_overflow",
                    "output byte usage overflow",
                )
            })?;
        Ok(ExecutionUsage {
            steps,
            output_cells,
            output_bytes,
        })
    }

    /// Steps are the exact fixed-record JIT input charge. Pure Filter/Project
    /// emits at most one row per input row, so accepting every input row is a
    /// safe output-cell and output-byte upper bound.
    pub fn usage_upper(&self, backend: Backend) -> Result<ExecutionUsage> {
        self.budget_usage(None, backend)
    }

    /// Return the same budget charges applied by the JIT to this execution,
    /// including its intermediate i64 buffer and the accepted output rows.
    pub fn execution_usage(&self, execution: &Execution) -> Result<ExecutionUsage> {
        self.budget_usage(Some(execution.rows.len()), execution.backend)
    }

    /// Resolve backend support without executing input or reading local files.
    /// Auto returns the concrete backend that execution would select.
    pub fn preflight(&self, backend: Backend) -> Result<Backend> {
        match self.runtime.prepare(backend.portable()) {
            Ok(prepared) => Ok(Backend::from_portable(prepared.backend())),
            Err(error) => {
                #[cfg(feature = "jit")]
                if backend != Backend::Interpreter
                    && scalar::preflight_fixed_sum(&self.encoded).is_ok()
                {
                    return Ok(Backend::Jit);
                }
                Err(Error::new(
                    Stage::Execute,
                    "backend_unavailable",
                    format!("{error:#}"),
                ))
            }
        }
    }

    pub fn run(&self, limits: &RunLimits) -> Result<Vec<Vec<Cell>>> {
        Ok(self.run_with_backend(Backend::Auto, limits)?.rows)
    }

    pub fn run_with_backend(&self, backend: Backend, limits: &RunLimits) -> Result<Execution> {
        self.run_authorized(backend, limits, &HostPolicy::portable())
    }

    pub fn run_authorized(
        &self,
        backend: Backend,
        limits: &RunLimits,
        policy: &HostPolicy,
    ) -> Result<Execution> {
        let prepared = match self.runtime.prepare(backend.portable()) {
            Ok(prepared) => Some(prepared),
            Err(error) => {
                #[cfg(feature = "jit")]
                if backend != Backend::Interpreter
                    && scalar::preflight_fixed_sum(&self.encoded).is_ok()
                {
                    None
                } else {
                    return Err(Error::new(
                        Stage::Execute,
                        "backend_unavailable",
                        format!("{error:#}"),
                    ));
                }
                #[cfg(not(feature = "jit"))]
                return Err(Error::new(
                    Stage::Execute,
                    "backend_unavailable",
                    format!("{error:#}"),
                ));
            }
        };
        policy
            .authorize(&self.runtime)
            .map_err(|error| Error::new(Stage::BindInput, "policy_denied", format!("{error:#}")))?;
        let max_input_bytes = self
            .bounds
            .max_input_bytes
            .unwrap_or(usize::MAX)
            .min(limits.max_input_bytes);
        let local_bytes = self
            .local_file
            .map(|file| file.read(max_input_bytes))
            .transpose()?;
        let input = local_bytes.as_deref().or(self.input);
        if input.is_some_and(|bytes| bytes.len() > max_input_bytes) {
            return Err(input_budget("input exceeds RunLimits.max_input_bytes"));
        }
        let execution = if let Some(prepared) = prepared {
            let execution = prepared
                .run_authorized(input, &limits.portable(), policy)
                .map_err(|error| execution_error(&format!("{error:#}")))?;
            Execution {
                rows: execution.rows,
                backend: Backend::from_portable(execution.backend),
                cache_hit: execution.cache_hit,
            }
        } else {
            #[cfg(feature = "jit")]
            {
                let input = input.ok_or_else(|| {
                    Error::new(
                        Stage::BindInput,
                        "missing_input",
                        "missing RecordInput bytes",
                    )
                })?;
                let execution = scalar::run_fixed_sum(&self.encoded, input, &limits.portable())
                    .map_err(|error| execution_error(&error))?;
                Execution {
                    rows: execution.rows,
                    backend: Backend::Jit,
                    cache_hit: execution.cache_hit,
                }
            }
            #[cfg(not(feature = "jit"))]
            unreachable!("fixed SUM requires the JIT feature")
        };
        Ok(execution)
    }

    pub fn stream(
        &self,
        backend: Backend,
        limits: &RunLimits,
        mut options: StreamOptions,
    ) -> Result<InputStream<'_>> {
        if self.local_file.is_some() {
            return Err(Error::new(
                Stage::Execute,
                "unsupported_streaming",
                "LocalFiles requires buffered execution",
            ));
        }
        let to_u64 = |value| u64::try_from(value).unwrap_or(u64::MAX);
        options.max_input_bytes = options
            .max_input_bytes
            .min(to_u64(limits.max_input_bytes))
            .min(self.bounds.max_input_bytes.map(to_u64).unwrap_or(u64::MAX));
        let mut inner = self
            .runtime
            .stream(
                backend.portable(),
                &limits.portable(),
                &HostPolicy::portable(),
                options,
            )
            .map_err(|error| {
                Error::new(Stage::Execute, "backend_unavailable", format!("{error:#}"))
            })?;
        if let Some(input) = self.input {
            inner
                .push(input, |_| Ok(()))
                .map_err(|error| execution_error(&format!("{error:#}")))?;
        }
        Ok(InputStream { inner })
    }

    pub fn supports_streaming(&self, backend: Backend) -> bool {
        self.local_file.is_none() && self.runtime.supports_streaming(backend.portable())
    }
}

fn stream_event(event: PortableStreamEvent) -> StreamEvent {
    match event {
        PortableStreamEvent::Window(window) => StreamEvent::Window(Window {
            window_id: window.window_id,
            first: window.first,
            last: window.last,
            execution: Execution {
                rows: window.execution.rows,
                backend: Backend::from_portable(window.execution.backend),
                cache_hit: window.execution.cache_hit,
            },
        }),
        PortableStreamEvent::End(end) => StreamEvent::End(end),
    }
}

impl InputStream<'_> {
    pub fn backend(&self) -> Backend {
        Backend::from_portable(self.inner.backend())
    }

    pub fn push(
        &mut self,
        bytes: &[u8],
        mut emit: impl FnMut(Execution) -> std::io::Result<()>,
    ) -> Result<()> {
        self.push_events(bytes, |event| match event {
            StreamEvent::Window(window) => emit(window.execution),
            StreamEvent::End(_) => Ok(()),
        })
    }

    pub fn push_events(
        &mut self,
        bytes: &[u8],
        mut emit: impl FnMut(StreamEvent) -> std::io::Result<()>,
    ) -> Result<()> {
        self.inner
            .push_events(bytes, |event| emit(stream_event(event)).map_err(Into::into))
            .map_err(|error| execution_error(&format!("{error:#}")))
    }

    pub fn finish(self, mut emit: impl FnMut(Execution) -> std::io::Result<()>) -> Result<()> {
        self.finish_events(|event| match event {
            StreamEvent::Window(window) => emit(window.execution),
            StreamEvent::End(_) => Ok(()),
        })
    }

    pub fn finish_events(
        self,
        mut emit: impl FnMut(StreamEvent) -> std::io::Result<()>,
    ) -> Result<()> {
        self.inner
            .finish_events(|event| emit(stream_event(event)).map_err(Into::into))
            .map_err(|error| execution_error(&format!("{error:#}")))
    }

    pub fn read_from(
        self,
        reader: impl Read,
        mut emit: impl FnMut(Execution) -> std::io::Result<()>,
    ) -> Result<()> {
        self.read_from_events(reader, |event| match event {
            StreamEvent::Window(window) => emit(window.execution),
            StreamEvent::End(_) => Ok(()),
        })
    }

    pub fn read_from_events(
        self,
        reader: impl Read,
        mut emit: impl FnMut(StreamEvent) -> std::io::Result<()>,
    ) -> Result<()> {
        self.inner
            .read_from_events(reader, |event| {
                emit(stream_event(event)).map_err(Into::into)
            })
            .map_err(|error| execution_error(&format!("{error:#}")))
    }
}

fn check_envelope(plan: &Plan) -> Result<()> {
    let expected_version = Version {
        minor_number: 110,
        producer: crate::builder::PRODUCER.into(),
        ..Default::default()
    };
    if plan.version != Some(expected_version) {
        return Err(Error::validate(
            "unsupported_version",
            "expected Substrait 0.110 with producer substrait-l2core/1",
        ));
    }
    if plan.execution_behavior
        != Some(ExecutionBehavior {
            variable_eval_mode: substrait_prost::execution_behavior::VariableEvaluationMode::PerPlan
                as i32,
        })
    {
        return Err(Error::validate(
            "unsupported_execution_behavior",
            "expected per-plan expression evaluation",
        ));
    }
    Ok(())
}

fn root(plan: &Plan) -> Result<&RelRoot> {
    let [relation] = plan.relations.as_slice() else {
        return Err(Error::validate(
            "invalid_root",
            "expected exactly one Plan relation",
        ));
    };
    match &relation.rel_type {
        Some(plan_rel::RelType::Root(root)) => Ok(root),
        _ => Err(Error::validate("invalid_root", "expected one RelRoot")),
    }
}

fn inspect_relation(rel: Option<&Rel>) -> Result<Source> {
    let mut current = rel.ok_or_else(|| Error::validate("invalid_root", "missing root input"))?;
    loop {
        match current.rel_type.as_ref() {
            Some(RelType::Read(read)) => {
                return match read.read_type.as_ref() {
                    Some(ReadType::VirtualTable(table)) => {
                        Ok(Source::Values(InputStats::values(table.expressions.len())))
                    }
                    Some(ReadType::NamedTable(table)) => {
                        if table.names.is_empty()
                            || table.names.iter().any(|name| {
                                name.is_empty()
                                    || name.contains(['.', '/', '\\', ':', '*', '?', '[', ']'])
                                    || name.to_ascii_lowercase().starts_with("__loom_")
                            })
                        {
                            Err(Error::validate(
                                "invalid_named_table",
                                "NamedTable requires non-empty logical name parts",
                            ))
                        } else if table.advanced_extension.is_some() {
                            Err(Error::validate(
                                "unsupported_read",
                                "NamedTable.advanced_extension is not part of L2S1",
                            ))
                        } else {
                            Ok(Source::Named(table.names.clone()))
                        }
                    }
                    Some(ReadType::ExtensionTable(table)) => {
                        let url = table.detail.as_ref().map(|d| d.type_url.as_str());
                        match url {
                            Some(program::INPUT_URL | record::URL) => Ok(Source::Anonymous),
                            _ => Err(Error::validate(
                                "unsupported_read",
                                "ExtensionTable must be RecordInput or DecodeInput",
                            )),
                        }
                    }
                    Some(ReadType::LocalFiles(files)) => {
                        if files.advanced_extension.is_some() {
                            return Err(Error::validate(
                                "unsupported_read",
                                "LocalFiles.advanced_extension is not part of L2S1",
                            ));
                        }
                        let [file] = files.items.as_slice() else {
                            return Err(Error::validate(
                                "unsupported_read",
                                "LocalFiles requires exactly one file",
                            ));
                        };
                        if file.start != 0 || file.length != 0 || file.partition_index != 0 {
                            return Err(Error::validate(
                                "unsupported_read",
                                "LocalFiles slices and partitions are not supported",
                            ));
                        }
                        let Some(PathType::UriFile(uri)) = &file.path_type else {
                            return Err(Error::validate(
                                "unsupported_read",
                                "LocalFiles requires one uri_file, not a path, folder or glob",
                            ));
                        };
                        let Some(path) = uri.strip_prefix("file://") else {
                            return Err(Error::validate(
                                "unsupported_read",
                                "LocalFiles accepts only local file:// URIs",
                            ));
                        };
                        if !path.starts_with('/')
                            || path.len() == 1
                            || path.ends_with('/')
                            || path.contains(['\0', '*', '?', '[', ']', '#'])
                        {
                            return Err(Error::validate(
                                "invalid_local_file_uri",
                                "LocalFiles requires one absolute, non-glob file URI",
                            ));
                        }
                        match file.file_format.as_ref() {
                            Some(FileFormat::Extension(detail))
                                if matches!(
                                    detail.type_url.as_str(),
                                    program::INPUT_URL | record::URL
                                ) => {}
                            _ => return Err(Error::validate(
                                "unsupported_read",
                                "LocalFiles requires a RecordInput or DecodeInput extension format",
                            )),
                        }
                        Ok(Source::LocalFile(uri.clone()))
                    }
                    Some(ReadType::IcebergTable(_)) => Err(Error::validate(
                        "host_path_forbidden",
                        "L2S1 plans cannot contain dataset locations",
                    )),
                    None => Err(Error::validate(
                        "unsupported_read",
                        "missing ReadRel.read_type",
                    )),
                }
            }
            Some(RelType::Filter(filter)) => {
                current = filter.input.as_deref().ok_or_else(|| {
                    Error::validate("invalid_relation", "FilterRel is missing its input")
                })?;
            }
            Some(RelType::Project(project)) => {
                if !matches!(
                    project
                        .common
                        .as_ref()
                        .and_then(|common| common.emit_kind.as_ref()),
                    Some(EmitKind::Emit(_))
                ) {
                    return Err(Error::validate(
                        "invalid_emit",
                        "ProjectRel requires an explicit outputMapping",
                    ));
                }
                current = project.input.as_deref().ok_or_else(|| {
                    Error::validate("invalid_relation", "ProjectRel is missing its input")
                })?;
            }
            Some(RelType::Aggregate(aggregate)) => {
                if !matches!(
                    aggregate
                        .common
                        .as_ref()
                        .and_then(|common| common.emit_kind.as_ref()),
                    Some(EmitKind::Emit(_))
                ) {
                    return Err(Error::validate(
                        "invalid_emit",
                        "AggregateRel requires an explicit outputMapping",
                    ));
                }
                current = aggregate.input.as_deref().ok_or_else(|| {
                    Error::validate("invalid_relation", "AggregateRel is missing its input")
                })?;
            }
            Some(RelType::Sort(sort)) => {
                current = sort.input.as_deref().ok_or_else(|| {
                    Error::validate("invalid_relation", "SortRel is missing its input")
                })?;
            }
            Some(RelType::Fetch(fetch)) => {
                current = fetch.input.as_deref().ok_or_else(|| {
                    Error::validate("invalid_relation", "FetchRel is missing its input")
                })?;
            }
            Some(_) => {
                return Err(Error::validate(
                    "unsupported_relation",
                    "L2S1 accepts only ReadRel, ProjectRel, FilterRel, AggregateRel, SortRel and FetchRel",
                ))
            }
            None => {
                return Err(Error::validate(
                    "unsupported_relation",
                    "relation is missing rel_type",
                ))
            }
        }
    }
}

fn portable_plan(plan: &Plan, physical: Option<&PhysicalInput>) -> Result<Plan> {
    let mut bound = plan.clone();
    bound.version.as_mut().expect("checked version").producer = PORTABLE_PRODUCER.into();
    if physical.is_none() {
        match inspect_relation(root(&bound)?.input.as_ref())? {
            Source::Named(_) => {
                if !bound.expected_type_urls.is_empty() {
                    return Err(Error::validate(
                        "unexpected_input_declaration",
                        "NamedTable cannot declare an anonymous physical type",
                    ));
                }
                replace_read(root_mut(&mut bound)?.input.as_mut(), |read| {
                    read.read_type = Some(ReadType::VirtualTable(Default::default()));
                    Ok(())
                })?;
                return Ok(bound);
            }
            Source::LocalFile(_) => {
                if !bound.expected_type_urls.is_empty() {
                    return Err(Error::validate(
                        "unexpected_input_declaration",
                        "LocalFiles cannot declare an anonymous physical type",
                    ));
                }
                let mut url = None;
                replace_read(root_mut(&mut bound)?.input.as_mut(), |read| {
                    let Some(ReadType::LocalFiles(files)) = &read.read_type else {
                        unreachable!("checked LocalFiles read")
                    };
                    let Some(FileFormat::Extension(detail)) = files.items[0].file_format.as_ref()
                    else {
                        unreachable!("checked local extension format")
                    };
                    url = Some(detail.type_url.clone());
                    read.read_type = Some(ReadType::ExtensionTable(ExtensionTable {
                        detail: Some(detail.clone()),
                    }));
                    Ok(())
                })?;
                bound.expected_type_urls = vec![url.expect("checked local extension URL")];
                return Ok(bound);
            }
            _ => {}
        }
    }
    if let Some(physical) = physical {
        replace_read(root_mut(&mut bound)?.input.as_mut(), |read| {
            if read.base_schema.as_ref() != Some(&physical.schema) {
                return Err(Error::bind(
                    "schema_mismatch",
                    "read schema differs from the physical input schema",
                ));
            }
            read.read_type = Some(physical.read_type.clone());
            Ok(())
        })?;
        bound.expected_type_urls = vec![physical.url.clone()];
    }
    Ok(bound)
}

fn root_mut(plan: &mut Plan) -> Result<&mut RelRoot> {
    let [relation] = plan.relations.as_mut_slice() else {
        return Err(Error::validate("invalid_root", "expected exactly one root"));
    };
    match &mut relation.rel_type {
        Some(plan_rel::RelType::Root(root)) => Ok(root),
        _ => Err(Error::validate("invalid_root", "expected one RelRoot")),
    }
}

fn replace_read(
    rel: Option<&mut Rel>,
    replace: impl FnOnce(&mut substrait_prost::ReadRel) -> Result<()>,
) -> Result<()> {
    let mut current = rel.ok_or_else(|| Error::validate("invalid_root", "missing root input"))?;
    loop {
        match current.rel_type.as_mut() {
            Some(RelType::Read(read)) => return replace(read),
            Some(RelType::Filter(filter)) => {
                current = filter.input.as_deref_mut().ok_or_else(|| {
                    Error::validate("invalid_relation", "FilterRel is missing its input")
                })?;
            }
            Some(RelType::Project(project)) => {
                current = project.input.as_deref_mut().ok_or_else(|| {
                    Error::validate("invalid_relation", "ProjectRel is missing its input")
                })?;
            }
            Some(RelType::Aggregate(aggregate)) => {
                current = aggregate.input.as_deref_mut().ok_or_else(|| {
                    Error::validate("invalid_relation", "AggregateRel is missing its input")
                })?;
            }
            Some(RelType::Sort(sort)) => {
                current = sort.input.as_deref_mut().ok_or_else(|| {
                    Error::validate("invalid_relation", "SortRel is missing its input")
                })?;
            }
            Some(RelType::Fetch(fetch)) => {
                current = fetch.input.as_deref_mut().ok_or_else(|| {
                    Error::validate("invalid_relation", "FetchRel is missing its input")
                })?;
            }
            _ => {
                return Err(Error::validate(
                    "unsupported_relation",
                    "unable to locate physical read",
                ))
            }
        }
    }
}

fn portable_stats(plan: &Plan) -> Option<InputStats> {
    let mut portable = plan.clone();
    portable.version.as_mut().expect("checked version").producer = PORTABLE_PRODUCER.into();
    let bytes = portable.encode_to_vec();
    let (_, input) = loom_substrait_scan::validate_portable_plan(&bytes).ok()?;
    input.as_ref().map(InputStats::portable)
}

fn expression_steps(expression: &substrait_prost::Expression) -> Option<usize> {
    use substrait_prost::expression::RexType;
    let children = match expression.rex_type.as_ref()? {
        RexType::Literal(_) | RexType::Selection(_) => 0,
        RexType::Cast(cast) => expression_steps(cast.input.as_deref()?)?,
        RexType::IfThen(if_then) => {
            let mut total = expression_steps(if_then.r#else.as_deref()?)?;
            for branch in &if_then.ifs {
                total = total.checked_add(expression_steps(branch.r#if.as_ref()?)?)?;
                total = total.checked_add(expression_steps(branch.then.as_ref()?)?)?;
            }
            total
        }
        RexType::ScalarFunction(function) => {
            let mut total = 0usize;
            for argument in &function.arguments {
                let Some(substrait_prost::function_argument::ArgType::Value(expression)) =
                    argument.arg_type.as_ref()
                else {
                    return None;
                };
                total = total.checked_add(expression_steps(expression)?)?;
            }
            total
        }
        _ => return None,
    };
    children.checked_add(1)
}

fn operator_steps(rel: Option<&Rel>) -> Option<usize> {
    let rel = rel?;
    match rel.rel_type.as_ref()? {
        RelType::Read(_) => Some(0),
        RelType::Filter(filter) => operator_steps(filter.input.as_deref())?
            .checked_add(1)?
            .checked_add(expression_steps(filter.condition.as_deref()?)?),
        RelType::Project(project) => {
            let mut total = operator_steps(project.input.as_deref())?.checked_add(1)?;
            for expression in &project.expressions {
                total = total.checked_add(expression_steps(expression)?)?;
            }
            Some(total)
        }
        _ => None,
    }
}

fn virtual_expression_steps(rel: Option<&Rel>) -> Option<usize> {
    let mut current = rel?;
    loop {
        match current.rel_type.as_ref()? {
            RelType::Read(read) => {
                let Some(ReadType::VirtualTable(table)) = &read.read_type else {
                    return Some(0);
                };
                let mut total = 0usize;
                for row in &table.expressions {
                    for expression in &row.fields {
                        total = total.checked_add(expression_steps(expression)?)?;
                    }
                }
                return Some(total);
            }
            RelType::Filter(filter) => current = filter.input.as_deref()?,
            RelType::Project(project) => current = project.input.as_deref()?,
            RelType::Aggregate(aggregate) => current = aggregate.input.as_deref()?,
            RelType::Sort(sort) => current = sort.input.as_deref()?,
            _ => return None,
        }
    }
}

fn retained_state(rel: Option<&Rel>) -> Option<bool> {
    let rel = rel?;
    match rel.rel_type.as_ref()? {
        RelType::Read(_) => Some(false),
        RelType::Aggregate(_) | RelType::Sort(_) => Some(true),
        RelType::Filter(filter) => retained_state(filter.input.as_deref()),
        RelType::Project(project) => retained_state(project.input.as_deref()),
        RelType::Fetch(fetch) => retained_state(fetch.input.as_deref()),
        _ => None,
    }
}

fn global_aggregate(rel: Option<&Rel>) -> Option<bool> {
    let rel = rel?;
    match rel.rel_type.as_ref()? {
        RelType::Read(_) => Some(false),
        RelType::Aggregate(aggregate) => Some(
            aggregate.grouping_expressions.is_empty()
                || global_aggregate(aggregate.input.as_deref())?,
        ),
        RelType::Filter(filter) => global_aggregate(filter.input.as_deref()),
        RelType::Project(project) => global_aggregate(project.input.as_deref()),
        RelType::Sort(sort) => global_aggregate(sort.input.as_deref()),
        RelType::Fetch(fetch) => global_aggregate(fetch.input.as_deref()),
        _ => None,
    }
}

fn static_bounds(plan: &Plan, schema: &Schema, stats: InputStats) -> StaticBounds {
    let root = root(plan).ok();
    let operators = root.and_then(|root| operator_steps(root.input.as_ref()));
    let virtual_expressions = root.and_then(|root| virtual_expression_steps(root.input.as_ref()));
    let scan_steps = stats
        .max_rows
        .checked_mul(stats.row_steps)
        .and_then(|steps| steps.checked_add(stats.header_steps));
    let relational_steps = operators.and_then(|steps| stats.max_rows.checked_mul(steps));
    let max_steps = match (scan_steps, relational_steps, virtual_expressions) {
        (Some(scan), Some(relational), Some(values)) => scan
            .checked_add(relational)
            .and_then(|steps| steps.checked_add(values)),
        _ => None,
    };
    let output_rows = if root
        .and_then(|root| global_aggregate(root.input.as_ref()))
        .unwrap_or(false)
    {
        stats.max_rows.max(1)
    } else {
        stats.max_rows
    };
    let max_output_cells = output_rows.checked_mul(schema.types.len());
    let has_text = schema
        .types
        .iter()
        .any(|ty| matches!(ty.kind, Some(Kind::String(_))));
    let row_bytes = 64usize.saturating_add(
        schema
            .types
            .len()
            .saturating_mul(std::mem::size_of::<Cell>()),
    );
    let max_output_bytes = if has_text {
        None
    } else {
        output_rows.checked_mul(row_bytes)
    };
    StaticBounds {
        max_steps,
        max_input_bytes: Some(stats.max_bytes),
        max_output_cells,
        max_output_bytes,
        max_scratch_bytes: (!root
            .and_then(|root| retained_state(root.input.as_ref()))
            .unwrap_or(false))
        .then_some(0),
    }
}

fn profile_error(detail: &str) -> Error {
    let code = if detail.contains("unsupported program relation") {
        "unsupported_relation"
    } else if detail.contains("unsupported program source") {
        "unsupported_read"
    } else if detail.contains("unsupported program type") {
        "unsupported_type"
    } else if detail.contains("invalid filter") || detail.contains("expected boolean expression") {
        "invalid_filter"
    } else if detail.contains("mapping") || detail.contains("output layout") {
        "invalid_emit"
    } else if detail.contains("schema") || detail.contains("result width") {
        "invalid_schema"
    } else if detail.contains("function") || detail.contains("library") {
        "unsupported_function"
    } else {
        "profile_rejected"
    };
    Error::validate(code, detail.to_owned())
}

fn execution_error(detail: &str) -> Error {
    let limited = detail.contains("budget") || detail.contains("limit exceeded");
    let code = if detail.contains("step budget") {
        "step_budget"
    } else if detail.contains("result cell budget") {
        "output_cell_budget"
    } else if detail.contains("materialization byte budget") || detail.contains("text budget") {
        "output_byte_budget"
    } else if detail.contains("input") && limited {
        "input_budget"
    } else if limited {
        "resource_limit"
    } else {
        "execution"
    };
    Error::new(
        if limited {
            Stage::ResourceLimit
        } else {
            Stage::Execute
        },
        code,
        detail.to_owned(),
    )
}
