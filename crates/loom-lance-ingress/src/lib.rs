//! Extract metadata from local Lance datasets through the Lance SDK.
//! The standalone plan generator lives in loom-lance-layout.

mod source_contract;

pub use source_contract::{extract_sidecar_bytes_from_lance_path, lance_source_facts_from_path};
