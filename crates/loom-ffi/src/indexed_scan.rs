//! Projection and window execution for verified indexed-copy plans. The
//! reader knows typed ranges and FSST symbols. Layout discovery is offline.
//! Every input is pinned and checked before any rows are visible.
use crate::ffi::LoomSidecarError::{self as Error, *};
use crate::scan::{check_snapshot, read_at, status};
use arrow::ffi::{FFI_ArrowArray, FFI_ArrowSchema};
use arrow_buffer::{Buffer, NullBuffer};
use arrow_data::ArrayData;
use arrow_schema::{DataType, Field, Schema};
use loom_ir_core::indexed::{Extra, Kind, Plan, Span, FSST_TABLE_SIZE, MAX_VECTOR_BYTES};
use loom_ir_core::sidecar::SidecarOverlay;
use std::{
    collections::HashMap,
    ffi::{c_char, c_void, CStr},
    fs::{self, File, Metadata},
    panic::{catch_unwind, AssertUnwindSafe},
    path::Path,
    sync::Arc,
};

type Result<T> = std::result::Result<T, Error>;

// The Lance FSST header stores the active symbol count in its low byte.
// There are count little-endian 8-byte symbols followed by count lengths.
// The page's input binding covers this table and all its compressed rows.
struct Symbols {
    table: Box<[u8; FSST_TABLE_SIZE as usize]>,
    count: usize,
}

impl Symbols {
    fn parse(table: Box<[u8; FSST_TABLE_SIZE as usize]>) -> Result<Self> {
        let count = table[0] as usize;
        if &table[4..8] != b"TSSF"
            || table[3] != 1
            || table[8 + 8 * count..8 + 9 * count]
                .iter()
                .any(|n| !(1..=8).contains(n))
        {
            return Err(VerificationFailed);
        }
        Ok(Self { table, count })
    }

    fn append(&self, codes: &[u8], out: &mut Vec<u8>) -> Result<()> {
        let mut it = codes.iter();
        while let Some(&code) = it.next() {
            let value = if code == 255 {
                std::slice::from_ref(it.next().ok_or(VerificationFailed)?)
            } else {
                let i = code as usize;
                if i >= self.count {
                    return Err(VerificationFailed);
                }
                let start = 8 + 8 * i;
                let size = self.table[8 + 8 * self.count + i] as usize;
                &self.table[start..start + size]
            };
            if out.len() + value.len() > MAX_VECTOR_BYTES as usize {
                return Err(VerificationFailed);
            }
            out.extend_from_slice(value);
        }
        Ok(())
    }
}

struct FsstRun {
    symbols: Arc<Symbols>,
    ends: Vec<u32>,
}

struct Run {
    file: usize,
    start: u64,
    end: u64,
    offset: Option<u64>,
    width: u64,
    tail: Vec<(u64, u64)>,
    fsst: Option<FsstRun>,
}

struct Column {
    runs: Vec<Run>,
    ty: DataType,
    width: Option<u64>,
}

pub struct LoomIndex {
    files: Vec<(File, Metadata)>,
    columns: Vec<Column>,
    rows: u64,
}

fn latest(root: &Path) -> Result<u64> {
    let mut latest = 0;
    for entry in fs::read_dir(root.join("_versions")).map_err(|_| IoError)? {
        let name = entry.map_err(|_| IoError)?.file_name();
        let Some(stem) = name.to_str().and_then(|s| s.strip_suffix(".manifest")) else {
            continue;
        };
        if !stem.bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }
        let n = stem.parse::<u64>().map_err(|_| VerificationFailed)?;
        latest = latest.max(if stem.len() == 20 { u64::MAX - n } else { n });
    }
    Ok(latest)
}

impl LoomIndex {
    fn open(path: &Path, version: u64, overlay: SidecarOverlay) -> Result<(Self, Schema)> {
        let (plan, rows) = Plan::verified(&overlay).map_err(|_| VerificationFailed)?;
        let bindings = overlay
            .bindings
            .into_iter()
            .map(|b| (b.host_data_range.1, b.content_hash));
        Self::open_verified(path, version, plan, rows, bindings)
    }

