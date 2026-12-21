//! Parquet-specific sidecar extract and embed — Phase 50.
//!
//! This module provides host-adapter functions for extracting and embedding
//! [`loom_ir_core::sidecar::SidecarOverlay`] payloads in Parquet's
//! `KeyValue` metadata mechanism. The sidecar is strippable: unknown `loom.*`
//! keys are silently ignored by standard Parquet readers.
//!
//! # Embedding strategy
//!
//! - File-level: one `KeyValue` with key `"loom.sidecar.v1"` carrying the
//!   base64-encoded sidecar overlay bytes.
//! - Per-binding: optional `KeyValue` entries with keys `"loom.hash.<granule_id>"`
//!   for binding-level redundancy.
//!
//! # Why base64?
//!
//! The Parquet `KeyValue.value` field is `Option<String>`. Binary sidecar bytes
//! are base64-encoded (standard alphabet, no padding) to guarantee a lossless
//! roundtrip through the string field.

use base64::Engine as _;
use loom_ir_core::sidecar::{ChunkBinding, SidecarCodecError, SidecarOverlay};
use parquet::file::metadata::{KeyValue, ParquetMetaData};
use std::path::Path;

/// Key used for the file-level sidecar payload in Parquet's KeyValue metadata.
const SIDECAR_KEY: &str = "loom.sidecar.v1";

/// Prefix for per-column content-hash KeyValue keys.
const HASH_KEY_PREFIX: &str = "loom.hash.";

/// Read the embedded sidecar from an already authorized file. Metadata I/O
/// and an invalid sidecar have separate errors at the host boundary.
pub fn read_embedded(
    file: std::fs::File,
) -> std::io::Result<Result<Option<SidecarOverlay>, SidecarCodecError>> {
    let reader = parquet::arrow::arrow_reader::ParquetRecordBatchReaderBuilder::try_new(file)
        .map_err(std::io::Error::other)?;
    Ok(extract_sidecar_from_parquet_metadata(reader.metadata()))
}

/// Extract a sidecar overlay from Parquet file metadata.
///
/// Scans `FileMetaData.key_value_metadata()` for the `"loom.sidecar.v1"` key.
/// If found, base64-decodes the value and calls [`SidecarOverlay::decode`].
/// Returns `Ok(Some(overlay))` on success, `Ok(None)` if no sidecar key exists.
pub fn extract_sidecar_from_parquet_metadata(
    metadata: &ParquetMetaData,
) -> Result<Option<SidecarOverlay>, SidecarCodecError> {
    let kv_list = match metadata.file_metadata().key_value_metadata() {
        Some(list) => list,
        None => return Ok(None),
    };

    for kv in kv_list {
        if kv.key == SIDECAR_KEY {
            let encoded = match &kv.value {
                Some(v) => v.as_bytes(),
                None => continue,
            };
            let decoded = base64::engine::general_purpose::STANDARD
                .decode(encoded)
                .map_err(|e| {
                    SidecarCodecError::Malformed(format!(
                        "base64 decode of sidecar KeyValue failed: {e}"
                    ))
                })?;
            return SidecarOverlay::decode(&decoded).map(Some);
        }
    }

    Ok(None)
}

/// Embed a sidecar overlay into a Parquet KeyValue metadata list.
///
/// Encodes the overlay, base64-encodes the binary bytes, and pushes a
/// `"loom.sidecar.v1"` entry. Also pushes per-binding `"loom.hash.*"` entries
/// for each [`ChunkBinding`] in the overlay. Any existing `"loom.sidecar.v1"`
/// entry is removed first (idempotent re-embed). Existing `"loom.hash.*"`
/// entries are also cleaned up.
///
/// This function only modifies the provided `kv_metadata` list. It does not
/// mutate host data pages or chunks — sidecar embedding is additive metadata.
pub fn embed_sidecar_into_key_value_metadata(
    kv_metadata: &mut Vec<KeyValue>,
    overlay: &SidecarOverlay,
) -> Result<(), SidecarCodecError> {
    let encoded = overlay.encode()?;
    // Remove any existing loom sidecar entries (idempotent re-embed).
    kv_metadata.retain(|kv| kv.key != SIDECAR_KEY && !kv.key.starts_with(HASH_KEY_PREFIX));

    // Encode and base64-wrap the overlay.
    let b64 = base64::engine::general_purpose::STANDARD.encode(&encoded);

    kv_metadata.push(KeyValue::new(SIDECAR_KEY.to_string(), Some(b64)));

    // Per-binding hash entries.
    for binding in &overlay.bindings {
        kv_metadata.push(KeyValue::new(
            format!("{HASH_KEY_PREFIX}{}", binding.granule_id),
            Some(binding.content_hash.clone()),
        ));
    }
    Ok(())
}

