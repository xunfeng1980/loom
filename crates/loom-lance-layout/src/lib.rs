//! Offline layout reader for standalone Lance data files. Only flat, all-valid
//! fixed-width buffers are lowered. No Lance SDK or protobuf reaches loom_scan.
use loom_ir_core::{
    indexed::{Field as IndexedField, Group, Kind, Plan, Span},
    sidecar::{compute_chunk_hash, SidecarOverlay},
};
use prost::Message;

/// Embedded in the offline CLI. No Python code is loaded by the extension.
pub const INDEX_PRODUCER: &str = include_str!("indexed.py");

// Subset of lance-file's file.proto, file2.proto and encodings_v2_1.proto.
// Encoding descriptors are matched in full so an unknown encoding cannot be
// silently treated as flat when prost skips an unfamiliar field.
#[derive(Message)]
struct Descriptor {
    #[prost(message, optional, tag = "1")]
    schema: Option<Schema>,
    #[prost(uint64, tag = "2")]
    length: u64,
}
#[derive(Message)]
struct Schema {
    #[prost(message, repeated, tag = "1")]
    fields: Vec<Field>,
}
#[derive(Message)]
struct Field {
    #[prost(string, tag = "2")]
    name: String,
    #[prost(int32, tag = "4")]
    parent: i32,
    #[prost(string, tag = "5")]
    logical_type: String,
    #[prost(int32, tag = "7")]
    encoding: i32,
}
#[derive(Message)]
struct Metadata {
    #[prost(message, optional, tag = "1")]
    encoding: Option<Encoding>,
    #[prost(message, repeated, tag = "2")]
    pages: Vec<Page>,
    #[prost(uint64, repeated, tag = "3")]
    offsets: Vec<u64>,
    #[prost(uint64, repeated, tag = "4")]
    sizes: Vec<u64>,
}
#[derive(Message)]
struct Page {
    #[prost(uint64, repeated, tag = "1")]
    offsets: Vec<u64>,
    #[prost(uint64, repeated, tag = "2")]
    sizes: Vec<u64>,
    #[prost(uint64, tag = "3")]
    length: u64,
    #[prost(message, optional, tag = "4")]
    encoding: Option<Encoding>,
    #[prost(uint64, tag = "5")]
    priority: u64,
}
#[derive(Message)]
struct Encoding {
    #[prost(message, optional, tag = "2")]
    direct: Option<Direct>,
}
#[derive(Message)]
struct Direct {
    // DirectEncoding.encoding contains a serialized google.protobuf.Any.
    #[prost(message, optional, tag = "1")]
    descriptor: Option<Any>,
}
#[derive(Message)]
struct Any {
    #[prost(string, tag = "1")]
    type_url: String,
    #[prost(bytes, tag = "2")]
    value: Vec<u8>,
}

fn encoding(enc: Option<Encoding>, url: &str) -> Result<Vec<u8>, String> {
    enc.and_then(|e| e.direct)
        .and_then(|d| d.descriptor)
        .filter(|a| a.type_url == url)
        .map(|a| a.value)
        .ok_or_else(|| format!("expected direct {url}"))
}

#[derive(Message)]
struct Layout {
    #[prost(message, optional, tag = "1")]
    mini: Option<Mini>,
}
#[derive(Message)]
struct Mini {
    #[prost(bytes, tag = "3")]
    value_compression: Vec<u8>,
    #[prost(int32, repeated, tag = "6")]
    layers: Vec<i32>,
    #[prost(uint64, tag = "7")]
    buffers: u64,
    #[prost(uint64, tag = "9")]
    items: u64,
    #[prost(bool, tag = "10")]
    large: bool,
}

fn region(data: &[u8], start: u64, len: u64) -> Result<&[u8], String> {
    let end = start
        .checked_add(len)
        .filter(|&n| n <= data.len() as u64)
        .ok_or("invalid Lance range")?;
    Ok(&data[start as usize..end as usize])
}

fn word(b: &[u8]) -> u64 {
    u64::from_le_bytes(b[..8].try_into().unwrap())
}
fn entry(b: &[u8]) -> (u64, u64) {
    (word(b), word(&b[8..]))
}

struct Column {
    field: IndexedField,
    spans: Vec<Span>,
}