    fn open_verified(
        path: &Path,
        version: u64,
        plan: Plan,
        rows: u64,
        bindings: impl ExactSizeIterator<Item = (u64, String)>,
    ) -> Result<(Self, Schema)> {
        let root = path.canonicalize().map_err(|_| IoError)?;
        if bindings.len() != plan.sources.len()
            || plan.version.is_some() != root.is_dir()
            || (version != 0 && plan.version != Some(version))
        {
            return Err(VerificationFailed);
        }
        let mut files = vec![];
        for (name, (size, hash)) in plan.sources.iter().zip(bindings) {
            let input = if name.is_empty() {
                root.clone()
            } else {
                root.join(name)
            };
            // All relative paths are limited to the three dataset subdirectories.
            // Disallow links in either the subdirectory or the filename.
            if input.canonicalize().map_err(|_| IoError)? != input {
                return Err(VerificationFailed);
            }
            let mut file = File::open(input).map_err(|_| IoError)?;
            let stamp = file.metadata().map_err(|_| IoError)?;
            if !stamp.is_file() || stamp.len() != size {
                return Err(VerificationFailed);
            }
            let mut hasher = blake3::Hasher::new();
            std::io::copy(&mut file, &mut hasher).map_err(|_| IoError)?;
            if hash != format!("blake3:{}", hasher.finalize()) {
                return Err(VerificationFailed);
            }
            check_snapshot(&file, &stamp)?;
            files.push((file, stamp));
        }
        // A pinned sidecar survives appends. An unversioned sidecar must still
        // identify the current head at bind, including after a delete-only commit.
        if version == 0 && root.is_dir() && Some(latest(&root)?) != plan.version {
            return Err(VerificationFailed);
        }
        let mut columns = vec![];
        let mut fields = vec![];
        for field in plan.fields {
            let width = field.width();
            let mut ty = match field.kind {
                Kind::I32 => DataType::Int32,
                Kind::I64 => DataType::Int64,
                Kind::F32 => DataType::Float32,
                Kind::F64 => DataType::Float64,
                Kind::Utf8 => DataType::Utf8,
                Kind::Binary => DataType::Binary,
            };
            if field.dimension != 0 {
                ty = DataType::FixedSizeList(
                    Field::new("item", ty, false).into(),
                    field.dimension as i32,
                );
            }
            fields.push(Field::new(field.name, ty.clone(), field.nullable));
            columns.push(Column {
                runs: vec![],
                ty,
                width,
            });
        }
        let mut tables: HashMap<(usize, u64), Arc<Symbols>> = HashMap::new();
        let mut base = 0;
        for group in plan.groups {
            for (column, spans) in columns.iter_mut().zip(group.columns) {
                let mut start = base;
                for Span(offset, width, n, extra) in spans {
                    let mut tail = vec![];
                    let mut fsst = None;
                    match extra {
                        Some(Extra::Fsst { table, ends }) => {
                            let key = (group.file, table);
                            let symbols = match tables.get(&key) {
                                Some(s) => s.clone(),
                                None => {
                                    let mut bytes = Box::new([0; FSST_TABLE_SIZE as usize]);
                                    read_at(&files[group.file].0, bytes.as_mut(), table)?;
                                    let s = Arc::new(Symbols::parse(bytes)?);
                                    tables.insert(key, s.clone());
                                    s
                                }
                            };
                            fsst = Some(FsstRun { symbols, ends });
                        }
                        Some(Extra::Tail(pieces)) => tail = pieces,
                        None => {}
                    }
                    column.runs.push(Run {
                        file: group.file,
                        start,
                        end: start + n,
                        offset,
                        width,
                        tail,
                        fsst,
                    });
                    start += n;
                }
            }
            base += group.rows;
        }
        Ok((
            Self {
                files,
                columns,
                rows,
            },
            Schema::new(fields),
        ))
    }

