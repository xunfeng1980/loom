//! Read Parquet metadata, generate bound Substrait plans and extract embedded plans.

mod indexed_layout;
mod physical_layout;
pub mod sidecar_parquet;
pub mod source_contract;

pub use indexed_layout::generate_indexed_sidecar;
pub use physical_layout::generate_physical_sidecar;
pub use source_contract::{
    extract_sidecar_bytes_from_parquet_path, parquet_column_chunk_hash,
    parquet_source_facts_from_path, read_column_chunk_physical_bytes, ParquetPhysicalError,
};
