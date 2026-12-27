//! The transport is a deliberately small subset of POSIX ustar. The three
//! fixed regular members have no host names, permissions or extraction API.
//! Only tar::Header is used. No general archive traversal or decompression.
use super::{invalid, Result};
use crate::MAX_PLAN_BYTES;
use std::io::{self, Read, Seek, SeekFrom, Write};

const BLOCK: usize = 512;
const ZERO: [u8; BLOCK] = [0; BLOCK];
const PLAN: &str = "data.substrait";
const DATA: &str = "data";
const SUMS: &str = "BLAKE3SUMS";
const SUMS_SIZE: usize = 2 * (64 + 2 + 1) + PLAN.len() + DATA.len();
const MAX_USTAR: u64 = 0o77_777_777_777;

fn header(name: &str, size: u64) -> Result<tar::Header> {
    if size > MAX_USTAR {
        return Err(invalid("member exceeds the ustar size limit"));
    }
    let mut h = tar::Header::new_ustar();
    h.set_path(name).map_err(invalid)?;
    h.set_entry_type(tar::EntryType::Regular);
    h.set_mode(0o644);
    h.set_uid(0);
    h.set_gid(0);
    h.set_mtime(0);
    h.set_size(size);
    h.set_cksum();
    Ok(h)
}

fn padding(size: u64) -> usize {
    (size.wrapping_neg() % BLOCK as u64) as usize
}

fn member(reader: &mut impl Read, name: &str) -> Result<u64> {
    let mut bytes = ZERO;
    reader.read_exact(&mut bytes).map_err(invalid)?;
    let len = tar::Header::from_byte_slice(&bytes)
        .size()
        .map_err(invalid)?;
    // Exact comparison also rejects links, alternate paths, extension records,
    // base-256 sizes, noncanonical checksums and duplicate members.
    if header(name, len)?.as_bytes() != &bytes {
        return Err(invalid(format!("expected canonical {name} header")));
    }
    Ok(len)
}

fn zeros(reader: &mut impl Read, n: usize) -> Result<()> {
    let mut buf = ZERO;
    reader.read_exact(&mut buf[..n]).map_err(invalid)?;
    if buf != ZERO {
        return Err(invalid("nonzero padding or unexpected member"));
    }
    Ok(())
}

fn eof(reader: &mut impl Read) -> Result<()> {
    if reader.read(&mut [0]).map_err(invalid)? != 0 {
        return Err(invalid("unexpected trailing data"));
    }
    Ok(())
}

fn sums(plan: &[u8], data: &blake3::Hash) -> String {
    format!("{}  {PLAN}\n{data}  {DATA}\n", blake3::hash(plan))
}

pub(super) struct Metadata {
    pub plan: Vec<u8>,
    pub size: u64,
    pub digest: blake3::Hash,
}

pub(super) fn open(reader: &mut impl Read) -> Result<Metadata> {
    let n = member(reader, PLAN)?;
    if !(1..=MAX_PLAN_BYTES as u64).contains(&n) {
        return Err(invalid("invalid dataset plan length"));
    }
    let mut plan = vec![0; n as usize];
    reader.read_exact(&mut plan).map_err(invalid)?;
    zeros(reader, padding(n))?;
    if member(reader, SUMS)? != SUMS_SIZE as u64 {
        return Err(invalid("wrong checksum file size"));
    }
    let mut manifest = [0; SUMS_SIZE];
    reader.read_exact(&mut manifest).map_err(invalid)?;
    let start = 64 + 2 + PLAN.len() + 1;
    let digest = blake3::Hash::from_hex(&manifest[start..start + 64]).map_err(invalid)?;
    if manifest != sums(&plan, &digest).as_bytes() {
        return Err(invalid("plan checksum or manifest mismatch"));
    }
    zeros(reader, padding(SUMS_SIZE as u64))?;
    let size = member(reader, DATA)?;
    Ok(Metadata { plan, size, digest })
}

// The bounded reader never returns padding as payload, including when a
// partial record is split across calls. Finish must succeed before publishing.
pub(super) struct Payload<R> {
    input: io::Take<R>,
    hash: blake3::Hasher,
}

impl<R: Read> Read for Payload<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.input.read(buf)?;
        self.hash.update(&buf[..n]);
        Ok(n)
    }
}

impl<R: Read> Payload<R> {
    pub fn new(reader: R, size: u64) -> Self {
        Self {
            input: reader.take(size),
            hash: blake3::Hasher::new(),
        }
    }

    pub fn finish(self, meta: &Metadata) -> Result<()> {
        if self.input.limit() != 0 {
            return Err(invalid("truncated dataset payload"));
        }
        if self.hash.finalize() != meta.digest {
            return Err(invalid("data checksum mismatch"));
        }
        let mut reader = self.input.into_inner();
        zeros(&mut reader, padding(meta.size))?;
        zeros(&mut reader, BLOCK)?;
        zeros(&mut reader, BLOCK)?;
        eof(&mut reader)
    }
}

/// The producer reads the source once and backfills the manifest, so the
/// digest always describes the bytes actually copied. The output is private
/// staging until the caller verifies the finished package.
pub(super) fn write(
    output: &mut (impl Write + Seek),
    plan: &[u8],
    input: impl Read,
    size: u64,
) -> Result<()> {
    if output.seek(SeekFrom::End(0)).map_err(invalid)? != 0 {
        return Err(invalid("expected empty dataset staging file"));
    }
    let data = header(DATA, size)?;
    let n = plan.len() as u64;
    output
        .write_all(header(PLAN, n)?.as_bytes())
        .map_err(invalid)?;
    output.write_all(plan).map_err(invalid)?;
    output.write_all(&ZERO[..padding(n)]).map_err(invalid)?;
    output
        .write_all(header(SUMS, SUMS_SIZE as u64)?.as_bytes())
        .map_err(invalid)?;
    let offset = output.stream_position().map_err(invalid)?;
    output.write_all(&ZERO).map_err(invalid)?;
    output.write_all(data.as_bytes()).map_err(invalid)?;
    let mut payload = Payload::new(input, size);
    if io::copy(&mut payload, output).map_err(invalid)? != size {
        return Err(invalid("input shorter than declared length"));
    }
    eof(&mut payload.input.into_inner())?;
    output.write_all(&ZERO[..padding(size)]).map_err(invalid)?;
    output.write_all(&ZERO).map_err(invalid)?;
    output.write_all(&ZERO).map_err(invalid)?;
    output.seek(SeekFrom::Start(offset)).map_err(invalid)?;
    output
        .write_all(sums(plan, &payload.hash.finalize()).as_bytes())
        .map_err(invalid)?;
    output.flush().map_err(invalid)?;
    output.rewind().map_err(invalid)
}
