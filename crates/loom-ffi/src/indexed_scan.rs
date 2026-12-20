//! Typed Indexed HOST_NATIVE reads and the canonical L2S1 JIT boundary.
//! Layout discovery is offline. Every input is pinned and checked before rows
//! are visible; JIT never substitutes a second physical plan or native reader.
use crate::ffi::LoomSidecarError::{self as Error, *};
use crate::l2s1::{
    l2s1_carray::export_batch, record_batch, result_schema, write_publication,
    LoomPublicationProgress, LoomRunLimits,
};
use crate::scan::{check_snapshot, read_at, status};
use arrow::ffi::{FFI_ArrowArray, FFI_ArrowSchema};
use arrow_buffer::{Buffer, NullBuffer};
use arrow_data::ArrayData;
use arrow_schema::{DataType, Field, Schema};
use loom_ir_core::indexed::{Extra, Kind, Plan, Span, FSST_TABLE_SIZE, MAX_VECTOR_BYTES};
use loom_ir_core::sidecar::SidecarOverlay;
use prost::Message;
use std::{
    collections::HashMap,
    ffi::{c_char, c_void, CStr},
    fs::{self, File, Metadata},
    panic::{catch_unwind, AssertUnwindSafe},
    path::Path,
    ptr::NonNull,
    sync::{Arc, Mutex},
};
use substrait_l2core::{
    builder,
    proto::{
        plan_rel, rel::RelType, ExecutionBehavior, Plan as SubstraitPlan, ReadRel, Rel, Version,
    },
    Backend, BoundProgram, HostCatalog, IndexedSource, IndexedWindowSession, Program,
    PublicationProgress, RunLimits,
};

type Result<T> = std::result::Result<T, Error>;

// The Lance FSST header stores the active symbol count in its low byte.
// There are count little-endian 8-byte symbols followed by count lengths.
// The page's input binding covers this table and all its compressed rows.
struct Symbols {
    table: Box<[u8; FSST_TABLE_SIZE as usize]>,
    count: usize,
}

impl Symbols {
    fn parse(table: Box<[u8; FSST_TABLE_SIZE as usize]>) -> Result<Self> {
        let count = table[0] as usize;
        if &table[4..8] != b"TSSF"
            || table[3] != 1
            || table[8 + 8 * count..8 + 9 * count]
                .iter()
                .any(|n| !(1..=8).contains(n))
        {
            return Err(VerificationFailed);
        }
        Ok(Self { table, count })
    }

    fn append(&self, codes: &[u8], out: &mut Vec<u8>) -> Result<()> {
        let mut it = codes.iter();
        while let Some(&code) = it.next() {
            let value = if code == 255 {
                std::slice::from_ref(it.next().ok_or(VerificationFailed)?)
            } else {
                let i = code as usize;
                if i >= self.count {
                    return Err(VerificationFailed);
                }
                let start = 8 + 8 * i;
                let size = self.table[8 + 8 * self.count + i] as usize;
                &self.table[start..start + size]
            };
            if out.len() + value.len() > MAX_VECTOR_BYTES as usize {
                return Err(VerificationFailed);
            }
            out.extend_from_slice(value);
        }
        Ok(())
    }
}

struct FsstRun {
    symbols: Arc<Symbols>,
    ends: Vec<u32>,
}

struct Run {
    file: usize,
    start: u64,
    end: u64,
    offset: Option<u64>,
    width: u64,
    tail: Vec<(u64, u64)>,
    fsst: Option<FsstRun>,
}

struct Column {
    runs: Vec<Run>,
    ty: DataType,
    width: Option<u64>,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct LoomIndexJitUsage {
    pub steps: u64,
    pub input_bytes: u64,
    pub output_cells: u64,
    pub output_bytes: u64,
    pub scratch_bytes: u64,
}

fn indexed_error(error: substrait_l2core::Error) -> Error {
    match error.code() {
        "invalid_indexed_input" => VerificationFailed,
        "backend_unavailable" => BackendUnavailable,
        _ => ExecutionFailed,
    }
}

struct IndexedJit {
    session: Mutex<Option<IndexedWindowSession<'static>>>,
    // `bound` references the two heap-owned values below. Their addresses stay
    // stable until Drop releases the session, bound and then those values.
    bound: NonNull<BoundProgram<'static>>,
    _catalog: Box<HostCatalog>,
    program: Box<Program>,
}

impl IndexedJit {
    fn new(program: Program, sources: Vec<IndexedSource>) -> Result<Self> {
        let input = program.indexed_input(sources).map_err(indexed_error)?;
        let program = Box::new(program);
        let catalog = Box::new(HostCatalog::new().with_indexed(input));
        let bound = unsafe {
            let program = &*program as *const Program;
            let catalog = &*catalog as *const HostCatalog;
            (*program).bind(&*catalog).map_err(indexed_error)?
        };
        if bound.preflight(Backend::Jit).map_err(indexed_error)? != Backend::Jit {
            return Err(BackendUnavailable);
        }
        let bound = NonNull::from(Box::leak(Box::new(bound)));
        Ok(Self {
            session: Mutex::new(None),
            bound,
            _catalog: catalog,
            program,
        })
    }

