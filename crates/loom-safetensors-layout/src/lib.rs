//! Offline projection of SafeTensors onto IndexedScan or FixedWidthScan Substrait extension tables.
//! A [rows] tensor becomes a scalar column, [rows, dim] a fixed-size list.
//! Only the header is buffered. All data, even unselected tensors, is hashed.

use loom_ir_core::{
    indexed::{Field, Group, Kind, Plan, Span, MAX_DIM, MAX_VECTOR_BYTES},
    sidecar::SidecarOverlay,
};
use safetensors::tensor::{Dtype, Metadata, TensorInfo};
use serde::de::{self, Deserializer, MapAccess, Visitor};
use std::{
    collections::{HashMap, HashSet},
    fmt,
    fs::File,
    io::{self, Read},
    path::Path,
};

const MAX_HEADER: u64 = 100_000_000;
const DUCKDB_VECTOR_ROWS: u64 = 2048;

// Reject duplicate tensor names before they can collapse into a JSON map.
// Metadata::new checks contiguous intervals, shape products and dtype sizes.
struct Header;

impl<'de> Visitor<'de> for Header {
    type Value = Metadata;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("a SafeTensors header object")
    }

    fn visit_map<M: MapAccess<'de>>(self, mut map: M) -> Result<Metadata, M::Error> {
        let mut names = HashSet::new();
        let mut tensors = Vec::new();
        while let Some(name) = map.next_key::<String>()? {
            if !names.insert(name.clone()) {
                return Err(de::Error::custom("duplicate SafeTensors key"));
            }
            if name == "__metadata__" {
                map.next_value::<HashMap<String, String>>()?;
            } else {
                tensors.push((name, map.next_value::<TensorInfo>()?));
            }
        }
        tensors.sort_by_key(|(_, t)| t.data_offsets);
        Metadata::new(None, tensors).map_err(de::Error::custom)
    }
}

fn layout(header: &[u8], size: u64, selected: Option<&str>) -> Result<Plan, String> {
    if header.first() != Some(&b'{') {
        return Err("expected SafeTensors JSON header".into());
    }
    let mut json = serde_json::Deserializer::from_slice(header);
    let metadata = json.deserialize_map(Header).map_err(|e| e.to_string())?;
    json.end().map_err(|e| e.to_string())?;
    let base = 8 + header.len() as u64;
    if base.checked_add(metadata.data_len() as u64) != Some(size) {
        return Err("SafeTensors payload length mismatch".into());
    }
    let names = match selected {
        Some(name) => vec![name.to_owned()],
        None => metadata.offset_keys(),
    };
    let mut fields = Vec::new();
    let mut columns = Vec::new();
    let mut row_count = None;
    for name in names {
        let t = metadata
            .info(&name)
            .ok_or_else(|| format!("unknown tensor {name:?}"))?;
        let (rows, dimension) = match *t.shape.as_slice() {
            [n] => (n as u64, 0),
            [n, d] if (1..=MAX_DIM as usize).contains(&d) => (n as u64, d as u32),
            _ => {
                return Err(format!(
                    "unsupported shape {:?} for {name:?}, select a vector or matrix with --tensor",
                    t.shape
                ))
            }
        };
        if row_count.replace(rows).is_some_and(|prev| prev != rows) {
            return Err("tensor row counts differ, select one with --tensor NAME".into());
        }
        let kind = match t.dtype {
            Dtype::I32 => Kind::I32,
            Dtype::I64 => Kind::I64,
            Dtype::F32 => Kind::F32,
            Dtype::F64 => Kind::F64,
            ty => return Err(format!("unsupported SafeTensors dtype {ty:?} for {name:?}")),
        };
        let field = Field {
            name,
            kind,
            dimension,
            nullable: false,
        };
        let width = field.width().ok_or("expected fixed-width scalar")?;
        if width * rows.min(DUCKDB_VECTOR_ROWS) > MAX_VECTOR_BYTES {
            return Err("tensor exceeds the DuckDB column window budget".into());
        }
        // The format stores offsets relative to the end of the JSON header.
        let start = base
            .checked_add(t.data_offsets.0 as u64)
            .ok_or("tensor offset overflow")?;
        let spans = if rows == 0 {
            vec![]
        } else {
            vec![Span(Some(start), width, rows, None)]
        };
        columns.push(spans);
        fields.push(field);
    }
    let rows = row_count.ok_or("SafeTensors file has no tensors")?;
    let plan = Plan {
        version: None,
        sources: vec![String::new()],
        fields,
        groups: vec![Group {
            file: 0,
            rows,
            columns,
        }],
    };
    plan.validate(&[size])?;
    Ok(plan)
}

