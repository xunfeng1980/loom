use crate::{Error, Result};
use loom_ir_core::{
    indexed::{Extra, Field, Group, Kind, Plan as IndexedPlan, Span},
    sidecar::{compute_chunk_hash, ChunkBinding, SidecarOverlay},
};
use prost::Message;
use std::sync::Arc;
use substrait_prost::{
    plan_rel, read_rel::ReadType, rel::RelType, Plan, PlanRel, ReadRel, Rel, RelRoot,
};

pub const URL: &str = "type.googleapis.com/loom.physical.v1.IndexedScan";
pub const MAX_WINDOW_ROWS: u64 = 65_536;

#[derive(Clone, Debug)]
pub struct IndexedSource {
    bytes: Arc<[u8]>,
    content_hash: String,
}

impl IndexedSource {
    pub fn new(bytes: impl Into<Arc<[u8]>>, content_hash: impl Into<String>) -> Self {
        Self {
            bytes: bytes.into(),
            content_hash: content_hash.into(),
        }
    }

    pub fn from_bytes(bytes: impl Into<Arc<[u8]>>) -> Self {
        let bytes = bytes.into();
        let content_hash = compute_chunk_hash(&bytes);
        Self {
            bytes,
            content_hash,
        }
    }

    pub fn bytes(&self) -> &[u8] {
        &self.bytes
    }

    pub fn content_hash(&self) -> &str {
        &self.content_hash
    }
}

#[derive(Clone, Debug)]
pub struct IndexedInput {
    plan: Arc<IndexedPlan>,
    sources: Arc<[IndexedSource]>,
    rows: u64,
}

impl IndexedInput {
    pub fn new(plan: IndexedPlan, sources: Vec<IndexedSource>) -> Result<Self> {
        Self::from_shared(Arc::new(plan), sources)
    }

    pub fn from_shared(plan: Arc<IndexedPlan>, sources: Vec<IndexedSource>) -> Result<Self> {
        let rows = validate_binding(&plan, &sources)?;
        Ok(Self {
            plan,
            sources: sources.into(),
            rows,
        })
    }

    pub fn plan(&self) -> &IndexedPlan {
        &self.plan
    }

    pub fn sources(&self) -> &[IndexedSource] {
        &self.sources
    }

    pub const fn rows(&self) -> u64 {
        self.rows
    }

    pub fn validate(&self) -> Result<()> {
        validate_binding(&self.plan, &self.sources).map(|_| ())
    }

    pub(crate) fn validate_for(&self, expected: &IndexedPlan) -> Result<()> {
        if !same_plan(&self.plan, expected) {
            return Err(invalid("Indexed binding plan differs from the ReadRel"));
        }
        self.validate()
    }

    pub(crate) fn row_width(&self, columns: &[usize]) -> Result<usize> {
        row_width_for(&self.plan, columns)
    }