    fn bound(&self) -> &'static BoundProgram<'static> {
        unsafe { self.bound.as_ref() }
    }
}

impl Drop for IndexedJit {
    fn drop(&mut self) {
        self.session
            .get_mut()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take();
        unsafe { drop(Box::from_raw(self.bound.as_ptr())) };
    }
}

pub struct LoomIndex {
    files: Vec<(File, Metadata)>,
    columns: Vec<Column>,
    rows: u64,
    jit: Option<IndexedJit>,
}

fn indexed_read(rel: &Rel) -> Result<&ReadRel> {
    match rel.rel_type.as_ref().ok_or(BackendUnavailable)? {
        RelType::Read(read) => Ok(read),
        RelType::Filter(filter) => indexed_read(filter.input.as_deref().ok_or(BackendUnavailable)?),
        RelType::Project(project) => {
            indexed_read(project.input.as_deref().ok_or(BackendUnavailable)?)
        }
        RelType::Aggregate(aggregate) => {
            indexed_read(aggregate.input.as_deref().ok_or(BackendUnavailable)?)
        }
        RelType::Sort(sort) => indexed_read(sort.input.as_deref().ok_or(BackendUnavailable)?),
        RelType::Fetch(fetch) => indexed_read(fetch.input.as_deref().ok_or(BackendUnavailable)?),
        _ => Err(BackendUnavailable),
    }
}

fn canonical_execution(indexed_plan: &SubstraitPlan, execution_bytes: &[u8]) -> Result<Vec<u8>> {
    let mut execution = SubstraitPlan::decode(execution_bytes).map_err(|_| DecodeFailed)?;
    if execution.encode_to_vec() != execution_bytes {
        return Err(DecodeFailed);
    }
    let expected = loom_ir_core::substrait::read_table(indexed_plan).ok_or(VerificationFailed)?;
    let [relation] = execution.relations.as_slice() else {
        return Err(BackendUnavailable);
    };
    let Some(plan_rel::RelType::Root(root)) = &relation.rel_type else {
        return Err(BackendUnavailable);
    };
    let input = root.input.as_ref().ok_or(BackendUnavailable)?;
    if indexed_read(input)? != expected {
        return Err(VerificationFailed);
    }
    execution.version = Some(Version {
        minor_number: 110,
        producer: builder::PRODUCER.into(),
        ..Default::default()
    });
    execution.execution_behavior = Some(ExecutionBehavior {
        variable_eval_mode:
            substrait_l2core::proto::execution_behavior::VariableEvaluationMode::PerPlan as i32,
    });
    execution
        .expected_type_urls
        .clone_from(&indexed_plan.expected_type_urls);
    Ok(execution.encode_to_vec())
}

fn prepare_jit(indexed_plan: &SubstraitPlan, execution_bytes: &[u8]) -> Result<Program> {
    let canonical = canonical_execution(indexed_plan, execution_bytes)?;
    Program::load(&canonical).map_err(|_| BackendUnavailable)
}

fn latest(root: &Path) -> Result<u64> {
    let mut latest = 0;
    for entry in fs::read_dir(root.join("_versions")).map_err(|_| IoError)? {
        let name = entry.map_err(|_| IoError)?.file_name();
        let Some(stem) = name.to_str().and_then(|s| s.strip_suffix(".manifest")) else {
            continue;
        };
        if !stem.bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }
        let n = stem.parse::<u64>().map_err(|_| VerificationFailed)?;
        latest = latest.max(if stem.len() == 20 { u64::MAX - n } else { n });
    }
    Ok(latest)
}

impl LoomIndex {
    fn open(path: &Path, version: u64, overlay: SidecarOverlay) -> Result<(Self, Schema)> {
        let (plan, rows) = Plan::verified(&overlay).map_err(|_| VerificationFailed)?;
        let bindings = overlay
            .bindings
            .into_iter()
            .map(|b| (b.host_data_range.1, b.content_hash));
        Self::open_verified(path, version, plan, rows, bindings)
    }

