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

pub const FSST_TABLE_SIZE: u64 = 8 + 256 * 8 + 256;

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub enum Extra {
    // An embedding straddling multiple data pages.
    Tail(Vec<(u64, u64)>),
    // Absolute dictionary offset and cumulative compressed row ends.
    // The span's width is the total input size for this run.
    Fsst { table: u64, ends: Vec<u32> },
}

/// (first value offset, bytes per value, consecutive row count, optional layout).
/// None denotes nulls. Some(offset) with length zero is an empty string/blob.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Span(
    pub Option<u64>,
    pub u64,
    pub u64,
    #[serde(default, skip_serializing_if = "Option::is_none")] pub Option<Extra>,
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
                for &Span(offset, width, n, ref extra) in spans {
                    if n == 0 || n > left {
                        return Err("invalid span count".into());
                    }
                    left -= n;
                    let mut full = width;
                    if let Some(Extra::Fsst { table, ends }) = extra {
                        if field.width().is_some()
                            || width > MAX_VECTOR_BYTES
                            || table
                                .checked_add(FSST_TABLE_SIZE)
                                .is_none_or(|e| e > sizes[g.file])
                            || offset
                                .and_then(|s| s.checked_add(width))
                                .is_none_or(|e| e > sizes[g.file])
                            || ends.len() as u64 != n
                            || ends.last().copied().map(u64::from) != Some(width)
                            || !ends.is_sorted()
                        {
                            return Err("invalid FSST table, codes or row offsets".into());
                        }
                        continue;
                    }
                    if let Some(Extra::Tail(tail)) = extra {
                        if tail.is_empty()
                            || n != 1
                            || field.dimension == 0
                            || offset.is_none()
                            || width == 0
                        {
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

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> Plan {
        Plan {
            version: Some(5),
            sources: vec!["_versions/5.manifest".into(), "data/part.lance".into()],
            fields: vec![Field {
                name: "text".into(),
                kind: Kind::Utf8,
                dimension: 0,
                nullable: false,
            }],
            groups: vec![Group {
                file: 1,
                rows: 3,
                columns: vec![vec![Span(
                    Some(FSST_TABLE_SIZE),
                    5,
                    3,
                    Some(Extra::Fsst {
                        table: 0,
                        ends: vec![0, 2, 5],
                    }),
                )]],
            }],
        }
    }

    #[test]
    fn validates_fsst_offsets_type_and_extent() {
        let mut p = sample();
        let sizes = [1, FSST_TABLE_SIZE + 5];
        assert_eq!(p.validate(&sizes), Ok(3));
        assert!(p.validate(&[1, FSST_TABLE_SIZE + 4]).is_err());
        p.fields[0].kind = Kind::I32;
        assert!(p.validate(&sizes).is_err());
        p.fields[0].kind = Kind::Binary;
        for (table, ends) in [
            (6, vec![0, 2, 5]),
            (u64::MAX, vec![0, 2, 5]),
            (0, vec![0, 5]),
            (0, vec![0, 2, 4]),
            (0, vec![2, 1, 5]),
        ] {
            p.groups[0].columns[0][0].3 = Some(Extra::Fsst { table, ends });
            assert!(p.validate(&sizes).is_err());
        }
    }

    #[test]
    fn binds_snapshot_and_plan_identity() {
        let mut p = sample();
        let mut overlay = p
            .overlay(vec![(1, "manifest".into()), (4096, "data".into())])
            .unwrap();
        assert_eq!(Plan::verified(&overlay).unwrap().1, 3);
        overlay.bindings[0].ir_identity.clear();
        assert!(Plan::verified(&overlay).is_err());
        p.version = Some(4);
        assert!(p.validate(&[1, 4096]).is_err());
        p.version = Some(5);
        p.groups[0].file = 0;
        assert!(p.validate(&[4096, 4096]).is_err());
        p.groups[0].file = 1;
        for path in ["data/../part.lance", "/part.lance", "data/sub/part.lance"] {
            p.sources[1] = path.into();
            assert!(p.validate(&[1, 4096]).is_err());
        }
    }

    #[test]
    fn checks_nullability_and_split_embeddings() {
        let mut p = sample();
        let sizes = [1, 16];
        p.groups[0].columns[0] = vec![
            Span(None, 0, 2, None),
            Span(Some(0), 4, 1, Some(Extra::Tail(vec![(8, 8)]))),
        ];
        p.fields[0].kind = Kind::F32;
        p.fields[0].dimension = 3;
        assert!(p.validate(&sizes).is_err());
        p.fields[0].nullable = true;
        assert_eq!(p.validate(&sizes), Ok(3));
        assert!(p.validate(&[1, 15]).is_err());
        p.fields[0].dimension = 4;
        assert!(p.validate(&sizes).is_err());
    }
}
