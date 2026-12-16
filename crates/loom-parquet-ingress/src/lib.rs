//! Read Parquet metadata, generate bound Substrait plans and extract embedded plans.

pub mod decode_ir_gen;
mod physical_layout;
mod indexed_layout;
pub use indexed_layout::generate_indexed_sidecar;
pub use physical_layout::generate_physical_sidecar;
pub mod source_contract;
pub mod sidecar_parquet;

pub use decode_ir_gen::{generate_decode_ir_from_parquet, parquet_to_raw_host};
pub use source_contract::{
    extract_sidecar_bytes_from_parquet_path,
    parquet_column_chunk_hash,
    parquet_source_facts_from_path,
    read_column_chunk_physical_bytes,
    ParquetPhysicalError,
};
