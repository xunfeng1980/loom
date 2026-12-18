//! Type-check the portable record program independently of the schema compiler.
//! Input bytes, the cursor, row iteration and output budgets belong to the host.
use super::*;
use expression::{prepare, Context, ExprType, Prepared};
use record_field::Kind;
use record_input::Repeat;
use std::collections::HashSet;
use substrait_prost::r#type as ty;

mod stream;
pub use stream::RecordStream;
use stream::{Fragment, Span};

const MAX_FIELDS: usize = 128;
const MAX_COLUMNS: usize = 32;
const MAX_TERMS: usize = 1024;
const MAX_GROUP_DEPTH: usize = 16;

#[derive(Clone, Copy)]
enum Scalar {
    I32,
    I64,
    F32,
    F64,
    Text,
    Bool,
}

impl Scalar {
    fn slot(self) -> Option<ExprType> {
        match self {
            Self::I32 | Self::I64 => Some(ExprType::Int),
            Self::Bool => Some(ExprType::Bool),
            Self::Text | Self::F32 | Self::F64 => None,
        }
    }

    fn column(self, nullable: bool) -> Type {
        let nullability = if nullable {
            ty::Nullability::Nullable
        } else {
            ty::Nullability::Required
        } as i32;
        let kind = match self {
            Self::I32 => ty::Kind::I32(ty::I32 {
                nullability,
                ..Default::default()
            }),
            Self::I64 => ty::Kind::I64(ty::I64 {
                nullability,
                ..Default::default()
            }),
            Self::F32 => ty::Kind::Fp32(ty::Fp32 {
                nullability,
                ..Default::default()
            }),
            Self::F64 => ty::Kind::Fp64(ty::Fp64 {
                nullability,
                ..Default::default()
            }),
            Self::Text => ty::Kind::String(ty::String {
                nullability,
                ..Default::default()
            }),
            Self::Bool => ty::Kind::Bool(ty::Boolean {
                nullability,
                ..Default::default()
            }),
        };
        Type { kind: Some(kind) }
    }
}

// Execution only sees checked field kinds, byte options and expressions.
// Group children occupy the next 'children' slots in the same flat block.
struct PreparedField {
    name: Box<str>,
    kind: Kind,
    align: bool,
    hidden: bool,
    children: usize,
    bits: u32,
    size_eos: bool,
    contents: Box<[u8]>,
    terminator: Option<u8>,
    pad_right: Option<u8>,
    when: Option<Prepared>,
    size: Option<Prepared>,
    valid: Option<Prepared>,
    value: Option<Prepared>,
}

fn check_field(
    f: &RecordField,
    slots: &[Option<ExprType>],
    repeated: bool,
) -> Result<(PreparedField, Option<Scalar>), String> {
    let kind = f.kind();
    let bytes = matches!(kind, Kind::Bytes | Kind::Utf8 | Kind::Ascii);
    let bits = matches!(kind, Kind::BitsBe | Kind::BitsLe);
    let magic = !f.contents.is_empty();
    let sized = f.size.is_some() || f.size_eos;
    if bits != (f.bits != 0) || f.bits > 64 || (kind == Kind::Value) != f.value.is_some() {
        return Err("invalid bit width or computed field".into());
    }
    if (kind == Kind::Group) != (f.children != 0) || (f.size.is_some() && f.size_eos) {
        return Err("invalid children or conflicting sizes".into());
    }
    if kind == Kind::Group {
        if !f.hidden
            || f.valid.is_some()
            || magic
            || f.terminator.is_some()
            || f.pad_right.is_some()
        {
            return Err("invalid record group options".into());
        }
    } else if bytes {
        if f.terminator.is_some_and(|n| n > 255)
            || f.pad_right.is_some_and(|n| n > 255)
            || (f.pad_right.is_some() && !sized)
            || (magic && (kind != Kind::Bytes || sized || f.terminator.is_some()))
            || (!magic && !sized && f.terminator.is_none())
        {
            return Err("invalid byte range, contents, padding or terminator".into());
        }
    } else if sized || magic || f.terminator.is_some() || f.pad_right.is_some() {
        return Err("unexpected byte options on a scalar field".into());
    }
    let optional = |expr: &Option<RecordExpr>, current| {
        expr.as_ref()
            .map(|e| prepare(e, slots, current, repeated))
            .transpose()
    };
    let when = optional(&f.when, None)?;
    if when.as_ref().is_some_and(|e| e.ty() != ExprType::Bool) {
        return Err("field condition must be boolean".into());
    }
    let size = optional(&f.size, None)?;
    if size.as_ref().is_some_and(|e| e.ty() != ExprType::Int) {
        return Err("field size must be an integer".into());
    }
    let value = optional(&f.value, None)?;
    let scalar = match kind {
        Kind::Invalid => return Err("invalid record field kind".into()),
        Kind::Group => None,
        Kind::U1
        | Kind::S1
        | Kind::U2le
        | Kind::U2be
        | Kind::S2le
        | Kind::S2be
        | Kind::S4le
        | Kind::S4be => Some(Scalar::I32),
        Kind::U4le | Kind::U4be | Kind::U8le | Kind::U8be | Kind::S8le | Kind::S8be => {
            Some(Scalar::I64)
        }
        Kind::F4le | Kind::F4be => Some(Scalar::F32),
        Kind::F8le | Kind::F8be => Some(Scalar::F64),
        Kind::Bytes | Kind::Ascii | Kind::Utf8 => Some(Scalar::Text),
        Kind::BitsBe | Kind::BitsLe => Some(match f.bits {
            1 => Scalar::Bool,
            2..=31 => Scalar::I32,
            _ => Scalar::I64,
        }),
        Kind::Value => Some(match value.as_ref().ok_or("missing value")?.ty() {
            ExprType::Int => Scalar::I64,
            ExprType::Bool => Scalar::Bool,
        }),
    };
    let valid = optional(&f.valid, scalar.and_then(Scalar::slot))?;
    if valid.as_ref().is_some_and(|e| e.ty() != ExprType::Bool) {
        return Err("validation must be boolean".into());
    }
    Ok((
        PreparedField {
            name: f.name.as_str().into(),
            kind,
            align: f.align,
            hidden: f.hidden,
            children: f.children as usize,
            bits: f.bits,
            size_eos: f.size_eos,
            contents: f.contents.as_slice().into(),
            terminator: f.terminator.map(|b| b as u8),
            pad_right: f.pad_right.map(|b| b as u8),
            when,
            size,
            valid,
            value,
        },
        scalar,
    ))
}

enum Repetition {
    Once,
    Eos { aligned: bool },
    Count(Prepared),
    Until(Prepared),
}

pub(super) struct Checked {
    prefix: Vec<PreparedField>,
    row: Vec<PreparedField>,
    repeat: Repetition,
    pub(super) columns: Vec<(String, Type)>,
    pub(super) step_cost: (usize, usize),
}

