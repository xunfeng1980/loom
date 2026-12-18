//! File bindings live in a Substrait Plan enhancement. In memory we keep
//! the unbound Plan separately for hashing, verification and execution.

use std::fmt;

use crate::l2_core::{Capability, L2CoreProgram};
use crate::substrait;

/// Every input window and the intervening layout bytes are bound to the IR.
pub const PHYSICAL_FEATURE: &str = "l2core.physical.v1";

/// Canonical, disjoint partition of the file. The gaps protect page headers,
/// indices and footer without hashing the entire file again for each column.
pub fn physical_ranges(
    program: &L2CoreProgram,
    host_len: u64,
) -> Result<Vec<(String, std::ops::Range<u64>)>, SidecarCodecError> {
    let mut slices: Vec<_> = program
        .capabilities
        .iter()
        .filter_map(|c| match c {
            Capability::InputSlice(s) => Some(s),
            _ => None,
        })
        .collect();
    if slices.is_empty() || slices.len() > u16::MAX as usize {
        return Err(SidecarCodecError::Malformed(
            "invalid physical input count".into(),
        ));
    }
    slices.sort_unstable_by_key(|s| s.offset);
    let mut ranges = Vec::new();
    let mut start = 0;
    let mut ids = std::collections::HashSet::new();
    for s in slices {
        if s.id.is_empty()
            || s.id.len() > 255
            || s.id.starts_with("layout.")
            || !ids.insert(&s.id)
            || s.length == 0
            || s.offset < start
        {
            return Err(SidecarCodecError::Malformed(
                "invalid or overlapping physical input".into(),
            ));
        }
        let end = s
            .offset
            .checked_add(s.length)
            .filter(|&end| end <= host_len)
            .ok_or(SidecarCodecError::Truncated)?;
        if start < s.offset {
            ranges.push((format!("layout.{start}"), start..s.offset));
        }
        ranges.push((s.id.clone(), s.offset..end));
        start = end;
    }
    if start < host_len {
        ranges.push((format!("layout.{start}"), start..host_len));
    }
    if ranges.len() > u16::MAX as usize {
        return Err(SidecarCodecError::Malformed(
            "too many physical bindings".into(),
        ));
    }
    Ok(ranges)
}

// ---------------------------------------------------------------------------
// Types
// ---------------------------------------------------------------------------

/// A host-neutral sidecar overlay that rides on a host file (Parquet, Vortex,
/// Lance). Contains an unbound Substrait Plan plus per-granule content-hash
/// bindings that tie host data ranges to the IR identity.
#[derive(Debug, serde::Serialize, serde::Deserialize, Clone, PartialEq, Eq)]
pub struct SidecarOverlay {
    /// Unbound Substrait Kernel or IndexedScan Plan.
    pub ir_bytes: Vec<u8>,
    /// Per-granule content-hash bindings tying host data ranges to the IR.
    pub bindings: Vec<ChunkBinding>,
}

/// A content-hash binding for one host data granule (column chunk, fragment,
/// row group).
#[derive(Debug, serde::Serialize, serde::Deserialize, Clone, PartialEq, Eq)]
pub struct ChunkBinding {
    /// Identifier for this granule (column name, column index, fragment id).
    pub granule_id: String,
    /// Byte range `(offset, length)` of the host data this binding covers.
    pub host_data_range: (u64, u64),
    /// BLAKE3 hash of the host data bytes, formatted as `"blake3:<hex>"`.
    pub content_hash: String,
    /// Hash of the unbound Plan, including its producer metadata.
    pub ir_identity: String,
}

// ---------------------------------------------------------------------------
// Error type
// ---------------------------------------------------------------------------

/// Failure modes for the sidecar overlay codec.
#[derive(Debug, serde::Serialize, serde::Deserialize, Clone, PartialEq, Eq)]
pub enum SidecarCodecError {
    /// Malformed or unexpected format during decode.
    Malformed(String),
    /// Bytes end before the expected length.
    Truncated,
    /// A hash field does not match the expected `blake3:<hex>` format.
    BadHashFormat(String),
}

impl fmt::Display for SidecarCodecError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SidecarCodecError::Malformed(msg) => write!(f, "malformed sidecar: {msg}"),
            SidecarCodecError::Truncated => write!(f, "truncated sidecar data"),
            SidecarCodecError::BadHashFormat(field) => {
                write!(f, "bad hash format in sidecar field `{field}`")
            }
        }
    }
}

impl std::error::Error for SidecarCodecError {}

