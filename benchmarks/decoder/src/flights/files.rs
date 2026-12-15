//! Offline encoding of the five projected flight fields. The manifest is
//! constructed from the source rows and lives only for this benchmark run.
use anyhow::{ensure, Result};
use fsst::Compressor;
use loom_ffi::interp::physical::Encoding;
use std::{
    fs::{self, File},
    io::{Read, Seek, SeekFrom, Write},
    time::SystemTime,
};

pub const CODECS: [(Encoding, &str); 3] = [
    (Encoding::RunEnds, "rle"),
    (Encoding::PackedStatus, "rle_linestatus_paged"),
    (Encoding::Fsst3, "taxpayer_fsst"),
];

pub struct Batch {
    pub file: String,
    pub rows: usize,
    offset: u64,
    lengths: [usize; 3],
    digest: blake3::Hash,
    pub strings: Vec<StringLayout>,
    pub output: [usize; 3],
}

pub struct StringLayout {
    pub valid: usize,
    pub offsets: usize,
    pub payload: usize,
    pub len: usize,
}

// A freshness check for the local fixture. Only the encoder's digest can
// authorize new bytes. Cache hits operate on the original immutable bytes.
#[derive(PartialEq, Eq)]
pub struct FileVersion {
    len: u64,
    modified: SystemTime,
    #[cfg(unix)]
    identity: (u64, u64, i64, i64),
}

impl Batch {
    pub fn version(&self) -> Result<FileVersion> {
        #[cfg(unix)]
        use std::os::unix::fs::MetadataExt;
        let m = fs::metadata(&self.file)?;
        Ok(FileVersion {
            len: m.len(),
            modified: m.modified()?,
            #[cfg(unix)]
            identity: (m.dev(), m.ino(), m.ctime(), m.ctime_nsec()),
        })
    }

    pub fn read(&self) -> Result<Vec<u8>> {
        let mut f = File::open(&self.file)?;
        f.seek(SeekFrom::Start(self.offset))?;
        let mut raw = vec![0; self.lengths.iter().sum()];
        f.read_exact(&mut raw)?;
        // All paths receive the exact trusted bytes from the encoder. This
        // check also protects the handwritten reference from replaced files.
        ensure!(blake3::hash(&raw) == self.digest, "batch digest mismatch");
        Ok(raw)
    }

    pub fn columns<'a>(&self, raw: &'a [u8]) -> [&'a [u8]; 3] {
        let (a, rest) = raw.split_at(self.lengths[0]);
        let (b, c) = rest.split_at(self.lengths[1]);
        [a, b, c]
    }
}

struct Flight<'a> {
    day: i32,
    late: bool,
    strings: [&'a [u8]; 3],
}

fn encode(rows: &[Flight], file: &mut File, path: &str) -> Result<Batch> {
    let n = rows.len();
    ensure!(n > 0 && n.is_multiple_of(8), "need complete bit groups");
    let mut rle = Vec::new();
    let mut values = Vec::new();
    for (i, r) in rows.iter().enumerate() {
        if i + 1 == n || rows[i + 1].day != r.day {
            rle.extend(((i + 1) as u32).to_le_bytes());
            values.extend(r.day.to_le_bytes());
        }
    }
    rle.extend(values);
    let mut bits = Vec::new();
    let mut tag = (n / 8) * 2 + 1;
    while tag >= 128 {
        bits.push(tag as u8 | 128);
        tag >>= 7;
    }
    bits.push(tag as u8);
    for group in rows.chunks_exact(8) {
        bits.push(
            group
                .iter()
                .enumerate()
                .fold(0, |b, (i, r)| b | ((r.late as u8) << i)),
        );
    }

    let mut data = vec![0; 16];
    data[..4].copy_from_slice(&(n as u32).to_le_bytes());
    let mut strings = Vec::new();
    let mut out = 0;
    for col in 0..3 {
        let sample = rows.iter().take(4096).map(|r| r.strings[col]).collect();
        let codec = Compressor::train(&sample);
        data.resize(data.len().next_multiple_of(8), 0);
        let at = data.len() as u32;
        data[4 + col * 4..8 + col * 4].copy_from_slice(&at.to_le_bytes());
        data.push(codec.symbol_table().len().try_into()?);
        data.extend(codec.symbol_lengths());
        data.resize(data.len().next_multiple_of(8), 0);
        for s in codec.symbol_table() {
            data.extend(s.to_u64().to_le_bytes());
        }
        let mut codes = Vec::new();
        data.extend([0; 4]);
        let mut len = 0;
        for r in rows {
            let s = r.strings[col];
            ensure!(
                !s.is_empty() && s.is_ascii(),
                "unexpected airport or carrier code"
            );
            codes.extend(codec.compress(s));
            data.extend((codes.len() as u32).to_le_bytes());
            len += s.len();
        }
        let offsets = out + n / 8;
        let payload = offsets + (n + 1) * 4;
        strings.push(StringLayout {
            valid: out,
            offsets,
            payload,
            len,
        });
        out = payload + 8 * codes.len();
        data.extend(codes);
    }
    let offset = file.stream_position()?;
    let lengths = [rle.len(), bits.len(), data.len()];
    let raw = [rle, bits, data].concat();
    file.write_all(&raw)?;
    Ok(Batch {
        file: path.into(),
        rows: n,
        offset,
        lengths,
        digest: blake3::hash(&raw),
        strings,
        output: [4 * n, n, out],
    })
}