impl Checked {
    pub(super) fn operations(&self) -> impl Iterator<Item = RecordOp> + '_ {
        self.prefix
            .iter()
            .chain(&self.row)
            .flat_map(|f| [&f.when, &f.size, &f.valid, &f.value])
            .flatten()
            .chain(match &self.repeat {
                Repetition::Count(e) | Repetition::Until(e) => Some(e),
                _ => None,
            })
            .flat_map(Prepared::operations)
    }
}

#[derive(Default)]
struct Verifier {
    slots: Vec<Option<ExprType>>,
    columns: Vec<(String, Type)>,
}

impl Verifier {
    // Each group consumes an exact span inside its own parent. Validate the
    // prefix and row separately so no substream can straddle a repeat boundary.
    fn block(
        &mut self,
        mut fields: &[RecordField],
        out: &mut Vec<PreparedField>,
        repeated: bool,
        nullable: bool,
        depth: usize,
    ) -> Result<(), String> {
        if depth > MAX_GROUP_DEPTH {
            return Err("record group nesting limit exceeded".into());
        }
        while let Some((f, rest)) = fields.split_first() {
            let optional = nullable || f.when.is_some();
            let (field, scalar) = check_field(f, &self.slots, repeated)
                .map_err(|e| format!("record field {}: {e}", f.name))?;
            out.push(field);
            self.slots.push(scalar.and_then(Scalar::slot));
            if let Some(scalar) = scalar {
                if !f.hidden {
                    self.columns.push((f.name.clone(), scalar.column(optional)));
                }
                fields = rest;
            } else {
                let (children, next) = rest
                    .split_at_checked(f.children as usize)
                    .ok_or("record group extends beyond its parent")?;
                self.block(children, out, repeated, optional, depth + 1)?;
                fields = next;
            }
        }
        Ok(())
    }
}

pub(super) fn validate(layout: &RecordInput) -> Result<Checked, String> {
    let fields = || layout.prefix.iter().chain(&layout.row);
    if layout.prefix.len() + layout.row.len() > MAX_FIELDS
        || !(1..=MAX_COLUMNS).contains(&fields().filter(|f| !f.hidden).count())
        || !layout.row.iter().any(|f| {
            !matches!(f.kind(), Kind::Value | Kind::Group) || f.size.is_some() || f.size_eos
        })
    {
        return Err("invalid record field count or no consuming row fields".into());
    }
    let terms = |fields: &[RecordField], extra: &Option<RecordExpr>| {
        fields
            .iter()
            .flat_map(|f| [&f.when, &f.size, &f.value, &f.valid])
            .chain([extra])
            .flatten()
            .map(|expr| expr.terms.len())
            .sum::<usize>()
    };
    let header_terms = terms(&layout.prefix, &layout.count);
    let row_terms = terms(&layout.row, &layout.until);
    if header_terms + row_terms > MAX_TERMS {
        return Err("record expression budget exceeded".into());
    }
    let mut names = HashSet::new();
    for f in fields() {
        if f.name.is_empty()
            || f.name.len() > 128
            || !f
                .name
                .bytes()
                .enumerate()
                .all(|(i, b)| b == b'_' || b.is_ascii_alphabetic() || (i > 0 && b.is_ascii_digit()))
            || !names.insert(f.name.to_ascii_lowercase())
        {
            return Err("invalid or duplicate record field name".into());
        }
    }
    let mut verifier = Verifier::default();
    let mut prefix = Vec::with_capacity(layout.prefix.len());
    let mut row = Vec::with_capacity(layout.row.len());
    verifier.block(&layout.prefix, &mut prefix, false, false, 0)?;
    verifier.block(
        &layout.row,
        &mut row,
        layout.repeat() != Repeat::Once,
        false,
        0,
    )?;
    let slots = &verifier.slots;
    let repeat = match (layout.repeat(), &layout.count, &layout.until) {
        (Repeat::Once, None, None) => Repetition::Once,
        (Repeat::Eos, None, None) => Repetition::Eos {
            aligned: row
                .iter()
                .find(|f| f.align || f.kind != Kind::Value)
                .is_some_and(|f| f.align || !matches!(f.kind, Kind::BitsBe | Kind::BitsLe)),
        },
        (Repeat::Count, Some(count), None) => {
            let count = prepare(count, &slots[..prefix.len()], None, false)?;
            if count.ty() != ExprType::Int {
                return Err("repeat count must be an integer".into());
            }
            Repetition::Count(count)
        }
        (Repeat::Until, None, Some(until)) => {
            let until = prepare(until, slots, None, true)?;
            if until.ty() != ExprType::Bool {
                return Err("repeat-until must be boolean".into());
            }
            Repetition::Until(until)
        }
        _ => return Err("invalid record repetition".into()),
    };
    Ok(Checked {
        step_cost: (prefix.len() + header_terms, row.len() + row_terms),
        prefix,
        row,
        repeat,
        columns: verifier.columns,
    })
}

// pos is the byte position reported to expressions. Up to seven residual
// bits of the last consumed byte survive both chunk and row boundaries.
struct Reader {
    size: usize,
    byte: u8,
    pos: usize,
    bits_left: u32,
    little: bool,
    progressed: bool,
    index: usize,
    slots: Vec<Option<i64>>,
    values: Vec<Value>,
    text_left: usize,
}

impl Reader {
    fn expr(&self, expr: &Prepared, current: Option<i64>) -> Result<i64, String> {
        expr.eval(Context {
            fields: &self.slots,
            current,
            index: self.index,
            size: self.size,
            pos: self.pos,
        })
    }

    fn bits(&mut self, width: u32, little: bool, bytes: &[u8]) -> Result<Value, String> {
        let mut bytes = bytes.iter();
        self.little = little;
        let mut value = 0u64;
        let mut read = 0;
        while read < width {
            if self.bits_left == 0 {
                self.byte = *bytes.next().ok_or("truncated bits")?;
                self.bits_left = 8;
            }
            let n = self.bits_left.min(width - read);
            let shift = if little {
                8 - self.bits_left
            } else {
                self.bits_left - n
            };
            let byte = u64::from(self.byte);
            let part = (byte >> shift) & ((1 << n) - 1);
            if little {
                value |= part << read;
            } else {
                value = (value << n) | part;
            }
            self.bits_left -= n;
            read += n;
        }
        self.progressed = true;
        if width == 1 {
            Ok(Value::Bool(value != 0))
        } else {
            unsigned(value)
        }
    }

