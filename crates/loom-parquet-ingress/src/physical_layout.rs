//! Index the original Parquet pages without a value reader.
use crate::ParquetPhysicalError as Error;
use loom_ir_core::{
    indexed::{Field, Group, Kind, Plan, Span},
    sidecar::{compute_chunk_hash, SidecarOverlay},
};
use parquet::basic::{Compression, ConvertedType, LogicalType, Type};
use parquet::file::metadata::{ColumnChunkMetaData, FooterTail, ParquetMetaDataReader};
use parquet::thrift::TSerializable;
use thrift::protocol::TCompactInputProtocol;

fn invalid(reason: impl std::fmt::Display) -> Error {
    Error(format!("invalid Parquet: {reason}"))
}
fn unsupported(reason: &str) -> Error {
    Error(format!("unsupported Parquet: {reason}"))
}

fn column(col: &ColumnChunkMetaData) -> Result<Field, Error> {
    let d = col.column_descr();
    if d.max_def_level() != 0 || d.max_rep_level() != 0 || d.path().parts().len() != 1 {
        return Err(unsupported("expected flat REQUIRED columns"));
    }
    let kind = match (col.column_type(), d.logical_type_ref(), d.converted_type()) {
        (Type::INT32, None, ConvertedType::NONE | ConvertedType::INT_32)
        | (
            Type::INT32,
            Some(LogicalType::Integer {
                bit_width: 32,
                is_signed: true,
            }),
            _,
        ) => Kind::I32,
        (Type::INT64, None, ConvertedType::NONE | ConvertedType::INT_64)
        | (
            Type::INT64,
            Some(LogicalType::Integer {
                bit_width: 64,
                is_signed: true,
            }),
            _,
        ) => Kind::I64,
        (Type::FLOAT, None, ConvertedType::NONE) => Kind::F32,
        (Type::DOUBLE, None, ConvertedType::NONE) => Kind::F64,
        _ => return Err(unsupported("expected signed integers or floats")),
    };
    Ok(Field {
        name: d.name().to_owned(),
        kind,
        dimension: 0,
        nullable: false,
    })
}

#[allow(deprecated)]
fn append_pages(
    file: &[u8],
    col: &ColumnChunkMetaData,
    rows: i64,
    field: &Field,
    out: &mut Vec<Span>,
) -> Result<(), Error> {
    use parquet::format::{Encoding, PageHeader, PageType};
    if col.file_path().is_some()
        || col.compression() != Compression::UNCOMPRESSED
        || col.dictionary_page_offset().is_some()
    {
        return Err(unsupported(
            "expected local uncompressed pages without dictionary",
        ));
    }
    if col.num_values() != rows || col.compressed_size() != col.uncompressed_size() {
        return Err(invalid("column count or size mismatch"));
    }
    let start = usize::try_from(col.data_page_offset()).map_err(invalid)?;
    let size = usize::try_from(col.compressed_size()).map_err(invalid)?;
    let end = start.checked_add(size).ok_or_else(|| invalid("overflow"))?;
    let mut bytes = file
        .get(start..end)
        .filter(|_| start >= 4)
        .ok_or_else(|| invalid("range outside data"))?;
    let width = field
        .width()
        .ok_or_else(|| unsupported("expected fixed-width values"))?;
    let mut left = rows;
    while !bytes.is_empty() {
        let h = PageHeader::read_from_in_protocol(&mut TCompactInputProtocol::new(&mut bytes))
            .map_err(invalid)?;
        let n = match (h.type_, h.data_page_header, h.data_page_header_v2) {
            (PageType::DATA_PAGE, Some(v), None) if v.encoding == Encoding::PLAIN => v.num_values,
            (PageType::DATA_PAGE_V2, None, Some(v))
                if v.encoding == Encoding::PLAIN
                    && v.num_nulls == 0
                    && v.num_values == v.num_rows
                    && v.definition_levels_byte_length == 0
                    && v.repetition_levels_byte_length == 0 =>
            {
                v.num_rows
            }
            _ => return Err(unsupported("expected required V1/V2 PLAIN data pages")),
        };
        if n <= 0
            || i64::from(n) > left
            || h.compressed_page_size != h.uncompressed_page_size
            || i64::from(h.compressed_page_size) != i64::from(n) * width as i64
        {
            return Err(invalid("inconsistent page length"));
        }
        let offset = end - bytes.len();
        let (payload, rest) = bytes
            .split_at_checked(h.compressed_page_size as usize)
            .ok_or_else(|| invalid("short page"))?;
        if h.crc
            .is_some_and(|crc| crc as u32 != crc32fast::hash(payload))
        {
            return Err(invalid("page CRC mismatch"));
        }
        out.push(Span(Some(offset as u64), width, n as u64, None));
        left -= i64::from(n);
        bytes = rest;
    }
    if left != 0 {
        return Err(invalid("incomplete column chunk"));
    }
    Ok(())
}

/// Accept several row groups and several V1/V2 pages per column. Validate every
/// group before publishing a sidecar, including columns that a query may prune.
pub fn generate_physical_sidecar(file: &[u8]) -> Result<SidecarOverlay, Error> {
    if file.len() < 12 || !file.starts_with(b"PAR1") || !file.ends_with(b"PAR1") {
        return Err(invalid("missing PAR1 header or trailer"));
    }
    let (body, trailer) = file.split_at(file.len() - 8);
    let tail = FooterTail::try_from(trailer).map_err(invalid)?;
    let footer = body
        .len()
        .checked_sub(tail.metadata_length())
        .filter(|&n| n >= 4)
        .ok_or_else(|| invalid("invalid footer offset"))?;
    let meta = ParquetMetaDataReader::decode_metadata(&body[footer..]).map_err(invalid)?;
    if !matches!(meta.file_metadata().version(), 1 | 2) {
        return Err(unsupported("unknown file metadata version"));
    }
    let first = meta
        .row_groups()
        .first()
        .ok_or_else(|| unsupported("empty file"))?;
    let fields = first
        .columns()
        .iter()
        .map(column)
        .collect::<Result<Vec<_>, _>>()?;
    let mut groups = Vec::with_capacity(meta.row_groups().len());
    let mut rows = 0i64;
    for group in meta.row_groups() {
        if group.num_rows() <= 0 || group.num_columns() != fields.len() {
            return Err(invalid("bad row group"));
        }
        rows = rows
            .checked_add(group.num_rows())
            .ok_or_else(|| invalid("row overflow"))?;
        let mut columns = vec![Vec::new(); fields.len()];
        for ((field, spans), col) in fields.iter().zip(&mut columns).zip(group.columns()) {
            let actual = column(col)?;
            if actual.name != field.name
                || actual.kind != field.kind
                || actual.dimension != field.dimension
                || actual.nullable != field.nullable
            {
                return Err(invalid("row group schema mismatch"));
            }
            append_pages(&body[..footer], col, group.num_rows(), field, spans)?;
        }
        groups.push(Group {
            file: 0,
            rows: group.num_rows() as u64,
            columns,
        });
    }
    if rows != meta.file_metadata().num_rows() {
        return Err(invalid("inconsistent file and row group counts"));
    }
    Plan {
        version: None,
        sources: vec![String::new()],
        fields,
        groups,
    }
    .overlay(vec![(file.len() as u64, compute_chunk_hash(file))])
    .map_err(invalid)
}
