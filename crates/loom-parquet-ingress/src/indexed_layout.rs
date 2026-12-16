//! Offline nullable / variable-size adapter. Arrow supplies logical nulls
//! and shape. Each non-null value must also match its original PLAIN bytes.
use arrow_array::{cast::AsArray, Array};
use arrow_schema::DataType;
use bytes::Bytes;
use loom_ir_core::{
    indexed::{Extra, Field, Group, Kind, Plan, Span, MAX_DIM},
    sidecar::{compute_chunk_hash, SidecarOverlay},
};
use parquet::{
    arrow::arrow_reader::ParquetRecordBatchReaderBuilder, basic::Compression,
    file::metadata::ColumnChunkMetaData, thrift::TSerializable,
};
use std::ops::Range;
use thrift::protocol::TCompactInputProtocol;

fn field(f: &arrow_schema::Field) -> Result<Field, String> {
    let (ty, dimension) = match f.data_type() {
        DataType::FixedSizeList(item, n) if (1..=MAX_DIM as i32).contains(n) => {
            (item.data_type(), *n as u32)
        }
        t => (t, 0),
    };
    let kind = match ty {
        DataType::Int32 => Kind::I32,
        DataType::Int64 => Kind::I64,
        DataType::Float32 => Kind::F32,
        DataType::Float64 => Kind::F64,
        DataType::Utf8 if dimension == 0 => Kind::Utf8,
        DataType::Binary if dimension == 0 => Kind::Binary,
        _ => return Err(format!("unsupported Parquet field {f}")),
    };
    Ok(Field {
        name: f.name().clone(),
        kind,
        dimension,
        nullable: f.is_nullable(),
    })
}

fn u32_at(b: &[u8]) -> Result<usize, String> {
    Ok(u32::from_le_bytes(b.get(..4).ok_or("missing length")?.try_into().unwrap()) as usize)
}

// Only the value section is needed. Skip V1 length-prefixed level streams
// and V2 level sections, leaving level decoding to the offline native reader.
#[allow(deprecated)]
fn pages(file: &[u8], col: &ColumnChunkMetaData) -> Result<Vec<Range<usize>>, String> {
    use parquet::format::{Encoding, PageHeader, PageType};
    if col.compression() != Compression::UNCOMPRESSED
        || col.file_path().is_some()
        || col.dictionary_page_offset().is_some()
        || col.data_page_offset() < 4
        || col.compressed_size() < 0
    {
        return Err("expected local uncompressed PLAIN columns".into());
    }
    let start = col.data_page_offset() as usize;
    let end = start
        .checked_add(col.compressed_size() as usize)
        .ok_or("bad page size")?;
    let mut remaining = file.get(start..end).ok_or("short page")?;
    let mut result = vec![];
    while !remaining.is_empty() {
        let h = PageHeader::read_from_in_protocol(&mut TCompactInputProtocol::new(&mut remaining))
            .map_err(|e| e.to_string())?;
        if h.compressed_page_size < 0 || h.compressed_page_size != h.uncompressed_page_size {
            return Err("invalid page size".into());
        }
        let (page, rest) = remaining
            .split_at_checked(h.compressed_page_size as usize)
            .ok_or("truncated page")?;
        if h.crc.is_some_and(|c| c as u32 != crc32fast::hash(page)) {
            return Err("page CRC mismatch".into());
        }
        let mut skip = 0;
        match (h.type_, h.data_page_header, h.data_page_header_v2) {
            (PageType::DATA_PAGE, Some(p), None) if p.encoding == Encoding::PLAIN => {
                let d = col.column_descr();
                for (level, encoding) in [
                    (d.max_rep_level(), p.repetition_level_encoding),
                    (d.max_def_level(), p.definition_level_encoding),
                ] {
                    if level > 0 {
                        if encoding != Encoding::RLE {
                            return Err("unsupported level section".into());
                        }
                        skip += 4 + u32_at(page.get(skip..).ok_or("invalid levels")?)?;
                    }
                }
            }
            (PageType::DATA_PAGE_V2, None, Some(p))
                if p.encoding == Encoding::PLAIN
                    && p.repetition_levels_byte_length >= 0
                    && p.definition_levels_byte_length >= 0 =>
            {
                skip = p.repetition_levels_byte_length as usize
                    + p.definition_levels_byte_length as usize;
            }
            _ => return Err("unsupported Parquet page encoding".into()),
        }
        if skip > page.len() {
            return Err("invalid level lengths".into());
        }
        if skip < page.len() {
            result.push(end - remaining.len() + skip..end - rest.len());
        }
        remaining = rest;
    }
    result.reverse();
    Ok(result)
}

