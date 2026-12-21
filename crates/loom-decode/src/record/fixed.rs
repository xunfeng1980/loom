//! Fixed-stride subset of verified record readers shared by native backends.
use super::{
    record_field::Kind, record_input::Repeat, record_term, Input, RecordOp, RecordTerm, MAX_BYTES,
};
use crate::program::MAX_ROWS;

/// Only a verified [Input] can produce a layout. Keep its offsets, output
/// positions and cost read-only, including after cloning it for native code.
#[derive(Clone, Debug)]
pub struct FixedLayout(Layout);

#[derive(Clone, Debug)]
pub struct Layout {
    pub stride: usize,
    pub fields: Vec<FixedField>,
    pub row_steps: usize,
}

impl std::ops::Deref for FixedLayout {
    type Target = Layout;

    fn deref(&self) -> &Layout {
        &self.0
    }
}

/// One integer read. Bounds are inclusive in the signed i64 expression
/// domain. Unsigned eight-byte reads must additionally reject the high bit.
#[derive(Clone, Debug)]
pub struct FixedField {
    pub offset: usize,
    pub width: usize,
    pub signed: bool,
    pub big_endian: bool,
    /// Hidden fields still consume bytes and must pass validation.
    pub output: Option<usize>,
    pub min: Option<i64>,
    pub max: Option<i64>,
    pub name: String,
    /// True for i64 columns, including unsigned four-byte integers.
    pub wide: bool,
}

impl Input {
    /// A validated unconditional row integer, relative to its own start.
    /// Cursor-based backends determine the actual offset and output position.
    pub fn integer_field(&self, index: usize) -> Option<FixedField> {
        let f = self.layout().row.get(index)?;
        if f.when.is_some() {
            return None;
        }
        use Kind::*;
        let (width, signed, big_endian) = match f.kind() {
            U1 => (1, false, false),
            S1 => (1, true, false),
            U2le => (2, false, false),
            U2be => (2, false, true),
            S2le => (2, true, false),
            S2be => (2, true, true),
            U4le => (4, false, false),
            U4be => (4, false, true),
            S4le => (4, true, false),
            S4be => (4, true, true),
            U8le => (8, false, false),
            U8be => (8, false, true),
            S8le => (8, true, false),
            S8be => (8, true, true),
            _ => return None,
        };
        let mut field = FixedField {
            offset: 0,
            width,
            signed,
            big_endian,
            output: None,
            min: None,
            max: None,
            name: f.name.clone(),
            wide: width == 8 || (width == 4 && !signed),
        };
        if let Some(expr) = &f.valid {
            let mut terms = expr.terms.iter().rev();
            field.restrict(&mut terms)?;
            if terms.next().is_some() {
                return None;
            }
        }
        Some(field)
    }

    /// Recognize a prefix-free stream of integer records. A single unsupported
    /// field or predicate disqualifies the entire layout, even if hidden.
    pub fn fixed_layout(&self) -> Option<FixedLayout> {
        let input = self.layout();
        if !input.prefix.is_empty() || input.repeat() != Repeat::Eos {
            return None;
        }
        let mut fields = Vec::with_capacity(input.row.len());
        let mut stride = 0;
        let mut outputs = 0;
        for (index, f) in input.row.iter().enumerate() {
            // A verified inline group contributes no bytes of its own.
            if f.kind() == Kind::Group && f.when.is_none() && f.size.is_none() && !f.size_eos {
                continue;
            }
            let mut field = self.integer_field(index)?;
            field.offset = stride;
            field.output = (!f.hidden).then_some(outputs);
            outputs += usize::from(!f.hidden);
            stride += field.width;
            fields.push(field);
        }
        // Validation guarantees a consuming field and at least one output.
        Some(FixedLayout(Layout {
            stride,
            fields,
            row_steps: self.step_cost().1,
        }))
    }
}

impl FixedLayout {
    pub fn max_rows(&self) -> usize {
        (MAX_ROWS as usize).min(MAX_BYTES / self.stride)
    }

    /// Check the actual buffer before entering a native loop. The verifier
    /// includes all group markers and predicate terms in the per-row cost.
    pub fn rows(&self, data_len: usize, max_steps: usize) -> Result<usize, String> {
        if data_len > MAX_BYTES {
            return Err("record input exceeds byte budget".into());
        }
        if data_len == 0 {
            return Err("incomplete input row".into());
        }
        if !data_len.is_multiple_of(self.stride) {
            return Err("truncated record".into());
        }
        let rows = data_len / self.stride;
        if rows > self.max_rows() {
            return Err("record row budget exceeded".into());
        }
        if rows
            .checked_mul(self.row_steps)
            .is_none_or(|n| n > max_steps)
        {
            return Err("step budget exceeded".into());
        }
        Ok(rows)
    }
}

