//! Reorder verified plain column spans into records without interpreting
//! scalar values. The RecordInput JIT owns nulls, text validation and numbers.
use super::{invalid, unsupported, Ranges};
use crate::{
    builder::{self, PlanBuilder},
    record::{
        record_field::Kind as Field, record_input::Repeat, record_term::Kind as Term, RecordExpr,
        RecordField, RecordInput, RecordOp, RecordTerm,
    },
    Error, Program, Result, Stage,
};
use loom_ir::indexed::{Kind, Span, MAX_VECTOR_BYTES};
use prost::Message;

pub(super) struct Gather {
    ranges: Ranges,
    pub bytes: usize,
    pub rows: usize,
    pub cells: usize,
    pub payload: usize,
}

fn expr(terms: &[Term]) -> RecordExpr {
    RecordExpr {
        terms: terms
            .iter()
            .cloned()
            .map(|kind| RecordTerm { kind: Some(kind) })
            .collect(),
    }
}

impl Gather {
    pub fn new(ranges: Ranges, rows: u64) -> Result<(Program, Self)> {
        let mut row = Vec::new();
        let mut overhead = 0u64;
        let mut id = 0;
        for f in &ranges.fields {
            if f.dimension != 0 {
                return Err(unsupported("list-valued scans require a vector reader"));
            }
            let kind = match f.kind {
                Kind::I32 => Field::S4le,
                Kind::I64 => Field::S8le,
                Kind::F32 => Field::F4le,
                Kind::F64 => Field::F8le,
                Kind::Utf8 => Field::Utf8,
                Kind::Binary => return Err(unsupported("binary spans are unsupported")),
            };
            let mut hidden = |kind: Field| {
                let name = loop {
                    let name = format!("_loom_span{id}");
                    id += 1;
                    if !ranges
                        .fields
                        .iter()
                        .any(|f| f.name.eq_ignore_ascii_case(&name))
                    {
                        break name;
                    }
                };
                let index = row.len() as u32;
                row.push(RecordField {
                    name,
                    hidden: true,
                    kind: kind as i32,
                    ..Default::default()
                });
                Term::Field(index)
            };
            let mut field = RecordField {
                name: f.name.clone(),
                kind: kind as i32,
                ..Default::default()
            };
            if f.nullable {
                overhead += 1;
                field.when = Some(expr(&[
                    hidden(Field::U1),
                    Term::Integer(1),
                    Term::Op(RecordOp::Eq.into()),
                ]));
            }
            if f.kind == Kind::Utf8 {
                overhead += 4;
                field.size = Some(expr(&[hidden(Field::U4le)]));
            }
            row.push(field);
        }
        let too_large = || {
            Error::new(
                Stage::ResourceLimit,
                "scratch_budget",
                "staged records exceed the RecordInput limit",
            )
        };
        let mut bytes = overhead.checked_mul(rows).ok_or_else(too_large)?;
        for Span(_, width, count, extra) in ranges.groups.iter().flat_map(|g| &g.columns).flatten()
        {
            if extra.is_some() {
                return Err(unsupported(
                    "only contiguous, uncompressed spans are supported",
                ));
            }
            bytes = width
                .checked_mul(*count)
                .and_then(|n| bytes.checked_add(n))
                .ok_or_else(too_large)?;
        }
        if bytes > MAX_VECTOR_BYTES || rows > crate::program::MAX_ROWS {
            return Err(too_large());
        }
        let names = ranges.fields.iter().map(|f| f.name.clone()).collect();
        let layout = RecordInput {
            row,
            repeat: Repeat::Eos as i32,
            ..Default::default()
        };
        let plan = PlanBuilder::new().root(builder::record(&layout)?, names);
        let program = Program::load(&plan.encode_to_vec())?;
        let cells = ranges
            .fields
            .len()
            .checked_mul(rows as usize)
            .ok_or_else(too_large)?;
        let payload = (bytes - overhead * rows) as usize;
        Ok((
            program,
            Self {
                ranges,
                bytes: bytes as usize,
                rows: rows as usize,
                cells,
                payload,
            },
        ))
    }

    pub fn usage(&self, size: u64) -> Result<crate::ExecutionUsage> {
        Ok(crate::ExecutionUsage {
            input_bytes: usize::try_from(size).map_err(invalid)?,
            steps: self.rows,
            scratch_bytes: self.bytes,
            output_cells: self.cells,
            output_bytes: self.payload,
        })
    }

    pub fn pack(&self, file: &[u8]) -> Result<Vec<u8>> {
        let mut out = Vec::with_capacity(self.bytes);
        for group in &self.ranges.groups {
            // Validation proves every run is in the pinned file and every
            // column covers exactly group.rows, including runs of nulls.
            let mut columns: Vec<_> = group
                .columns
                .iter()
                .map(|spans| {
                    spans.iter().flat_map(|&Span(start, width, n, _)| {
                        (0..n).map(move |i| (start.map(|s| s + i * width), width))
                    })
                })
                .collect();
            for _ in 0..group.rows {
                for (field, column) in self.ranges.fields.iter().zip(&mut columns) {
                    let (start, width) =
                        column.next().ok_or_else(|| invalid("incomplete column"))?;
                    if field.nullable {
                        out.push(u8::from(start.is_some()));
                    }
                    if field.kind == Kind::Utf8 {
                        out.extend_from_slice(&(width as u32).to_le_bytes());
                    }
                    if let Some(offset) = start {
                        let range = offset as usize..(offset + width) as usize;
                        out.extend_from_slice(
                            file.get(range)
                                .ok_or_else(|| invalid("span out of bounds"))?,
                        );
                    }
                }
            }
        }
        if out.len() != self.bytes {
            return Err(invalid("incorrect staged record length"));
        }
        Ok(out)
    }
}