fn append(spans: &mut Vec<Span>, offset: Option<u64>, len: u64) {
    if let Some(Span(previous, width, n, tail)) = spans.last_mut() {
        if tail.is_none() && *width == len && previous.map(|p| p + len * (*n)) == offset {
            *n += 1;
            return;
        }
    }
    spans.push(Span(offset, len, 1, None));
}

fn locate(
    file: &[u8],
    pages: &mut Vec<Range<usize>>,
    f: &Field,
    array: &dyn Array,
    out: &mut Vec<Span>,
) -> Result<(), String> {
    for i in 0..array.len() {
        if array.is_null(i) {
            append(out, None, 0);
            continue;
        }
        let page = pages.last_mut().ok_or("missing PLAIN values")?;
        let list;
        let bytes = match f.kind {
            Kind::Utf8 => array.as_string::<i32>().value(i).as_bytes(),
            Kind::Binary => array.as_binary::<i32>().value(i),
            _ => {
                let width = f.width().unwrap() as usize;
                let (values, index) = if f.dimension > 0 {
                    let child = array.as_fixed_size_list().value(i);
                    if child.null_count() != 0 {
                        return Err("null embedding element".into());
                    }
                    (child.to_data(), 0)
                } else {
                    (array.to_data(), i)
                };
                list = values;
                let start = (list.offset() + index) * (width / f.dimension.max(1) as usize);
                &list.buffers()[0].as_slice()[start..start + width]
            }
        };
        if f.width().is_none() {
            if u32_at(&file[page.clone()])? != bytes.len() {
                return Err("binary length mismatch".into());
            }
            page.start += 4;
        }
        let start = page.start;
        // A V1 data page can end in the middle of a repeated field.
        if f.dimension > 0 && bytes.len() > page.len() {
            let first = page.len();
            let mut rest = bytes;
            let mut tail = vec![];
            while !rest.is_empty() {
                let page = pages.last_mut().ok_or("truncated fixed-size list")?;
                let n = rest.len().min(page.len());
                if file[page.start..page.start + n] != rest[..n] {
                    return Err("vector bytes disagree with Arrow".into());
                }
                if rest.len() != bytes.len() {
                    tail.push((page.start as u64, n as u64));
                }
                rest = &rest[n..];
                page.start += n;
                if page.start == page.end {
                    pages.pop();
                }
            }
            out.push(Span(
                Some(start as u64),
                first as u64,
                1,
                Some(Extra::Tail(tail)),
            ));
            continue;
        }
        if file[page.clone()].get(..bytes.len()) != Some(bytes) {
            return Err("native values disagree with PLAIN bytes".into());
        }
        page.start += bytes.len();
        if page.start == page.end {
            pages.pop();
        }
        append(out, Some(start as u64), bytes.len() as u64);
    }
    Ok(())
}

pub fn generate_indexed_sidecar(file: Vec<u8>) -> Result<SidecarOverlay, String> {
    let file = Bytes::from(file);
    let builder =
        ParquetRecordBatchReaderBuilder::try_new(file.clone()).map_err(|e| e.to_string())?;
    let fields = builder
        .schema()
        .fields()
        .iter()
        .map(|f| field(f))
        .collect::<Result<Vec<_>, _>>()?;
    let meta = builder.metadata().clone();
    if !matches!(meta.file_metadata().version(), 1 | 2) || meta.row_groups().is_empty() {
        return Err("unsupported Parquet version or empty file".into());
    }
    let mut groups = vec![];
    for (id, group) in meta.row_groups().iter().enumerate() {
        if group.num_columns() != fields.len() {
            return Err("expected one physical leaf per field".into());
        }
        let mut data = group
            .columns()
            .iter()
            .map(|col| pages(&file, col))
            .collect::<Result<Vec<_>, _>>()?;
        let mut columns = vec![vec![]; fields.len()];
        let reader = ParquetRecordBatchReaderBuilder::try_new(file.clone())
            .map_err(|e| e.to_string())?
            .with_row_groups(vec![id])
            .build()
            .map_err(|e| e.to_string())?;
        for batch in reader {
            let batch = batch.map_err(|e| e.to_string())?;
            for (i, f) in fields.iter().enumerate() {
                locate(
                    &file,
                    &mut data[i],
                    f,
                    batch.column(i).as_ref(),
                    &mut columns[i],
                )?;
            }
        }
        if data.iter().any(|p| !p.is_empty()) {
            return Err("trailing unclaimed page values".into());
        }
        groups.push(Group {
            file: 0,
            rows: group.num_rows() as u64,
            columns,
        });
    }
    Plan {
        version: None,
        sources: vec![String::new()],
        fields,
        groups,
    }
    .overlay(vec![(file.len() as u64, compute_chunk_hash(&file))])
}