    #[cfg(feature = "jit")]
    pub(crate) fn pack(
        &self,
        expected: &IndexedPlan,
        columns: &[usize],
        offset: u64,
        count: u64,
    ) -> Result<Vec<u8>> {
        self.validate_for(expected)?;
        if columns.is_empty()
            || columns
                .iter()
                .any(|&column| column >= self.plan.fields.len())
            || columns.windows(2).any(|columns| columns[0] >= columns[1])
        {
            return Err(Error::new(
                crate::Stage::Execute,
                "backend_unavailable",
                "Indexed JIT requires a nonempty ordered column projection",
            ));
        }
        let end = offset
            .checked_add(count)
            .filter(|&end| end <= self.rows && count <= MAX_WINDOW_ROWS)
            .ok_or_else(|| invalid("Indexed row window is out of range"))?;
        let row_width = self.row_width(columns)?;
        let count = usize::try_from(count).map_err(|_| invalid("Indexed window is too large"))?;
        let input_bytes = row_width
            .checked_mul(count)
            .filter(|&bytes| bytes as u64 <= loom_ir_core::indexed::MAX_VECTOR_BYTES)
            .ok_or_else(|| invalid("Indexed window exceeds the byte bound"))?;
        let mut packed = vec![0; input_bytes];
        let mut column_offset = 0usize;
        for &field_index in columns {
            let field = &self.plan.fields[field_index];
            let width = plain_width(field).ok_or_else(|| {
                Error::new(
                    crate::Stage::Execute,
                    "backend_unavailable",
                    "Indexed JIT requires required scalar I32/I64 fields",
                )
            })?;
            let mut logical = 0u64;
            let mut written = 0usize;
            for group in &self.plan.groups {
                let mut span_start = logical;
                for Span(span_offset, span_width, span_rows, extra) in &group.columns[field_index] {
                    let span_end = span_start + span_rows;
                    let from = offset.max(span_start);
                    let to = end.min(span_end);
                    if from < to {
                        let base = span_offset.ok_or_else(|| {
                            Error::new(
                                crate::Stage::Execute,
                                "backend_unavailable",
                                "Indexed JIT cannot read null spans",
                            )
                        })?;
                        if extra.is_some() || *span_width != width as u64 {
                            return Err(Error::new(
                                crate::Stage::Execute,
                                "backend_unavailable",
                                "Indexed JIT requires plain fixed-width spans",
                            ));
                        }
                        let source = self.sources[group.file].bytes();
                        let mut source_offset = base
                            .checked_add(
                                (from - span_start)
                                    .checked_mul(width as u64)
                                    .ok_or_else(|| invalid("Indexed source offset overflow"))?,
                            )
                            .ok_or_else(|| invalid("Indexed source offset overflow"))?;
                        for row in from..to {
                            let target = (row - offset) as usize * row_width + column_offset;
                            let target_end = target + width;
                            let source_end = source_offset + width as u64;
                            let source_slice = source
                                .get(source_offset as usize..source_end as usize)
                                .ok_or_else(|| invalid("Indexed source range is truncated"))?;
                            packed[target..target_end].copy_from_slice(source_slice);
                            source_offset = source_end;
                            written += width;
                        }
                    }
                    span_start = span_end;
                }
                logical += group.rows;
            }
            if written != count * width {
                return Err(invalid("Indexed window does not cover every row"));
            }
            column_offset += width;
        }
        Ok(packed)
    }
}

fn invalid(detail: impl Into<String>) -> Error {
    Error::bind("invalid_indexed_input", detail)
}

fn validate_binding(plan: &IndexedPlan, sources: &[IndexedSource]) -> Result<u64> {
    let sizes = sources
        .iter()
        .map(|source| source.bytes.len() as u64)
        .collect::<Vec<_>>();
    let rows = plan.validate(&sizes).map_err(invalid)?;
    for source in sources {
        if compute_chunk_hash(&source.bytes) != source.content_hash {
            return Err(invalid("Indexed source content hash mismatch"));
        }
    }
    Ok(rows)
}

fn plain_width(field: &Field) -> Option<usize> {
    if field.nullable || field.dimension != 0 {
        return None;
    }
    match field.kind {
        Kind::I32 => Some(4),
        Kind::I64 => Some(8),
        _ => None,
    }
}

pub(crate) fn row_width_for(plan: &IndexedPlan, columns: &[usize]) -> Result<usize> {
    columns.iter().try_fold(0usize, |total, &column| {
        let field = plan.fields.get(column).ok_or_else(|| {
            Error::new(
                crate::Stage::Execute,
                "backend_unavailable",
                "Indexed field projection is out of range",
            )
        })?;
        total
            .checked_add(plain_width(field).ok_or_else(|| {
                Error::new(
                    crate::Stage::Execute,
                    "backend_unavailable",
                    "Indexed JIT requires required scalar I32/I64 fields",
                )
            })?)
            .ok_or_else(|| invalid("Indexed row width overflow"))
    })
}

fn same_plan(left: &IndexedPlan, right: &IndexedPlan) -> bool {
    left.version == right.version
        && left.sources == right.sources
        && left.fields.len() == right.fields.len()
        && left.groups.len() == right.groups.len()
        && left.fields.iter().zip(&right.fields).all(|(left, right)| {
            left.name == right.name
                && left.kind == right.kind
                && left.dimension == right.dimension
                && left.nullable == right.nullable
        })
        && left
            .groups
            .iter()
            .zip(&right.groups)
            .all(|(left, right)| same_group(left, right))
}

fn same_group(left: &Group, right: &Group) -> bool {
    left.file == right.file
        && left.rows == right.rows
        && left.columns.len() == right.columns.len()
        && left
            .columns
            .iter()
            .zip(&right.columns)
            .all(|(left, right)| {
                left.len() == right.len()
                    && left.iter().zip(right).all(|(left, right)| {
                        left.0 == right.0
                            && left.1 == right.1
                            && left.2 == right.2
                            && same_extra(left.3.as_ref(), right.3.as_ref())
                    })
            })
}