pub fn prepare() -> Result<Vec<Batch>> {
    let raw = fs::read_to_string("projected.tsv")?;
    let mut rows = Vec::new();
    for line in raw.lines() {
        let fields: Vec<_> = line.split('\t').collect();
        ensure!(
            fields.len() == 5 && matches!(fields[1], "true" | "false"),
            "bad projection"
        );
        rows.push(Flight {
            day: fields[0].parse()?,
            late: fields[1] == "true",
            strings: [
                fields[2].as_bytes(),
                fields[3].as_bytes(),
                fields[4].as_bytes(),
            ],
        });
    }
    ensure!(rows.len() == 336776, "unexpected source row count");
    let mut batches = Vec::new();
    let (left, right) = rows.split_at(168384);
    for (i, part) in [left, right].into_iter().enumerate() {
        let path = format!("flights-{i}.bin");
        let mut file = File::create(&path)?;
        for chunk in part.chunks(65536) {
            batches.push(encode(chunk, &mut file, &path)?);
        }
    }
    Ok(batches)
}

#[test]
fn duckdb_keeps_long_values_after_input_and_vector_reuse() -> Result<()> {
    use crate::{
        db::Database,
        scan::{Backend, Scan},
    };
    use std::{cell::RefCell, rc::Rc};
    let db = Database::open()?;
    let mut file = tempfile::NamedTempFile::new()?;
    let path = file.path().to_str().unwrap().to_owned();
    let mut batches = Vec::new();
    for day in [12, 13] {
        let rows: Vec<_> = (0..2056)
            .map(|i| Flight {
                day,
                late: i % 3 == 0,
                strings: [
                    b"123456789012",
                    if i % 2 == 0 { b"1234567890123" } else { b"ORD" },
                    b"long city name spanning multiple symbols",
                ],
            })
            .collect();
        batches.push(encode(&rows, file.as_file_mut(), &path)?);
    }
    let batches = Rc::new(batches);
    let scan = Rc::new(RefCell::new(Scan::new(
        Backend::DuckDbCached,
        batches.clone(),
        Default::default(),
    )));
    db.query("SELECT count(*) FROM flight_scan()", Some(&scan))?;
    let cold = scan.borrow().times.result(0);
    assert_eq!(cold["batch_cache_misses"], 2);
    assert_eq!(cold["input_checks"], 6);
    scan.borrow_mut().reset();
    db.query(
        "CREATE TEMP TABLE persisted AS FROM flight_scan()",
        Some(&scan),
    )?;
    let warm = scan.borrow().times.result(0);
    assert_eq!(warm["batch_cache_hits"], 2);
    assert_eq!(warm["input_checks"], 0);
    assert_eq!(warm["file_read_hash_ns"], 0);
    assert_eq!(scan.borrow().times.heap_strings, 6168);
    assert_eq!(scan.borrow().times.direct_chunks, 4);
    let control = Rc::new(RefCell::new(Scan::new(
        Backend::DuckDb,
        batches,
        Default::default(),
    )));
    assert_eq!(
        db.query("FROM persisted ORDER BY rowid", None)?,
        db.query("FROM flight_scan()", Some(&control))?
    );
    drop(control);
    drop(scan);
    drop(file);
    let result = db.query(
        "SELECT day_no, count(*), count(*) FILTER (WHERE late),
        count(*) FILTER (WHERE carrier='123456789012' AND origin='1234567890123'
            AND dest='long city name spanning multiple symbols'),
        count(*) FILTER (WHERE origin='ORD')
        FROM persisted GROUP BY day_no ORDER BY day_no",
        None,
    )?;
    assert_eq!(
        result,
        [
            ["12", "2056", "686", "1028", "1028"],
            ["13", "2056", "686", "1028", "1028"]
        ]
    );
    Ok(())
}