    fn read(&self, id: usize, mut row: u64, n: u64) -> Result<ArrayData> {
        let column = self.columns.get(id).ok_or(VerificationFailed)?;
        let end = row
            .checked_add(n)
            .filter(|&v| v <= self.rows && n <= 65536)
            .ok_or(VerificationFailed)?;
        let first = column.runs.partition_point(|r| r.end <= row);
        let mut valid = Vec::with_capacity(n as usize);
        let mut offsets = vec![0i32];
        let mut values = Vec::<u8>::new();
        let mut last_file = None;
        for run in &column.runs[first..] {
            if row == end {
                break;
            }
            let take = end.min(run.end) - row;
            let width = column.width.unwrap_or(run.width);
            let old = values.len();
            if run.offset.is_some() && last_file != Some(run.file) {
                if let Some(idx) = last_file {
                    self.check(idx)?;
                }
                last_file = Some(run.file);
            }
            if let Some(fsst) = &run.fsst {
                let from = (row - run.start) as usize;
                let to = from + take as usize;
                let base = if from == 0 { 0 } else { fsst.ends[from - 1] };
                let mut codes = vec![0; (fsst.ends[to - 1] - base) as usize];
                read_at(
                    &self.files[run.file].0,
                    &mut codes,
                    run.offset.ok_or(VerificationFailed)? + u64::from(base),
                )?;
                let mut cursor = 0;
                for &stop in &fsst.ends[from..to] {
                    let next = (stop - base) as usize;
                    fsst.symbols.append(&codes[cursor..next], &mut values)?;
                    offsets.push(values.len() as i32);
                    valid.push(true);
                    cursor = next;
                }
                row += take;
                continue;
            }
            let len = old as u64 + width * take;
            if len > MAX_VECTOR_BYTES {
                return Err(VerificationFailed);
            }
            values.resize(len as usize, 0);
            if let Some(offset) = run.offset {
                let file = &self.files[run.file].0;
                let mut cursor = old + (run.width * take) as usize;
                read_at(
                    file,
                    &mut values[old..cursor],
                    offset + (row - run.start) * width,
                )?;
                for &(pos, size) in &run.tail {
                    let next = cursor + size as usize;
                    read_at(file, &mut values[cursor..next], pos)?;
                    cursor = next;
                }
            }
            valid.extend(std::iter::repeat_n(run.offset.is_some(), take as usize));
            if column.width.is_none() {
                offsets.extend((1..=take).map(|j| (old as u64 + width * j) as i32));
            }
            row += take;
        }
        if let Some(idx) = last_file {
            self.check(idx)?;
        }
        if row != end {
            return Err(VerificationFailed);
        }
        let len = n as usize;
        let mut builder = ArrayData::builder(column.ty.clone())
            .len(len)
            .nulls(Some(NullBuffer::from(valid)));
        #[cfg(target_endian = "big")]
        if let Some(width) = column.width {
            let size = match &column.ty {
                DataType::FixedSizeList(_, d) => width / (*d as u64),
                _ => width,
            };
            for v in values.chunks_exact_mut(size as usize) {
                v.reverse();
            }
        }
        match &column.ty {
            DataType::FixedSizeList(item, d) => {
                let child = ArrayData::builder(item.data_type().clone())
                    .len(len * (*d as usize))
                    .add_buffer(Buffer::from(values))
                    .build()
                    .map_err(|_| DecodeFailed)?;
                builder = builder.add_child_data(child);
            }
            DataType::Binary | DataType::Utf8 => {
                builder = builder
                    .add_buffer(Buffer::from_vec(offsets))
                    .add_buffer(Buffer::from(values));
            }
            _ => builder = builder.add_buffer(Buffer::from(values)),
        }
        let array = builder.build().map_err(|_| DecodeFailed)?;
        array.validate_full().map_err(|_| DecodeFailed)?;
        Ok(array)
    }

    fn check(&self, id: usize) -> Result<()> {
        let (file, stamp) = &self.files[id];
        check_snapshot(file, stamp)
    }
}

/// Open a fixed-width Substrait extension table on a host-supplied local file.
/// # Safety
/// Provide a valid C string, readable bytes and disjoint writable outputs.
/// Release the Arrow schema and the returned LoomIndex independently.
#[no_mangle]
pub unsafe extern "C" fn loom_substrait_open(
    path: *const c_char,
    bytes: *const u8,
    len: usize,
    out: *mut *mut LoomIndex,
    rows: *mut u64,
    schema: *mut c_void,
) -> i32 {
    status(|| {
        if path.is_null() || bytes.is_null() || out.is_null() || rows.is_null() || schema.is_null()
        {
            return Err(NullPointer);
        }
        out.write(std::ptr::null_mut());
        let path = Path::new(CStr::from_ptr(path).to_str().map_err(|_| IoError)?);
        let projection = loom_substrait_scan::decode(std::slice::from_raw_parts(bytes, len))
            .map_err(|_| DecodeFailed)?;
        let binding = (projection.file_size, format!("blake3:{}", projection.hash));
        let (index, fields) = LoomIndex::open_verified(
            path,
            0,
            projection.ranges,
            projection.rows,
            std::iter::once(binding),
        )?;
        let arrow = FFI_ArrowSchema::try_from(&fields).map_err(|_| DecodeFailed)?;
        schema.cast::<FFI_ArrowSchema>().write(arrow);
        rows.write(index.rows);
        out.write(Box::into_raw(Box::new(index)));
        Ok(())
    })
}

