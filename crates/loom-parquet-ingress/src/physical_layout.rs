//! Compile Parquet metadata to a program over the original file. No column
//! reader, Arrow materialization or payload transcode is involved.

use std::collections::HashSet;

use loom_ir_core::full_verifier::verify_l2_core;
use loom_ir_core::l2_core::{
    Capability, InputSliceCapability, L2CoreProgram, L2CoreStmt, L2DataType,
    OutputBuilderCapability, ResourceBudget, ScalarExpr, ScalarValue,
};
use loom_ir_core::l2core_codec::encode_l2core_program;
use loom_ir_core::sidecar::{
    compute_chunk_hash, physical_ranges, ChunkBinding, SidecarOverlay, PHYSICAL_FEATURE,
};
use parquet::basic::{Compression, ConvertedType, LogicalType, Type};
use parquet::file::metadata::{ColumnChunkMetaData, FooterTail, ParquetMetaDataReader};
use parquet::thrift::TSerializable;
use thrift::protocol::TCompactInputProtocol;

use crate::ParquetPhysicalError as Error;

struct PhysicalPage {
    name: String,
    ty: L2DataType,
    width: u64,
    offset: u64,
    length: u64,
}

fn invalid(reason: impl std::fmt::Display) -> Error {
    Error(format!("invalid Parquet: {reason}"))
}

fn unsupported(reason: &str) -> Error {
    Error(format!("unsupported Parquet: {reason}"))
}

// parquet 58 exposes the raw Thrift PageHeader through its format module.
// Keep this dependency local to the metadata parser.
#[allow(deprecated)]
fn plain_page(
    file_before_footer: &[u8],
    col: &ColumnChunkMetaData,
    rows: u64,
) -> Result<PhysicalPage, Error> {
    use parquet::format::{Encoding, PageHeader, PageType};

    let desc = col.column_descr();
    if desc.max_def_level() != 0 || desc.max_rep_level() != 0 || desc.path().parts().len() != 1 {
        return Err(unsupported("expected flat REQUIRED columns"));
    }
    if col.file_path().is_some() || col.compression() != Compression::UNCOMPRESSED {
        return Err(unsupported("expected local UNCOMPRESSED columns"));
    }
    if col.dictionary_page_offset().is_some() {
        return Err(unsupported("dictionary page"));
    }
    let (ty, width, signed) = match col.column_type() {
        Type::INT32 => (L2DataType::Int32, 4, ConvertedType::INT_32),
        Type::INT64 => (L2DataType::Int64, 8, ConvertedType::INT_64),
        _ => return Err(unsupported("expected INT32 or INT64")),
    };
    match desc.logical_type_ref() {
        None if desc.converted_type() == ConvertedType::NONE || desc.converted_type() == signed => {
        }
        Some(LogicalType::Integer {
            bit_width,
            is_signed: true,
        }) if *bit_width == (width * 8) as i8 => {}
        _ => {
            return Err(unsupported(
                "logical type must match the signed physical integer",
            ))
        }
    }
    if col.num_values() != rows as i64 || col.compressed_size() != col.uncompressed_size() {
        return Err(invalid("inconsistent column count or size"));
    }
    let start = usize::try_from(col.data_page_offset()).map_err(invalid)?;
    let size = usize::try_from(col.compressed_size()).map_err(invalid)?;
    let end = start
        .checked_add(size)
        .ok_or_else(|| invalid("column range overflow"))?;
    let mut payload = file_before_footer
        .get(start..end)
        .filter(|_| start >= 4)
        .ok_or_else(|| invalid("column outside data region"))?;
    // Thrift consumes only the header. The remaining bytes must form one page.
    let header = PageHeader::read_from_in_protocol(&mut TCompactInputProtocol::new(&mut payload))
        .map_err(invalid)?;
    if header.type_ != PageType::DATA_PAGE {
        return Err(unsupported("expected a V1 data page"));
    }
    let data = header
        .data_page_header
        .ok_or_else(|| invalid("missing data page header"))?;
    if data.encoding != Encoding::PLAIN {
        return Err(unsupported("expected PLAIN encoding"));
    }
    if i64::from(data.num_values) != col.num_values() {
        return Err(unsupported("expected one page per column with all rows"));
    }
    let length = rows
        .checked_mul(width)
        .ok_or_else(|| invalid("payload length overflow"))?;
    if header.compressed_page_size != header.uncompressed_page_size
        || u64::try_from(header.compressed_page_size).ok() != Some(length)
        || payload.len() as u64 != length
    {
        return Err(invalid(
            "page length must equal row count times integer width",
        ));
    }
    if header
        .crc
        .is_some_and(|crc| crc as u32 != crc32fast::hash(payload))
    {
        return Err(invalid("page CRC mismatch"));
    }
    Ok(PhysicalPage {
        name: desc.name().to_owned(),
        ty,
        width,
        offset: (end - payload.len()) as u64,
        length,
    })
}

