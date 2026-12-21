use crate::{
    analysis::{Analysis, Fallibility, HostPolicy, Requirements},
    Error, Result, Stage,
};
use loom_decode::{
    program::{self, Op},
    record::{self, RecordInput},
    PortableInput as PhysicalDecoder,
};
use loom_ir::execution::StaticBounds;
use loom_jit::{Cell, Limits};
#[cfg(feature = "jit")]
use loom_jit::{DirectKernel, DirectStream, Query};
pub use loom_jit::{StreamEnd, StreamOptions};
use prost::Message;
use std::sync::Arc;
#[cfg(feature = "jit")]
use std::sync::OnceLock;
use std::{
    collections::BTreeMap,
    io::{self, Read},
};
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

#[derive(Debug)]
pub struct Execution {
    pub rows: Vec<Vec<Cell>>,
    pub backend: Backend,
    pub cache_hit: Option<bool>,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct ExecutionUsage {
    pub steps: usize,
    pub input_bytes: usize,
    pub output_cells: usize,
    pub output_bytes: usize,
    pub scratch_bytes: usize,
}

#[cfg(feature = "jit")]
impl ExecutionUsage {
    pub(crate) fn accumulate(&mut self, other: Self) -> Result<()> {
        fn add(left: &mut usize, value: usize) -> Result<()> {
            *left = left.checked_add(value).ok_or_else(|| {
                Error::new(
                    Stage::ResourceLimit,
                    "usage_overflow",
                    "cumulative usage overflow",
                )
            })?;
            Ok(())
        }
        add(&mut self.steps, other.steps)?;
        add(&mut self.input_bytes, other.input_bytes)?;
        add(&mut self.output_cells, other.output_cells)?;
        add(&mut self.output_bytes, other.output_bytes)?;
        add(&mut self.scratch_bytes, other.scratch_bytes)
    }
}

#[derive(Debug)]
pub struct IndexedWindow {
    pub offset: u64,
    pub count: u64,
    pub execution: Execution,
    pub usage: ExecutionUsage,
}

pub struct IndexedWindowSession<'a> {
    #[cfg(feature = "jit")]
    bound: &'a BoundProgram<'a>,
    #[cfg(not(feature = "jit"))]
    _unavailable: std::marker::PhantomData<&'a ()>,
    remaining: RunLimits,
    usage: ExecutionUsage,
    progress: crate::PublicationProgress,
    failed: bool,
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
    #[cfg(feature = "jit")]
    inner: DirectStream<'a>,
    #[cfg(not(feature = "jit"))]
    _unavailable: std::marker::PhantomData<&'a ()>,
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
    pub(crate) fn charge(&mut self, usage: ExecutionUsage) -> Result<()> {
        fn take(left: &mut usize, used: usize, code: &'static str) -> Result<()> {
            *left = left.checked_sub(used).ok_or_else(|| {
                Error::new(
                    Stage::ResourceLimit,
                    code,
                    "cumulative execution budget exceeded",
                )
            })?;
            Ok(())
        }
        take(&mut self.max_steps, usage.steps, "step_budget")?;
        take(&mut self.max_input_bytes, usage.input_bytes, "input_budget")?;
        take(
            &mut self.max_output_cells,
            usage.output_cells,
            "output_cell_budget",
        )?;
        take(
            &mut self.max_output_bytes,
            usage.output_bytes,
            "output_byte_budget",
        )?;
        take(
            &mut self.max_scratch_bytes,
            usage.scratch_bytes,
            "scratch_budget",
        )?;
        Ok(())
    }

    /// Check a complete operation without consuming the caller's limits.
    pub(crate) fn check_usage(mut self, usage: ExecutionUsage) -> Result<()> {
        self.charge(usage)
    }

