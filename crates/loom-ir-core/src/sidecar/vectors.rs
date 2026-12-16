//! L2PV v1. The only executable choice on the wire is a closed column decoder.
//! The host starts with the 32-byte BLAKE3 of the entire sidecar, followed by
//! one contiguous block per (batch, column) in that order. Blocks are hashed
//! independently so a projected scan need not touch unrequested columns.
use super::{
    compute_chunk_hash, read_u16, read_u32, read_u8_len_str, write_u8_len_str, ChunkBinding,
    SidecarCodecError as Error, SidecarOverlay,
};
use std::collections::HashSet;

pub const MAGIC: &[u8; 4] = b"L2PV";
pub const BATCH_ROWS: usize = 65536;
pub const MAX_BLOCK: usize = 16 * 1024 * 1024;
pub const PREFIX: u64 = 32;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum Codec {
    RunEndsI32 = 1,
    PackedBool = 2,
    FsstAscii = 3,
    PlainI64 = 4,
    PlainI32 = 5,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Column {
    pub name: String,
    pub codec: Codec,
}

#[derive(Debug, PartialEq, Eq)]
pub struct VectorPlan {
    pub columns: Vec<Column>,
    pub rows: Vec<u32>,
}

fn bad(msg: &str) -> Error {
    Error::Malformed(format!("L2PV: {msg}"))
}

pub fn fingerprint(sidecar: &[u8]) -> [u8; 32] {
    *blake3::hash(sidecar).as_bytes()
}

impl VectorPlan {
    fn check(&self) -> Result<(), Error> {
        let mut names = HashSet::new();
        if self.columns.is_empty()
            || self.rows.is_empty()
            || self.columns.len().saturating_mul(self.rows.len()) > u16::MAX as usize
            || self
                .rows
                .iter()
                .any(|n| *n == 0 || *n as usize > BATCH_ROWS)
        {
            return Err(bad("invalid batch dimensions"));
        }
        for col in &self.columns {
            if col.name.is_empty()
                || col.name.len() > 255
                || col.name.contains('\0')
                || !names.insert(col.name.to_ascii_lowercase())
            {
                return Err(bad("invalid or duplicate column name"));
            }
        }
        Ok(())
    }

    /// One opcode and UTF-8 name per column, then the logical length of each batch.
    pub fn overlay(&self, blocks: Vec<(u32, String)>) -> Result<SidecarOverlay, Error> {
        self.check()?;
        let mut ir = MAGIC.to_vec();
        ir.extend(1u16.to_le_bytes());
        ir.extend((self.columns.len() as u16).to_le_bytes());
        ir.extend((self.rows.len() as u16).to_le_bytes());
        for col in &self.columns {
            ir.push(col.codec as u8);
            write_u8_len_str(&mut ir, &col.name);
        }
        for rows in &self.rows {
            ir.extend(rows.to_le_bytes());
        }
        let identity = compute_chunk_hash(&ir);
        let mut offset = PREFIX;
        let mut bindings = Vec::new();
        for (index, (len, hash)) in blocks.into_iter().enumerate() {
            super::validate_hash_format(&hash, "content_hash")?;
            bindings.push(ChunkBinding {
                granule_id: format!("block.{index}"),
                host_data_range: (offset, len.into()),
                content_hash: hash,
                ir_identity: identity.clone(),
            });
            offset += u64::from(len);
        }
        let overlay = SidecarOverlay {
            ir_bytes: ir,
            bindings,
        };
        Self::verify(&overlay, Some(offset))?;
        Ok(overlay)
    }

    pub fn verify(overlay: &SidecarOverlay, host_len: Option<u64>) -> Result<Self, Error> {
        let ir = &overlay.ir_bytes;
        let mut pos = 4;
        if !ir.starts_with(MAGIC) || read_u16(ir, &mut pos)? != 1 {
            return Err(bad("unknown vector IR version"));
        }
        let width = read_u16(ir, &mut pos)? as usize;
        let batches = read_u16(ir, &mut pos)? as usize;
        if width * batches != overlay.bindings.len() || width * batches == 0 {
            return Err(bad("binding count mismatch"));
        }
        let mut columns = Vec::new();
        for _ in 0..width {
            let codec = match ir.get(pos).ok_or(Error::Truncated)? {
                1 => Codec::RunEndsI32,
                2 => Codec::PackedBool,
                3 => Codec::FsstAscii,
                4 => Codec::PlainI64,
                5 => Codec::PlainI32,
                _ => return Err(bad("unknown opcode")),
            };
            pos += 1;
            columns.push(Column {
                codec,
                name: read_u8_len_str(ir, &mut pos)?,
            });
        }
        let rows = (0..batches)
            .map(|_| read_u32(ir, &mut pos))
            .collect::<Result<Vec<_>, _>>()?;
        if pos != ir.len() {
            return Err(bad("trailing program bytes"));
        }
        let plan = Self { columns, rows };
        plan.check()?;
        let identity = compute_chunk_hash(ir);
        let mut offset = PREFIX;
        for (i, b) in overlay.bindings.iter().enumerate() {
            let (at, len) = b.host_data_range;
            let rows = u64::from(plan.rows[i / width]);
            let valid_len = match plan.columns[i % width].codec {
                Codec::RunEndsI32 => len.is_multiple_of(8) && len <= 8 * rows,
                Codec::PackedBool => {
                    let groups = rows.div_ceil(8);
                    let tag = groups * 2 + 1;
                    len == groups + u64::from((u64::BITS - tag.leading_zeros()).div_ceil(7))
                }
                Codec::FsstAscii => len >= 8 + 4 * (rows + 1) + rows,
                Codec::PlainI64 => len == 8 * rows,
                Codec::PlainI32 => len == 4 * rows,
            };
            if b.ir_identity != identity
                || b.granule_id != format!("block.{i}")
                || at != offset
                || len == 0
                || len > MAX_BLOCK as u64
                || !valid_len
            {
                return Err(bad("invalid block binding"));
            }
            offset += len;
        }
        if host_len.is_some_and(|n| n != offset) {
            return Err(bad("HashMismatch: file size changed"));
        }
        Ok(plan)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn verify_before_accepting_any_opcode_or_range() {
        let plan = VectorPlan {
            columns: vec![Column {
                name: "a".into(),
                codec: Codec::RunEndsI32,
            }],
            rows: vec![5, 3],
        };
        let overlay = plan
            .overlay(vec![(8, compute_chunk_hash(&[0; 8])); 2])
            .unwrap();
        let parsed = SidecarOverlay::decode(&overlay.encode()).unwrap();
        assert_eq!(VectorPlan::verify(&parsed, Some(48)).unwrap(), plan);
        for i in 0..=parsed.ir_bytes.len() {
            let mut bad = parsed.clone();
            bad.ir_bytes.truncate(i);
            if i == parsed.ir_bytes.len() {
                bad.ir_bytes[10] = 99;
            }
            assert!(VectorPlan::verify(&bad, None).is_err());
        }
        assert!(VectorPlan::verify(&parsed, Some(49)).is_err());
        let mut bad = parsed.clone();
        bad.bindings[1].host_data_range.0 = 32;
        assert!(VectorPlan::verify(&bad, None).is_err());
        let mut bad = parsed;
        bad.bindings[0].ir_identity = compute_chunk_hash(b"other");
        assert!(VectorPlan::verify(&bad, None).is_err());
    }
}