/// Dispatch a bound Substrait read to the verified physical scan path.
/// This only classifies the envelope. Callers must still open and verify it.
/// # Safety
/// A non-null pointer must be readable for len bytes.
#[no_mangle]
pub unsafe extern "C" fn loom_substrait_is_bound(bytes: *const u8, len: usize) -> bool {
    !bytes.is_null()
        && std::panic::catch_unwind(|| {
            loom_ir_core::substrait::is_bound(std::slice::from_raw_parts(bytes, len))
        })
        .unwrap_or(false)
}

/// Open an indexed plan for a local host. Version zero selects the head.
/// A successful null plan delegates a non-indexed single file to L2Core.
/// # Safety
/// Provide a valid C string, readable bytes and disjoint writable outputs.
/// Release a returned Arrow schema and index independently.
#[no_mangle]
pub unsafe extern "C" fn loom_index_open(
    path: *const c_char,
    version: u64,
    bytes: *const u8,
    len: usize,
    out: *mut *mut LoomIndex,
    rows: *mut u64,
    schema: *mut c_void,
) -> i32 {
    status(|| {
        if path.is_null() || bytes.is_null() || out.is_null() || rows.is_null() || schema.is_null()
        {
            return Err(NullPointer);
        }
        out.write(std::ptr::null_mut());
        let bytes = std::slice::from_raw_parts(bytes, len);
        let path = Path::new(CStr::from_ptr(path).to_str().map_err(|_| IoError)?);
        let overlay = SidecarOverlay::decode(bytes).map_err(|_| DecodeFailed)?;
        if !loom_ir_core::substrait::is_indexed(&overlay.ir_bytes) {
            return if version != 0 || path.is_dir() {
                Err(VerificationFailed)
            } else {
                Ok(())
            };
        }
        let (index, fields) = LoomIndex::open(path, version, overlay)?;
        let arrow = FFI_ArrowSchema::try_from(&fields).map_err(|_| DecodeFailed)?;
        schema.cast::<FFI_ArrowSchema>().write(arrow);
        rows.write(index.rows);
        out.write(Box::into_raw(Box::new(index)));
        Ok(())
    })
}

/// Read one projected range as a caller-owned Arrow C Data Interface array.
/// # Safety
/// The index must stay live and the caller must release the returned array.
#[no_mangle]
pub unsafe extern "C" fn loom_index_read(
    index: *const LoomIndex,
    column: usize,
    row: u64,
    count: u64,
    out: *mut c_void,
) -> i32 {
    status(|| {
        if index.is_null() || out.is_null() {
            return Err(NullPointer);
        }
        let array = (*index).read(column, row, count)?;
        out.cast::<FFI_ArrowArray>()
            .write(FFI_ArrowArray::new(&array));
        Ok(())
    })
}

