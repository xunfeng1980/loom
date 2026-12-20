//! Projection and window execution for verified indexed-copy plans. The
//! reader knows typed ranges and FSST symbols. Layout discovery is offline.
//! Every input is pinned and checked before any rows are visible.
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
use loom_substrait_scan::record::{record_field, record_input, RecordField, RecordInput};
use prost::Message;
use std::{
    collections::HashMap,
    ffi::{c_char, c_void, CStr},
    fs::{self, File, Metadata},
    panic::{catch_unwind, AssertUnwindSafe},
    path::Path,
    sync::{Arc, Mutex},
};
use substrait_l2core::{
    builder,
    proto::{
        expression::{field_reference, reference_segment, FieldReference, RexType},
        function_argument, plan_rel,
        rel::RelType,
        rel_common::EmitKind,
        ExecutionBehavior, Expression, Plan as SubstraitPlan, ReadRel, Rel, RelCommon, Version,
    },
    Backend, HostCatalog, Program, PublicationProgress, RunLimits,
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

struct IndexedJit {
    program: Program,
    columns: Vec<usize>,
    row_width: usize,
    publication: Mutex<PublicationProgress>,
}

impl IndexedJit {
    fn publication(&self) -> PublicationProgress {
        *self
            .publication
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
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

struct RemappedRelation {
    fields: Vec<Option<i32>>,
    width: usize,
}

pub struct LoomIndex {
    files: Vec<(File, Metadata)>,
    columns: Vec<Column>,
    rows: u64,
    jit: Option<IndexedJit>,
}

fn indexed_read_mut(rel: &mut Rel) -> Result<&mut ReadRel> {
    match rel.rel_type.as_mut() {
        Some(RelType::Read(read)) => Ok(read),
        Some(RelType::Filter(filter)) => {
            indexed_read_mut(filter.input.as_deref_mut().ok_or(BackendUnavailable)?)
        }
        Some(RelType::Project(project)) => {
            indexed_read_mut(project.input.as_deref_mut().ok_or(BackendUnavailable)?)
        }
        _ => Err(BackendUnavailable),
    }
}

fn require_direct(common: Option<&RelCommon>) -> Result<()> {
    match common.and_then(|common| common.emit_kind.as_ref()) {
        None | Some(EmitKind::Direct(_)) => Ok(()),
        Some(EmitKind::Emit(_)) => Err(BackendUnavailable),
    }
}

fn require_project_mapping(
    common: Option<&RelCommon>,
    input_width: usize,
    expression_count: usize,
) -> Result<()> {
    let Some(EmitKind::Emit(emit)) = common.and_then(|common| common.emit_kind.as_ref()) else {
        return Err(BackendUnavailable);
    };
    let input_width = i32::try_from(input_width).map_err(|_| BackendUnavailable)?;
    let expression_count = i32::try_from(expression_count).map_err(|_| BackendUnavailable)?;
    let end = input_width
        .checked_add(expression_count)
        .ok_or(BackendUnavailable)?;
    if emit.output_mapping.iter().copied().eq(input_width..end) {
        Ok(())
    } else {
        Err(BackendUnavailable)
    }
}

fn root_field(reference: &FieldReference, input_width: usize) -> Result<usize> {
    if !matches!(
        reference.root_type,
        Some(field_reference::RootType::RootReference(_))
    ) {
        return Err(BackendUnavailable);
    }
    let Some(field_reference::ReferenceType::DirectReference(segment)) = &reference.reference_type
    else {
        return Err(BackendUnavailable);
    };
    let Some(reference_segment::ReferenceType::StructField(field)) = &segment.reference_type else {
        return Err(BackendUnavailable);
    };
    if field.child.is_some() {
        return Err(BackendUnavailable);
    }
    usize::try_from(field.field)
        .ok()
        .filter(|&field| field < input_width)
        .ok_or(BackendUnavailable)
}

fn require_expression(
    expression: &Expression,
    input: &[Option<usize>],
    required: &mut [bool],
) -> Result<()> {
    match expression.rex_type.as_ref().ok_or(BackendUnavailable)? {
        RexType::Literal(_) => Ok(()),
        RexType::Selection(reference) => {
            let field = root_field(reference, input.len())?;
            if let Some(source) = input[field] {
                *required.get_mut(source).ok_or(BackendUnavailable)? = true;
            }
            Ok(())
        }
        RexType::Cast(cast) => require_expression(
            cast.input.as_deref().ok_or(BackendUnavailable)?,
            input,
            required,
        ),
        RexType::IfThen(if_then) => {
            require_expression(
                if_then.r#else.as_deref().ok_or(BackendUnavailable)?,
                input,
                required,
            )?;
            for branch in &if_then.ifs {
                require_expression(
                    branch.r#if.as_ref().ok_or(BackendUnavailable)?,
                    input,
                    required,
                )?;
                require_expression(
                    branch.then.as_ref().ok_or(BackendUnavailable)?,
                    input,
                    required,
                )?;
            }
            Ok(())
        }
        RexType::ScalarFunction(function) => {
            for argument in &function.arguments {
                let Some(function_argument::ArgType::Value(expression)) = &argument.arg_type else {
                    return Err(BackendUnavailable);
                };
                require_expression(expression, input, required)?;
            }
            Ok(())
        }
        _ => Err(BackendUnavailable),
    }
}

fn required_fields(
    rel: &Rel,
    input_width: usize,
    required: &mut [bool],
) -> Result<Vec<Option<usize>>> {
    match rel.rel_type.as_ref().ok_or(BackendUnavailable)? {
        RelType::Read(read) => {
            require_direct(read.common.as_ref())?;
            Ok((0..input_width).map(Some).collect())
        }
        RelType::Filter(filter) => {
            require_direct(filter.common.as_ref())?;
            let input = required_fields(
                filter.input.as_deref().ok_or(BackendUnavailable)?,
                input_width,
                required,
            )?;
            require_expression(
                filter.condition.as_deref().ok_or(BackendUnavailable)?,
                &input,
                required,
            )?;
            Ok(input)
        }
        RelType::Project(project) => {
            let input = required_fields(
                project.input.as_deref().ok_or(BackendUnavailable)?,
                input_width,
                required,
            )?;
            require_project_mapping(
                project.common.as_ref(),
                input.len(),
                project.expressions.len(),
            )?;
            for expression in &project.expressions {
                require_expression(expression, &input, required)?;
            }
            Ok(vec![None; project.expressions.len()])
        }
        _ => Err(BackendUnavailable),
    }
}

fn remap_expression(expression: &mut Expression, input: &[Option<i32>]) -> Result<()> {
    match expression.rex_type.as_mut().ok_or(BackendUnavailable)? {
        RexType::Literal(_) => Ok(()),
        RexType::Selection(reference) => {
            let field = root_field(reference, input.len())?;
            let mapped = input[field].ok_or(BackendUnavailable)?;
            let Some(field_reference::ReferenceType::DirectReference(segment)) =
                &mut reference.reference_type
            else {
                return Err(BackendUnavailable);
            };
            let Some(reference_segment::ReferenceType::StructField(field)) =
                &mut segment.reference_type
            else {
                return Err(BackendUnavailable);
            };
            field.field = mapped;
            Ok(())
        }
        RexType::Cast(cast) => {
            remap_expression(cast.input.as_deref_mut().ok_or(BackendUnavailable)?, input)
        }
        RexType::IfThen(if_then) => {
            remap_expression(
                if_then.r#else.as_deref_mut().ok_or(BackendUnavailable)?,
                input,
            )?;
            for branch in &mut if_then.ifs {
                remap_expression(branch.r#if.as_mut().ok_or(BackendUnavailable)?, input)?;
                remap_expression(branch.then.as_mut().ok_or(BackendUnavailable)?, input)?;
            }
            Ok(())
        }
        RexType::ScalarFunction(function) => {
            for argument in &mut function.arguments {
                let Some(function_argument::ArgType::Value(expression)) = &mut argument.arg_type
                else {
                    return Err(BackendUnavailable);
                };
                remap_expression(expression, input)?;
            }
            Ok(())
        }
        _ => Err(BackendUnavailable),
    }
}

fn remap_relation(
    rel: &mut Rel,
    read_fields: &[Option<i32>],
    physical: &ReadRel,
) -> Result<RemappedRelation> {
    match rel.rel_type.as_mut().ok_or(BackendUnavailable)? {
        RelType::Read(read) => {
            require_direct(read.common.as_ref())?;
            **read = physical.clone();
            Ok(RemappedRelation {
                fields: read_fields.to_vec(),
                width: read_fields.iter().flatten().count(),
            })
        }
        RelType::Filter(filter) => {
            require_direct(filter.common.as_ref())?;
            let input = remap_relation(
                filter.input.as_deref_mut().ok_or(BackendUnavailable)?,
                read_fields,
                physical,
            )?;
            remap_expression(
                filter.condition.as_deref_mut().ok_or(BackendUnavailable)?,
                &input.fields,
            )?;
            Ok(input)
        }
        RelType::Project(project) => {
            let input = remap_relation(
                project.input.as_deref_mut().ok_or(BackendUnavailable)?,
                read_fields,
                physical,
            )?;
            require_project_mapping(
                project.common.as_ref(),
                input.fields.len(),
                project.expressions.len(),
            )?;
            for expression in &mut project.expressions {
                remap_expression(expression, &input.fields)?;
            }
            let input_width = i32::try_from(input.width).map_err(|_| BackendUnavailable)?;
            let expression_count =
                i32::try_from(project.expressions.len()).map_err(|_| BackendUnavailable)?;
            let end = input_width
                .checked_add(expression_count)
                .ok_or(BackendUnavailable)?;
            let Some(EmitKind::Emit(emit)) = project
                .common
                .as_mut()
                .and_then(|common| common.emit_kind.as_mut())
            else {
                return Err(BackendUnavailable);
            };
            emit.output_mapping = (input_width..end).collect();
            Ok(RemappedRelation {
                fields: (0..expression_count).map(Some).collect(),
                width: project.expressions.len(),
            })
        }
        _ => Err(BackendUnavailable),
    }
}

fn fixed_record_layout(
    index: &LoomIndex,
    schema: &Schema,
    columns: &[usize],
) -> Result<(RecordInput, usize)> {
    let mut row = Vec::with_capacity(columns.len());
    let mut row_width = 0usize;
    for &id in columns {
        let field = schema.fields().get(id).ok_or(VerificationFailed)?;
        let column = index.columns.get(id).ok_or(VerificationFailed)?;
        let kind = match (field.data_type(), field.is_nullable(), column.width) {
            (DataType::Int32, false, Some(4)) => record_field::Kind::S4le,
            (DataType::Int64, false, Some(8)) => record_field::Kind::S8le,
            _ => return Err(BackendUnavailable),
        };
        let width = column.width.ok_or(BackendUnavailable)?;
        if column.runs.iter().any(|run| {
            run.offset.is_none() || run.width != width || !run.tail.is_empty() || run.fsst.is_some()
        }) {
            return Err(BackendUnavailable);
        }
        row_width = row_width
            .checked_add(width as usize)
            .ok_or(BackendUnavailable)?;
        row.push(RecordField {
            name: field.name().clone(),
            kind: kind as i32,
            ..Default::default()
        });
    }
    Ok((
        RecordInput {
            row,
            repeat: record_input::Repeat::Eos as i32,
            ..Default::default()
        },
        row_width,
    ))
}

fn prepare_jit(
    index: &LoomIndex,
    schema: &Schema,
    indexed_plan: &SubstraitPlan,
    execution_bytes: &[u8],
) -> Result<IndexedJit> {
    let mut execution = SubstraitPlan::decode(execution_bytes).map_err(|_| DecodeFailed)?;
    if execution.encode_to_vec() != execution_bytes {
        return Err(DecodeFailed);
    }
    let expected = loom_ir_core::substrait::read_table(indexed_plan).ok_or(VerificationFailed)?;
    let [relation] = execution.relations.as_mut_slice() else {
        return Err(BackendUnavailable);
    };
    let Some(plan_rel::RelType::Root(root)) = relation.rel_type.as_mut() else {
        return Err(BackendUnavailable);
    };
    let input = root.input.as_mut().ok_or(BackendUnavailable)?;
    if indexed_read_mut(input)? != expected {
        return Err(VerificationFailed);
    }
    let mut required = vec![false; schema.fields().len()];
    let output = required_fields(input, schema.fields().len(), &mut required)?;
    for source in output.into_iter().flatten() {
        *required.get_mut(source).ok_or(BackendUnavailable)? = true;
    }
    let columns = required
        .iter()
        .enumerate()
        .filter_map(|(field, &required)| required.then_some(field))
        .collect::<Vec<_>>();
    let (layout, row_width) = fixed_record_layout(index, schema, &columns)?;
    let physical = builder::record(&layout).map_err(|_| BackendUnavailable)?;
    let Some(RelType::Read(physical)) = physical.rel_type else {
        return Err(BackendUnavailable);
    };
    let mut read_fields = vec![None; schema.fields().len()];
    for (packed, &source) in columns.iter().enumerate() {
        read_fields[source] = Some(i32::try_from(packed).map_err(|_| BackendUnavailable)?);
    }
    let output = remap_relation(input, &read_fields, &physical)?;
    if output.fields.iter().any(Option::is_none) {
        return Err(BackendUnavailable);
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
    execution.expected_type_urls = vec![loom_substrait_scan::record::URL.into()];
    let program = Program::load(&execution.encode_to_vec()).map_err(|_| BackendUnavailable)?;
    let selected = program
        .preflight(&HostCatalog::new().with_input(Vec::new()), Backend::Jit)
        .map_err(|_| BackendUnavailable)?;
    if selected != Backend::Jit {
        return Err(BackendUnavailable);
    }
    Ok(IndexedJit {
        program,
        columns,
        row_width,
        publication: Mutex::new(PublicationProgress::default()),
    })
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

    fn open_jit(
        path: &Path,
        version: u64,
        overlay: SidecarOverlay,
        execution_bytes: &[u8],
    ) -> Result<(Self, Schema)> {
        let indexed_plan =
            SubstraitPlan::decode(overlay.ir_bytes.as_slice()).map_err(|_| DecodeFailed)?;
        let (mut index, base_schema) = Self::open(path, version, overlay)?;
        let jit = prepare_jit(&index, &base_schema, &indexed_plan, execution_bytes)?;
        let output_schema = result_schema(&jit.program).map_err(|_| BackendUnavailable)?;
        index.jit = Some(jit);
        Ok((index, output_schema))
    }

    fn pack_fixed(&self, row: u64, n: u64, columns: &[usize], row_width: usize) -> Result<Vec<u8>> {
        let end = row
            .checked_add(n)
            .filter(|&end| end <= self.rows && n <= 65536)
            .ok_or(VerificationFailed)?;
        let count = n as usize;
        let input_bytes = row_width
            .checked_mul(count)
            .filter(|&bytes| bytes <= MAX_VECTOR_BYTES as usize)
            .ok_or(VerificationFailed)?;
        let mut packed = vec![0; input_bytes];
        let mut column_offset = 0usize;
        for &id in columns {
            let column = self.columns.get(id).ok_or(VerificationFailed)?;
            let width = column.width.ok_or(BackendUnavailable)? as usize;
            let mut values = vec![0; width.checked_mul(count).ok_or(VerificationFailed)?];
            let mut row = row;
            let first = column.runs.partition_point(|run| run.end <= row);
            let mut written = 0usize;
            let mut last_file = None;
            for run in &column.runs[first..] {
                if row == end {
                    break;
                }
                if run.offset.is_none()
                    || run.width != width as u64
                    || !run.tail.is_empty()
                    || run.fsst.is_some()
                {
                    return Err(BackendUnavailable);
                }
                if last_file != Some(run.file) {
                    if let Some(file) = last_file {
                        self.check(file)?;
                    }
                    last_file = Some(run.file);
                }
                let take = end.min(run.end) - row;
                let len = width.checked_mul(take as usize).ok_or(VerificationFailed)?;
                let offset = (row - run.start)
                    .checked_mul(width as u64)
                    .and_then(|offset| run.offset.and_then(|base| base.checked_add(offset)))
                    .ok_or(VerificationFailed)?;
                read_at(
                    &self.files[run.file].0,
                    &mut values[written..written + len],
                    offset,
                )?;
                written += len;
                row += take;
            }
            if let Some(file) = last_file {
                self.check(file)?;
            }
            if row != end || written != values.len() {
                return Err(VerificationFailed);
            }
            for (index, value) in values.chunks_exact(width).enumerate() {
                let start = index * row_width + column_offset;
                packed[start..start + width].copy_from_slice(value);
            }
            column_offset = column_offset.checked_add(width).ok_or(VerificationFailed)?;
        }
        if column_offset != row_width {
            return Err(VerificationFailed);
        }
        Ok(packed)
    }

    fn read_jit(
        &self,
        row: u64,
        count: u64,
        limits: RunLimits,
    ) -> Result<(FFI_ArrowArray, FFI_ArrowSchema, LoomIndexJitUsage)> {
        let jit = self.jit.as_ref().ok_or(BackendUnavailable)?;
        let mut publication = jit
            .publication
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        publication.clear_current_window();
        let input = self.pack_fixed(row, count, &jit.columns, jit.row_width)?;
        publication.set_current_window(Some(count), None);
        let input_bytes = u64::try_from(input.len()).map_err(|_| ExecutionFailed)?;
        let catalog = HostCatalog::new().with_input(input);
        let bound = jit.program.bind(&catalog).map_err(|_| ExecutionFailed)?;
        let execution = bound
            .run_with_backend(Backend::Jit, &limits)
            .map_err(|_| ExecutionFailed)?;
        if execution.backend != Backend::Jit {
            return Err(ExecutionFailed);
        }
        let output_rows = execution.rows.len() as u64;
        publication.current_window_output_rows = Some(output_rows);
        let usage = bound
            .execution_usage(&execution)
            .map_err(|_| ExecutionFailed)?;
        let batch = record_batch(&jit.program, &execution.rows).map_err(|_| ExecutionFailed)?;
        let (array, schema) = export_batch(batch).map_err(|_| ExecutionFailed)?;
        let usage = LoomIndexJitUsage {
            steps: u64::try_from(usage.steps).map_err(|_| ExecutionFailed)?,
            input_bytes,
            output_cells: u64::try_from(usage.output_cells).map_err(|_| ExecutionFailed)?,
            output_bytes: u64::try_from(usage.output_bytes).map_err(|_| ExecutionFailed)?,
            scratch_bytes: 0,
        };
        publication.publish(count, output_rows);
        Ok((array, schema, usage))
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

/// Open an indexed plan for a local host. Version zero selects the head.
/// Every non-Indexed or invalid plan is rejected; no fallback handle is returned.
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

/// Open an explicit L2S1 JIT adapter for required scalar I32/I64 Indexed spans.
/// `execution_bytes` is a canonical Substrait plan containing only Project/Filter
/// above the exact Indexed read in the bound sidecar. Only referenced columns are
/// packed; unselected fields retain full sidecar, span and source-file validation.
/// Unsupported referenced layouts and JIT capabilities are rejected before a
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
        let result = limits
            .read()
            .into_core()
            .map_err(|_| VerificationFailed)
            .and_then(|limits| (*index).read_jit(row, count, limits));
        if let Some(jit) = (*index).jit.as_ref() {
            write_publication(out_progress, jit.publication());
        }
        let (array, schema, usage) = result?;
        out_array.write(array);
        out_schema.write(schema);
        if !out_usage.is_null() {
            out_usage.write(usage);
        }
        Ok(())
    })
}

/// Execute one independent row window through the explicit L2S1 JIT adapter.
/// Errors do not invoke the native Indexed reader or publish the current
/// window; earlier successful windows remain published and cannot be retracted.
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

/// Execute one row window and return its exact L2S1 budget charges. Scratch is
/// zero for the supported fixed Record Filter/Project pipeline. The host can
/// subtract all five charges from a scan-owned remaining budget before the next
/// window, including when the returned Arrow array contains no rows. Windows
/// are independent; a later failure does not retract earlier output.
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

/// Execute one row window and additionally retain publication counts on error.
/// Earlier successful windows remain valid after any later failure. On failure,
/// current-window input is known after packing succeeds and output is known
/// after execution succeeds; neither flag implies that the current window was
/// published.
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

/// Read one projected range as a caller-owned Arrow C Data Interface array.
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