// ---------------------------------------------------------------------------
// Hash verification types
// ---------------------------------------------------------------------------

/// Result of verifying one granule's content-hash binding against host data.
#[derive(Debug, serde::Serialize, serde::Deserialize, Clone, PartialEq, Eq)]
pub struct HashVerificationResult {
    /// Identifier for this granule (column name, fragment id, etc.).
    pub granule_id: String,
    /// The original binding from the sidecar.
    pub binding: ChunkBinding,
    /// The hash recomputed from actual host data bytes.
    pub recomputed_hash: String,
    /// Whether `recomputed_hash` equals `binding.content_hash`.
    pub matches: bool,
}

// ---------------------------------------------------------------------------
// Content-hash computation
// ---------------------------------------------------------------------------

/// Compute the BLAKE3-256 content-hash of raw host data bytes.
///
/// Uses BLAKE3 for tamper-resistant content-hash identity. The hash
/// is formatted as `"blake3:<hex>"` where hex is the lowercase 256-bit
/// (32-byte) hash zero-padded to 64 hexadecimal characters.
pub fn compute_chunk_hash(data: &[u8]) -> String {
    let hash = blake3::hash(data);
    format!("blake3:{hash}")
}

/// Verify a single [`ChunkBinding`] against actual host data bytes.
///
/// Recomputes the BLAKE3 hash of `host_data` and compares it with
/// `binding.content_hash`. Returns a [`HashVerificationResult`] with
/// the granule id, binding, recomputed hash, and match status.
pub fn verify_chunk_binding(binding: &ChunkBinding, host_data: &[u8]) -> HashVerificationResult {
    let recomputed_hash = compute_chunk_hash(host_data);
    let matches = recomputed_hash == binding.content_hash;
    HashVerificationResult {
        granule_id: binding.granule_id.clone(),
        binding: binding.clone(),
        recomputed_hash,
        matches,
    }
}

// ---------------------------------------------------------------------------
// Substrait binding enhancement
// ---------------------------------------------------------------------------

impl SidecarOverlay {
    /// Bind the exact unbound plan, including an external author's producer
    /// name. Re-encoding the internal program would substitute Loom's name.
    pub fn plan_hash(&self) -> String {
        compute_chunk_hash(&self.ir_bytes)
    }

    pub fn encode(&self) -> Result<Vec<u8>, SidecarCodecError> {
        substrait::bind(&self.ir_bytes, &self.bindings).map_err(SidecarCodecError::Malformed)
    }
    pub fn decode(bytes: &[u8]) -> Result<Self, SidecarCodecError> {
        let (ir_bytes, bindings) =
            substrait::unbind(bytes).map_err(SidecarCodecError::Malformed)?;
        for b in &bindings {
            if b.granule_id.len() > 255
                || b.host_data_range
                    .0
                    .checked_add(b.host_data_range.1)
                    .is_none()
            {
                return Err(SidecarCodecError::Malformed("invalid input binding".into()));
            }
            validate_hash_format(&b.content_hash, "content_hash")?;
            validate_hash_format(&b.ir_identity, "ir_identity")?;
        }
        Ok(Self { ir_bytes, bindings })
    }
}