impl FixedField {
    // Walk bounded postfix expressions from the root. Only conjunctions of
    // total comparisons against literals can be collapsed into a range.
    fn restrict<'a>(&mut self, terms: &mut impl Iterator<Item = &'a RecordTerm>) -> Option<()> {
        use record_term::Kind::{Integer, Op};
        use RecordOp::*;
        let Op(code) = terms.next()?.kind? else {
            return None;
        };
        match RecordOp::try_from(code).ok()? {
            True => Some(()),
            And => {
                self.restrict(terms)?;
                self.restrict(terms)
            }
            cmp @ (Eq | Ge | Le) => {
                let n = match terms.next()?.kind? {
                    Integer(n) => n,
                    Op(op) if op == Negate as i32 => {
                        let Integer(n) = terms.next()?.kind? else {
                            return None;
                        };
                        n.checked_neg()?
                    }
                    _ => return None,
                };
                if terms.next()?.kind? != Op(Current.into()) {
                    return None;
                }
                if matches!(cmp, Eq | Ge) {
                    self.min = Some(self.min.map_or(n, |low| low.max(n)));
                }
                if matches!(cmp, Eq | Le) {
                    self.max = Some(self.max.map_or(n, |high| high.min(n)));
                }
                Some(())
            }
            _ => None,
        }
    }

    #[inline]
    fn bytes<const N: usize>(&self, row: &[u8]) -> Result<[u8; N], String> {
        let mut bytes = *row
            .get(self.offset..)
            .and_then(|tail| tail.first_chunk::<N>())
            .ok_or("truncated record")?;
        if self.big_endian {
            bytes.reverse();
        }
        Ok(bytes)
    }

    /// Read and validate this field from a row starting at byte zero.
    #[inline]
    pub fn read(&self, row: &[u8]) -> Result<i64, String> {
        let n = match (self.width, self.signed) {
            (1, false) => u8::from_le_bytes(self.bytes(row)?) as i64,
            (1, true) => i8::from_le_bytes(self.bytes(row)?) as i64,
            (2, false) => u16::from_le_bytes(self.bytes(row)?) as i64,
            (2, true) => i16::from_le_bytes(self.bytes(row)?) as i64,
            (4, false) => u32::from_le_bytes(self.bytes(row)?) as i64,
            (4, true) => i32::from_le_bytes(self.bytes(row)?) as i64,
            (8, false) => i64::try_from(u64::from_le_bytes(self.bytes(row)?))
                .map_err(|_| "unsigned value exceeds i64")?,
            (8, true) => i64::from_le_bytes(self.bytes(row)?),
            _ => return Err("invalid integer width".into()),
        };
        if self.min.is_some_and(|low| n < low) || self.max.is_some_and(|high| n > high) {
            return Err("record validation failed".into());
        }
        Ok(n)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::record::{encode, verify_input, RecordExpr, RecordField, RecordInput, Value::Int};
    use record_term::Kind::{self as Term, Integer};
    use RecordOp::*;

    fn op(op: RecordOp) -> Term {
        Term::Op(op.into())
    }

    fn expr(terms: &[Term]) -> Option<RecordExpr> {
        Some(RecordExpr {
            terms: terms
                .iter()
                .map(|&kind| RecordTerm { kind: Some(kind) })
                .collect(),
        })
    }

    fn stream(kinds: &[Kind]) -> RecordInput {
        RecordInput {
            repeat: Repeat::Eos.into(),
            row: kinds
                .iter()
                .enumerate()
                .map(|(i, &kind)| RecordField {
                    kind: kind.into(),
                    name: format!("f{i}"),
                    ..Default::default()
                })
                .collect(),
            ..Default::default()
        }
    }

    fn verify(layout: &RecordInput) -> Input {
        verify_input(&encode(layout).unwrap()).unwrap()
    }

    #[test]
    fn every_integer_matches_the_portable_reader_and_schema() {
        use Kind::*;
        let input = verify(&stream(&[
            U1, S1, U2le, U2be, S2le, S2be, U4le, U4be, S4le, S4be, U8le, U8be, S8le, S8be,
        ]));
        let layout = input.fixed_layout().unwrap();
        assert_eq!(layout.stride, 58);
        let mut extremes = [0xff; 58];
        for i in [10, 11] {
            assert_eq!(
                layout.fields[i].read(&extremes).unwrap_err(),
                "unsigned value exceeds i64"
            );
        }
        extremes[26..34].copy_from_slice(&i64::MAX.to_le_bytes());
        extremes[34..42].copy_from_slice(&i64::MAX.to_be_bytes());
        // Distinct bytes reveal swapped byte orders.
        for row in [extremes, std::array::from_fn(|i| i as u8)] {
            input
                .visit(&row, 1, 0, |values| {
                    assert_eq!(layout.fields.len(), values.len());
                    for (i, field) in layout.fields.iter().enumerate() {
                        let (name, ty) = &input.columns()[i];
                        assert_eq!(field.output, Some(i));
                        assert_eq!(&field.name, name);
                        assert_eq!(
                            field.wide,
                            matches!(ty.kind, Some(substrait_prost::r#type::Kind::I64(_)))
                        );
                        assert_eq!(Int(field.read(&row)?), values[i]);
                    }
                    Ok(())
                })
                .unwrap();
        }
    }

    #[test]
    fn inline_groups_preserve_hidden_checks_offsets_and_step_cost() {
        let mut wire = stream(&[Kind::Group, Kind::S1, Kind::S2be, Kind::U1]);
        wire.row[0].hidden = true;
        wire.row[0].children = 2;
        wire.row[1].hidden = true;
        wire.row[1].valid = expr(&[op(Current), Integer(-1), op(Eq)]);
        wire.row[2].valid = expr(&[
            op(Current),
            Integer(5),
            op(Negate),
            op(Ge),
            op(Current),
            Integer(9),
            op(Le),
            op(And),
        ]);
        wire.row[3].valid = expr(&[op(True)]);
        let layout = verify(&wire).fixed_layout().unwrap();
        assert_eq!((layout.stride, layout.row_steps), (4, 16));
        assert_eq!(layout.rows(8, 32), Ok(2));
        assert_eq!(layout.rows(8, 31).unwrap_err(), "step budget exceeded");
        let [hidden, signed, tail] = layout.fields.as_slice() else {
            panic!()
        };
        assert_eq!(
            (hidden.output, signed.output, tail.output),
            (None, Some(0), Some(1))
        );
        assert_eq!((hidden.offset, signed.offset, tail.offset), (0, 1, 3));
        assert_eq!((hidden.min, hidden.max), (Some(-1), Some(-1)));
        assert_eq!(hidden.read(&[255]), Ok(-1));
        assert_eq!(hidden.read(&[0]).unwrap_err(), "record validation failed");
        assert_eq!((signed.min, signed.max), (Some(-5), Some(9)));
        for n in -6i16..=10 {
            let [a, b] = n.to_be_bytes();
            assert_eq!(signed.read(&[255, a, b]).is_ok(), (-5..=9).contains(&n));
        }
        assert!(signed.read(&[255, 0]).is_err());
        let mut detached = signed.clone();
        detached.offset = usize::MAX;
        assert!(detached.read(&[0; 4]).is_err());
        detached.offset = 0;
        detached.width = 3;
        assert!(detached.read(&[0; 4]).is_err());
    }

    #[test]
    fn rejects_empty_partial_oversized_and_over_budget_streams() {
        let layout = verify(&stream(&[Kind::S2le])).fixed_layout().unwrap();
        assert_eq!(layout.rows(0, 10).unwrap_err(), "incomplete input row");
        assert_eq!(layout.rows(3, 10).unwrap_err(), "truncated record");
        let n = layout.max_rows();
        assert_eq!(n, MAX_ROWS as usize);
        assert_eq!(layout.rows(2 * n, n), Ok(n));
        assert_eq!(
            layout.rows(2 * (n + 1), n + 1).unwrap_err(),
            "record row budget exceeded"
        );
        let wide = verify(&stream(&[Kind::S8be; 3])).fixed_layout().unwrap();
        assert_eq!(wide.max_rows(), MAX_BYTES / 24);
        assert_eq!(
            wide.rows(usize::MAX, usize::MAX).unwrap_err(),
            "record input exceeds byte budget"
        );
    }

    #[test]
    fn unsupported_verified_streams_never_drop_fields_or_predicates() {
        let unsupported = |wire: &RecordInput| assert!(verify(wire).fixed_layout().is_none());
        let mut wire = stream(&[Kind::U1, Kind::S1]);
        wire.row[1].hidden = true;
        for terms in [
            vec![op(False)],
            vec![op(Current), Term::Field(0), op(Eq)],
            vec![op(Current), Integer(0), op(Ge), op(True), op(Or)],
            vec![op(Current), Integer(0), op(Ge), op(False), op(And)],
            vec![op(Current), Integer(i64::MIN), op(Negate), op(Eq)],
        ] {
            wire.row[1].valid = expr(&terms);
            unsupported(&wire);
        }
        wire.row[1].valid = None;
        wire.row[1].when = expr(&[op(True)]);
        unsupported(&wire);
        wire.row[1].when = None;
        wire.row[1].kind = Kind::F4le.into();
        unsupported(&wire);
        let mut group = stream(&[Kind::Group, Kind::U1]);
        group.row[0].hidden = true;
        group.row[0].children = 1;
        group.row[0].size = expr(&[Integer(2)]);
        unsupported(&group);
        group.row[0].size = None;
        group.row[0].when = expr(&[op(True)]);
        unsupported(&group);
        let mut wire = stream(&[Kind::U1, Kind::S1]);
        wire.repeat = Repeat::Once.into();
        unsupported(&wire);
        wire.repeat = Repeat::Eos.into();
        wire.prefix.push(wire.row.remove(0));
        unsupported(&wire);
    }
}
