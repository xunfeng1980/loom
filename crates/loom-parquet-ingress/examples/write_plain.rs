//! Generate the deterministic input for scripts/duckdb-physical.sh.
use std::fs::File;
use std::sync::Arc;

use arrow_array::{Int32Array, Int64Array, RecordBatch};
use arrow_schema::{DataType, Field, Schema};
use parquet::arrow::ArrowWriter;
use parquet::basic::{Compression, Encoding};
use parquet::file::properties::{WriterProperties, WriterVersion};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let path = std::env::args_os()
        .nth(1)
        .ok_or("expected an output path")?;
    let mut ids = vec![i32::MIN, i32::MAX, 0, -7, 42];
    let mut amounts = vec![i64::MIN, i64::MAX, 0, -10_737_418_240, 5_000_000_000];
    for i in 5..10_000i64 {
        ids.push((i * 2_654_435_761) as i32);
        amounts.push(i.wrapping_mul(6_364_136_223_846_793_005));
    }
    let schema = Arc::new(Schema::new(vec![
        Field::new("id", DataType::Int32, false),
        Field::new("amount", DataType::Int64, false),
    ]));
    let batch = RecordBatch::try_new(
        schema.clone(),
        vec![
            Arc::new(Int32Array::from(ids)),
            Arc::new(Int64Array::from(amounts)),
        ],
    )?;
    let props = WriterProperties::builder()
        .set_writer_version(WriterVersion::PARQUET_1_0)
        .set_dictionary_enabled(false)
        .set_encoding(Encoding::PLAIN)
        .set_compression(Compression::UNCOMPRESSED)
        .set_data_page_row_count_limit(20_000)
        .build();
    let mut writer = ArrowWriter::try_new(File::create_new(path)?, schema, Some(props))?;
    writer.write(&batch)?;
    writer.close()?;
    Ok(())
}