    // Evaluate guards and dynamic lengths once, even for a field split
    // across thousands of chunks. Inline group markers consume no bytes.
    fn span(&mut self, f: &PreparedField) -> Result<Span, String> {
        if f.align || f.kind == Kind::Group {
            self.bits_left = 0;
        }
        if let Some(expr) = &f.when {
            if self.expr(expr, None)? == 0 {
                return Ok(Span::Skip);
            }
        }
        use Kind::*;
        Ok(Span::Exact(match f.kind {
            Invalid => return Err("invalid scalar kind".into()),
            U1 | S1 => 1,
            U2le | U2be | S2le | S2be => 2,
            U4le | U4be | S4le | S4be | F4le | F4be => 4,
            U8le | U8be | S8le | S8be | F8le | F8be => 8,
            BitsLe | BitsBe => {
                if self.bits_left != 0 && self.little != (f.kind == BitsLe) {
                    return Err("bit order changed inside a byte".into());
                }
                f.bits.saturating_sub(self.bits_left).div_ceil(8) as usize
            }
            Value => 0,
            Group | Bytes | Utf8 | Ascii => {
                if let Some(size) = &f.size {
                    usize::try_from(self.expr(size, None)?).map_err(|_| "invalid field size")?
                } else if f.size_eos {
                    self.size
                        .checked_sub(self.pos)
                        .ok_or("invalid field size")?
                } else if let Some(end) = f.terminator {
                    return Ok(Span::Terminated(end));
                } else {
                    f.contents.len()
                }
            }
        }))
    }

    fn bytes(&mut self, f: &PreparedField, mut bytes: &[u8]) -> Result<Value, String> {
        if !f.contents.is_empty() && bytes != f.contents.as_ref() {
            return Err("record contents mismatch".into());
        }
        if let Some(pad) = f.pad_right {
            while let Some(rest) = bytes.strip_suffix(&[pad]) {
                bytes = rest;
            }
        }
        if let Some(term) = f.terminator {
            if f.size.is_none() && !f.size_eos {
                // The span already ended at the first terminator.
                bytes = bytes
                    .strip_suffix(&[term])
                    .ok_or("unterminated record field")?;
            } else if let Some(end) = bytes.iter().position(|&b| b == term) {
                bytes = &bytes[..end];
            }
        }
        // Charge before allocating. A hidden text field still needs encoding
        // validation, but no copy or hex expansion is necessary.
        let text = if f.kind == Kind::Bytes {
            if f.hidden {
                return Ok(Value::Null);
            }
            let n = bytes.len().checked_mul(2).ok_or("record bytes overflow")?;
            self.charge(n)?;
            let mut text = String::with_capacity(n);
            const HEX: &[u8] = b"0123456789abcdef";
            for &b in bytes {
                text.push(HEX[(b >> 4) as usize] as char);
                text.push(HEX[(b & 15) as usize] as char);
            }
            text
        } else {
            if f.kind == Kind::Ascii && !bytes.is_ascii() {
                return Err("non-ASCII record text".into());
            }
            let s = std::str::from_utf8(bytes).map_err(|_| "invalid UTF-8 record text")?;
            if f.hidden {
                return Ok(Value::Null);
            }
            self.charge(s.len())?;
            s.to_owned()
        };
        Ok(Value::Text(text))
    }

    fn charge(&mut self, n: usize) -> Result<(), String> {
        self.text_left = self
            .text_left
            .checked_sub(n)
            .ok_or("record text budget exceeded")?;
        Ok(())
    }

    fn read(&mut self, f: &PreparedField, bytes: &[u8]) -> Result<Value, String> {
        fn fixed<const N: usize>(bytes: &[u8]) -> Result<[u8; N], String> {
            bytes.try_into().map_err(|_| "truncated number".into())
        }
        let value = match f.kind {
            Kind::Invalid | Kind::Group => return Err("invalid scalar kind".into()),
            Kind::U1 => u8::from_le_bytes(fixed(bytes)?) as i64,
            Kind::S1 => i8::from_le_bytes(fixed(bytes)?) as i64,
            Kind::U2le => u16::from_le_bytes(fixed(bytes)?) as i64,
            Kind::U2be => u16::from_be_bytes(fixed(bytes)?) as i64,
            Kind::S2le => i16::from_le_bytes(fixed(bytes)?) as i64,
            Kind::S2be => i16::from_be_bytes(fixed(bytes)?) as i64,
            Kind::U4le => u32::from_le_bytes(fixed(bytes)?) as i64,
            Kind::U4be => u32::from_be_bytes(fixed(bytes)?) as i64,
            Kind::S4le => i32::from_le_bytes(fixed(bytes)?) as i64,
            Kind::S4be => i32::from_be_bytes(fixed(bytes)?) as i64,
            Kind::U8le => return unsigned(u64::from_le_bytes(fixed(bytes)?)),
            Kind::U8be => return unsigned(u64::from_be_bytes(fixed(bytes)?)),
            Kind::S8le => i64::from_le_bytes(fixed(bytes)?),
            Kind::S8be => i64::from_be_bytes(fixed(bytes)?),
            Kind::F4le => return float(f32::from_le_bytes(fixed(bytes)?)),
            Kind::F4be => return float(f32::from_be_bytes(fixed(bytes)?)),
            Kind::F8le => return double(f64::from_le_bytes(fixed(bytes)?)),
            Kind::F8be => return double(f64::from_be_bytes(fixed(bytes)?)),
            Kind::Bytes | Kind::Ascii | Kind::Utf8 => return self.bytes(f, bytes),
            Kind::BitsLe | Kind::BitsBe => return self.bits(f.bits, f.kind == Kind::BitsLe, bytes),
            Kind::Value => {
                let expr = f.value.as_ref().ok_or("missing computed value")?;
                let n = self.expr(expr, None)?;
                if expr.ty() == ExprType::Bool {
                    return Ok(Value::Bool(n != 0));
                }
                n
            }
        };
        Ok(Value::Int(value))
    }

    fn field(
        &mut self,
        f: &PreparedField,
        children: &[PreparedField],
        skipped: bool,
        bytes: &[u8],
    ) -> Result<(), String> {
        self.pos = self
            .pos
            .checked_add(bytes.len())
            .ok_or("record position overflow")?;
        self.progressed |= !bytes.is_empty();
        if !skipped && !matches!(f.kind, Kind::BitsLe | Kind::BitsBe | Kind::Value) {
            self.bits_left = 0;
        }
        if f.kind == Kind::Group {
            self.slots.push(None);
            if skipped {
                self.slots.resize(self.slots.len() + children.len(), None);
                self.values
                    .extend(children.iter().filter(|f| !f.hidden).map(|_| Value::Null));
            } else if f.size.is_some() || f.size_eos {
                // The whole region is available. Nested positions are local
                // and unused bytes in the region are padding, never peers.
                let outer = (self.size, self.pos);
                self.size = bytes.len();
                self.pos = 0;
                let mut region = bytes;
                self.fields(
                    children,
                    &mut region,
                    &mut Fragment::default(),
                    MAX_BYTES,
                    true,
                )?;
                (self.size, self.pos) = outer;
                self.bits_left = 0;
            }
            // Unsized children follow inline in the same checked block.
            return Ok(());
        }
        let value = if skipped {
            Value::Null
        } else {
            self.read(f, bytes)?
        };
        let current = match value {
            Value::Int(n) => Some(n),
            Value::Bool(b) => Some(i64::from(b)),
            _ => None,
        };
        if let Some(expr) = &f.valid {
            if !skipped && self.expr(expr, current)? == 0 {
                return Err("record validation failed".into());
            }
        }
        self.slots.push(current);
        if !f.hidden {
            self.values.push(value);
        }
        Ok(())
    }