impl Column {
    fn push(&mut self, offset: u64, rows: u64) -> Result<(), String> {
        let width = self.field.width().ok_or("unsupported fixed-width type")?;
        if let Some(Span(Some(previous), span_width, count, None)) = self.spans.last_mut() {
            let end = width
                .checked_mul(*count)
                .and_then(|len| previous.checked_add(len));
            if *span_width == width && end == Some(offset) {
                *count = count.checked_add(rows).ok_or("span row overflow")?;
                return Ok(());
            }
        }
        self.spans.push(Span(Some(offset), width, rows, None));
        Ok(())
    }
}

fn append_page(data: &[u8], col: &mut Column, p: Page, version: (u16, u16)) -> Result<(), String> {
    let width = col.field.width().ok_or("unsupported fixed-width type")?;
    let bits = (width * 8) as u8;
    let n = p.length;
    if n == 0 || n > data.len() as u64 / width {
        return Err("bad Lance page length".into());
    }
    if version == (0, 3) {
        // Lance 2.0 ArrayEncoding.Nullable.NoNulls.Flat, page buffer zero.
        let flat = [0x12, 10, 0x0a, 8, 0x0a, 6, 0x0a, 4, 8, bits, 0x12, 0];
        if encoding(p.encoding, "/lance.encodings.ArrayEncoding")? != flat
            || p.offsets.len() != 1
            || p.sizes != [n * width]
        {
            return Err("expected Lance 2.0 flat page".into());
        }
        region(data, p.offsets[0], p.sizes[0])?;
        col.push(p.offsets[0], n)?;
        return Ok(());
    }
    let large = version == (2, 2);
    let expected = Layout {
        mini: Some(Mini {
            value_compression: vec![0x0a, 2, 8, bits], // CompressiveEncoding.Flat
            layers: vec![1],                           // RepDefAllValidItem
            buffers: 1,
            items: n,
            large,
        }),
    };
    if encoding(p.encoding, "/lance.encodings21.PageLayout")? != expected.encode_to_vec()
        || p.offsets.len() != 2
        || p.sizes.len() != 2
    {
        return Err("expected all-valid flat Lance mini-blocks".into());
    }
    let meta = region(data, p.offsets[0], p.sizes[0])?;
    let payload = region(data, p.offsets[1], p.sizes[1])?;
    let stride = if large { 4 } else { 2 };
    if meta.is_empty() || meta.len() % stride != 0 {
        return Err("invalid Lance mini-block table".into());
    }
    let mut left = n;
    let mut cursor = 0;
    // High bits count 8-byte units minus one. Low bits give log2(rows),
    // with a zero sentinel for a partial final block. A full last block
    // may still carry its ordinary log2(row count).
    for (i, chunk) in meta.chunks_exact(stride).enumerate() {
        let mut bytes = [0; 8];
        bytes[..stride].copy_from_slice(chunk);
        let desc = word(&bytes);
        let size = ((desc >> 4) + 1) * 8;
        let log = desc & 15;
        let last = (i + 1) * stride == meta.len();
        if !last && log == 0 {
            return Err("invalid Lance mini-block sentinel".into());
        }
        let count = if log == 0 { left } else { 1 << log };
        let block = region(payload, cursor, size)?;
        bytes.fill(0);
        bytes[..stride].copy_from_slice(&block[2..2 + stride]);
        if block[..2] != [0, 0]
            || count == 0
            || count > left
            || word(&bytes) != count * width
            || (8 + count * width).next_multiple_of(8) != size
        {
            return Err("inconsistent Lance mini-block size".into());
        }
        col.push(p.offsets[1] + cursor + 8, count)?;
        cursor += size;
        left -= count;
    }
    if left != 0 || cursor != payload.len() as u64 {
        return Err("incomplete Lance page".into());
    }
    Ok(())
}

