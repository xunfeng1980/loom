//! Indexed physical copies. An LIX1 program names immutable inputs, projected
//! fields and runs of byte slices in logical row order. No value bytes, file
//! handles, arbitrary expressions or format-specific readers are serialized.
use crate::sidecar::{compute_chunk_hash, ChunkBinding, SidecarOverlay};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;

pub const MAGIC: &[u8] = b"LIX1";
pub const MAX_VECTOR_BYTES: u64 = 64 << 20;
pub const MAX_DIM: u32 = 16384;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Kind {
    I32,
    I64,
    F32,
    F64,
    Utf8,
    Binary,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Field {
    pub name: String,
    pub kind: Kind,
    /// Zero for scalars. Otherwise a fixed-size list with non-null items.
    pub dimension: u32,
    pub nullable: bool,
}
impl Field {
    pub fn width(&self) -> Option<u64> {
        let unit = match self.kind {
            Kind::I32 | Kind::F32 => 4,
            Kind::I64 | Kind::F64 => 8,
            _ => return None,
        };
        Some(unit * u64::from(self.dimension.max(1)))
    }
}

/// (first value offset, bytes per value, consecutive row count).
/// None denotes nulls. Some(offset) with length zero is an empty string/blob.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Span(
    pub Option<u64>,
    pub u64,
    pub u64,
    // When one vector straddles pages, append these (offset, bytes) pieces.
    #[serde(default, skip_serializing_if = "Vec::is_empty")] pub Vec<(u64, u64)>,
);

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Group {
    pub file: usize,
    pub rows: u64,
    pub columns: Vec<Vec<Span>>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Plan {
    pub version: Option<u64>,
    pub sources: Vec<String>,
    pub fields: Vec<Field>,
    pub groups: Vec<Group>,
}

impl Plan {
    /// Check every column, including those pruned by DuckDB. Each group must
    /// reference a single data file. Metadata inputs cannot supply row values.
    pub fn validate(&self, sizes: &[u64]) -> Result<u64, String> {
        if self.fields.is_empty()
            || self.fields.len() > 4096
            || sizes.len() != self.sources.len()
            || sizes.is_empty()
            || sizes.len() > u16::MAX as usize
        {
            return Err("bad input or column count".into());
        }
        let mut names = HashSet::new();
        for f in &self.fields {
            if f.name.is_empty()
                || f.name.contains('\0')
                || !names.insert(f.name.to_ascii_lowercase())
                || f.dimension > MAX_DIM
                || (f.dimension != 0 && f.width().is_none())
            {
                return Err("invalid field name or dimension".into());
            }
        }
        if self.version.is_none() && self.sources != [""] {
            return Err("single-file plans cannot name other inputs".into());
        }
        if self.version == Some(0) {
            return Err("invalid snapshot".into());
        }
        if let Some(version) = self.version {
            let manifest = &self.sources[0];
            if manifest != &format!("_versions/{version}.manifest")
                && manifest != &format!("_versions/{:020}.manifest", u64::MAX - version)
            {
                return Err("manifest does not identify the requested snapshot".into());
            }
            let mut seen = HashSet::new();
            for name in &self.sources[1..] {
                let (folder, basename) = name.split_once('/').ok_or("bad relative source")?;
                if !seen.insert(name)
                    || !basename
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b"_-.".contains(&b))
                    || !match folder {
                        "data" => basename.ends_with(".lance"),
                        "_deletions" => basename.ends_with(".arrow") || basename.ends_with(".bin"),
                        _ => false,
                    }
                {
                    return Err("invalid dataset input".into());
                }
            }
        }
        let mut rows = 0u64;
        for g in &self.groups {
            if g.file >= sizes.len()
                || g.columns.len() != self.fields.len()
                || (self.version.is_some() && !self.sources[g.file].starts_with("data/"))
            {
                return Err("invalid group".into());
            }
            rows = rows
                .checked_add(g.rows)
                .filter(|&n| n <= u32::MAX as u64)
                .ok_or("row count overflow")?;
            for (field, spans) in self.fields.iter().zip(&g.columns) {
                let mut left = g.rows;
                for &Span(offset, width, n, ref tail) in spans {
                    if n == 0 || n > left {
                        return Err("invalid span count".into());
                    }
                    left -= n;
                    let mut full = width;
                    if !tail.is_empty() {
                        if n != 1 || field.dimension == 0 || offset.is_none() || width == 0 {
                            return Err("unexpected split value".into());
                        }
                        for &(pos, size) in tail {
                            if size == 0
                                || pos.checked_add(size).is_none_or(|end| end > sizes[g.file])
                            {
                                return Err("bad vector continuation".into());
                            }
                            full = full.checked_add(size).ok_or("vector width overflow")?;
                        }
                    }
                    match offset {
                        None if !field.nullable || width != 0 => {
                            return Err("unexpected null".into())
                        }
                        None => (),
                        Some(start) => {
                            if field.width().is_some_and(|w| w != full)
                                || width > MAX_VECTOR_BYTES
                                || width
                                    .checked_mul(n)
                                    .and_then(|len| start.checked_add(len))
                                    .is_none_or(|end| end > sizes[g.file])
                            {
                                return Err("invalid data range".into());
                            }
                        }
                    }
                }
                if left != 0 {
                    return Err("incomplete column".into());
                }
            }
        }
        Ok(rows)
    }

    pub fn overlay(&self, inputs: Vec<(u64, String)>) -> Result<SidecarOverlay, String> {
        self.validate(&inputs.iter().map(|i| i.0).collect::<Vec<_>>())?;
        let mut ir_bytes = MAGIC.to_vec();
        serde_json::to_writer(&mut ir_bytes, self).map_err(|e| e.to_string())?;
        if ir_bytes.len() > u32::MAX as usize {
            return Err("indexed plan too large".into());
        }
        let identity = compute_chunk_hash(&ir_bytes);
        let bindings = inputs
            .into_iter()
            .enumerate()
            .map(|(i, (size, content_hash))| ChunkBinding {
                granule_id: format!("input.{i}"),
                host_data_range: (0, size),
                content_hash,
                ir_identity: identity.clone(),
            })
            .collect();
        Ok(SidecarOverlay { ir_bytes, bindings })
    }

    pub fn verified(overlay: &SidecarOverlay) -> Result<(Self, u64), String> {
        let payload = overlay
            .ir_bytes
            .strip_prefix(MAGIC)
            .ok_or("bad indexed magic")?;
        let plan: Self = serde_json::from_slice(payload).map_err(|e| e.to_string())?;
        let identity = compute_chunk_hash(&overlay.ir_bytes);
        let mut sizes = Vec::new();
        for (i, b) in overlay.bindings.iter().enumerate() {
            if b.granule_id != format!("input.{i}")
                || b.ir_identity != identity
                || b.host_data_range.0 != 0
            {
                return Err("invalid indexed binding".into());
            }
            sizes.push(b.host_data_range.1);
        }
        let rows = plan.validate(&sizes)?;
        Ok((plan, rows))
    }
}