/// # Safety
/// Pass null or a unique live index after all reads complete.
#[no_mangle]
pub unsafe extern "C" fn loom_index_close(index: *mut LoomIndex) {
    if !index.is_null() {
        let _ = catch_unwind(AssertUnwindSafe(|| drop(Box::from_raw(index))));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn table() -> Box<[u8; FSST_TABLE_SIZE as usize]> {
        let mut bytes = Box::new([0; FSST_TABLE_SIZE as usize]);
        bytes[0] = 1;
        bytes[3] = 1;
        bytes[4..8].copy_from_slice(b"TSSF");
        bytes[8..10].copy_from_slice(b"ab");
        bytes[16] = 2;
        bytes
    }

    #[test]
    fn fsst_preserves_binary_literals_and_checks_each_row() {
        let symbols = Symbols::parse(table()).unwrap();
        let mut value = vec![];
        symbols.append(&[0, 255, 255, 255, 0], &mut value).unwrap();
        symbols.append(&[], &mut value).unwrap();
        assert_eq!(value, b"ab\xff\0");
        assert!(symbols.append(&[1], &mut value).is_err());
        assert!(symbols.append(&[255], &mut value).is_err());
    }

    #[test]
    fn fsst_rejects_inactive_or_malformed_tables() {
        for (index, value) in [(3, 0), (4, 1), (16, 0), (16, 9)] {
            let mut bytes = table();
            bytes[index] = value;
            assert!(Symbols::parse(bytes).is_err());
        }
    }

    #[test]
    fn rust_and_lean_fsst_windows() {
        use arrow_array::BinaryArray;
        use loom_ir_core::indexed::{Field as PlanField, Group};
        use loom_ir_core::sidecar::compute_chunk_hash;
        use std::{
            io::Write,
            process::{Command, Stdio},
        };

        // Run the real plan validator, binding and Arrow projection. The
        // Lean process below receives exactly these table positions, row
        // endpoints, codes and observed results, all numeric test data.
        let mut checks = String::new();
        for (codes, ends, rows, table_at, expected) in [
            (
                vec![0, 255, 255, 255, 0],
                vec![0, 1, 5],
                3,
                0,
                Some(vec![vec![], b"ab".to_vec(), vec![255, 0]]),
            ),
            (vec![], vec![0, 0], 2, 0, Some(vec![vec![], vec![]])),
            (vec![1], vec![1], 1, 0, None),         // no such symbol
            (vec![255], vec![1], 1, 0, None),       // incomplete escape
            (vec![255, 0], vec![1, 2], 2, 0, None), // cannot cross a row
            (vec![0, 0], vec![2, 1, 2], 3, 0, None),
            (vec![0], vec![0], 1, 0, None), // unclaimed code byte
            (vec![0], vec![1], 2, 0, None), // wrong row count
            (vec![0], vec![1], 1, 2, None), // truncated table
            (vec![0], vec![1], 1, u64::MAX, None), // overflowing table
        ] {
            let mut bytes = table().to_vec();
            bytes.extend_from_slice(&codes);
            let size = bytes.len() as u64;
            let host = tempfile::NamedTempFile::new().unwrap();
            fs::write(host.path(), &bytes).unwrap();
            let width = codes.len() as u64;
            let plan = Plan {
                version: None,
                sources: vec![String::new()],
                fields: vec![PlanField {
                    name: "s".into(),
                    kind: Kind::Binary,
                    nullable: false,
                    dimension: 0,
                }],
                groups: vec![Group {
                    file: 0,
                    rows,
                    columns: vec![vec![Span(
                        Some(FSST_TABLE_SIZE),
                        width,
                        rows,
                        Some(Extra::Fsst {
                            table: table_at,
                            ends: ends.clone(),
                        }),
                    )]],
                }],
            };
            let accepted = plan.validate(&[size]).is_ok();
            let observed = if accepted {
                let overlay = plan
                    .overlay(vec![(size, compute_chunk_hash(&bytes))])
                    .unwrap();
                let bytes = overlay.encode().unwrap();
                let bound = SidecarOverlay::decode(&bytes).unwrap();
                let (index, _) = LoomIndex::open(host.path(), 0, bound).unwrap();
                index.read(0, 0, rows).ok().map(|array| {
                    let binary = BinaryArray::from(array);
                    (0..rows as usize)
                        .map(|i| {
                            let single = BinaryArray::from(index.read(0, i as u64, 1).unwrap());
                            assert_eq!(single.value(0), binary.value(i));
                            binary.value(i).to_vec()
                        })
                        .collect::<Vec<_>>()
                })
            } else {
                None
            };
            assert_eq!(observed, expected, "codes={codes:?} ends={ends:?}");
            let run = format!("({{data := ⟨{FSST_TABLE_SIZE}, {width}⟩, table := {table_at}, rows := {rows}, ends := {ends:?}}} : Indexed.Run)");
            let result = observed.map_or("none".to_owned(), |v| format!("some {v:?}"));
            checks.push_str(&format!("\n#guard Indexed.Run.valid {run} {size} == {accepted}\n#guard Indexed.decodeRun {run} {size} [[97,98]] {codes:?} 0 == {result}\n"));
        }
        let symbols = Symbols::parse(table()).unwrap();
        let mut full = vec![0; MAX_VECTOR_BYTES as usize - 1];
        assert!(symbols.append(&[0], &mut full).is_err());
        assert_eq!(full.len(), MAX_VECTOR_BYTES as usize - 1);
        if std::env::var("LOOM_PARITY").as_deref() == Ok("lean") {
            let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
            let model = fs::read_to_string(root.join("contrib/kloom/formal/Indexed.lean")).unwrap();
            let mut child = Command::new("lean")
                .args(["-DwarningAsError=true", "--stdin"])
                .current_dir(root)
                .stdin(Stdio::piped())
                .spawn()
                .unwrap();
            write!(child.stdin.take().unwrap(),"{model}\n#guard Indexed.maxBytes == {MAX_VECTOR_BYTES}\n#guard Indexed.tableBytes == {FSST_TABLE_SIZE}\n{checks}").unwrap();
            assert!(
                child.wait().unwrap().success(),
                "Lean indexed model disagrees with Rust"
            );
        }
    }
}