    fn open_verified(
        path: &Path,
        version: u64,
        plan: Plan,
        rows: u64,
        bindings: impl ExactSizeIterator<Item = (u64, String)>,
    ) -> Result<(Self, Schema)> {
        let root = path.canonicalize().map_err(|_| IoError)?;
        if bindings.len() != plan.sources.len()
            || plan.version.is_some() != root.is_dir()
            || (version != 0 && plan.version != Some(version))
        {
            return Err(VerificationFailed);
        }
        let mut files = vec![];
        for (name, (size, hash)) in plan.sources.iter().zip(bindings) {
            let input = if name.is_empty() {
                root.clone()
            } else {
                root.join(name)
            };
            // All relative paths are limited to the three dataset subdirectories.
            // Disallow links in either the subdirectory or the filename.
            if input.canonicalize().map_err(|_| IoError)? != input {
                return Err(VerificationFailed);
            }
            let mut file = File::open(input).map_err(|_| IoError)?;
            let stamp = file.metadata().map_err(|_| IoError)?;
            if !stamp.is_file() || stamp.len() != size {
                return Err(VerificationFailed);
            }
            let mut hasher = blake3::Hasher::new();
            std::io::copy(&mut file, &mut hasher).map_err(|_| IoError)?;
            if hash != format!("blake3:{}", hasher.finalize()) {
                return Err(VerificationFailed);
            }
            check_snapshot(&file, &stamp)?;
            files.push((file, stamp));
        }
        // A pinned sidecar survives appends. An unversioned sidecar must still
        // identify the current head at bind, including after a delete-only commit.
        if version == 0 && root.is_dir() && Some(latest(&root)?) != plan.version {
            return Err(VerificationFailed);
        }
        let mut columns = vec![];
        let mut fields = vec![];
        for field in plan.fields {
            let width = field.width();
            let mut ty = match field.kind {
                Kind::I32 => DataType::Int32,
                Kind::I64 => DataType::Int64,
                Kind::F32 => DataType::Float32,
                Kind::F64 => DataType::Float64,
                Kind::Utf8 => DataType::Utf8,
                Kind::Binary => DataType::Binary,
            };
            if field.dimension != 0 {
                ty = DataType::FixedSizeList(
                    Field::new("item", ty, false).into(),
                    field.dimension as i32,
                );
            }
            fields.push(Field::new(field.name, ty.clone(), field.nullable));
            columns.push(Column {
                runs: vec![],
                ty,
                width,
            });
        }
        let mut tables: HashMap<(usize, u64), Arc<Symbols>> = HashMap::new();
        let mut base = 0;
        for group in plan.groups {
            for (column, spans) in columns.iter_mut().zip(group.columns) {
                let mut start = base;
                for Span(offset, width, n, extra) in spans {
                    let mut tail = vec![];
                    let mut fsst = None;
                    match extra {
                        Some(Extra::Fsst { table, ends }) => {
                            let key = (group.file, table);
                            let symbols = match tables.get(&key) {
                                Some(s) => s.clone(),
                                None => {
                                    let mut bytes = Box::new([0; FSST_TABLE_SIZE as usize]);
                                    read_at(&files[group.file].0, bytes.as_mut(), table)?;
                                    let s = Arc::new(Symbols::parse(bytes)?);
                                    tables.insert(key, s.clone());
                                    s
                                }
                            };
                            fsst = Some(FsstRun { symbols, ends });
                        }
                        Some(Extra::Tail(pieces)) => tail = pieces,
                        None => {}
                    }
                    column.runs.push(Run {
                        file: group.file,
                        start,
                        end: start + n,
                        offset,
                        width,
                        tail,
                        fsst,
                    });
                    start += n;
                }
            }
            base += group.rows;
        }
        Ok((
            Self {
                files,
                columns,
                rows,
                jit: None,
            },
            Schema::new(fields),
        ))
    }

    fn indexed_sources(&self) -> Result<Vec<IndexedSource>> {
        self.files
            .iter()
            .map(|(file, stamp)| {
                check_snapshot(file, stamp)?;
                let len = usize::try_from(stamp.len()).map_err(|_| VerificationFailed)?;
                let mut bytes = vec![0; len];
                read_at(file, &mut bytes, 0)?;
                check_snapshot(file, stamp)?;
                Ok(IndexedSource::from_bytes(bytes))
            })
            .collect()
    }

    fn open_jit(
        path: &Path,
        version: u64,
        overlay: SidecarOverlay,
        execution_bytes: &[u8],
    ) -> Result<(Self, Schema)> {
        let indexed_plan =
            SubstraitPlan::decode(overlay.ir_bytes.as_slice()).map_err(|_| DecodeFailed)?;
        let (mut index, _) = Self::open(path, version, overlay)?;
        let program = prepare_jit(&indexed_plan, execution_bytes)?;
        let jit = IndexedJit::new(program, index.indexed_sources()?)?;
        let output_schema = result_schema(&jit.program).map_err(|_| BackendUnavailable)?;
        index.jit = Some(jit);
        Ok((index, output_schema))
    }