/// Build an external sidecar from one immutable snapshot of the host file.
/// Unsupported columns reject the entire file so no output schema is silently narrowed.
pub fn generate_physical_sidecar(file: &[u8]) -> Result<SidecarOverlay, Error> {
    if file.len() < 12 || !file.starts_with(b"PAR1") || !file.ends_with(b"PAR1") {
        return Err(invalid("missing PAR1 header or trailer"));
    }
    let (body, trailer) = file.split_at(file.len() - 8);
    let tail = FooterTail::try_from(trailer).map_err(invalid)?;
    let footer = body
        .len()
        .checked_sub(tail.metadata_length())
        .filter(|&pos| pos >= 4)
        .ok_or_else(|| invalid("invalid footer offset"))?;
    let meta = ParquetMetaDataReader::decode_metadata(&body[footer..]).map_err(invalid)?;
    let [group] = meta.row_groups() else {
        return Err(unsupported("expected exactly one row group"));
    };
    if group.num_rows() <= 0 || group.num_columns() == 0 {
        return Err(unsupported("empty row group"));
    }
    if group.num_rows() != meta.file_metadata().num_rows() {
        return Err(invalid("inconsistent file and row group counts"));
    }
    let rows = group.num_rows() as u64;
    let mut names = HashSet::new();
    let mut pages = Vec::new();
    for col in group.columns() {
        let page = plain_page(&body[..footer], col, rows)?;
        if page.name.is_empty()
            || page.name.contains('\0')
            || !names.insert(page.name.to_ascii_lowercase())
        {
            return Err(unsupported(
                "expected distinct, non-empty DuckDB column names",
            ));
        }
        pages.push(page);
    }
    let program = integer_program(rows, pages);
    if let Some(error) = verify_l2_core(&program).first_error() {
        return Err(Error(format!("generated IR rejected: {}", error.message)));
    }
    let ir_bytes = encode_l2core_program(&program);
    let ir_identity = compute_chunk_hash(&ir_bytes);
    let bindings = physical_ranges(&program, file.len() as u64)
        .map_err(invalid)?
        .into_iter()
        .map(|(granule_id, range)| ChunkBinding {
            granule_id,
            host_data_range: (range.start, range.end - range.start),
            content_hash: compute_chunk_hash(&file[range.start as usize..range.end as usize]),
            ir_identity: ir_identity.clone(),
        })
        .collect();
    Ok(SidecarOverlay { ir_bytes, bindings })
}

fn integer_program(rows: u64, pages: Vec<PhysicalPage>) -> L2CoreProgram {
    let n = pages.len() as u64;
    let mut capabilities = Vec::new();
    let mut body = Vec::new();
    let mut input_bytes = 0;
    let uint = |v| ScalarExpr::Const(ScalarValue::UInt64(v));
    for (index, page) in pages.into_iter().enumerate() {
        let input = format!("rg0.col{index}.page0");
        let output = format!("output_{}", page.name);
        input_bytes += page.length;
        capabilities.push(Capability::InputSlice(InputSliceCapability {
            id: input.clone(),
            offset: page.offset,
            length: page.length,
        }));
        capabilities.push(Capability::OutputBuilder(OutputBuilderCapability {
            id: output.clone(),
            arrow_type: page.ty,
            nullable: false,
            max_events: rows,
        }));
        body.push(L2CoreStmt::ForRange {
            index: "i".into(),
            start: uint(0),
            end: uint(rows),
            body: vec![
                L2CoreStmt::ReadInput {
                    capability: input,
                    offset: ScalarExpr::Mul(
                        Box::new(ScalarExpr::Var("i".into())),
                        Box::new(uint(page.width)),
                    ),
                    width: uint(page.width),
                    bind: "v".into(),
                },
                L2CoreStmt::AppendValue {
                    builder: output,
                    value: ScalarExpr::Var("v".into()),
                },
            ],
        });
    }
    L2CoreProgram {
        artifact_version: 1,
        required_features: vec!["l2core.copy.v0".into(), PHYSICAL_FEATURE.into()],
        optional_features: vec![],
        capabilities,
        body,
        resource_budget: ResourceBudget {
            max_rows: rows,
            max_steps: (2 * rows + 1) * n,
            max_builder_events: rows * n,
            max_input_bytes_read: input_bytes,
            max_scratch_bytes: 0,
            max_constraint_count: 8 * n,
        },
    }
}

/// Specialize only the precise copy loops emitted above. A declaration of the
/// physical feature alone must never authorize skipping arbitrary L2Core code.
pub fn plain_scan_columns(program: &L2CoreProgram) -> Option<Vec<(String, u64, usize)>> {
    let rows = program.resource_budget.max_rows;
    let n = program.capabilities.len() / 2;
    if n == 0 || n > u16::MAX as usize || rows == 0 || rows > i32::MAX as u64 {
        return None;
    }
    let mut columns = Vec::new();
    let mut pages = Vec::new();
    for pair in program.capabilities.chunks_exact(2) {
        let [Capability::InputSlice(s), Capability::OutputBuilder(b)] = pair else {
            return None;
        };
        let width = match b.arrow_type {
            L2DataType::Int32 => 4,
            L2DataType::Int64 => 8,
            _ => return None,
        };
        let name = b.id.strip_prefix("output_")?;
        if name.is_empty() || name.contains('\0') || s.length != rows * width {
            return None;
        }
        pages.push(PhysicalPage {
            name: name.to_owned(),
            ty: b.arrow_type.clone(),
            width,
            offset: s.offset,
            length: s.length,
        });
        columns.push((name.to_owned(), s.offset, width as usize));
    }
    (integer_program(rows, pages) == *program).then_some(columns)
}