/// Embed a sidecar overlay into an existing Parquet file on disk.
///
/// **NON-PRODUCTION: This convenience function performs a full read-rewrite
/// cycle, re-encoding all data pages through the ArrowWriter.** The original
/// Parquet encoding parameters (compression, page sizes, encoding scheme) are
/// not preserved.  Use [`embed_sidecar_into_key_value_metadata`] with a
/// metadata-only rewrite path for production deployments.
///
/// **Prefer the external sidecar model** (separate `.substrait` sidecar file
/// distributed alongside the host data file) for production so data pages
/// are never touched.
///
/// Reads the file, extracts existing metadata, embeds the sidecar overlay
/// via [`embed_sidecar_into_key_value_metadata`], and rewrites the file
/// with the modified metadata. All existing row data is preserved but
/// re-encoded through the default ArrowWriter properties.
#[deprecated(
    since = "0.2.0",
    note = "this function rewrites data pages through ArrowWriter. Use embed_sidecar_into_key_value_metadata with metadata-only paths, or the external sidecar model."
)]
pub fn embed_sidecar_into_parquet_file(
    path: &Path,
    overlay: &SidecarOverlay,
) -> Result<(), SidecarCodecError> {
    use parquet::arrow::arrow_reader::ParquetRecordBatchReaderBuilder;
    use parquet::arrow::ArrowWriter;
    use parquet::file::properties::WriterProperties;
    use std::fs::File;

    let file = File::open(path).map_err(|e| {
        SidecarCodecError::Malformed(format!("read Parquet file {}: {e}", path.display()))
    })?;
    let builder = ParquetRecordBatchReaderBuilder::try_new(file).map_err(|e| {
        SidecarCodecError::Malformed(format!("open Parquet file {}: {e}", path.display()))
    })?;

    let schema = builder.schema().clone();
    let metadata = builder.metadata().clone();
    let file_meta = metadata.file_metadata();

    // Build key_value_metadata from existing metadata
    let mut kv_metadata: Vec<KeyValue> = file_meta
        .key_value_metadata()
        .map(|kv_list| kv_list.to_vec())
        .unwrap_or_default();

    embed_sidecar_into_key_value_metadata(&mut kv_metadata, overlay)?;

    // Read all batches
    let reader_file = File::open(path).map_err(|e| {
        SidecarCodecError::Malformed(format!("re-open Parquet file {}: {e}", path.display()))
    })?;
    let reader = ParquetRecordBatchReaderBuilder::try_new(reader_file)
        .map_err(|e| {
            SidecarCodecError::Malformed(format!("re-open Parquet file {}: {e}", path.display()))
        })?
        .build()
        .map_err(|e| {
            SidecarCodecError::Malformed(format!(
                "build Parquet reader for {}: {e}",
                path.display()
            ))
        })?;

    let batches: Vec<_> = reader
        .into_iter()
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| {
            SidecarCodecError::Malformed(format!("read batches from {}: {e}", path.display()))
        })?;

    // Write to a temporary file first, then atomically rename.
    // This prevents data loss: if File::create(path) truncates the
    // original and the writer subsequently fails mid-batch, the
    // original Parquet data would be irrecoverably lost.
    let tmp_path = path.with_extension("tmp.loom-sidecar");
    let out_file = File::create(&tmp_path).map_err(|e| {
        SidecarCodecError::Malformed(format!(
            "create temp output file {}: {e}",
            tmp_path.display()
        ))
    })?;
    let props = WriterProperties::builder()
        .set_key_value_metadata(Some(kv_metadata))
        .build();
    let mut writer = ArrowWriter::try_new(out_file, schema.clone(), Some(props)).map_err(|e| {
        SidecarCodecError::Malformed(format!(
            "create Parquet writer for {}: {e}",
            tmp_path.display()
        ))
    })?;
    for batch in &batches {
        writer.write(batch).map_err(|e| {
            SidecarCodecError::Malformed(format!("write batch to {}: {e}", tmp_path.display()))
        })?;
    }
    writer.close().map_err(|e| {
        SidecarCodecError::Malformed(format!(
            "close Parquet writer for {}: {e}",
            tmp_path.display()
        ))
    })?;

    // Atomically replace the original file with the new one.
    std::fs::rename(&tmp_path, path).map_err(|e| {
        let _ = std::fs::remove_file(&tmp_path);
        SidecarCodecError::Malformed(format!(
            "rename temp {} to {}: {e}",
            tmp_path.display(),
            path.display()
        ))
    })?;

    Ok(())
}

// ---------------------------------------------------------------------------
// Chunk binding generation from Parquet data
// ---------------------------------------------------------------------------