    fn read_jit(
        &self,
        row: u64,
        count: u64,
        limits: RunLimits,
        progress: &mut PublicationProgress,
    ) -> Result<(FFI_ArrowArray, FFI_ArrowSchema, LoomIndexJitUsage)> {
        let jit = self.jit.as_ref().ok_or(BackendUnavailable)?;
        let mut session = jit
            .session
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if session.is_none() {
            *session = Some(jit.bound().indexed_windows(limits).map_err(indexed_error)?);
        }
        let session = session.as_mut().ok_or(BackendUnavailable)?;
        let result = session.run(row, count);
        *progress = *session.progress();
        let window = result.map_err(|error| indexed_error(error.into_parts().0))?;
        if window.execution.backend != Backend::Jit {
            return Err(ExecutionFailed);
        }
        let batch =
            record_batch(&jit.program, &window.execution.rows).map_err(|_| ExecutionFailed)?;
        let (array, schema) = export_batch(batch).map_err(|_| ExecutionFailed)?;
        Ok((
            array,
            schema,
            LoomIndexJitUsage {
                steps: u64::try_from(window.usage.steps).map_err(|_| ExecutionFailed)?,
                input_bytes: u64::try_from(window.usage.input_bytes)
                    .map_err(|_| ExecutionFailed)?,
                output_cells: u64::try_from(window.usage.output_cells)
                    .map_err(|_| ExecutionFailed)?,
                output_bytes: u64::try_from(window.usage.output_bytes)
                    .map_err(|_| ExecutionFailed)?,
                scratch_bytes: u64::try_from(window.usage.scratch_bytes)
                    .map_err(|_| ExecutionFailed)?,
            },
        ))
    }

    fn read(&self, id: usize, mut row: u64, n: u64) -> Result<ArrayData> {
        let column = self.columns.get(id).ok_or(VerificationFailed)?;
        let end = row
            .checked_add(n)
            .filter(|&v| v <= self.rows && n <= 65536)
            .ok_or(VerificationFailed)?;
        let first = column.runs.partition_point(|r| r.end <= row);
        let mut valid = Vec::with_capacity(n as usize);
        let mut offsets = vec![0i32];
        let mut values = Vec::<u8>::new();
        let mut last_file = None;
        for run in &column.runs[first..] {
            if row == end {
                break;
            }
            let take = end.min(run.end) - row;
            let width = column.width.unwrap_or(run.width);
            let old = values.len();
            if run.offset.is_some() && last_file != Some(run.file) {
                if let Some(idx) = last_file {
                    self.check(idx)?;
                }
                last_file = Some(run.file);
            }
            if let Some(fsst) = &run.fsst {
                let from = (row - run.start) as usize;
                let to = from + take as usize;
                let base = if from == 0 { 0 } else { fsst.ends[from - 1] };
                let mut codes = vec![0; (fsst.ends[to - 1] - base) as usize];
                read_at(
                    &self.files[run.file].0,
                    &mut codes,
                    run.offset.ok_or(VerificationFailed)? + u64::from(base),
                )?;
                let mut cursor = 0;
                for &stop in &fsst.ends[from..to] {
                    let next = (stop - base) as usize;
                    fsst.symbols.append(&codes[cursor..next], &mut values)?;
                    offsets.push(values.len() as i32);
                    valid.push(true);
                    cursor = next;
                }
                row += take;
                continue;
            }
            let len = old as u64 + width * take;
            if len > MAX_VECTOR_BYTES {
                return Err(VerificationFailed);
            }
            values.resize(len as usize, 0);
            if let Some(offset) = run.offset {
                let file = &self.files[run.file].0;
                let mut cursor = old + (run.width * take) as usize;
                read_at(
                    file,
                    &mut values[old..cursor],
                    offset + (row - run.start) * width,
                )?;
                for &(pos, size) in &run.tail {
                    let next = cursor + size as usize;
                    read_at(file, &mut values[cursor..next], pos)?;
                    cursor = next;
                }
            }
            valid.extend(std::iter::repeat_n(run.offset.is_some(), take as usize));
            if column.width.is_none() {
                offsets.extend((1..=take).map(|j| (old as u64 + width * j) as i32));
            }
            row += take;
        }
        if let Some(idx) = last_file {
            self.check(idx)?;
        }
        if row != end {
            return Err(VerificationFailed);
        }
        let len = n as usize;
        let mut builder = ArrayData::builder(column.ty.clone())
            .len(len)
            .nulls(Some(NullBuffer::from(valid)));
        #[cfg(target_endian = "big")]
        if let Some(width) = column.width {
            let size = match &column.ty {
                DataType::FixedSizeList(_, d) => width / (*d as u64),
                _ => width,
            };
            for v in values.chunks_exact_mut(size as usize) {
                v.reverse();
            }
        }
        match &column.ty {
            DataType::FixedSizeList(item, d) => {
                let child = ArrayData::builder(item.data_type().clone())
                    .len(len * (*d as usize))
                    .add_buffer(Buffer::from(values))
                    .build()
                    .map_err(|_| DecodeFailed)?;
                builder = builder.add_child_data(child);
            }
            DataType::Binary | DataType::Utf8 => {
                builder = builder
                    .add_buffer(Buffer::from_vec(offsets))
                    .add_buffer(Buffer::from(values));
            }
            _ => builder = builder.add_buffer(Buffer::from(values)),
        }
        let array = builder.build().map_err(|_| DecodeFailed)?;
        array.validate_full().map_err(|_| DecodeFailed)?;
        Ok(array)
    }