#[cfg(test)]
fn test_batch(path: &std::path::Path) -> Result<Batch> {
    let rows: Vec<_> = (0..128)
        .map(|i| Flight {
            day: 12,
            late: i % 2 == 0,
            strings: [b"AA", b"JFK", b"ORD"],
        })
        .collect();
    encode(&rows, &mut File::create(path)?, path.to_str().unwrap())
}

#[test]
fn replacement_invalidates_only_the_changed_file() -> Result<()> {
    use crate::scan::{Backend, Scan};
    use std::rc::Rc;
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("second.bin");
    let batches = vec![
        test_batch(&dir.path().join("first.bin"))?,
        test_batch(&path)?,
    ];
    let mut scan = Scan::new(Backend::DuckDbCached, Rc::new(batches), Default::default());
    let run = |scan: &mut Scan| -> Result<()> {
        scan.reset();
        while let Some((batch, _, _)) = scan.current()? {
            scan.pos = batch.rows;
        }
        Ok(())
    };
    run(&mut scan)?;
    let good = fs::read(&path)?;
    let mut bad = good.clone();
    bad[0] ^= 1;
    let replacement = dir.path().join("replacement.bin");
    fs::write(&replacement, bad)?;
    // Matching size and mtime must not disguise a different inode.
    #[cfg(unix)]
    File::open(&replacement)?.set_modified(path.metadata()?.modified()?)?;
    fs::rename(&replacement, &path)?;
    let err = run(&mut scan).unwrap_err();
    assert_eq!(err.to_string(), "batch digest mismatch");
    assert_eq!(scan.times.result(0)["batch_cache_hits"], 1);

    fs::write(&path, good)?;
    run(&mut scan)?;
    let repaired = scan.times.result(0);
    assert_eq!(repaired["batch_cache_hits"], 1);
    assert_eq!(repaired["input_checks"], 3);
    assert_eq!(repaired["compilations"], 0);
    run(&mut scan)?;
    assert_eq!(scan.times.result(0)["batch_cache_hits"], 2);
    fs::remove_file(&path)?;
    assert!(run(&mut scan).is_err());
    Ok(())
}

#[test]
fn partial_binding_never_enters_the_cache() -> Result<()> {
    use crate::scan::{Backend, Scan};
    use std::rc::Rc;
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("malformed.bin");
    let mut batch = test_batch(&path)?;
    let mut bytes = batch.read()?;
    // Digest passes, then the third binding fails after two successful binds.
    bytes[batch.lengths[0] + batch.lengths[1]] ^= 1;
    batch.digest = blake3::hash(&bytes);
    fs::write(&path, bytes)?;
    let mut scan = Scan::new(
        Backend::DuckDbCached,
        Rc::new(vec![batch]),
        Default::default(),
    );
    for _ in 0..2 {
        scan.reset();
        let err = scan.current().err().expect("malformed FSST was accepted");
        assert_eq!(err.to_string(), "invalid FSST batch header");
        let timing = scan.times.result(0);
        assert_eq!(timing["batch_cache_hits"], 0);
        assert_eq!(timing["input_checks"], 2);
    }
    Ok(())
}