fn same_extra(left: Option<&Extra>, right: Option<&Extra>) -> bool {
    match (left, right) {
        (None, None) => true,
        (Some(Extra::Tail(left)), Some(Extra::Tail(right))) => left == right,
        (
            Some(Extra::Fsst {
                table: left_table,
                ends: left_ends,
            }),
            Some(Extra::Fsst {
                table: right_table,
                ends: right_ends,
            }),
        ) => left_table == right_table && left_ends == right_ends,
        _ => false,
    }
}

pub(crate) fn metadata(plan: &Plan) -> Result<Option<IndexedPlan>> {
    let read = root_read(plan)?;
    let Some(ReadType::ExtensionTable(table)) = &read.read_type else {
        return Ok(None);
    };
    let Some(detail) = table
        .detail
        .as_ref()
        .filter(|detail| detail.type_url == URL)
    else {
        return Ok(None);
    };
    decode(detail).map(Some)
}

pub(crate) fn decode(detail: &prost_types::Any) -> Result<IndexedPlan> {
    let scan = wire::IndexedScan::decode(detail.value.as_slice())
        .map_err(|error| invalid(format!("invalid IndexedScan protobuf: {error}")))?;
    if scan.encoded_len() != detail.value.len() {
        return Err(invalid("noncanonical IndexedScan protobuf"));
    }
    let fields = scan
        .fields
        .into_iter()
        .map(|field| {
            let kind = match field.kind() {
                wire::DataType::I32 => Kind::I32,
                wire::DataType::I64 => Kind::I64,
                wire::DataType::F32 => Kind::F32,
                wire::DataType::F64 => Kind::F64,
                wire::DataType::Utf8 => Kind::Utf8,
                wire::DataType::Binary => Kind::Binary,
                _ => return Err(invalid("unsupported Indexed data type")),
            };
            Ok(Field {
                name: field.name,
                kind,
                dimension: field.dimension,
                nullable: field.nullable,
            })
        })
        .collect::<Result<Vec<_>>>()?;
    let groups = scan
        .groups
        .into_iter()
        .map(|group| {
            Ok(Group {
                file: usize::try_from(group.file)
                    .map_err(|_| invalid("Indexed input number overflow"))?,
                rows: group.rows,
                columns: group
                    .columns
                    .into_iter()
                    .map(|column| column.runs.into_iter().map(decode_span).collect())
                    .collect(),
            })
        })
        .collect::<Result<Vec<_>>>()?;
    Ok(IndexedPlan {
        version: scan.version,
        sources: scan.sources,
        fields,
        groups,
    })
}

fn decode_span(span: wire::Span) -> Span {
    let extra = span.extra.map(|extra| match extra {
        wire::span::Extra::Tail(tail) => Extra::Tail(
            tail.parts
                .into_iter()
                .map(|part| (part.offset, part.length))
                .collect(),
        ),
        wire::span::Extra::Fsst(fsst) => Extra::Fsst {
            table: fsst.table,
            ends: fsst.ends,
        },
    });
    Span(span.offset, span.width, span.count, extra)
}