    fn check(&self, id: usize) -> Result<()> {
        let (file, stamp) = &self.files[id];
        check_snapshot(file, stamp)
    }
}

/// Open a fixed-width Substrait extension table on a host-supplied local file.
/// # Safety
/// Provide a valid C string, readable bytes and disjoint writable outputs.
/// Release the Arrow schema and the returned LoomIndex independently.
#[no_mangle]
pub unsafe extern "C" fn loom_substrait_open(
    path: *const c_char,
    bytes: *const u8,
    len: usize,
    out: *mut *mut LoomIndex,
    rows: *mut u64,
    schema: *mut c_void,
) -> i32 {
    status(|| {
        if path.is_null() || bytes.is_null() || out.is_null() || rows.is_null() || schema.is_null()
        {
            return Err(NullPointer);
        }
        out.write(std::ptr::null_mut());
        let path = Path::new(CStr::from_ptr(path).to_str().map_err(|_| IoError)?);
        let projection = loom_substrait_scan::decode(std::slice::from_raw_parts(bytes, len))
            .map_err(|_| DecodeFailed)?;
        let binding = (projection.file_size, format!("blake3:{}", projection.hash));
        let (index, fields) = LoomIndex::open_verified(
            path,
            0,
            projection.ranges,
            projection.rows,
            std::iter::once(binding),
        )?;
        let arrow = FFI_ArrowSchema::try_from(&fields).map_err(|_| DecodeFailed)?;
        schema.cast::<FFI_ArrowSchema>().write(arrow);
        rows.write(index.rows);
        out.write(Box::into_raw(Box::new(index)));
        Ok(())
    })
}

/// Dispatch a bound Substrait read to the verified physical scan path.
/// This only classifies the envelope. Callers must still open and verify it.
/// # Safety
/// A non-null pointer must be readable for len bytes.
#[no_mangle]
pub unsafe extern "C" fn loom_substrait_is_bound(bytes: *const u8, len: usize) -> bool {
    !bytes.is_null()
        && std::panic::catch_unwind(|| {
            loom_ir_core::substrait::is_bound(std::slice::from_raw_parts(bytes, len))
        })
        .unwrap_or(false)
}

/// Open an explicit HOST_NATIVE Indexed adapter for a local host. Version zero
/// selects the head. Every non-Indexed or invalid plan is rejected.
/// # Safety
/// Provide a valid C string, readable bytes and disjoint writable outputs.
/// Release a returned Arrow schema and index independently.
#[no_mangle]
pub unsafe extern "C" fn loom_index_open(
    path: *const c_char,
    version: u64,
    bytes: *const u8,
    len: usize,
    out: *mut *mut LoomIndex,
    rows: *mut u64,
    schema: *mut c_void,
) -> i32 {
    status(|| {
        if path.is_null() || bytes.is_null() || out.is_null() || rows.is_null() || schema.is_null()
        {
            return Err(NullPointer);
        }
        out.write(std::ptr::null_mut());
        let bytes = std::slice::from_raw_parts(bytes, len);
        let path = Path::new(CStr::from_ptr(path).to_str().map_err(|_| IoError)?);
        let overlay = SidecarOverlay::decode(bytes).map_err(|_| DecodeFailed)?;
        if !loom_ir_core::substrait::is_indexed(&overlay.ir_bytes) {
            return Err(VerificationFailed);
        }
        let (index, fields) = LoomIndex::open(path, version, overlay)?;
        let arrow = FFI_ArrowSchema::try_from(&fields).map_err(|_| DecodeFailed)?;
        schema.cast::<FFI_ArrowSchema>().write(arrow);
        rows.write(index.rows);
        out.write(Box::into_raw(Box::new(index)));
        Ok(())
    })
}