/// Validate that a hash string follows the `blake3:<hex>` format.
fn validate_hash_format(hash: &str, field_name: &str) -> Result<(), SidecarCodecError> {
    let rest = hash
        .strip_prefix("blake3:")
        .ok_or_else(|| SidecarCodecError::BadHashFormat(field_name.to_string()))?;
    if rest.len() != 64 || !rest.chars().all(|c| c.is_ascii_hexdigit()) {
        return Err(SidecarCodecError::BadHashFormat(field_name.to_string()));
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    fn make_overlay(ir_bytes: Vec<u8>, bindings: Vec<ChunkBinding>) -> SidecarOverlay {
        use crate::l2_core::*;
        let ir_bytes = substrait::encode_l2core_program(&L2CoreProgram {
            artifact_version: 1,
            required_features: vec![],
            optional_features: vec![],
            capabilities: vec![],
            resource_budget: ResourceBudget::bounded_rows(1),
            body: vec![L2CoreStmt::LetScalar {
                name: "literal".into(),
                expr: ScalarExpr::Const(ScalarValue::Bytes(ir_bytes)),
            }],
        });
        SidecarOverlay { ir_bytes, bindings }
    }

    fn make_binding() -> ChunkBinding {
        ChunkBinding {
            granule_id: "col_int32".to_string(),
            host_data_range: (0, 1024),
            content_hash: "blake3:0000000000000000000000000000000000000000000000000000000000000001"
                .to_string(),
            ir_identity: "blake3:abcdef0123456789abcdef0123456789abcdef0123456789abcdef0123456789"
                .to_string(),
        }
    }

    // —— roundtrip tests ——

    #[test]
    fn test_roundtrip_empty_bindings() {
        let original = make_overlay(vec![0xAA, 0xBB, 0xCC], vec![]);
        let encoded = original.encode().unwrap();
        let decoded = SidecarOverlay::decode(&encoded).expect("decode must succeed");
        assert_eq!(original, decoded);
    }

    #[test]
    fn test_roundtrip_with_bindings() {
        let b1 = ChunkBinding {
            granule_id: "col_a".to_string(),
            host_data_range: (0, 512),
            content_hash: "blake3:1111111111111111111111111111111111111111111111111111111111111111"
                .to_string(),
            ir_identity: "blake3:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
                .to_string(),
        };
        let b2 = ChunkBinding {
            granule_id: "col_b".to_string(),
            host_data_range: (512, 1024),
            content_hash: "blake3:2222222222222222222222222222222222222222222222222222222222222222"
                .to_string(),
            ir_identity: "blake3:bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"
                .to_string(),
        };
        let original = make_overlay(vec![0x01, 0x02, 0x03], vec![b1, b2]);
        let encoded = original.encode().unwrap();
        let decoded = SidecarOverlay::decode(&encoded).expect("decode must succeed");
        assert_eq!(original, decoded);
    }

    // —— determinism test ——

    #[test]
    fn test_deterministic_encode() {
        let overlay = make_overlay(vec![0x42; 16], vec![make_binding()]);
        let buf1 = overlay.encode().unwrap();
        let buf2 = overlay.encode().unwrap();
        assert_eq!(buf1, buf2);
    }

    // —— negative tests ——

    #[test]
    fn test_decode_truncated() {
        let overlay = make_overlay(vec![0x00; 8], vec![make_binding()]);
        let full = overlay.encode().unwrap();
        // Take only the first 4 bytes
        let truncated = &full[..4];
        let result = SidecarOverlay::decode(truncated);
        assert!(result.is_err());
    }

    #[test]
    fn test_decode_truncated_mid_binding() {
        let overlay = make_overlay(vec![0x00; 8], vec![make_binding()]);
        let full = overlay.encode().unwrap();
        // Truncate in the middle of a binding
        let truncated = &full[..full.len() - 8];
        let result = SidecarOverlay::decode(truncated);
        assert!(matches!(
            result,
            Err(SidecarCodecError::Truncated) | Err(SidecarCodecError::Malformed(_))
        ));
    }

    #[test]
    fn test_decode_malformed() {
        // Random bytes that won't parse coherently
        let random = vec![0xFFu8; 64];
        let result = SidecarOverlay::decode(&random);
        // Should either return Truncated (if we run off the end) or Malformed
        assert!(result.is_err());
    }

    #[test]
    fn test_decode_bad_hash_format_content_hash() {
        let mut binding = make_binding();
        binding.content_hash = "not-a-valid-hash".to_string();
        let overlay = make_overlay(vec![0x00; 8], vec![binding]);
        let encoded = overlay.encode().unwrap();
        let result = SidecarOverlay::decode(&encoded);
        assert!(
            matches!(result, Err(SidecarCodecError::BadHashFormat(ref f)) if f == "content_hash")
        );
    }

    #[test]
    fn test_decode_bad_hash_format_ir_identity() {
        let mut binding = make_binding();
        binding.ir_identity = "wrong:0000000000000000".to_string();
        let overlay = make_overlay(vec![0x00; 8], vec![binding]);
        let encoded = overlay.encode().unwrap();
        let result = SidecarOverlay::decode(&encoded);
        assert!(
            matches!(result, Err(SidecarCodecError::BadHashFormat(ref f)) if f == "ir_identity")
        );
    }

    #[test]
    fn test_large_ir_bytes() {
        let overlay = make_overlay(vec![0xAB; 65536], vec![make_binding()]);
        let encoded = overlay.encode().unwrap();
        let decoded = SidecarOverlay::decode(&encoded).expect("decode must succeed");
        assert_eq!(overlay, decoded);
    }

    #[test]
    fn test_large_ir_bytes_roundtrip_deterministic() {
        let overlay = make_overlay(vec![0xCD; 65536], vec![make_binding()]);
        let buf1 = overlay.encode().unwrap();
        let buf2 = overlay.encode().unwrap();
        assert_eq!(buf1, buf2);
    }
}