    // Each completed field contributes exactly one slot, including hidden
    // fields, skipped descendants and group markers. The slot count is thus
    // also the continuation point in the flat, verified instruction block.
    fn fields(
        &mut self,
        mut fields: &[PreparedField],
        data: &mut &[u8],
        fragment: &mut Fragment,
        mut budget: usize,
        eof: bool,
    ) -> Result<bool, String> {
        while let Some((f, rest)) = fields.split_first() {
            let index = self.index;
            let annotate = |e| format!("record {index} field {}: {e}", f.name);
            let span = match fragment.pending {
                Some(span) => span,
                None => self.span(f).map_err(annotate)?,
            };
            let Some(bytes) = fragment.take(span, data, budget, eof).map_err(annotate)? else {
                return Ok(false);
            };
            budget -= bytes.len();
            let before = self.slots.len();
            self.field(f, &rest[..f.children], matches!(span, Span::Skip), bytes)
                .map_err(annotate)?;
            fragment.clear();
            fields = &fields[self.slots.len() - before..];
        }
        Ok(true)
    }
}

fn unsigned(n: u64) -> Result<Value, String> {
    Ok(Value::Int(
        i64::try_from(n).map_err(|_| "unsigned value exceeds i64")?,
    ))
}

fn float(n: f32) -> Result<Value, String> {
    if !n.is_finite() {
        return Err("non-finite record float".into());
    }
    Ok(Value::Float(n))
}

fn double(n: f64) -> Result<Value, String> {
    if !n.is_finite() {
        return Err("non-finite record float".into());
    }
    Ok(Value::Double(n))
}

pub(super) fn visit(
    layout: &Checked,
    data: &[u8],
    max_rows: usize,
    max_bytes: usize,
    emit: &mut impl FnMut(&[Value]) -> Result<(), String>,
) -> Result<(), String> {
    RecordStream::new(layout, data.len(), max_rows, MAX_BYTES, max_bytes).drive(data, true, emit)
}

#[cfg(test)]
mod tests {
    use super::*;
    use record_term::Kind::{self as Term, Field, Integer, Op};
    use Value::{Bool, Double, Float, Int, Null, Text};

    fn expr(terms: &[Term]) -> Option<RecordExpr> {
        Some(RecordExpr {
            terms: terms
                .iter()
                .map(|&kind| RecordTerm { kind: Some(kind) })
                .collect(),
        })
    }

    fn field(name: &str, kind: Kind) -> RecordField {
        RecordField {
            name: name.into(),
            kind: kind as i32,
            ..Default::default()
        }
    }

    fn once(row: Vec<RecordField>) -> RecordInput {
        RecordInput {
            row,
            repeat: Repeat::Once as i32,
            ..Default::default()
        }
    }

    fn visit(
        layout: &RecordInput,
        data: &[u8],
        max_rows: usize,
        max_bytes: usize,
        emit: &mut impl FnMut(&[Value]) -> Result<(), String>,
    ) -> Result<(), String> {
        let input = Input {
            layout: layout.clone(),
            checked: validate(layout)?,
        };
        input.visit(data, max_rows, max_bytes, emit)
    }

    fn rows(layout: &RecordInput, data: &[u8]) -> Result<Vec<Vec<Value>>, String> {
        let input = Input {
            layout: layout.clone(),
            checked: validate(layout)?,
        };
        let mut output = Vec::new();
        let result = input
            .visit(data, 100, 1024, |row| {
                output.push(row.to_vec());
                Ok(())
            })
            .map(|_| output);

        // Exercise every supported fixture, including invalid data, in the
        // most fragmented case. In particular, test bit and group boundaries.
        if input.supports_streaming() {
            let incremental = streamed(&input, data.chunks(1), MAX_BYTES, 1024);
            assert_eq!(incremental, result);
        }
        result
    }