/// Open an explicit L2S1 JIT adapter for a canonical Plan containing the exact
/// Indexed ExtensionTable ReadRel from the bound sidecar. Only the L2S1 envelope
/// is normalized; the relation tree and typed physical payload are preserved.
/// The common Program loader and preflight reject unsupported reads before a
/// handle is returned.
/// # Safety
/// Provide valid C strings, readable plan bytes and disjoint writable outputs.
/// Release the Arrow schema and returned index independently.
#[no_mangle]
pub unsafe extern "C" fn loom_index_open_jit(
    path: *const c_char,
    version: u64,
    bytes: *const u8,
    len: usize,
    execution_bytes: *const u8,
    execution_len: usize,
    out: *mut *mut LoomIndex,
    rows: *mut u64,
    schema: *mut c_void,
) -> i32 {
    status(|| {
        if path.is_null()
            || bytes.is_null()
            || execution_bytes.is_null()
            || out.is_null()
            || rows.is_null()
            || schema.is_null()
        {
            return Err(NullPointer);
        }
        out.write(std::ptr::null_mut());
        let bytes = std::slice::from_raw_parts(bytes, len);
        let execution_bytes = std::slice::from_raw_parts(execution_bytes, execution_len);
        let path = Path::new(CStr::from_ptr(path).to_str().map_err(|_| IoError)?);
        let overlay = SidecarOverlay::decode(bytes).map_err(|_| DecodeFailed)?;
        if !loom_ir_core::substrait::is_indexed(&overlay.ir_bytes) {
            return Err(VerificationFailed);
        }
        let (index, fields) = LoomIndex::open_jit(path, version, overlay, execution_bytes)?;
        let arrow = FFI_ArrowSchema::try_from(&fields).map_err(|_| DecodeFailed)?;
        schema.cast::<FFI_ArrowSchema>().write(arrow);
        rows.write(index.rows);
        out.write(Box::into_raw(Box::new(index)));
        Ok(())
    })
}

unsafe fn read_jit_status(
    index: *const LoomIndex,
    row: u64,
    count: u64,
    limits: *const LoomRunLimits,
    out_array: *mut FFI_ArrowArray,
    out_schema: *mut FFI_ArrowSchema,
    out_usage: *mut LoomIndexJitUsage,
    out_progress: *mut LoomPublicationProgress,
) -> i32 {
    status(|| {
        if !out_array.is_null() {
            out_array.write(FFI_ArrowArray::empty());
        }
        if !out_schema.is_null() {
            out_schema.write(FFI_ArrowSchema::empty());
        }
        if !out_usage.is_null() {
            out_usage.write(LoomIndexJitUsage::default());
        }
        write_publication(out_progress, PublicationProgress::default());
        if index.is_null() || limits.is_null() || out_array.is_null() || out_schema.is_null() {
            return Err(NullPointer);
        }
        let mut progress = PublicationProgress::default();
        let result = limits
            .read()
            .into_core()
            .map_err(|_| VerificationFailed)
            .and_then(|limits| (*index).read_jit(row, count, limits, &mut progress));
        write_publication(out_progress, progress);
        let (array, schema, usage) = result?;
        out_array.write(array);
        out_schema.write(schema);
        if !out_usage.is_null() {
            out_usage.write(usage);
        }
        Ok(())
    })
}

/// Execute one independent row window through the common L2S1 runtime.
/// The first call's limits initialize one cumulative Indexed window session;
/// later calls retain that session's remaining limits. Errors never invoke the
/// HOST_NATIVE reader and poison the common session.
/// # Safety
/// The index must be a live handle from `loom_index_open_jit`; limits and
/// disjoint Arrow outputs must be valid. Release both roots with
/// `loom_l2s1_free_carray` after success.
#[no_mangle]
pub unsafe extern "C" fn loom_index_read_jit(
    index: *const LoomIndex,
    row: u64,
    count: u64,
    limits: *const LoomRunLimits,
    out_array: *mut FFI_ArrowArray,
    out_schema: *mut FFI_ArrowSchema,
) -> i32 {
    read_jit_status(
        index,
        row,
        count,
        limits,
        out_array,
        out_schema,
        std::ptr::null_mut(),
        std::ptr::null_mut(),
    )
}

