//! Emit directly into one caller-owned DuckDB chunk. The cached module
//! contains only offsets, integer operations and vector element types.
use super::*;
use crate::duckdb_native::Vector;
use std::{
    mem::{offset_of, size_of},
    ptr,
};

// Same limit as the verified record profile. The output argument starts
// with the same error slot as a SQL kernel, followed by vector addresses.
const MAX_COLUMNS: usize = 32;
#[repr(C, align(8))]
struct Chunk {
    error_row: i64,
    columns: [*mut u8; MAX_COLUMNS],
}

pub(crate) struct VectorKernel {
    layout: FixedLayout,
    wide: Vec<bool>,
    ir: String,
}

impl VectorKernel {
    pub(crate) fn lower(layout: &FixedLayout, columns: &[usize]) -> Result<Self> {
        ensure!(columns.len() <= MAX_COLUMNS, "too many JIT vectors");
        let mut e = Emitter::default();
        // Emit all input guards before any store, even for an empty projection.
        let fields = record::scan(layout, &mut e)?;
        let mut start = String::new();
        let mut wide = Vec::with_capacity(columns.len());
        for (i, &column) in columns.iter().enumerate() {
            let field = fields.get(column).context("invalid JIT vector column")?;
            let offset = offset_of!(Chunk, columns) + i * size_of::<*mut u8>();
            start.push_str(&format!(
                "  %slot{i} = getelementptr i8, ptr %out, i64 {offset}\n  %col{i} = load ptr, ptr %slot{i}, align 1\n"
            ));
            let is_wide = field.ty == SlotType::RequiredBigInt;
            wide.push(is_wide);
            let (ty, value) = if is_wide {
                ("i64", field.value.clone())
            } else {
                // The verifier maps only signed <= 32-bit or unsigned
                // <= 16-bit input fields to an INTEGER vector.
                ("i32", e.temp(format!("trunc i64 {} to i32", field.value)))
            };
            let dest = e.temp(format!("getelementptr {ty}, ptr %col{i}, i64 %i"));
            e.body
                .push_str(&format!("  store {ty} {value}, ptr {dest}, align 1\n"));
        }
        Ok(Self {
            layout: layout.clone(),
            wide,
            ir: loop_ir(record::INTRINSICS, &start, "", &e.body, ""),
        })
    }

    pub(crate) fn fill(
        &self,
        data: &[u8],
        row_offset: usize,
        vectors: &mut [Vector<'_>],
    ) -> Result<()> {
        // The host charged the whole scan's step budget before calling
        // DuckDB. Prove the extent of this individual chunk independently.
        let n = self
            .layout
            .rows(data.len(), usize::MAX)
            .map_err(anyhow::Error::msg)?;
        ensure!(
            vectors.len() == self.wide.len(),
            "JIT vector count mismatch"
        );
        let mut chunk = Chunk {
            error_row: 0,
            columns: [ptr::null_mut(); MAX_COLUMNS],
        };
        for (i, (vector, &wide)) in vectors.iter_mut().zip(&self.wide).enumerate() {
            chunk.columns[i] = match (vector, wide) {
                (Vector::I32(v), false) if v.len() == n => v.as_mut_ptr().cast(),
                (Vector::I64(v), true) if v.len() == n => v.as_mut_ptr().cast(),
                _ => bail!("JIT vector {i} type or length mismatch"),
            };
        }
        // SAFETY: n is positive, data contains exactly n records, and each
        // selected pointer comes from a disjoint mutable slice of exactly n
        // elements of its generated type. No address escapes this call.
        let (code, _) = unsafe {
            engine::call(
                &self.ir,
                &Source::Bytes(data),
                n,
                ptr::from_mut(&mut chunk).cast(),
            )?
        };
        if code != 0 {
            let row = row_offset
                .checked_add(usize::try_from(chunk.error_row)?)
                .context("record index overflow")?;
            record::failure(&self.layout, code, row)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use loom_substrait_scan::record::{
        encode, record_field::Kind, record_input::Repeat, verify_input, RecordField, RecordInput,
    };

    fn layout() -> FixedLayout {
        let row = [
            ("time", Kind::S8be, false),
            ("tag", Kind::U8le, true),
            ("value", Kind::S2le, false),
            ("device", Kind::U4be, false),
            ("other", Kind::U8be, false),
        ]
        .into_iter()
        .map(|(name, kind, hidden)| RecordField {
            name: name.into(),
            kind: kind.into(),
            hidden,
            ..Default::default()
        })
        .collect();
        let bytes = encode(&RecordInput {
            row,
            repeat: Repeat::Eos.into(),
            ..Default::default()
        })
        .unwrap();
        verify_input(&bytes).unwrap().fixed_layout().unwrap()
    }

    #[test]
    fn reordered_chunk_writes_keep_wide_values_and_validate_every_record() -> Result<()> {
        let layout = layout();
        let kernel = VectorKernel::lower(&layout, &[1, 2, 0])?;
        let mut data = vec![0; layout.stride * 2];
        data[..8].copy_from_slice(&i64::MIN.to_be_bytes());
        data[16..18].copy_from_slice(&(-300i16).to_le_bytes());
        data[18..22].copy_from_slice(&u32::MAX.to_be_bytes());
        let mut time = [1i64; 2];
        let mut device = [1i64; 2];
        let mut value = [1i32; 2];
        kernel.fill(
            &data,
            22,
            &mut [
                Vector::I32(&mut value),
                Vector::I64(&mut device),
                Vector::I64(&mut time),
            ],
        )?;
        assert_eq!(value, [-300, 0]);
        assert_eq!(device, [i64::from(u32::MAX), 0]);
        assert_eq!(time, [i64::MIN, 0]);
        let one = VectorKernel::lower(&layout, &[1])?;
        for (byte, field) in [(15, "tag"), (22, "other")] {
            data[layout.stride + byte] = 128;
            let error = one
                .fill(&data, 22, &mut [Vector::I32(&mut value)])
                .unwrap_err();
            assert!(
                error
                    .to_string()
                    .contains(&format!("record 23 field {field}")),
                "{error}"
            );
            data[layout.stride + byte] = 0;
        }
        Ok(())
    }

    #[test]
    fn rejects_mismatched_buffers_before_any_vector_store() -> Result<()> {
        let layout = layout();
        assert!(VectorKernel::lower(&layout, &[4]).is_err());
        assert!(VectorKernel::lower(&layout, &[0; MAX_COLUMNS + 1]).is_err());
        let kernel = VectorKernel::lower(&layout, &[1, 0])?;
        let data = vec![0; layout.stride * 2];
        let mut first = [123i32; 2];
        let mut wide = [456i64; 2];
        for bad in [&data[..0], &data[..data.len() - 1], &data[..layout.stride]] {
            assert!(kernel
                .fill(
                    bad,
                    0,
                    &mut [Vector::I32(&mut first), Vector::I64(&mut wide)]
                )
                .is_err());
        }
        assert!(kernel
            .fill(&data, 0, &mut [Vector::I32(&mut first)])
            .is_err());
        assert!(kernel
            .fill(
                &data,
                0,
                &mut [Vector::I32(&mut first), Vector::I64(&mut wide[..1])]
            )
            .is_err());
        assert!(kernel
            .fill(
                &data,
                0,
                &mut [Vector::I32(&mut first), Vector::I32(&mut [0; 2])]
            )
            .is_err());
        assert_eq!(first, [123; 2]);
        assert_eq!(wide, [456; 2]);
        Ok(())
    }
}