    fn streamed<'a>(
        input: &Input,
        chunks: impl IntoIterator<Item = &'a [u8]>,
        bytes: usize,
        text: usize,
    ) -> Result<Vec<Vec<Value>>, String> {
        let mut output = Vec::new();
        let mut emit = |row: &[Value]| {
            output.push(row.to_vec());
            Ok(())
        };
        let mut stream = input.stream(bytes, text)?;
        for chunk in chunks {
            stream.push(chunk, &mut emit)?;
        }
        stream.finish(emit)?;
        Ok(output)
    }

    #[test]
    fn stream_variable_rows_preserve_position_index_and_emit_before_eof() {
        let layout = RecordInput {
            row: vec![
                field("len", Kind::U1),
                RecordField {
                    size: expr(&[Field(0)]),
                    ..field("raw", Kind::Bytes)
                },
                field("tail", Kind::S2be),
                RecordField {
                    value: expr(&[Op(RecordOp::Position as i32)]),
                    ..field("end", Kind::Value)
                },
                RecordField {
                    value: expr(&[Op(RecordOp::Index as i32)]),
                    ..field("row", Kind::Value)
                },
            ],
            repeat: Repeat::Eos as i32,
            ..Default::default()
        };
        let input = verify_input(&encode(&layout).unwrap()).unwrap();
        let data = [2, 0xa0, 0x07, 0xff, 0xfe, 0, 0, 1];
        let expected = [
            vec![Int(2), Text("a007".into()), Int(-2), Int(5), Int(0)],
            vec![Int(0), Text("".into()), Int(1), Int(8), Int(1)],
        ];
        for cut in 0..=data.len() {
            let mut stream = input.stream(5, 4).unwrap();
            let mut seen = Vec::new();
            stream
                .push(&data[..cut], |row| {
                    seen.push(row.to_vec());
                    Ok(())
                })
                .unwrap();
            assert_eq!(
                seen.len(),
                usize::from(cut >= 5) + usize::from(cut == data.len())
            );
            stream.push(&[], |_| panic!("no new row")).unwrap();
            stream
                .push(&data[cut..], |row| {
                    seen.push(row.to_vec());
                    Ok(())
                })
                .unwrap();
            stream.finish(|_| panic!("already emitted")).unwrap();
            assert_eq!(seen, expected);
        }
        assert!(streamed(&input, data.chunks(1), 4, 4).is_err());
        assert!(streamed(&input, data.chunks(1), 5, 3).is_err());
        assert!(streamed(&input, data[..7].chunks(1), 5, 4).is_err());
        let mut stream = input.stream(5, 4).unwrap();
        // A declared span that cannot fit fails before any payload arrives.
        assert!(stream.push(&[127], |_| panic!()).is_err());
        assert!(stream.push(&data, |_| panic!()).is_err());
        assert!(stream.finish(|_| panic!()).is_err());
        let mut stream = input.stream(5, 4).unwrap();
        assert_eq!(
            stream.push(&data, |_| Err("cancel".into())).unwrap_err(),
            "cancel"
        );
        assert!(stream.finish(|_| panic!()).is_err());
    }

    #[test]
    fn stream_terminated_fields_are_bounded_and_cannot_replay_after_unwind() {
        let layout = once(vec![RecordField {
            terminator: Some(0),
            ..field("name", Kind::Ascii)
        }]);
        let input = verify_input(&encode(&layout).unwrap()).unwrap();
        let mut data = vec![b'x'; 65536];
        data.push(0);
        assert!(streamed(&input, data.chunks(1), data.len(), 65536).is_ok());
        let mut stream = input.stream(65536, 65536).unwrap();
        assert!(stream.push(&data[..65536], |_| panic!()).is_err());
        assert!(stream.push(&[0], |_| panic!()).is_err());

        let mut stream = input.stream(1, 0).unwrap();
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            stream.push(&[0], |_| panic!("cancel reader"))
        }));
        assert!(result.is_err());
        assert!(stream.finish(|_| panic!("replayed")).is_err());
    }

    #[test]
    fn stream_header_and_row_limits_and_cumulative_text() {
        let layout = RecordInput {
            prefix: vec![
                field("count", Kind::U2be),
                RecordField {
                    terminator: Some(0),
                    ..field("title", Kind::Utf8)
                },
            ],
            row: vec![
                field("len", Kind::U1),
                RecordField {
                    size: expr(&[Field(2)]),
                    ..field("name", Kind::Utf8)
                },
            ],
            repeat: Repeat::Count as i32,
            count: expr(&[Field(0)]),
            ..Default::default()
        };
        let input = verify_input(&encode(&layout).unwrap()).unwrap();
        let data = "\0\u{2}é\0\u{3}北\u{1}a".as_bytes();
        let expected = [
            vec![Int(2), Text("é".into()), Int(3), Text("北".into())],
            vec![Int(2), Text("é".into()), Int(1), Text("a".into())],
        ];
        for cut in 0..=data.len() {
            assert_eq!(
                streamed(&input, [&data[..cut], &data[cut..]], 5, 8).unwrap(),
                expected
            );
        }
        assert_eq!(streamed(&input, data.chunks(1), 5, 8).unwrap(), expected);
        assert!(streamed(&input, data.chunks(1), 4, 8).is_err());
        assert!(streamed(&input, data.chunks(1), 5, 7).is_err());
        for cut in 0..data.len() {
            assert!(streamed(&input, data[..cut].chunks(1), 5, 8).is_err());
        }
        assert!(streamed(&input, [data, &[0]], 5, 8).is_err());
        assert!(streamed(&input, [b"\0\x01\0\x01\xff".as_slice()], 5, 8).is_err());
    }

    #[test]
    fn stream_preflight_rejects_only_unbounded_length_dependencies() {
        let mut layout = once(vec![
            group("g", 2),
            RecordField {
                value: expr(&[Op(RecordOp::Length as i32)]),
                ..field("size", Kind::Value)
            },
            RecordField {
                size_eos: true,
                ..field("rest", Kind::Utf8)
            },
        ]);
        let check = |layout: &RecordInput| verify_input(&encode(layout).unwrap()).unwrap();
        let input = check(&layout);
        assert!(!input.supports_streaming());
        assert!(input.stream(8, 8).is_err());
        layout.row[0].size = expr(&[Integer(3)]);
        let input = check(&layout);
        assert_eq!(
            streamed(&input, b"abc".chunks(1), 3, 3).unwrap(),
            [[Int(3), Text("abc".into())]]
        );
        layout.row[0].size = expr(&[Op(RecordOp::Length as i32)]);
        assert!(!check(&layout).supports_streaming());
        layout.row[0].size = expr(&[Integer(3)]);
        layout.repeat = Repeat::Count as i32;
        layout.count = expr(&[Op(RecordOp::Length as i32)]);
        assert!(!check(&layout).supports_streaming());
    }

    #[test]
    fn stream_total_can_exceed_the_slice_budget() {
        let layout = RecordInput {
            row: vec![
                field("kind", Kind::U1),
                RecordField {
                    hidden: true,
                    size: expr(&[Integer(65535)]),
                    ..field("padding", Kind::Bytes)
                },
            ],
            repeat: Repeat::Eos as i32,
            ..Default::default()
        };
        let input = verify_input(&encode(&layout).unwrap()).unwrap();
        let chunk = vec![0; 65536];
        let mut stream = input.stream(chunk.len(), 0).unwrap();
        let mut seen = 0;
        for _ in 0..=MAX_BYTES / chunk.len() {
            stream
                .push(&chunk, |row| {
                    assert_eq!(row, &[Int(0)]);
                    seen += 1;
                    Ok(())
                })
                .unwrap();
        }
        stream.finish(|_| panic!()).unwrap();
        assert_eq!(seen, MAX_BYTES / chunk.len() + 1);
    }

    #[test]
    fn forged_instructions_are_rejected_without_the_compiler() {
        // Build the wire envelope directly, with a plausible required i32 schema.
        let wire = |layout: RecordInput| {
            read_plan(
                [("x".to_owned(), Scalar::I32.column(false))].into_iter(),
                layout.encode_to_vec(),
                "loom".into(),
                URL,
            )
            .encode_to_vec()
        };
        let layout = once(vec![field("x", Kind::U1)]);
        assert!(verify_input(&wire(layout.clone())).is_ok());
        let mut attacks = Vec::new();
        for code in [0, 99, -1] {
            let mut bad = layout.clone();
            bad.row[0].kind = code;
            attacks.push(bad);
            let mut bad = layout.clone();
            bad.repeat = code;
            attacks.push(bad);
        }
        for terms in [
            vec![Integer(0)],                                    // not a boolean
            vec![Field(0), Integer(0), Op(RecordOp::Eq as i32)], // forward ref
            vec![Op(RecordOp::True as i32), Op(99)],
            vec![
                Op(RecordOp::Index as i32),
                Integer(0),
                Op(RecordOp::Eq as i32),
            ],
        ] {
            let mut bad = layout.clone();
            bad.row[0].valid = expr(&terms);
            attacks.push(bad);
        }
        let mut bad = layout.clone();
        bad.row[0].size_eos = true;
        attacks.push(bad);
        let mut bad = layout.clone();
        bad.count = expr(&[Integer(1)]);
        attacks.push(bad);
        let mut bad = layout.clone();
        bad.repeat = Repeat::Count as i32;
        bad.count = expr(&[Field(0)]);
        attacks.push(bad);
        let mut bad = layout.clone();
        bad.repeat = Repeat::Until as i32;
        bad.until = expr(&[Field(0)]);
        attacks.push(bad);
        let mut bad = layout.clone();
        bad.prefix.push(RecordField {
            hidden: true,
            ..field("X", Kind::U2le)
        });
        attacks.push(bad);
        for bad in attacks {
            assert!(
                verify_input(&wire(bad.clone())).is_err(),
                "accepted {bad:?}"
            );
        }
        // The op is valid but its wire schema falsely promises a non-null x.
        let mut nullable = layout;
        nullable.row[0].when = expr(&[Op(RecordOp::False as i32)]);
        assert!(verify_input(&wire(nullable)).is_err());
    }

    #[test]
    fn checks_field_shapes_slots_and_whole_layout_limits() {
        let sized = RecordField {
            size: expr(&[Integer(1)]),
            ..field("s", Kind::Utf8)
        };
        for bad in [
            field("empty", Kind::Bytes),
            field("no_width", Kind::BitsLe),
            RecordField {
                bits: 65,
                ..field("wide", Kind::BitsBe)
            },
            RecordField {
                size_eos: true,
                ..sized.clone()
            },
            RecordField {
                terminator: Some(256),
                ..sized.clone()
            },
            RecordField {
                pad_right: Some(256),
                ..sized.clone()
            },
            RecordField {
                size: expr(&[Field(0)]),
                ..sized.clone()
            },
            RecordField {
                size: expr(&[Field(1)]),
                ..sized.clone()
            },
            RecordField {
                size: expr(&[Op(RecordOp::True as i32)]),
                ..sized.clone()
            },
            RecordField {
                contents: vec![1],
                ..sized.clone()
            },
            RecordField {
                value: expr(&[Integer(2)]),
                ..sized.clone()
            },
        ] {
            let mut layout = once(vec![field("a", Kind::F4be), field("b", Kind::BitsBe), bad]);
            layout.row[1].bits = 1;
            assert!(validate(&layout).is_err(), "accepted {layout:?}");
        }
        let mut many = once(
            (0..MAX_COLUMNS)
                .map(|i| field(&format!("x{i}"), Kind::U1))
                .collect(),
        );
        assert!(validate(&many).is_ok());
        many.row.push(field("overflow", Kind::U1));
        assert!(validate(&many).is_err());
        let mut check_true = vec![Op(RecordOp::Not as i32); 33];
        check_true[0] = Op(RecordOp::True as i32);
        many.row.pop();
        for f in &mut many.row {
            f.valid = expr(&check_true);
        }
        assert!(validate(&many).is_err());
        many.row = (0..=MAX_FIELDS)
            .map(|i| RecordField {
                hidden: i != 0,
                ..field(&format!("x{i}"), Kind::U1)
            })
            .collect();
        assert!(validate(&many).is_err());
    }

    #[test]
    fn text_and_float_validation_can_test_position_but_not_integer_current() {
        for mut f in [
            field("f", Kind::F4be),
            RecordField {
                size_eos: true,
                ..field("s", Kind::Utf8)
            },
        ] {
            f.valid = expr(&[
                Op(RecordOp::Current as i32),
                Integer(0),
                Op(RecordOp::Eq as i32),
            ]);
            assert!(validate(&once(vec![f.clone()])).is_err());
            f.valid = expr(&[
                Op(RecordOp::Position as i32),
                Integer(4),
                Op(RecordOp::Eq as i32),
            ]);
            assert!(rows(&once(vec![f.clone()]), b"test").is_ok());
            f.valid = expr(&[
                Op(RecordOp::Position as i32),
                Integer(5),
                Op(RecordOp::Eq as i32),
            ]);
            assert!(rows(&once(vec![f]), b"test").is_err());
        }
    }

    #[test]
    fn scalar_width_order_and_domain() {
        for (kind, data, value) in [
            (Kind::S1, vec![255], Int(-1)),
            (Kind::U1, vec![255], Int(255)),
            (Kind::S2le, vec![1, 128], Int(-32767)),
            (Kind::S2be, vec![128, 1], Int(-32767)),
            (Kind::U2le, vec![1, 255], Int(65281)),
            (Kind::U2be, vec![255, 1], Int(65281)),
            (Kind::S4le, vec![1, 0, 0, 128], Int(-2147483647)),
            (Kind::S4be, vec![128, 0, 0, 1], Int(-2147483647)),
            (Kind::U4le, vec![1, 0, 0, 128], Int(2147483649)),
            (Kind::U4be, vec![128, 0, 0, 1], Int(2147483649)),
            (Kind::U8be, i64::MAX.to_be_bytes().to_vec(), Int(i64::MAX)),
            (Kind::U8le, i64::MAX.to_le_bytes().to_vec(), Int(i64::MAX)),
            (Kind::S8be, i64::MIN.to_be_bytes().to_vec(), Int(i64::MIN)),
            (Kind::S8le, i64::MIN.to_le_bytes().to_vec(), Int(i64::MIN)),
            (Kind::F4le, 1.25f32.to_le_bytes().to_vec(), Float(1.25)),
            (Kind::F4be, 1.25f32.to_be_bytes().to_vec(), Float(1.25)),
            (Kind::F8le, 2.5f64.to_le_bytes().to_vec(), Double(2.5)),
            (Kind::F8be, 2.5f64.to_be_bytes().to_vec(), Double(2.5)),
        ] {
            let layout = once(vec![field("n", kind)]);
            assert_eq!(rows(&layout, &data).unwrap(), [[value]]);
            assert!(rows(&layout, &data[1..]).is_err());
        }
        for kind in [Kind::U8be, Kind::U8le, Kind::F8le, Kind::F8be] {
            assert!(rows(&once(vec![field("n", kind)]), &[255; 8]).is_err());
        }
        assert!(rows(
            &once(vec![field("n", Kind::F4be)]),
            &f32::INFINITY.to_be_bytes()
        )
        .is_err());
    }

    #[test]
    fn floating_schema_preserves_the_wire_width() {
        for (kind, scalar) in [(Kind::F4le, Scalar::F32), (Kind::F8le, Scalar::F64)] {
            let checked = validate(&once(vec![field("n", kind)])).unwrap();
            assert_eq!(checked.columns[0].1, scalar.column(false));
        }
    }

    #[test]
    fn packed_bits_cross_bytes_and_rows_until_explicit_alignment() {
        let bits = |name, kind, bits| RecordField {
            bits,
            ..field(name, kind)
        };
        let be = once(vec![
            bits("a", Kind::BitsBe, 5),
            bits("b", Kind::BitsBe, 9),
            bits("c", Kind::BitsBe, 2),
        ]);
        let le = once(vec![
            bits("c", Kind::BitsLe, 2),
            bits("b", Kind::BitsLe, 9),
            bits("a", Kind::BitsLe, 5),
        ]);
        assert_eq!(
            rows(&be, &[0xab, 0xcd]).unwrap(),
            [[Int(21), Int(243), Int(1)]]
        );
        assert_eq!(
            rows(&le, &[0xcd, 0xab]).unwrap(),
            [[Int(1), Int(243), Int(21)]]
        );
        let mut mixed = once(vec![
            bits("bit", Kind::BitsBe, 1),
            bits("n", Kind::BitsLe, 4),
            field("end", Kind::U1),
        ]);
        assert!(rows(&mixed, &[0x80, 0x2a, 0xff]).is_err());
        mixed.row[1].align = true;
        assert_eq!(
            rows(&mixed, &[0x80, 0x2a, 0xff]).unwrap(),
            [[Bool(true), Int(10), Int(255)]]
        );
        let mut stream = once(vec![bits("n", Kind::BitsLe, 2)]);
        stream.repeat = Repeat::Eos as i32;
        assert_eq!(
            rows(&stream, &[0xe4]).unwrap(),
            [[Int(0)], [Int(1)], [Int(2)], [Int(3)]]
        );
        stream.row[0].align = true;
        assert_eq!(rows(&stream, &[0xe4]).unwrap(), [[Int(0)]]);
        assert!(rows(&once(vec![bits("x", Kind::BitsBe, 64)]), &[255; 8]).is_err());
    }
    #[test]
    fn broadcast_text_is_charged_for_every_output_row() {
        let layout = RecordInput {
            prefix: vec![
                RecordField {
                    hidden: true,
                    contents: b"LO".to_vec(),
                    ..field("magic", Kind::Bytes)
                },
                RecordField {
                    hidden: true,
                    ..field("count", Kind::U1)
                },
                RecordField {
                    terminator: Some(0),
                    ..field("title", Kind::Utf8)
                },
            ],
            row: vec![RecordField {
                size: expr(&[Integer(1)]),
                ..field("raw", Kind::Bytes)
            }],
            repeat: Repeat::Count as i32,
            count: expr(&[Field(1)]),
            ..Default::default()
        };
        let data = b"LO\x02ab\0\x10\xff";
        assert_eq!(
            rows(&layout, data).unwrap(),
            [
                [Text("ab".into()), Text("10".into())],
                [Text("ab".into()), Text("ff".into())],
            ]
        );
        assert!(visit(&layout, data, 2, 8, &mut |_| Ok(())).is_ok());
        assert!(visit(&layout, data, 2, 7, &mut |_| Ok(())).is_err());
        assert!(visit(&layout, data, 1, 8, &mut |_| panic!("count exceeds limit")).is_err());
        assert!(rows(&layout, b"LO\0a\0").unwrap().is_empty());
        for invalid in [b"LA\0a\0".as_slice(), b"LO\0a", b"LO\0\xff\0", b"LO\0a\0x"] {
            assert!(rows(&layout, invalid).is_err());
        }
    }

    #[test]
    fn byte_sizes_delimiters_and_encodings_are_strict() {
        let mut layout = once(vec![
            field("length", Kind::S1),
            RecordField {
                size: expr(&[Field(0)]),
                pad_right: Some(32),
                terminator: Some(0),
                ..field("text", Kind::Ascii)
            },
            RecordField {
                size_eos: true,
                ..field("raw", Kind::Bytes)
            },
        ]);
        for bytes in [b"\x04hi  !", b"\x04hi\0x!"] {
            assert_eq!(
                rows(&layout, bytes).unwrap(),
                [[Int(4), Text("hi".into()), Text("21".into())]]
            );
        }
        for invalid in [b"\x04\xc3\xa9 x".as_slice(), b"\x04xy", b"\xff"] {
            assert!(rows(&layout, invalid).is_err());
        }
        layout.row[1].size = expr(&[Integer(i64::MAX)]);
        assert!(rows(&layout, &[0]).is_err());
    }

    #[test]
    fn conditional_slots_and_until_are_evaluated_in_row_order() {
        let layout = RecordInput {
            row: vec![
                field("flag", Kind::U1),
                RecordField {
                    value: expr(&[Field(0), Integer(1), Op(RecordOp::Eq as i32)]),
                    ..field("present", Kind::Value)
                },
                RecordField {
                    when: expr(&[Field(1)]),
                    valid: expr(&[
                        Op(RecordOp::Current as i32),
                        Integer(3),
                        Op(RecordOp::Lt as i32),
                    ]),
                    ..field("x", Kind::U1)
                },
                RecordField {
                    value: expr(&[Field(1), Field(2), Integer(-1), Op(RecordOp::Choose as i32)]),
                    ..field("computed", Kind::Value)
                },
            ],
            repeat: Repeat::Until as i32,
            until: expr(&[Field(0), Integer(0), Op(RecordOp::Eq as i32)]),
            ..Default::default()
        };
        let columns = validate(&layout).unwrap().columns;
        assert_eq!(columns[2].1, Scalar::I32.column(true));
        assert_eq!(columns[3].1, Scalar::I64.column(false));
        assert_eq!(
            rows(&layout, &[1, 2, 0]).unwrap(),
            [
                [Int(1), Bool(true), Int(2), Int(2)],
                [Int(0), Bool(false), Null, Int(-1)],
            ]
        );
        for invalid in [b"".as_slice(), &[1, 3, 0], &[1, 2], &[0, 0]] {
            assert!(rows(&layout, invalid).is_err());
        }
    }

    fn group(name: &str, children: u32) -> RecordField {
        RecordField {
            hidden: true,
            children,
            ..field(name, Kind::Group)
        }
    }

    #[test]
    fn groups_obey_local_bounds_positions_and_parent_padding() {
        let layout = once(vec![
            field("n", Kind::U1),
            RecordField {
                size: expr(&[Field(0)]),
                ..group("packet", 5)
            },
            field("tag", Kind::U1),
            RecordField {
                size: expr(&[Integer(1)]),
                ..group("payload", 1)
            },
            RecordField {
                value: expr(&[Op(RecordOp::Length as i32)]),
                ..field("inner_size", Kind::Value)
            },
            RecordField {
                value: expr(&[Op(RecordOp::Position as i32)]),
                ..field("offset", Kind::Value)
            },
            field("last", Kind::U1),
            field("tail", Kind::U1),
        ]);
        let data = [4, 1, 2, 3, 4, 5];
        assert_eq!(
            rows(&layout, &data).unwrap(),
            [[Int(4), Int(1), Int(1), Int(2), Int(3), Int(5)]]
        );
        // A short substream cannot borrow an available byte from the parent.
        assert!(rows(&layout, &[2, 1, 2, 3, 5]).is_err());
        assert!(rows(&layout, &[9, 1, 2, 3, 5]).is_err());
        let mut rest = layout;
        rest.row[3].size = None;
        rest.row[3].size_eos = true;
        assert!(rows(&rest, &data).is_err());
        rest.row[3].children = 3;
        assert_eq!(
            rows(&rest, &data).unwrap(),
            [[Int(4), Int(1), Int(3), Int(0), Int(2), Int(5)]]
        );
    }

    #[test]
    fn group_guard_skips_all_descendant_slots_but_only_emits_visible_columns() {
        let layout = once(vec![
            field("present", Kind::U1),
            RecordField {
                when: expr(&[Field(0), Integer(1), Op(RecordOp::Eq as i32)]),
                // A skipped group must not evaluate its size.
                size: expr(&[Integer(2), Field(0), Op(RecordOp::Div as i32)]),
                ..group("outer", 3)
            },
            group("inner", 2),
            RecordField {
                hidden: true,
                ..field("a", Kind::U1)
            },
            field("b", Kind::U1),
            field("tail", Kind::U1),
            RecordField {
                value: expr(&[Field(5)]),
                ..field("copy", Kind::Value)
            },
        ]);
        let input = verify_input(&encode(&layout).unwrap()).unwrap();
        assert_eq!(input.columns()[1].1, Scalar::I32.column(true));
        assert_eq!(input.columns()[2].1, Scalar::I32.column(false));
        assert_eq!(
            rows(&layout, &[0, 7]).unwrap(),
            [[Int(0), Null, Int(7), Int(7)]]
        );
        assert_eq!(
            rows(&layout, &[1, 6, 8, 9]).unwrap(),
            [[Int(1), Int(8), Int(9), Int(9)]]
        );
    }

    #[test]
    fn forged_group_spans_cannot_escape_the_verified_block() {
        let n = field("n", Kind::U1);
        let nested = |depth: u32| {
            let mut fields: Vec<_> = (1..=depth)
                .rev()
                .map(|i| group(&format!("g{i}"), i))
                .collect();
            fields.push(n.clone());
            once(fields)
        };
        let max = nested(MAX_GROUP_DEPTH as u32);
        assert_eq!(rows(&max, &[7]).unwrap(), [[Int(7)]]);
        for layout in [
            nested(MAX_GROUP_DEPTH as u32 + 1),
            once(vec![group("g", u32::MAX), n.clone()]),
            once(vec![group("g", 0), n.clone()]),
            once(vec![group("g", 1), group("h", 1), n.clone()]),
            RecordInput {
                prefix: vec![group("g", 1)],
                ..once(vec![n.clone()])
            },
            once(vec![
                RecordField {
                    hidden: false,
                    ..group("g", 1)
                },
                n.clone(),
            ]),
            once(vec![
                RecordField {
                    terminator: Some(0),
                    ..group("g", 1)
                },
                n.clone(),
            ]),
            once(vec![
                RecordField {
                    children: 1,
                    ..n.clone()
                },
                field("extra", Kind::U1),
            ]),
            once(vec![
                group("g", 1),
                RecordField {
                    when: expr(&[Field(0)]),
                    ..n.clone()
                },
            ]),
        ] {
            let wire = read_plan(
                [("n".into(), Scalar::I32.column(false))].into_iter(),
                layout.encode_to_vec(),
                "loom".into(),
                URL,
            )
            .encode_to_vec();
            assert!(verify_input(&wire).is_err(), "accepted {layout:?}");
        }
    }

    #[test]
    fn eos_requires_a_complete_first_row_even_after_a_prefix() {
        let mut layout = RecordInput {
            row: vec![field("x", Kind::U2le)],
            repeat: Repeat::Eos as i32,
            ..Default::default()
        };
        assert_eq!(rows(&layout, &[]).unwrap_err(), "incomplete input row");
        assert!(rows(&layout, &[1]).is_err());
        assert!(rows(&layout, &[1, 2, 3]).is_err());
        assert_eq!(rows(&layout, &[1, 2]).unwrap(), [[Int(513)]]);

        layout.prefix = vec![field("header", Kind::U1)];
        assert_eq!(rows(&layout, &[9]).unwrap_err(), "incomplete input row");
        assert!(rows(&layout, &[9, 1]).is_err());
        assert_eq!(rows(&layout, &[9, 1, 2]).unwrap(), [[Int(9), Int(513)]]);

        // A prefix can leave enough bits for a complete unaligned first row.
        for f in [&mut layout.prefix[0], &mut layout.row[0]] {
            f.kind = Kind::BitsBe as i32;
            f.bits = 4;
        }
        assert_eq!(rows(&layout, &[0xab]).unwrap(), [[Int(10), Int(11)]]);
        layout.row[0].align = true;
        assert_eq!(rows(&layout, &[0xab]).unwrap_err(), "incomplete input row");
    }

    #[test]
    fn prepared_input_reuses_lazy_expressions_and_resets_after_errors() {
        use RecordOp::*;
        let layout = RecordInput {
            prefix: vec![RecordField {
                hidden: true,
                valid: expr(&[Op(Current as i32), Integer(3), Op(Le as i32)]),
                ..field("n", Kind::U1)
            }],
            row: vec![
                field("x", Kind::U1),
                RecordField {
                    // x == 0 ? _index : 12 / (x - 1)
                    value: expr(&[
                        Field(1),
                        Integer(0),
                        Op(Eq as i32),
                        Op(Index as i32),
                        Integer(12),
                        Field(1),
                        Integer(1),
                        Op(Sub as i32),
                        Op(Div as i32),
                        Op(Choose as i32),
                    ]),
                    valid: expr(&[Op(Current as i32), Integer(0), Op(Ge as i32)]),
                    ..field("y", Kind::Value)
                },
            ],
            repeat: Repeat::Count as i32,
            count: expr(&[Field(0), Integer(0), Op(Add as i32)]),
            ..Default::default()
        };
        let bytes = encode(&layout).unwrap();
        let input = verify_input(&bytes).unwrap();
        // Both arms contribute to the static step and capability checks.
        assert_eq!(input.step_cost(), (7, 15));
        assert_eq!(
            input.operations().collect::<Vec<_>>(),
            [Current, Le, Current, Ge, Eq, Index, Sub, Div, Choose, Add]
        );
        let run = |data: &[u8]| {
            let mut out = Vec::new();
            input.visit(data, 3, 0, |row| {
                out.push(row.to_vec());
                Ok(())
            })?;
            Ok::<_, String>(out)
        };
        assert!(run(&[2, 0, 1]).unwrap_err().contains("division by zero"));
        assert_eq!(
            run(&[3, 3, 0, 4]).unwrap(),
            [[Int(3), Int(6)], [Int(0), Int(1)], [Int(4), Int(4)],]
        );
        assert!(run(&[0]).unwrap().is_empty());
        assert!(run(&[0, 7]).is_err());
        assert!(run(&[4]).unwrap_err().contains("validation failed"));
        assert_eq!(run(&[1, 0]).unwrap(), [[Int(0), Int(0)]]);
        assert_eq!(encode(input.layout()).unwrap(), bytes);
    }

    #[test]
    fn zero_progress_and_output_failures_stop_iteration() {
        let mut layout = once(vec![field("x", Kind::U1)]);
        layout.repeat = Repeat::Eos as i32;
        assert_eq!(
            visit(&layout, &[1, 2], 5, 8, &mut |_| Err("stop".into())).unwrap_err(),
            "stop"
        );
        layout.row[0].when = expr(&[Op(RecordOp::False as i32)]);
        assert!(visit(&layout, &[0], 100, 0, &mut |_| panic!("no progress")).is_err());
        layout.row[0] = RecordField {
            size: expr(&[Integer(0)]),
            ..field("x", Kind::Ascii)
        };
        assert!(rows(&layout, &[0]).is_err());
        layout.row[0] = RecordField {
            value: expr(&[Integer(0)]),
            ..field("x", Kind::Value)
        };
        assert!(validate(&layout).is_err());
    }
}