pub(crate) fn checking_bytes(plan: &Plan, indexed: &IndexedPlan) -> Result<Vec<u8>> {
    let read = root_read(plan)?;
    let leaf = Plan {
        version: plan.version.clone(),
        expected_type_urls: vec![URL.into()],
        relations: vec![PlanRel {
            rel_type: Some(plan_rel::RelType::Root(RelRoot {
                input: Some(Rel {
                    rel_type: Some(RelType::Read(Box::new(ReadRel {
                        base_schema: read.base_schema.clone(),
                        read_type: read.read_type.clone(),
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
    };
    let ir_bytes = leaf.encode_to_vec();
    let identity = compute_chunk_hash(&ir_bytes);
    let overlay = SidecarOverlay {
        ir_bytes,
        bindings: indexed
            .sources
            .iter()
            .enumerate()
            .map(|(index, _)| ChunkBinding {
                granule_id: format!("input.{index}"),
                host_data_range: (0, u64::MAX),
                content_hash: compute_chunk_hash(&[]),
                ir_identity: identity.clone(),
            })
            .collect(),
    };
    IndexedPlan::verified(&overlay).map_err(invalid)?;
    let bound = Plan::decode(
        overlay
            .encode()
            .map_err(|error| invalid(error.to_string()))?
            .as_slice(),
    )
    .map_err(|error| invalid(error.to_string()))?;
    let mut checked = plan.clone();
    checked.advanced_extensions = bound.advanced_extensions;
    Ok(checked.encode_to_vec())
}

fn root_read(plan: &Plan) -> Result<&ReadRel> {
    let [relation] = plan.relations.as_slice() else {
        return Err(invalid("expected one Indexed root"));
    };
    let Some(plan_rel::RelType::Root(root)) = &relation.rel_type else {
        return Err(invalid("expected one Indexed root"));
    };
    let mut current = root.input.as_ref();
    loop {
        let relation = current.ok_or_else(|| invalid("missing Indexed read"))?;
        match relation.rel_type.as_ref() {
            Some(RelType::Read(read)) => return Ok(read),
            Some(RelType::Filter(filter)) => current = filter.input.as_deref(),
            Some(RelType::Project(project)) => current = project.input.as_deref(),
            Some(RelType::Aggregate(aggregate)) => current = aggregate.input.as_deref(),
            Some(RelType::Sort(sort)) => current = sort.input.as_deref(),
            Some(RelType::Fetch(fetch)) => current = fetch.input.as_deref(),
            _ => return Err(invalid("missing Indexed read")),
        }
    }
}

mod wire {
    #[derive(Clone, PartialEq, prost::Message)]
    pub struct IndexedScan {
        #[prost(uint64, optional, tag = "1")]
        pub version: Option<u64>,
        #[prost(string, repeated, tag = "2")]
        pub sources: Vec<String>,
        #[prost(message, repeated, tag = "3")]
        pub fields: Vec<Field>,
        #[prost(message, repeated, tag = "4")]
        pub groups: Vec<Group>,
    }

    #[derive(Clone, PartialEq, prost::Message)]
    pub struct Field {
        #[prost(string, tag = "1")]
        pub name: String,
        #[prost(enumeration = "DataType", tag = "2")]
        pub kind: i32,
        #[prost(uint32, tag = "3")]
        pub dimension: u32,
        #[prost(bool, tag = "4")]
        pub nullable: bool,
    }

    #[derive(Clone, PartialEq, prost::Message)]
    pub struct Group {
        #[prost(uint64, tag = "1")]
        pub file: u64,
        #[prost(uint64, tag = "2")]
        pub rows: u64,
        #[prost(message, repeated, tag = "3")]
        pub columns: Vec<Column>,
    }

    #[derive(Clone, PartialEq, prost::Message)]
    pub struct Column {
        #[prost(message, repeated, tag = "1")]
        pub runs: Vec<Span>,
    }

    #[derive(Clone, PartialEq, prost::Message)]
    pub struct Span {
        #[prost(uint64, optional, tag = "1")]
        pub offset: Option<u64>,
        #[prost(uint64, tag = "2")]
        pub width: u64,
        #[prost(uint64, tag = "3")]
        pub count: u64,
        #[prost(oneof = "span::Extra", tags = "4, 5")]
        pub extra: Option<span::Extra>,
    }

    pub mod span {
        #[derive(Clone, PartialEq, prost::Oneof)]
        pub enum Extra {
            #[prost(message, tag = "4")]
            Tail(super::Tail),
            #[prost(message, tag = "5")]
            Fsst(super::Fsst),
        }
    }

    #[derive(Clone, PartialEq, prost::Message)]
    pub struct Tail {
        #[prost(message, repeated, tag = "1")]
        pub parts: Vec<Slice>,
    }

    #[derive(Clone, PartialEq, prost::Message)]
    pub struct Slice {
        #[prost(uint64, tag = "1")]
        pub offset: u64,
        #[prost(uint64, tag = "2")]
        pub length: u64,
    }

    #[derive(Clone, PartialEq, prost::Message)]
    pub struct Fsst {
        #[prost(uint64, tag = "1")]
        pub table: u64,
        #[prost(uint32, repeated, tag = "2")]
        pub ends: Vec<u32>,
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq, prost::Enumeration)]
    #[repr(i32)]
    pub enum DataType {
        Unspecified = 0,
        Boolean = 1,
        I32 = 2,
        I64 = 3,
        F32 = 4,
        F64 = 5,
        Utf8 = 6,
        Binary = 7,
        U32 = 8,
        U64 = 9,
        RowIndex = 10,
    }
}
