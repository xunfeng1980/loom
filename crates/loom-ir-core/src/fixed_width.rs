//! A common lowering for flat fixed-width regions. The resulting program uses
//! only existing L2Core operations. There are no format-specific opcodes.
use crate::full_verifier::verify_l2_core;
use crate::l2_core::{
    Capability, InputSliceCapability, L2CoreProgram, L2CoreStmt as Stmt, L2DataType,
    OutputBuilderCapability, ResourceBudget, ScalarExpr as Expr, ScalarType,
};
use crate::l2core_codec::encode_l2core_program;
use crate::sidecar::{
    compute_chunk_hash, physical_ranges, ChunkBinding, SidecarOverlay, PHYSICAL_FEATURE,
};
use std::collections::HashSet;

pub const BLOCK_ROWS: u64 = 65536;

#[derive(Debug)]
pub struct Column {
    pub name: String,
    pub ty: L2DataType,
    /// (absolute host byte offset, row count) in logical row order.
    pub spans: Vec<(u64, u64)>,
}

impl Column {
    pub fn width(&self) -> Result<u64, &'static str> {
        match self.ty {
            L2DataType::Int32 | L2DataType::Float32 => Ok(4),
            L2DataType::Int64 | L2DataType::Float64 => Ok(8),
            _ => Err("unsupported fixed-width type"),
        }
    }

    pub fn push(&mut self, mut offset: u64, mut rows: u64) -> Result<(), &'static str> {
        let width = self.width()?;
        while rows > 0 {
            if self.spans.len() >= u16::MAX as usize {
                return Err("too many physical windows");
            }
            let n = rows.min(BLOCK_ROWS);
            self.spans.push((offset, n));
            offset = offset.checked_add(n * width).ok_or("window overflow")?;
            rows -= n;
        }
        Ok(())
    }
}

fn program(columns: &[Column], rows: u64) -> Result<L2CoreProgram, &'static str> {
    let n = columns.len() as u64;
    let windows = columns.iter().map(|c| c.spans.len() as u64).sum::<u64>();
    if rows == 0
        || n == 0
        || windows > u16::MAX as u64
        || n > windows
        || rows > i64::MAX as u64 / (8 * n)
    {
        return Err("invalid physical dimensions");
    }
    let mut names = HashSet::new();
    let mut capabilities = Vec::new();
    let mut body = Vec::new();
    let mut input_bytes = 0;
    for (i, c) in columns.iter().enumerate() {
        if c.name.is_empty() || c.name.contains('\0') || !names.insert(c.name.to_ascii_lowercase())
        {
            return Err("invalid or duplicate column name");
        }
        let width = c.width()?;
        let output = format!("output_{}", c.name);
        let mut left = rows;
        for (j, &(offset, count)) in c.spans.iter().enumerate() {
            if count == 0 || count > left {
                return Err("invalid span length");
            }
            left -= count;
            let input = format!("rg0.col{i}.page{j}");
            capabilities.push(Capability::InputSlice(InputSliceCapability {
                id: input.clone(),
                offset,
                length: count * width,
            }));
            let value = match c.ty {
                L2DataType::Float32 => Expr::Bitcast {
                    target: ScalarType::Float32,
                    value: Box::new(Expr::var("v")),
                },
                L2DataType::Float64 => Expr::Bitcast {
                    target: ScalarType::Float64,
                    value: Box::new(Expr::var("v")),
                },
                _ => Expr::var("v"),
            };
            body.push(Stmt::ForRange {
                index: "i".into(),
                start: Expr::u64(0),
                end: Expr::u64(count),
                body: vec![
                    Stmt::ReadInput {
                        capability: input,
                        offset: Expr::Mul(Box::new(Expr::var("i")), Box::new(Expr::u64(width))),
                        width: Expr::u64(width),
                        bind: "v".into(),
                    },
                    Stmt::AppendValue {
                        builder: output.clone(),
                        value,
                    },
                ],
            });
        }
        if left != 0 {
            return Err("unequal column lengths");
        }
        input_bytes += rows * width;
        capabilities.push(Capability::OutputBuilder(OutputBuilderCapability {
            id: output,
            arrow_type: c.ty.clone(),
            nullable: false,
            max_events: rows,
        }));
    }
    Ok(L2CoreProgram {
        artifact_version: 1,
        required_features: vec!["l2core.copy.v0".into(), PHYSICAL_FEATURE.into()],
        optional_features: vec![],
        capabilities,
        body,
        resource_budget: ResourceBudget {
            max_rows: rows,
            max_steps: 2 * rows * n + windows,
            max_builder_events: rows * n,
            max_input_bytes_read: input_bytes,
            max_scratch_bytes: 0,
            max_constraint_count: 8 * windows,
        },
    })
}

pub fn generate(file: &[u8], columns: &[Column], rows: u64) -> Result<SidecarOverlay, String> {
    let p = program(columns, rows)?;
    let ranges = physical_ranges(&p, file.len() as u64).map_err(|e| e.to_string())?;
    if let Some(e) = verify_l2_core(&p).first_error() {
        return Err(e.message.clone());
    }
    let ir_bytes = encode_l2core_program(&p);
    let identity = compute_chunk_hash(&ir_bytes);
    let bindings = ranges
        .into_iter()
        .map(|(granule_id, r)| ChunkBinding {
            granule_id,
            host_data_range: (r.start, r.end - r.start),
            content_hash: compute_chunk_hash(&file[r.start as usize..r.end as usize]),
            ir_identity: identity.clone(),
        })
        .collect();
    Ok(SidecarOverlay { ir_bytes, bindings })
}

/// Recognize only the exact verified loop, expression, type and budget pattern.
/// The feature bit alone does not authorize replacing a program by a copy.
pub fn recognize(p: &L2CoreProgram) -> Option<Vec<Column>> {
    let mut columns = Vec::new();
    let mut spans = Vec::new();
    for cap in &p.capabilities {
        match cap {
            Capability::InputSlice(s) => spans.push((s.offset, s.length)),
            Capability::OutputBuilder(b) => {
                let mut c = Column {
                    name: b.id.strip_prefix("output_")?.into(),
                    ty: b.arrow_type.clone(),
                    spans: std::mem::take(&mut spans),
                };
                let width = c.width().ok()?;
                for (_, len) in &mut c.spans {
                    *len /= width;
                }
                columns.push(c);
            }
            _ => return None,
        }
    }
    (program(&columns, p.resource_budget.max_rows).ok()? == *p).then_some(columns)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reject_noncanonical_loop_and_malformed_windows() {
        let mut col = Column {
            name: "id".into(),
            ty: L2DataType::Int32,
            spans: Vec::new(),
        };
        col.push(4, BLOCK_ROWS + 1).unwrap();
        assert_eq!(col.spans, [(4, BLOCK_ROWS), (4 + 4 * BLOCK_ROWS, 1)]);
        let mut p = program(&[col], BLOCK_ROWS + 1).unwrap();
        assert!(recognize(&p).is_some());
        let Stmt::ForRange { body, .. } = &mut p.body[0] else {
            panic!()
        };
        let Stmt::AppendValue { value, .. } = &mut body[1] else {
            panic!()
        };
        *value = Expr::u64(0);
        assert!(recognize(&p).is_none());
        let bad = Column {
            name: "id".into(),
            ty: L2DataType::Int32,
            spans: vec![(0, 2), (4, 1)],
        };
        assert!(generate(&[0; 12], &[bad], 3).is_err());
    }
}
