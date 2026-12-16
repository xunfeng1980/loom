//! Offline transcode into independent column blocks. The original Parquet
//! remains untouched and is not needed by the DuckDB reader.
use arrow_array::{Array, BooleanArray, Int32Array, Int64Array, LargeStringArray, StringArray};
use arrow_schema::DataType;
use loom_ir_core::sidecar::{
    compute_chunk_hash,
    vectors::{fingerprint, Codec, Column, VectorPlan, BATCH_ROWS, MAX_BLOCK, PREFIX},
};
use parquet::arrow::arrow_reader::ParquetRecordBatchReaderBuilder;
use std::{
    error::Error,
    fs::File,
    io::{Seek, Write},
    path::Path,
};
use tempfile::NamedTempFile;

type Result<T> = std::result::Result<T, Box<dyn Error>>;

fn encode_column(array: &dyn Array, codec: Codec) -> Result<Vec<u8>> {
    if array.null_count() != 0 {
        return Err("null values are not supported by L2PV v1".into());
    }
    let n = array.len();
    let mut bytes = Vec::new();
    match codec {
        Codec::RunEndsI32 => {
            let a = array
                .as_any()
                .downcast_ref::<Int32Array>()
                .ok_or("expected Int32")?;
            let mut values = Vec::new();
            for i in 0..n {
                if i + 1 == n || a.value(i) != a.value(i + 1) {
                    bytes.extend(((i + 1) as u32).to_le_bytes());
                    values.extend(a.value(i).to_le_bytes());
                }
            }
            bytes.extend(values);
        }
        Codec::PlainI64 => {
            let a = array
                .as_any()
                .downcast_ref::<Int64Array>()
                .ok_or("expected Int64")?;
            for x in a.values() {
                bytes.extend(x.to_le_bytes());
            }
        }
        Codec::PackedBool => {
            let a = array
                .as_any()
                .downcast_ref::<BooleanArray>()
                .ok_or("expected Boolean")?;
            let mut header = n.div_ceil(8) * 2 + 1;
            while header >= 128 {
                bytes.push(header as u8 | 128);
                header >>= 7;
            }
            bytes.push(header as u8);
            for start in (0..n).step_by(8) {
                let mut packed = 0;
                for i in start..(start + 8).min(n) {
                    packed |= u8::from(a.value(i)) << (i - start);
                }
                bytes.push(packed);
            }
        }
        Codec::FsstAscii => {
            let strings: Vec<_> = if let Some(a) = array.as_any().downcast_ref::<StringArray>() {
                (0..n).map(|i| a.value(i).as_bytes()).collect()
            } else {
                let a = array
                    .as_any()
                    .downcast_ref::<LargeStringArray>()
                    .ok_or("expected UTF-8")?;
                (0..n).map(|i| a.value(i).as_bytes()).collect()
            };
            if strings.iter().any(|s| s.is_empty() || !s.is_ascii()) {
                return Err("FSST v1 requires nonempty ASCII strings".into());
            }
            let sample = strings.iter().take(4096).copied().collect();
            let compressor = fsst::Compressor::train(&sample);
            bytes.push(compressor.symbol_table().len().try_into()?);
            bytes.extend(compressor.symbol_lengths());
            bytes.resize(bytes.len().next_multiple_of(8), 0);
            for symbol in compressor.symbol_table() {
                bytes.extend(symbol.to_u64().to_le_bytes());
            }
            let mut codes = Vec::new();
            bytes.extend(0u32.to_le_bytes());
            for s in strings {
                if s.len() > MAX_BLOCK {
                    return Err("FSST value too large".into());
                }
                codes.extend(compressor.compress(s));
                if codes.len() > MAX_BLOCK {
                    return Err("FSST block too large".into());
                }
                bytes.extend((codes.len() as u32).to_le_bytes());
            }
            bytes.extend(codes);
        }
        Codec::PlainI32 => return Err("unexpected plain Int32 encoder".into()),
    }
    if bytes.len() > MAX_BLOCK {
        return Err("column block exceeds 16 MiB".into());
    }
    Ok(bytes)
}

pub fn encode(source: &Path, output: &Path) -> Result<u64> {
    let mut sidecar = output.as_os_str().to_owned();
    sidecar.push(".loomsidecar");
    if output.try_exists()? || Path::new(&sidecar).try_exists()? {
        return Err("output data or sidecar already exists".into());
    }
    let builder = ParquetRecordBatchReaderBuilder::try_new(File::open(source)?)?;
    let mut columns = Vec::new();
    for f in builder.schema().fields() {
        let codec = match f.data_type() {
            DataType::Int32 => Codec::RunEndsI32,
            DataType::Int64 => Codec::PlainI64,
            DataType::Boolean => Codec::PackedBool,
            DataType::Utf8 | DataType::LargeUtf8 => Codec::FsstAscii,
            ty => return Err(format!("unsupported column {} ({ty})", f.name()).into()),
        };
        columns.push(Column {
            name: f.name().clone(),
            codec,
        });
    }
    let dir = output.parent().unwrap_or(Path::new("."));
    let mut data = NamedTempFile::new_in(dir)?;
    data.write_all(&[0; PREFIX as usize])?;
    let mut plan = VectorPlan {
        columns,
        rows: Vec::new(),
    };
    let mut blocks = Vec::new();
    let mut count = 0;
    for batch in builder.with_batch_size(BATCH_ROWS).build()? {
        let batch = batch?;
        if blocks.len() + plan.columns.len() > u16::MAX as usize {
            return Err("too many column blocks".into());
        }
        plan.rows.push(batch.num_rows().try_into()?);
        count += batch.num_rows() as u64;
        for (col, array) in plan.columns.iter().zip(batch.columns()) {
            let bytes = encode_column(array.as_ref(), col.codec)?;
            blocks.push((bytes.len().try_into()?, compute_chunk_hash(&bytes)));
            data.write_all(&bytes)?;
        }
    }
    let overlay = plan.overlay(blocks)?.encode();
    data.rewind()?;
    data.write_all(&fingerprint(&overlay))?;
    let mut meta = NamedTempFile::new_in(dir)?;
    meta.write_all(&overlay)?;
    // Publish the host last. An interrupted pair is never accepted by a scan.
    meta.persist_noclobber(sidecar)?;
    data.persist_noclobber(output)?;
    Ok(count)
}