pub fn generate(path: &Path, selected: Option<&str>) -> Result<SidecarOverlay, String> {
    let (plan, size, hash) = discover(path, selected)?;
    plan.overlay(vec![(size, format!("blake3:{hash}"))])
}

pub fn generate_substrait(path: &Path, selected: Option<&str>) -> Result<Vec<u8>, String> {
    let (plan, size, hash) = discover(path, selected)?;
    loom_substrait_scan::encode(&plan, size, hash)
}

fn discover(path: &Path, selected: Option<&str>) -> Result<(Plan, u64, blake3::Hash), String> {
    let mut file = File::open(path).map_err(|e| e.to_string())?;
    let size = file.metadata().map_err(|e| e.to_string())?.len();
    let mut prefix = [0; 8];
    file.read_exact(&mut prefix).map_err(|e| e.to_string())?;
    let n = u64::from_le_bytes(prefix);
    if n == 0 || n > MAX_HEADER || n > size.saturating_sub(8) {
        return Err("invalid SafeTensors header length".into());
    }
    let mut header = vec![0; n as usize];
    file.read_exact(&mut header).map_err(|e| e.to_string())?;
    let plan = layout(&header, size, selected)?;
    let mut hash = blake3::Hasher::new();
    hash.update(&prefix).update(&header);
    let read = io::copy(&mut file, &mut hash).map_err(|e| e.to_string())?;
    if read != size - n - 8 {
        return Err("SafeTensors file changed during generation".into());
    }
    Ok((plan, size, hash.finalize()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(header: &str, bytes: u64, name: Option<&str>) -> Result<Plan, String> {
        layout(header.as_bytes(), 8 + header.len() as u64 + bytes, name)
    }

    #[test]
    fn selection_keeps_data_relative_offsets() {
        let h = r#"{"W":{"dtype":"F32","shape":[2,3],"data_offsets":[8,32]},"b":{"dtype":"I64","shape":[1],"data_offsets":[0,8]},"__metadata__":{"format":"pt"}}  "#;
        let p = parse(h, 32, Some("W")).unwrap();
        assert_eq!(p.fields[0].name, "W");
        assert_eq!(p.fields[0].dimension, 3);
        let s = &p.groups[0].columns[0][0];
        assert_eq!((s.0, s.1, s.2), (Some(8 + h.len() as u64 + 8), 12, 2));
        assert!(parse(h, 32, None).is_err());
        assert!(parse(h, 32, Some("missing")).is_err());
        assert!(parse(h, 31, Some("b")).is_err());
        assert!(parse(h, 33, Some("W")).is_err());
    }

    #[test]
    fn rejects_duplicates_gaps_overlaps_and_invalid_shapes() {
        for header in [
            r#"{"a":{"dtype":"F32","shape":[1],"data_offsets":[0,4]},"a":{"dtype":"F32","shape":[1],"data_offsets":[0,4]}}"#,
            r#"{"a":{"dtype":"F32","shape":[1],"data_offsets":[1,5]}}"#,
            r#"{"a":{"dtype":"F32","shape":[1],"data_offsets":[0,4]},"b":{"dtype":"F32","shape":[1],"data_offsets":[0,4]}}"#,
            r#"{"a":{"dtype":"F32","shape":[1,1,1],"data_offsets":[0,4]}}"#,
            r#"{"a":{"dtype":"F16","shape":[2],"data_offsets":[0,4]}}"#,
            r#"{"a":{"dtype":"F64","shape":[1],"data_offsets":[0,4]}}"#,
            r#"{"a":{"dtype":"F32","shape":[18446744073709551615,2],"data_offsets":[0,4]}}"#,
            r#"{"a":{"dtype":"F32","shape":[1],"data_offsets":[0,4]}} {}"#,
        ] {
            assert!(parse(header, 4, None).is_err(), "{header}");
        }
    }

    #[test]
    fn empty_first_axis_and_column_window_limit() {
        let h = r#"{"a":{"dtype":"F32","shape":[0,32],"data_offsets":[0,0]}}"#;
        assert_eq!(parse(h, 0, None).unwrap().groups[0].rows, 0);
        let h = r#"{"a":{"dtype":"F64","shape":[2048,8192],"data_offsets":[0,134217728]}}"#;
        assert!(parse(h, 134217728, None)
            .unwrap_err()
            .contains("window budget"));
    }
}