    #[cfg(feature = "jit")]
    fn engine(self) -> Limits {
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
    fn input(input: &PhysicalDecoder) -> Self {
        match input {
            PhysicalDecoder::Fold(input) => Self {
                max_bytes: input.max_bytes(),
                max_rows: input.max_rows(),
                header_steps: 0,
                row_steps: 1,
            },
            PhysicalDecoder::Record(input) => {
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

/// A host grant bound to content, not a path supplied by the producer.
/// The host opens the source only after policy, JIT and budget checks.
#[derive(Clone)]
pub struct LocalFile {
    open: Arc<dyn Fn() -> io::Result<Box<dyn Read>> + Send + Sync>,
    len: u64,
    digest: blake3::Hash,
    input: PhysicalInput,
}

impl std::fmt::Debug for LocalFile {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LocalFile")
            .field("len", &self.len)
            .field("digest", &self.digest)
            .finish_non_exhaustive()
    }
}

impl LocalFile {
    /// Supply a fresh, host-authorized reader on every call. A filesystem
    /// host must reject non-regular sources with InvalidInput.
    pub fn new(
        open: impl Fn() -> io::Result<Box<dyn Read>> + Send + Sync + 'static,
        len: u64,
        digest: blake3::Hash,
        mut input: PhysicalInput,
    ) -> Self {
        input.bytes.clear();
        Self {
            open: Arc::new(open),
            len,
            digest,
            input,
        }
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
        let file = (self.open)().map_err(|error| {
            let code = match error.kind() {
                io::ErrorKind::InvalidInput => "local_file_not_regular",
                _ => "local_file_open",
            };
            Error::bind(
                code,
                format!("unable to open authorized local file: {error}"),
            )
        })?;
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
    policy: Option<HostPolicy>,
    anonymous: Option<Vec<u8>>,
    indexed: Option<crate::IndexedInput>,
    tables: BTreeMap<Vec<String>, PhysicalInput>,
    local_files: BTreeMap<String, LocalFile>,
}

impl HostCatalog {
    pub fn new() -> Self {
        Self::default()
    }

    /// Apply a host-owned policy to every binding mode, before JIT or input I/O.
    /// A new catalog is required when the host grant changes.
    pub fn with_policy(mut self, policy: HostPolicy) -> Self {
        self.policy = Some(policy);
        self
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

    pub fn with_indexed(mut self, input: crate::IndexedInput) -> Self {
        self.indexed = Some(input);
        self
    }

    pub fn set_indexed(&mut self, input: crate::IndexedInput) {
        self.indexed = Some(input);
    }

    pub fn clear_indexed(&mut self) {
        self.indexed = None;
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
    Indexed,
    Named(Vec<String>),
    LocalFile(String),
}

pub struct Program {
    plan: Plan,
    encoded: Vec<u8>,
    hash: blake3::Hash,
    schema: Schema,
    source: Source,
    decoder: Option<PhysicalDecoder>,
    indexed: Option<Arc<loom_ir::indexed::Plan>>,
    indexed_columns: Option<Vec<usize>>,
    analysis: Analysis,
}

impl Program {
    /// The single read that was validated at load time. Adapters use this
    /// instead of walking the relation tree independently.
    pub fn source_read(&self) -> Result<&substrait_prost::ReadRel> {
        source_read(&self.plan)
    }

    /// Only anonymous record and fold inputs take an unlabelled byte buffer.
    pub fn expects_anonymous_input(&self) -> bool {
        matches!(self.source, Source::Anonymous)
    }

    pub(crate) fn fixed_record(&self) -> Option<&record::Input> {
        match (&self.source, self.decoder.as_ref()) {
            (Source::Anonymous, Some(PhysicalDecoder::Record(input)))
                if input.fixed_layout().is_some() =>
            {
                Some(input)
            }
            _ => None,
        }
    }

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
        let indexed = crate::indexed::metadata(&plan)?.map(Arc::new);
        let validation;
        let validation_bytes = if let Some(indexed) = indexed.as_ref() {
            validation = crate::indexed::checking_bytes(&plan, indexed)?;
            validation.as_slice()
        } else {
            bytes
        };
        let checked = loom_decode::validate_plan(validation_bytes, 0).map_err(|error| {
            if error.contains("expected boolean expression") {
                Error::validate("invalid_filter", error)
            } else {
                Error::validate("invalid_plan", error)
            }
        })?;
        if !matches!(source, Source::LocalFile(_)) {
            ensure_no_opaque_extensions(&checked)?;
        }
        let indexed_columns = indexed
            .as_ref()
            .and_then(|_| loom_jit::indexed_columns(&checked).ok());
        let schema = Schema {
            names: checked.root().names.clone(),
            types: checked.output_types().to_vec(),
        };
        let decoder = physical_input(&plan)?;
        match &source {
            Source::Anonymous => {
                let expected = match decoder.as_ref() {
                    Some(PhysicalDecoder::Fold(_)) => program::INPUT_URL,
                    Some(PhysicalDecoder::Record(_)) => record::URL,
                    None => unreachable!("anonymous input has a typed decoder"),
                };
                if plan.expected_type_urls != [expected] {
                    return Err(Error::validate(
                        "unexpected_input_declaration",
                        "ExtensionTable must declare its anonymous physical type",
                    ));
                }
            }
            Source::Indexed if plan.expected_type_urls != [crate::indexed::URL] => {
                return Err(Error::validate(
                    "unexpected_input_declaration",
                    "IndexedScan must declare its physical type",
                ));
            }
            Source::Named(_) | Source::LocalFile(_) if !plan.expected_type_urls.is_empty() => {
                return Err(Error::validate(
                    "unexpected_input_declaration",
                    "NamedTable and LocalFiles cannot declare an anonymous physical type",
                ));
            }
            _ => {}
        }
        let analysis =
            crate::analysis::analyze(&checked, decoder.as_ref(), indexed.as_deref(), &schema)?;
        Ok(Self {
            plan,
            encoded: bytes.to_vec(),
            hash: blake3::hash(bytes),
            schema,
            source,
            decoder,
            indexed,
            indexed_columns,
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

    pub fn indexed_plan(&self) -> Option<&loom_ir::indexed::Plan> {
        self.indexed.as_deref()
    }

    pub fn indexed_input(&self, sources: Vec<crate::IndexedSource>) -> Result<crate::IndexedInput> {
        let plan = self.indexed.clone().ok_or_else(|| {
            Error::bind(
                "invalid_indexed_input",
                "this program does not contain an IndexedScan read",
            )
        })?;
        crate::IndexedInput::from_shared(plan, sources)
    }

    pub fn requirements(&self) -> &Requirements {
        &self.analysis.requirements
    }

    pub fn fallibility(&self) -> Fallibility {
        self.analysis.fallibility.clone()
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
            Source::Indexed => self
                .indexed
                .as_ref()
                .and_then(|indexed| {
                    let rows =
                        usize::try_from(indexed.groups.iter().map(|group| group.rows).sum::<u64>())
                            .ok()?;
                    let columns = self.indexed_columns.as_deref()?;
                    let max_bytes = crate::indexed::row_width_for(indexed, columns)
                        .ok()?
                        .checked_mul(rows)?;
                    Some(static_bounds(
                        &self.plan,
                        &self.schema,
                        InputStats {
                            max_bytes,
                            max_rows: rows,
                            header_steps: 0,
                            row_steps: 1,
                        },
                    ))
                })
                .unwrap_or_default(),
            Source::Anonymous | Source::LocalFile(_) => self
                .decoder
                .as_ref()
                .map(InputStats::input)
                .map(|stats| static_bounds(&self.plan, &self.schema, stats))
                .unwrap_or_default(),
        }
    }

    pub(crate) fn authorize(&self, policy: &HostPolicy) -> Result<()> {
        policy
            .authorize_plan(
                &self.plan,
                &self.analysis.requirements,
                &self.analysis.fallibility,
            )
            .map_err(|e| Error::bind("policy_denied", e.to_string()))
    }

    #[cfg(feature = "jit")]
    pub(crate) fn scalar_row_steps(&self) -> Result<usize> {
        // A scalar call replaces the VALUES placeholder with host-supplied rows.
        operator_steps(root(&self.plan)?.input.as_ref())
            .and_then(|steps| steps.checked_add(1))
            .ok_or_else(|| Error::validate("invalid_scalar_plan", "unknown scalar operator cost"))
    }

    pub fn bind<'a>(&'a self, catalog: &'a HostCatalog) -> Result<BoundProgram<'a>> {
        let policy = catalog
            .policy
            .as_ref()
            .cloned()
            .unwrap_or_else(HostPolicy::portable);
        self.authorize(&policy)?;
        if !matches!(self.source, Source::Indexed) && catalog.indexed.is_some() {
            return Err(Error::bind(
                "unexpected_input",
                "this plan does not consume an Indexed input",
            ));
        }
        let (plan, input, local_file, indexed_input) = match &self.source {
            Source::Values(_) => {
                if catalog.anonymous.is_some() {
                    return Err(Error::bind(
                        "unexpected_input",
                        "VirtualTable does not consume an anonymous input",
                    ));
                }
                (self.plan.clone(), None, None, None)
            }
            Source::Anonymous => {
                let input = catalog.anonymous.as_deref().ok_or_else(|| {
                    Error::bind(
                        "missing_input",
                        "ExtensionTable requires an anonymous input",
                    )
                })?;
                (self.plan.clone(), Some(input), None, None)
            }
            Source::Indexed => {
                if catalog.anonymous.is_some() {
                    return Err(Error::bind(
                        "unexpected_input",
                        "IndexedScan uses its typed binding, not an anonymous input",
                    ));
                }
                let input = catalog.indexed.as_ref().ok_or_else(|| {
                    Error::bind(
                        "missing_indexed_input",
                        "IndexedScan requires an IndexedInput",
                    )
                })?;
                input.validate_for(
                    self.indexed
                        .as_ref()
                        .expect("Indexed source has physical metadata"),
                )?;
                (self.plan.clone(), None, None, Some(input))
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
                let plan = bound_plan(&self.plan, Some(physical))?;
                (plan, Some(physical.bytes.as_slice()), None, None)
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
                let plan = bound_plan(&self.plan, Some(&file.input))?;
                (plan, None, Some(file), None)
            }
        };
        let encoded = plan.encode_to_vec();
        let indexed = crate::indexed::metadata(&plan)?.map(Arc::new);
        let validation;
        let validation_bytes = if let Some(indexed) = indexed.as_ref() {
            validation = crate::indexed::checking_bytes(&plan, indexed)?;
            validation.as_slice()
        } else {
            encoded.as_slice()
        };
        let checked = loom_decode::validate_plan(validation_bytes, 0)
            .map_err(|error| Error::bind("invalid_bound_plan", error))?;
        ensure_no_opaque_extensions(&checked)?;
        let indexed_columns = if indexed.is_some() {
            loom_jit::indexed_columns(&checked)
                .map_err(|error| backend_unavailable(format!("{error:#}")))?
        } else {
            vec![]
        };
        let decoder = physical_input(&plan)?;
        let mut analysis =
            crate::analysis::analyze(&checked, decoder.as_ref(), indexed.as_deref(), &self.schema)?;
        // Physical substitution must not erase the logical source identity.
        // Reauthorize after binding because a NamedTable can add a decoder.
        analysis
            .requirements
            .reads
            .clone_from(&self.analysis.requirements.reads);
        policy
            .authorize_plan(&plan, &analysis.requirements, &analysis.fallibility)
            .map_err(|e| Error::bind("policy_denied", e.to_string()))?;
        let stats = match self.source {
            Source::Values(stats) => stats,
            Source::Indexed => {
                let input = indexed_input.expect("Indexed source has a binding");
                let rows = usize::try_from(input.rows())
                    .map_err(|_| Error::bind("invalid_indexed_input", "row count overflow"))?;
                InputStats {
                    max_bytes: input
                        .row_width(&indexed_columns)?
                        .checked_mul(rows)
                        .ok_or_else(|| {
                            Error::bind("invalid_indexed_input", "input byte bound overflow")
                        })?,
                    max_rows: rows,
                    header_steps: 0,
                    row_steps: 1,
                }
            }
            Source::Anonymous | Source::Named(_) | Source::LocalFile(_) => {
                decoder.as_ref().map(InputStats::input).ok_or_else(|| {
                    Error::bind("invalid_physical_input", "unable to inspect physical input")
                })?
            }
        };
        if input.is_some_and(|bytes| bytes.len() > stats.max_bytes) {
            return Err(input_budget(
                "input exceeds the physical reader's byte bound",
            ));
        }
        let bounds = static_bounds(&plan, &self.schema, stats);
        Ok(BoundProgram {
            policy,
            plan,
            encoded,
            #[cfg(feature = "jit")]
            checked: Arc::new(checked),
            decoder,
            indexed,
            #[cfg(feature = "jit")]
            indexed_columns,
            indexed_input,
            analysis,
            #[cfg(feature = "jit")]
            kernel: OnceLock::new(),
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
    policy: HostPolicy,
    plan: Plan,
    encoded: Vec<u8>,
    #[cfg(feature = "jit")]
    checked: Arc<loom_decode::ValidatedPlan>,
    decoder: Option<PhysicalDecoder>,
    indexed: Option<Arc<loom_ir::indexed::Plan>>,
    #[cfg(feature = "jit")]
    indexed_columns: Vec<usize>,
    indexed_input: Option<&'a crate::IndexedInput>,
    analysis: Analysis,
    #[cfg(feature = "jit")]
    kernel: OnceLock<Option<DirectKernel>>,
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
        &self.analysis.requirements
    }

    pub fn fallibility(&self) -> Fallibility {
        self.analysis.fallibility.clone()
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
        let Some(PhysicalDecoder::Record(record)) = self.decoder.as_ref() else {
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
            input_bytes: input.len(),
            output_cells,
            output_bytes,
            scratch_bytes: 0,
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

    pub fn indexed_window(
        &self,
        offset: u64,
        count: u64,
        limits: RunLimits,
    ) -> Result<IndexedWindow> {
        let mut session = self.indexed_windows(limits)?;
        session
            .run(offset, count)
            .map_err(|error| error.into_parts().0)
    }

    pub fn indexed_windows(&self, limits: RunLimits) -> Result<IndexedWindowSession<'_>> {
        let Some(input) = self.indexed_input else {
            return Err(Error::new(
                Stage::Execute,
                "indexed_window_unavailable",
                "row windows require an IndexedScan binding",
            ));
        };
        input.validate_for(
            self.indexed
                .as_ref()
                .expect("Indexed binding has physical metadata"),
        )?;
        self.preflight(Backend::Jit)?;
        self.policy
            .authorize_plan(
                &self.plan,
                &self.analysis.requirements,
                &self.analysis.fallibility,
            )
            .map_err(|error| Error::new(Stage::BindInput, "policy_denied", format!("{error:#}")))?;
        Ok(IndexedWindowSession {
            #[cfg(feature = "jit")]
            bound: self,
            #[cfg(not(feature = "jit"))]
            _unavailable: std::marker::PhantomData,
            remaining: limits,
            usage: ExecutionUsage::default(),
            progress: crate::PublicationProgress::default(),
            failed: false,
        })
    }

    #[cfg(feature = "jit")]
    fn indexed_usage(
        &self,
        count: u64,
        input_bytes: usize,
        output_rows: usize,
    ) -> Result<ExecutionUsage> {
        let rows = usize::try_from(count)
            .map_err(|_| Error::new(Stage::Execute, "usage_overflow", "row count overflow"))?;
        let width = self.schema.types.len();
        let output_cells = output_rows.checked_mul(width).ok_or_else(|| {
            Error::new(
                Stage::Execute,
                "usage_overflow",
                "output cell usage overflow",
            )
        })?;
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
        let output_bytes = output_rows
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
            steps: rows,
            input_bytes,
            output_cells,
            output_bytes,
            scratch_bytes: 0,
        })
    }

    #[cfg(feature = "jit")]
    fn query<'a>(&'a self, input: Option<&'a [u8]>) -> Query<'a> {
        Query::from_checked(self.checked.clone(), self.decoder.as_ref(), input)
            .with_indexed(self.indexed.as_deref())
    }

    #[cfg(feature = "jit")]
    fn prepare(&self, backend: Backend) -> Result<&Option<DirectKernel>> {
        if backend == Backend::Interpreter {
            return Err(Error::new(
                Stage::Execute,
                "backend_unavailable",
                "backend_unavailable: Rust Interpreter was removed",
            ));
        }
        if self.kernel.get().is_none() {
            let kernel = self
                .query(None)
                .prepare_jit()
                .map_err(|error| backend_unavailable(format!("{error:#}")))?;
            let _ = self.kernel.set(kernel);
        }
        Ok(self.kernel.get().expect("initialized JIT preflight"))
    }

    /// Resolve backend support without executing input or reading local files.
    /// Auto returns the concrete backend that execution would select.
    pub fn preflight(&self, backend: Backend) -> Result<Backend> {
        #[cfg(feature = "jit")]
        {
            self.prepare(backend)?;
            Ok(Backend::Jit)
        }
        #[cfg(not(feature = "jit"))]
        {
            let _ = backend;
            Err(backend_unavailable("LLVM JIT not enabled"))
        }
    }

    pub fn run(&self, limits: &RunLimits) -> Result<Vec<Vec<Cell>>> {
        Ok(self.run_with_backend(Backend::Auto, limits)?.rows)
    }

    pub fn run_with_backend(&self, backend: Backend, limits: &RunLimits) -> Result<Execution> {
        self.run_authorized(backend, limits, &self.policy)
    }

    pub fn run_authorized(
        &self,
        backend: Backend,
        limits: &RunLimits,
        policy: &HostPolicy,
    ) -> Result<Execution> {
        policy
            .authorize_plan(
                &self.plan,
                &self.analysis.requirements,
                &self.analysis.fallibility,
            )
            .map_err(|error| Error::new(Stage::BindInput, "policy_denied", format!("{error:#}")))?;
        self.preflight(backend)?;
        if self.indexed.is_some() {
            return Err(Error::new(
                Stage::Execute,
                "indexed_window_required",
                "IndexedScan execution requires an explicit row window",
            ));
        }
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
        #[cfg(feature = "jit")]
        {
            let query = self
                .query(input)
                .with_kernel(self.kernel.get().expect("preflighted kernel").as_ref());
            let execution = query
                .run(&limits.engine())
                .map_err(|error| execution_error(&format!("{error:#}")))?;
            Ok(Execution {
                rows: execution.rows,
                backend: Backend::Jit,
                cache_hit: execution.cache_hit,
            })
        }
        #[cfg(not(feature = "jit"))]
        {
            let _ = (input, limits);
            Err(backend_unavailable("LLVM JIT not enabled"))
        }
    }

    pub fn stream(
        &self,
        backend: Backend,
        limits: &RunLimits,
        options: StreamOptions,
    ) -> Result<InputStream<'_>> {
        if self.local_file.is_some() {
            return Err(Error::new(
                Stage::Execute,
                "unsupported_streaming",
                "LocalFiles requires buffered execution",
            ));
        }
        #[cfg(feature = "jit")]
        {
            let kernel = self.prepare(backend)?.as_ref().ok_or_else(|| {
                backend_unavailable("JIT streaming requires a regular record aggregate kernel")
            })?;
            self.policy
                .authorize_plan(
                    &self.plan,
                    &self.analysis.requirements,
                    &self.analysis.fallibility,
                )
                .map_err(|error| {
                    Error::new(Stage::BindInput, "policy_denied", format!("{error:#}"))
                })?;
            let to_u64 = |value| u64::try_from(value).unwrap_or(u64::MAX);
            let mut options = options;
            options.max_input_bytes = options.max_input_bytes.min(to_u64(limits.max_input_bytes));
            let mut inner = DirectStream::new(self.query(None), kernel, &limits.engine(), options)
                .map_err(|error| {
                    // Header steps and the first output allocation are charged at open.
                    let detail = format!("{error:#}");
                    let mapped = execution_error(&detail);
                    if mapped.stage() == Stage::ResourceLimit {
                        mapped
                    } else {
                        backend_unavailable(detail)
                    }
                })?;
            if let Some(input) = self.input {
                inner
                    .push_events(input, |_| Ok(()))
                    .map_err(|error| execution_error(&format!("{error:#}")))?;
            }
            Ok(InputStream { inner })
        }
        #[cfg(not(feature = "jit"))]
        {
            let _ = (backend, limits, options);
            Err(backend_unavailable("LLVM JIT not enabled"))
        }
    }

    pub fn supports_streaming(&self, backend: Backend) -> bool {
        if self.local_file.is_some() || backend == Backend::Interpreter {
            return false;
        }
        #[cfg(feature = "jit")]
        {
            self.prepare(Backend::Jit)
                .ok()
                .and_then(Option::as_ref)
                .is_some_and(DirectKernel::supports_streaming)
        }
        #[cfg(not(feature = "jit"))]
        {
            false
        }
    }
}

impl IndexedWindowSession<'_> {
    pub const fn progress(&self) -> &crate::PublicationProgress {
        &self.progress
    }

    pub const fn usage(&self) -> &ExecutionUsage {
        &self.usage
    }

    pub const fn remaining_limits(&self) -> &RunLimits {
        &self.remaining
    }

    pub const fn is_poisoned(&self) -> bool {
        self.failed
    }

    pub fn run(
        &mut self,
        offset: u64,
        count: u64,
    ) -> std::result::Result<IndexedWindow, crate::PublicationError<Error>> {
        if self.failed {
            return Err(crate::PublicationError::new(
                Error::new(
                    Stage::Execute,
                    "window_poisoned",
                    "Indexed window session is poisoned",
                ),
                self.progress,
            ));
        }
        self.progress.clear_current_window();
        #[cfg(feature = "jit")]
        let result: Result<IndexedWindow> = self.run_jit(offset, count);
        #[cfg(not(feature = "jit"))]
        let result: Result<IndexedWindow> = {
            let _ = (offset, count);
            Err(backend_unavailable("LLVM JIT not enabled"))
        };
        match result {
            Ok(window) => {
                self.progress
                    .publish(count, window.execution.rows.len() as u64);
                Ok(window)
            }
            Err(error) => {
                self.failed = true;
                Err(crate::PublicationError::new(error, self.progress))
            }
        }
    }

    #[cfg(feature = "jit")]
    fn run_jit(&mut self, offset: u64, count: u64) -> Result<IndexedWindow> {
        let input = self
            .bound
            .indexed_input
            .expect("Indexed window session has a binding");
        let indexed = self
            .bound
            .indexed
            .as_ref()
            .expect("Indexed window session has physical metadata");
        let packed = input.pack(indexed, &self.bound.indexed_columns, offset, count)?;
        self.progress.set_current_window(Some(count), None);
        if packed.len() > self.remaining.max_input_bytes {
            return Err(input_budget(
                "Indexed window exceeds the remaining input byte budget",
            ));
        }
        let execution = self
            .bound
            .query(Some(&packed))
            .with_kernel(
                self.bound
                    .kernel
                    .get()
                    .expect("preflighted Indexed kernel")
                    .as_ref(),
            )
            .run(&self.remaining.engine())
            .map_err(|error| execution_error(&format!("{error:#}")))?;
        let execution = Execution {
            rows: execution.rows,
            backend: Backend::Jit,
            cache_hit: execution.cache_hit,
        };
        let usage = self
            .bound
            .indexed_usage(count, packed.len(), execution.rows.len())?;
        self.progress
            .set_current_window(Some(count), Some(execution.rows.len() as u64));
        self.remaining.charge(usage)?;
        self.usage.accumulate(usage)?;
        Ok(IndexedWindow {
            offset,
            count,
            execution,
            usage,
        })
    }
}

#[cfg(feature = "jit")]
fn stream_event(event: loom_jit::StreamEvent) -> StreamEvent {
    match event {
        loom_jit::StreamEvent::Window(window) => StreamEvent::Window(Window {
            window_id: window.window_id,
            first: window.first,
            last: window.last,
            execution: Execution {
                rows: window.execution.rows,
                backend: Backend::Jit,
                cache_hit: window.execution.cache_hit,
            },
        }),
        loom_jit::StreamEvent::End(end) => StreamEvent::End(end),
    }
}

impl InputStream<'_> {
    pub fn backend(&self) -> Backend {
        #[cfg(feature = "jit")]
        {
            Backend::Jit
        }
        #[cfg(not(feature = "jit"))]
        unreachable!("a stream cannot be constructed without JIT")
    }

    pub fn retained_bytes(&self) -> usize {
        #[cfg(feature = "jit")]
        {
            self.inner.retained_bytes()
        }
        #[cfg(not(feature = "jit"))]
        {
            unreachable!("a stream cannot be constructed without JIT")
        }
    }

    pub fn peak_retained_bytes(&self) -> usize {
        #[cfg(feature = "jit")]
        {
            self.inner.peak_retained_bytes()
        }
        #[cfg(not(feature = "jit"))]
        {
            unreachable!("a stream cannot be constructed without JIT")
        }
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
        emit: impl FnMut(StreamEvent) -> std::io::Result<()>,
    ) -> Result<()> {
        #[cfg(feature = "jit")]
        {
            let mut emit = emit;
            self.inner
                .push_events(bytes, |event| emit(stream_event(event)).map_err(Into::into))
                .map_err(|error| execution_error(&format!("{error:#}")))
        }
        #[cfg(not(feature = "jit"))]
        {
            let _ = (bytes, emit);
            unreachable!("a stream cannot be constructed without JIT")
        }
    }

    pub fn finish(self, mut emit: impl FnMut(Execution) -> std::io::Result<()>) -> Result<()> {
        self.finish_events(|event| match event {
            StreamEvent::Window(window) => emit(window.execution),
            StreamEvent::End(_) => Ok(()),
        })
    }

    pub fn finish_events(self, emit: impl FnMut(StreamEvent) -> std::io::Result<()>) -> Result<()> {
        #[cfg(feature = "jit")]
        {
            let mut emit = emit;
            self.inner
                .finish_events(|event| emit(stream_event(event)).map_err(Into::into))
                .map_err(|error| execution_error(&format!("{error:#}")))
        }
        #[cfg(not(feature = "jit"))]
        {
            let _ = emit;
            unreachable!("a stream cannot be constructed without JIT")
        }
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
        emit: impl FnMut(StreamEvent) -> std::io::Result<()>,
    ) -> Result<()> {
        #[cfg(feature = "jit")]
        {
            let mut emit = emit;
            self.inner
                .read_from_events(reader, |event| {
                    emit(stream_event(event)).map_err(Into::into)
                })
                .map_err(|error| execution_error(&format!("{error:#}")))
        }
        #[cfg(not(feature = "jit"))]
        {
            let _ = (reader, emit);
            unreachable!("a stream cannot be constructed without JIT")
        }
    }
}

fn ensure_no_opaque_extensions(checked: &loom_decode::ValidatedPlan) -> Result<()> {
    if checked.has_opaque_extensions() {
        Err(Error::validate(
            "unverified_extension",
            "unverified extension",
        ))
    } else {
        Ok(())
    }
}

pub(crate) fn source_read(plan: &Plan) -> Result<&substrait_prost::ReadRel> {
    let mut current = root(plan)?.input.as_ref();
    let read = loop {
        let relation =
            current.ok_or_else(|| Error::validate("invalid_root", "missing root input"))?;
        match relation.rel_type.as_ref() {
            Some(RelType::Read(read)) => break read,
            Some(RelType::Filter(filter)) => current = filter.input.as_deref(),
            Some(RelType::Project(project)) => current = project.input.as_deref(),
            Some(RelType::Aggregate(aggregate)) => current = aggregate.input.as_deref(),
            Some(RelType::Sort(sort)) => current = sort.input.as_deref(),
            Some(RelType::Fetch(fetch)) => current = fetch.input.as_deref(),
            _ => {
                return Err(Error::validate(
                    "unsupported_relation",
                    "unable to locate physical read",
                ))
            }
        }
    };
    Ok(read)
}

fn physical_input(plan: &Plan) -> Result<Option<PhysicalDecoder>> {
    let read = source_read(plan)?;
    let (detail, url) = match read.read_type.as_ref() {
        Some(ReadType::ExtensionTable(table))
            if table
                .detail
                .as_ref()
                .is_some_and(|detail| detail.type_url == crate::indexed::URL) =>
        {
            return Ok(None);
        }
        Some(ReadType::ExtensionTable(ExtensionTable {
            detail: Some(detail),
        })) => (detail, detail.type_url.clone()),
        Some(ReadType::LocalFiles(files)) => {
            let Some(FileFormat::Extension(detail)) = files.items[0].file_format.as_ref() else {
                return Err(Error::validate(
                    "unsupported_read",
                    "LocalFiles requires a typed extension format",
                ));
            };
            (detail, detail.type_url.clone())
        }
        _ => return Ok(None),
    };
    let leaf = Plan {
        version: plan.version.clone(),
        expected_type_urls: vec![url.clone()],
        relations: vec![substrait_prost::PlanRel {
            rel_type: Some(plan_rel::RelType::Root(RelRoot {
                input: Some(Rel {
                    rel_type: Some(RelType::Read(Box::new(substrait_prost::ReadRel {
                        base_schema: read.base_schema.clone(),
                        read_type: Some(ReadType::ExtensionTable(ExtensionTable {
                            detail: Some(detail.clone()),
                        })),
                        ..Default::default()
                    }))),
                }),
                names: read
                    .base_schema
                    .as_ref()
                    .map(|schema| schema.names.clone())
                    .unwrap_or_default(),
            })),
            ..Default::default()
        }],
        ..Default::default()
    }
    .encode_to_vec();
    let decoder = match url.as_str() {
        program::INPUT_URL => program::verify_input(&leaf).map(PhysicalDecoder::Fold),
        record::URL => record::verify_input(&leaf).map(PhysicalDecoder::Record),
        _ => {
            return Err(Error::validate(
                "unsupported_read",
                "unsupported physical input type",
            ))
        }
    }
    .map_err(|error| Error::validate("invalid_physical_input", error))?;
    Ok(Some(decoder))
}

fn backend_unavailable(detail: impl Into<String>) -> Error {
    Error::new(Stage::Execute, "backend_unavailable", detail)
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

pub(crate) fn root(plan: &Plan) -> Result<&RelRoot> {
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
                            Some(crate::indexed::URL) => Ok(Source::Indexed),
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

fn bound_plan(plan: &Plan, physical: Option<&PhysicalInput>) -> Result<Plan> {
    let mut bound = plan.clone();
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

pub(crate) fn root_mut(plan: &mut Plan) -> Result<&mut RelRoot> {
    let [relation] = plan.relations.as_mut_slice() else {
        return Err(Error::validate("invalid_root", "expected exactly one root"));
    };
    match &mut relation.rel_type {
        Some(plan_rel::RelType::Root(root)) => Ok(root),
        _ => Err(Error::validate("invalid_root", "expected one RelRoot")),
    }
}

pub(crate) fn replace_read(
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

#[cfg(feature = "jit")]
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