/// Generate per-column [`ChunkBinding`]s with real content hashes from a
/// Parquet file's raw bytes.
///
/// Reads the entire file and produces per-field bindings whose hashes cover
/// the full file. This ensures the hash can be verified by a consumer that
/// also has access to the raw file bytes (e.g. the DuckDB extension).
///
/// Future: per-column byte-range bindings using row group / column chunk
/// metadata for fine-grained verification.
pub fn chunk_bindings_from_parquet(
    path: &Path,
    ir_identity: &str,
) -> Result<Vec<ChunkBinding>, SidecarCodecError> {
    use parquet::arrow::arrow_reader::ParquetRecordBatchReaderBuilder;
    use std::fs::File;

    let file = File::open(path).map_err(|e| {
        SidecarCodecError::Malformed(format!("open parquet file {}: {e}", path.display()))
    })?;
    let builder = ParquetRecordBatchReaderBuilder::try_new(file).map_err(|e| {
        SidecarCodecError::Malformed(format!("parquet reader for {}: {e}", path.display()))
    })?;
    let schema = builder.schema().clone();

    // Hash the raw file bytes so the hash is verifiable by any consumer
    // that has access to the file (e.g. the DuckDB extension).
    let raw_bytes = std::fs::read(path).map_err(|e| {
        SidecarCodecError::Malformed(format!("read raw file {}: {e}", path.display()))
    })?;
    let content_hash = loom_ir_core::sidecar::compute_chunk_hash(&raw_bytes);

    let mut bindings = Vec::with_capacity(schema.fields().len());
    for field in schema.fields() {
        bindings.push(ChunkBinding {
            granule_id: field.name().clone(),
            host_data_range: (0, raw_bytes.len() as u64),
            content_hash: content_hash.clone(),
            ir_identity: ir_identity.to_owned(),
        });
    }

    Ok(bindings)
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use loom_ir_core::{
        indexed::{Extra, Field, Group, Kind, Plan, Span, FSST_TABLE_SIZE},
        sidecar::{compute_chunk_hash, SidecarOverlay},
    };

    fn make_overlay() -> SidecarOverlay {
        let size = FSST_TABLE_SIZE + 17;
        Plan {
            version: None,
            sources: vec![String::new()],
            fields: vec![
                Field {
                    name: "id".into(),
                    kind: Kind::I32,
                    dimension: 0,
                    nullable: false,
                },
                Field {
                    name: "name".into(),
                    kind: Kind::Utf8,
                    dimension: 0,
                    nullable: true,
                },
            ],
            groups: vec![Group {
                file: 0,
                rows: 3,
                columns: vec![
                    vec![Span(Some(FSST_TABLE_SIZE + 5), 4, 3, None)],
                    vec![
                        Span(None, 0, 1, None),
                        Span(
                            Some(FSST_TABLE_SIZE),
                            5,
                            2,
                            Some(Extra::Fsst {
                                table: 0,
                                ends: vec![2, 5],
                            }),
                        ),
                    ],
                ],
            }],
        }
        .overlay(vec![(size, compute_chunk_hash(&vec![0; size as usize]))])
        .unwrap()
    }

    /// Write a minimal Parquet file with the given key_value_metadata and
    /// return its metadata. Uses real ArrowWriter → ParquetRecordBatchReaderBuilder.
    fn write_parquet_and_read_metadata(kv_metadata: Option<Vec<KeyValue>>) -> ParquetMetaData {
        use arrow_array::{ArrayRef, Int32Array, RecordBatch};
        use arrow_schema::{DataType, Field, Schema};
        use parquet::arrow::arrow_reader::ParquetRecordBatchReaderBuilder;
        use parquet::arrow::ArrowWriter;
        use parquet::file::properties::WriterProperties;
        use std::fs::File;
        use std::sync::Arc;

        let schema = Arc::new(Schema::new(vec![Field::new("x", DataType::Int32, false)]));
        let col: ArrayRef = Arc::new(Int32Array::from(vec![1, 2, 3]));
        let batch = RecordBatch::try_new(schema.clone(), vec![col]).unwrap();

        let temp = tempfile::NamedTempFile::new().expect("tempfile");
        let file = File::create(temp.path()).expect("create");

        let mut props_builder = WriterProperties::builder();
        if let Some(kv) = kv_metadata {
            props_builder = props_builder.set_key_value_metadata(Some(kv));
        }
        let props = props_builder.build();

        let mut writer = ArrowWriter::try_new(file, schema, Some(props)).expect("writer");
        writer.write(&batch).expect("write");
        writer.close().expect("close");

        let file = File::open(temp.path()).expect("reopen");
        let builder = ParquetRecordBatchReaderBuilder::try_new(file).expect("builder");
        Arc::unwrap_or_clone(Arc::clone(builder.metadata()))
    }

    #[test]
    fn extract_returns_none_when_no_sidecar_key() {
        let metadata = write_parquet_and_read_metadata(Some(vec![KeyValue::new(
            "other.key".to_string(),
            Some("value".to_string()),
        )]));
        let result = extract_sidecar_from_parquet_metadata(&metadata).expect("no error");
        assert!(result.is_none());
    }

    #[test]
    fn extract_returns_none_when_empty_kv() {
        let metadata = write_parquet_and_read_metadata(Some(vec![]));
        let result = extract_sidecar_from_parquet_metadata(&metadata).expect("no error");
        assert!(result.is_none());
    }

    #[test]
    fn extract_returns_none_when_no_kv_metadata() {
        let metadata = write_parquet_and_read_metadata(None);
        let result = extract_sidecar_from_parquet_metadata(&metadata).expect("no error");
        assert!(result.is_none());
    }

    #[test]
    fn embed_extract_roundtrip() {
        let overlay = make_overlay();
        let mut kv_metadata = Vec::new();
        embed_sidecar_into_key_value_metadata(&mut kv_metadata, &overlay).unwrap();

        let metadata = write_parquet_and_read_metadata(Some(kv_metadata));
        let extracted = extract_sidecar_from_parquet_metadata(&metadata)
            .expect("extract must succeed")
            .expect("sidecar must be present");

        assert_eq!(overlay, extracted);
        let (plan, rows) = Plan::verified(&extracted).expect("verified Indexed plan");
        assert_eq!(rows, 3);
        assert!(matches!(
            plan.groups[0].columns[1][1].3,
            Some(Extra::Fsst { .. })
        ));
    }

    #[test]
    fn embed_preserves_non_loom_keys() {
        let mut kv_metadata = vec![
            KeyValue::new("pandas".to_string(), Some("{}".to_string())),
            KeyValue::new("writer".to_string(), Some("my-writer".to_string())),
        ];
        let overlay = make_overlay();
        embed_sidecar_into_key_value_metadata(&mut kv_metadata, &overlay).unwrap();

        let metadata = write_parquet_and_read_metadata(Some(kv_metadata));
        let kv_list = metadata.file_metadata().key_value_metadata().unwrap();

        // Non-loom keys should be preserved.
        assert!(kv_list.iter().any(|kv| kv.key == "pandas"));
        assert!(kv_list.iter().any(|kv| kv.key == "writer"));

        // Loom keys should be present.
        assert!(kv_list.iter().any(|kv| kv.key == SIDECAR_KEY));
        assert!(kv_list
            .iter()
            .any(|kv| kv.key == format!("{HASH_KEY_PREFIX}input.0")));
    }

    #[test]
    fn idempotent_re_embed() {
        let overlay = make_overlay();
        let mut kv_metadata = Vec::new();

        // First embed
        embed_sidecar_into_key_value_metadata(&mut kv_metadata, &overlay).unwrap();
        let count_after_first = kv_metadata.len();

        // Second embed (should be idempotent — remove old, add new)
        embed_sidecar_into_key_value_metadata(&mut kv_metadata, &overlay).unwrap();
        assert_eq!(kv_metadata.len(), count_after_first);

        let metadata = write_parquet_and_read_metadata(Some(kv_metadata));
        let extracted = extract_sidecar_from_parquet_metadata(&metadata)
            .expect("extract must succeed")
            .expect("sidecar must be present");
        assert_eq!(overlay, extracted);
    }

    #[test]
    fn extract_rejects_bad_base64() {
        let metadata = write_parquet_and_read_metadata(Some(vec![KeyValue::new(
            SIDECAR_KEY.to_string(),
            Some("not-valid-base64!!!".to_string()),
        )]));
        let result = extract_sidecar_from_parquet_metadata(&metadata);
        assert!(result.is_err());
    }

    #[test]
    fn extract_rejects_corrupt_sidecar_bytes() {
        // Valid base64, but the decoded bytes aren't a valid sidecar.
        let b64 = base64::engine::general_purpose::STANDARD.encode(b"garbage");
        let metadata = write_parquet_and_read_metadata(Some(vec![KeyValue::new(
            SIDECAR_KEY.to_string(),
            Some(b64),
        )]));
        let result = extract_sidecar_from_parquet_metadata(&metadata);
        // Should fail with Truncated or Malformed
        assert!(result.is_err());
    }

    #[test]
    fn extract_skips_empty_value() {
        // KeyValue with no value should be skipped.
        let metadata = write_parquet_and_read_metadata(Some(vec![KeyValue::new(
            SIDECAR_KEY.to_string(),
            None::<String>,
        )]));
        let result = extract_sidecar_from_parquet_metadata(&metadata).expect("no error");
        assert!(result.is_none());
    }
}