/// Execute one row window and return its exact per-window L2S1 usage. The
/// common session owns cumulative charges across all five budget dimensions.
/// Errors return zero usage while retaining the session's publication counts.
/// # Safety
/// The index must be a live handle from `loom_index_open_jit`; limits, usage and
/// disjoint Arrow outputs must be valid. Release both Arrow roots with
/// `loom_l2s1_free_carray` after success.
#[no_mangle]
pub unsafe extern "C" fn loom_index_read_jit_usage(
    index: *const LoomIndex,
    row: u64,
    count: u64,
    limits: *const LoomRunLimits,
    out_array: *mut FFI_ArrowArray,
    out_schema: *mut FFI_ArrowSchema,
    out_usage: *mut LoomIndexJitUsage,
) -> i32 {
    if out_usage.is_null() {
        return NullPointer.code();
    }
    read_jit_status(
        index,
        row,
        count,
        limits,
        out_array,
        out_schema,
        out_usage,
        std::ptr::null_mut(),
    )
}

/// Execute one row window and return the common session's publication counts,
/// including current-window knowledge and counts retained after an error.
/// # Safety
/// The same requirements as `loom_index_read_jit_usage` apply. `out_progress`
/// must be writable and disjoint from every other argument.
#[no_mangle]
pub unsafe extern "C" fn loom_index_read_jit_usage_progress(
    index: *const LoomIndex,
    row: u64,
    count: u64,
    limits: *const LoomRunLimits,
    out_array: *mut FFI_ArrowArray,
    out_schema: *mut FFI_ArrowSchema,
    out_usage: *mut LoomIndexJitUsage,
    out_progress: *mut LoomPublicationProgress,
) -> i32 {
    if out_usage.is_null() || out_progress.is_null() {
        return NullPointer.code();
    }
    read_jit_status(
        index,
        row,
        count,
        limits,
        out_array,
        out_schema,
        out_usage,
        out_progress,
    )
}

/// Read one projected range through the explicit HOST_NATIVE adapter as a
/// caller-owned Arrow C Data Interface array. JIT handles are rejected.
/// # Safety
/// The index must stay live and the caller must release the returned array.
#[no_mangle]
pub unsafe extern "C" fn loom_index_read(
    index: *const LoomIndex,
    column: usize,
    row: u64,
    count: u64,
    out: *mut c_void,
) -> i32 {
    status(|| {
        if index.is_null() || out.is_null() {
            return Err(NullPointer);
        }
        if (*index).jit.is_some() {
            return Err(BackendUnavailable);
        }
        let array = (*index).read(column, row, count)?;
        out.cast::<FFI_ArrowArray>()
            .write(FFI_ArrowArray::new(&array));
        Ok(())
    })
}