/// Read data-file metadata only. Dataset manifests, dictionaries, nested
/// fields, validity streams and unrecognized versions are outside this subset.
pub fn generate(file: &[u8]) -> Result<SidecarOverlay, String> {
    let (body, f) = file.split_at(file.len().checked_sub(40).ok_or("short Lance trailer")?);
    let version = (
        u16::from_le_bytes([f[32], f[33]]),
        u16::from_le_bytes([f[34], f[35]]),
    );
    if &f[36..] != b"LANC" || !matches!(version, (0, 3) | (2, 1) | (2, 2)) {
        return Err(format!("unsupported Lance trailer {version:?}"));
    }
    let (start, table, globals) = (word(f), word(&f[8..]), word(&f[16..]));
    let global_count = u32::from_le_bytes(f[24..28].try_into().unwrap());
    let count = u64::from(u32::from_le_bytes(f[28..32].try_into().unwrap()));
    if global_count != 1
        || count == 0
        || count > u16::MAX as u64
        || start > table
        || table.checked_add(16 * count) != Some(globals)
        || globals.checked_add(16) != Some(body.len() as u64)
    {
        return Err("invalid Lance metadata tables".into());
    }
    let (schema, len) = entry(&body[globals as usize..]);
    let descriptor = Descriptor::decode(region(&body[..start as usize], schema, len)?)
        .map_err(|e| e.to_string())?;
    let fields = descriptor.schema.ok_or("missing Lance schema")?.fields;
    if fields.len() as u64 != count {
        return Err("expected one Lance column per field".into());
    }
    let mut columns = Vec::new();
    let mut buffers = Vec::new();
    let mut cursor = start;
    for (field, pair) in fields
        .into_iter()
        .zip(body[table as usize..globals as usize].chunks_exact(16))
    {
        let (pos, size) = entry(pair);
        if pos != cursor || field.parent != -1 || field.encoding != 1 {
            return Err("expected flat Lance fields".into());
        }
        let raw = region(&body[..table as usize], pos, size)?;
        let meta = Metadata::decode(raw).map_err(|e| e.to_string())?;
        cursor += size;
        if meta.encode_to_vec() != raw
            || !meta.offsets.is_empty()
            || !meta.sizes.is_empty()
            || encoding(meta.encoding, "/lance.encodings.ColumnEncoding")? != [0x0a, 0]
        {
            return Err("unsupported Lance column encoding".into());
        }
        let kind = match field.logical_type.as_str() {
            "int32" => Kind::I32,
            "int64" => Kind::I64,
            "float" => Kind::F32,
            "double" => Kind::F64,
            _ => return Err("unsupported Lance field type".into()),
        };
        let mut col = Column {
            field: IndexedField {
                name: field.name,
                kind,
                dimension: 0,
                nullable: false,
            },
            spans: Vec::new(),
        };
        let mut rows = 0u64;
        for page in meta.pages {
            // Lance 2.0 omits priority and uses serialized page order.
            if page.priority != rows && !(version == (0, 3) && page.priority == 0) {
                return Err("unexpected Lance page order".into());
            }
            rows = rows.checked_add(page.length).ok_or("page row overflow")?;
            buffers.extend(page.offsets.iter().copied().zip(page.sizes.iter().copied()));
            append_page(&body[..schema as usize], &mut col, page, version)?;
        }
        columns.push(col);
    }
    if cursor != table {
        return Err("inconsistent Lance metadata size".into());
    }
    // Include mini-block headers and metadata as well as the value regions.
    buffers.sort_unstable();
    if buffers
        .windows(2)
        .any(|pair| pair[0].0 + pair[0].1 > pair[1].0)
    {
        return Err("overlapping Lance page buffers".into());
    }
    if descriptor.length == 0 {
        return Err("empty Lance file".into());
    }
    Plan {
        version: None,
        sources: vec![String::new()],
        fields: columns.iter().map(|c| c.field.clone()).collect(),
        groups: vec![Group {
            file: 0,
            rows: descriptor.length,
            columns: columns.into_iter().map(|c| c.spans).collect(),
        }],
    }
    .overlay(vec![(file.len() as u64, compute_chunk_hash(file))])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn old_writer_and_corrupted_layouts() {
        let directory = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../assets/versions/rust-lance-6.lance/data");
        let path = std::fs::read_dir(directory)
            .unwrap()
            .map(|e| e.unwrap().path())
            .find(|p| p.extension().is_some_and(|e| e == "lance"))
            .unwrap();
        let file = std::fs::read(path).unwrap();
        let overlay = generate(&file).unwrap();
        let (p, rows) = Plan::verified(&overlay).unwrap();
        assert_eq!(p.fields.len(), 4);
        assert_eq!(rows, 3);
        assert_eq!(p.version, None);
        assert_eq!(p.sources, [""]);
        assert_eq!(overlay.bindings.len(), 1);
        assert_eq!(overlay.bindings[0].host_data_range, (0, file.len() as u64));
        assert!(matches!(
            p.groups[0].columns[0].as_slice(),
            [Span(Some(72), 4, 3, None)]
        ));
        for end in [0, 39, 40, file.len() - 1] {
            assert!(generate(&file[..end]).is_err());
        }
        // Block descriptor, payload size, column metadata offset and version.
        for pos in [0, 66, file.len() - 40, file.len() - 6] {
            let mut changed = file.clone();
            changed[pos] ^= 0x40;
            assert!(
                generate(&changed).is_err(),
                "accepted changed byte at {pos}"
            );
        }
    }
}