/// # Safety
/// Pass null or a unique live index after all reads complete.
#[no_mangle]
pub unsafe extern "C" fn loom_index_close(index: *mut LoomIndex) {
    if !index.is_null() {
        let _ = catch_unwind(AssertUnwindSafe(|| drop(Box::from_raw(index))));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn canonical_plan_preserves_typed_indexed_read_and_field_indices() {
        use loom_ir_core::indexed::{Field as IndexedField, Group};
        use loom_ir_core::sidecar::compute_chunk_hash;
        use substrait_l2core::builder::{field, PlanBuilder};

        let host = [0u8; 24];
        let ranges = Plan {
            version: None,
            sources: vec![String::new()],
            fields: vec![
                IndexedField {
                    name: "id".into(),
                    kind: Kind::I32,
                    nullable: false,
                    dimension: 0,
                },
                IndexedField {
                    name: "score".into(),
                    kind: Kind::I64,
                    nullable: false,
                    dimension: 0,
                },
            ],
            groups: vec![Group {
                file: 0,
                rows: 2,
                columns: vec![
                    vec![Span(Some(0), 4, 2, None)],
                    vec![Span(Some(8), 8, 2, None)],
                ],
            }],
        };
        let overlay = ranges
            .overlay(vec![(host.len() as u64, compute_chunk_hash(&host))])
            .unwrap();
        let indexed = SubstraitPlan::decode(overlay.ir_bytes.as_slice()).unwrap();
        let expected = loom_ir_core::substrait::read_table(&indexed).unwrap();
        let input = Rel {
            rel_type: Some(RelType::Read(Box::new(expected.clone()))),
        };
        let projected = builder::project(input, vec![field(1)]).unwrap();
        let execution = PlanBuilder::new();
        let execution = execution
            .root(projected, vec!["score".into()])
            .encode_to_vec();
        let canonical = canonical_execution(&indexed, &execution).unwrap();
        let original = SubstraitPlan::decode(execution.as_slice()).unwrap();
        let checked = SubstraitPlan::decode(canonical.as_slice()).unwrap();
        assert_eq!(checked.encode_to_vec(), canonical);
        assert_eq!(checked.relations, original.relations);
        assert_eq!(checked.expected_type_urls, indexed.expected_type_urls);
        let [relation] = checked.relations.as_slice() else {
            panic!("one root")
        };
        let Some(plan_rel::RelType::Root(root)) = &relation.rel_type else {
            panic!("root relation")
        };
        assert_eq!(
            indexed_read(root.input.as_ref().unwrap()).unwrap(),
            expected
        );
    }

    fn table() -> Box<[u8; FSST_TABLE_SIZE as usize]> {
        let mut bytes = Box::new([0; FSST_TABLE_SIZE as usize]);
        bytes[0] = 1;
        bytes[3] = 1;
        bytes[4..8].copy_from_slice(b"TSSF");
        bytes[8..10].copy_from_slice(b"ab");
        bytes[16] = 2;
        bytes
    }

    #[test]
    fn fsst_preserves_binary_literals_and_checks_each_row() {
        let symbols = Symbols::parse(table()).unwrap();
        let mut value = vec![];
        symbols.append(&[0, 255, 255, 255, 0], &mut value).unwrap();
        symbols.append(&[], &mut value).unwrap();
        assert_eq!(value, b"ab\xff\0");
        assert!(symbols.append(&[1], &mut value).is_err());
        assert!(symbols.append(&[255], &mut value).is_err());
    }

    #[test]
    fn fsst_rejects_inactive_or_malformed_tables() {
        for (index, value) in [(3, 0), (4, 1), (16, 0), (16, 9)] {
            let mut bytes = table();
            bytes[index] = value;
            assert!(Symbols::parse(bytes).is_err());
        }
    }

    #[test]
    fn fsst_windows_check_validation_and_projection() {
        use arrow_array::BinaryArray;
        use loom_ir_core::indexed::{Field as PlanField, Group};
        use loom_ir_core::sidecar::compute_chunk_hash;

        // Run the real plan validator, binding and Arrow projection.
        for (codes, ends, rows, table_at, expected) in [
            (
                vec![0, 255, 255, 255, 0],
                vec![0, 1, 5],
                3,
                0,
                Some(vec![vec![], b"ab".to_vec(), vec![255, 0]]),
            ),
            (vec![], vec![0, 0], 2, 0, Some(vec![vec![], vec![]])),
            (vec![1], vec![1], 1, 0, None),         // no such symbol
            (vec![255], vec![1], 1, 0, None),       // incomplete escape
            (vec![255, 0], vec![1, 2], 2, 0, None), // cannot cross a row
            (vec![0, 0], vec![2, 1, 2], 3, 0, None),
            (vec![0], vec![0], 1, 0, None), // unclaimed code byte
            (vec![0], vec![1], 2, 0, None), // wrong row count
            (vec![0], vec![1], 1, 2, None), // truncated table
            (vec![0], vec![1], 1, u64::MAX, None), // overflowing table
        ] {
            let mut bytes = table().to_vec();
            bytes.extend_from_slice(&codes);
            let size = bytes.len() as u64;
            let host = tempfile::NamedTempFile::new().unwrap();
            fs::write(host.path(), &bytes).unwrap();
            let width = codes.len() as u64;
            let plan = Plan {
                version: None,
                sources: vec![String::new()],
                fields: vec![PlanField {
                    name: "s".into(),
                    kind: Kind::Binary,
                    nullable: false,
                    dimension: 0,
                }],
                groups: vec![Group {
                    file: 0,
                    rows,
                    columns: vec![vec![Span(
                        Some(FSST_TABLE_SIZE),
                        width,
                        rows,
                        Some(Extra::Fsst {
                            table: table_at,
                            ends: ends.clone(),
                        }),
                    )]],
                }],
            };
            let accepted = plan.validate(&[size]).is_ok();
            let observed = if accepted {
                let overlay = plan
                    .overlay(vec![(size, compute_chunk_hash(&bytes))])
                    .unwrap();
                let bytes = overlay.encode().unwrap();
                let bound = SidecarOverlay::decode(&bytes).unwrap();
                let (index, _) = LoomIndex::open(host.path(), 0, bound).unwrap();
                index.read(0, 0, rows).ok().map(|array| {
                    let binary = BinaryArray::from(array);
                    (0..rows as usize)
                        .map(|i| {
                            let single = BinaryArray::from(index.read(0, i as u64, 1).unwrap());
                            assert_eq!(single.value(0), binary.value(i));
                            binary.value(i).to_vec()
                        })
                        .collect::<Vec<_>>()
                })
            } else {
                None
            };
            assert_eq!(observed, expected, "codes={codes:?} ends={ends:?}");
        }
        let symbols = Symbols::parse(table()).unwrap();
        let mut full = vec![0; MAX_VECTOR_BYTES as usize - 1];
        assert!(symbols.append(&[0], &mut full).is_err());
        assert_eq!(full.len(), MAX_VECTOR_BYTES as usize - 1);
    }
}
