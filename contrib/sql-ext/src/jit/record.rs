//! Lower verified fixed-stride fields directly into the SQL loop. Field names
//! are diagnostics only. Typed records retain independent scalar and text reads.
use super::*;
use emit::TextEncoding;
use loom_substrait_scan::record::{
    record_field::Kind, record_input::Repeat, record_term::Kind as Term, FixedField, Input,
};

pub(super) const TEXT_INVALID: i32 = 16_384;
pub(super) const TEXT_LIMIT: i32 = 16_385;

pub(super) const INTRINSICS: &str = r#"
declare i16 @llvm.bswap.i16(i16)
declare i32 @llvm.bswap.i32(i32)
declare i64 @llvm.bswap.i64(i64)

; Return zero for valid text and one for invalid ASCII/UTF-8 or a negative size.
define internal i32 @loom_sql_text_validate(ptr %text, i64 %n, i64 %encoding) {
entry:
  %negative = icmp slt i64 %n, 0
  br i1 %negative, label %invalid, label %raw_check
raw_check:
  %raw = icmp eq i64 %encoding, 2
  br i1 %raw, label %valid, label %loop
loop:
  %i = phi i64 [ 0, %raw_check ], [ %next, %advance ]
  %done = icmp uge i64 %i, %n
  br i1 %done, label %valid, label %first
first:
  %p = getelementptr i8, ptr %text, i64 %i
  %byte = load i8, ptr %p, align 1
  %b = zext i8 %byte to i32
  %is_ascii = icmp ult i32 %b, 128
  br i1 %is_ascii, label %one, label %multi
one:
  br label %advance
multi:
  %ascii_reject = icmp eq i64 %encoding, 1
  br i1 %ascii_reject, label %invalid, label %class
class:
  %c2 = icmp uge i32 %b, 194
  %df = icmp ule i32 %b, 223
  %two = and i1 %c2, %df
  %e0 = icmp uge i32 %b, 224
  %ef = icmp ule i32 %b, 239
  %three = and i1 %e0, %ef
  %f0 = icmp uge i32 %b, 240
  %f4 = icmp ule i32 %b, 244
  %four = and i1 %f0, %f4
  %two_or_three = or i1 %two, %three
  %known = or i1 %two_or_three, %four
  br i1 %known, label %bounds, label %invalid
bounds:
  %needed_three = select i1 %three, i64 3, i64 4
  %needed = select i1 %two, i64 2, i64 %needed_three
  %left = sub i64 %n, %i
  %enough = icmp uge i64 %left, %needed
  br i1 %enough, label %second, label %invalid
second:
  %second_index = add i64 %i, 1
  %second_ptr = getelementptr i8, ptr %text, i64 %second_index
  %second_byte = load i8, ptr %second_ptr, align 1
  %s = zext i8 %second_byte to i32
  %s_lo = icmp uge i32 %s, 128
  %s_hi = icmp ule i32 %s, 191
  %continuation = and i1 %s_lo, %s_hi
  br i1 %continuation, label %special, label %invalid
special:
  %is_e0 = icmp eq i32 %b, 224
  %e0_ok = icmp uge i32 %s, 160
  %e0_not_ok = xor i1 %e0_ok, true
  %e0_bad = and i1 %is_e0, %e0_not_ok
  %is_ed = icmp eq i32 %b, 237
  %ed_ok = icmp ule i32 %s, 159
  %ed_not_ok = xor i1 %ed_ok, true
  %ed_bad = and i1 %is_ed, %ed_not_ok
  %is_f0 = icmp eq i32 %b, 240
  %f0_ok = icmp uge i32 %s, 144
  %f0_not_ok = xor i1 %f0_ok, true
  %f0_bad = and i1 %is_f0, %f0_not_ok
  %is_f4 = icmp eq i32 %b, 244
  %f4_ok = icmp ule i32 %s, 143
  %f4_not_ok = xor i1 %f4_ok, true
  %f4_bad = and i1 %is_f4, %f4_not_ok
  %special_1 = or i1 %e0_bad, %ed_bad
  %special_2 = or i1 %f0_bad, %f4_bad
  %special_bad = or i1 %special_1, %special_2
  br i1 %special_bad, label %invalid, label %third_check
third_check:
  br i1 %two, label %advance, label %third
third:
  %third_index = add i64 %i, 2
  %third_ptr = getelementptr i8, ptr %text, i64 %third_index
  %third_byte = load i8, ptr %third_ptr, align 1
  %t = zext i8 %third_byte to i32
  %t_lo = icmp uge i32 %t, 128
  %t_hi = icmp ule i32 %t, 191
  %t_ok = and i1 %t_lo, %t_hi
  br i1 %t_ok, label %fourth_check, label %invalid
fourth_check:
  br i1 %three, label %advance, label %fourth
fourth:
  %fourth_index = add i64 %i, 3
  %fourth_ptr = getelementptr i8, ptr %text, i64 %fourth_index
  %fourth_byte = load i8, ptr %fourth_ptr, align 1
  %f = zext i8 %fourth_byte to i32
  %f_lo = icmp uge i32 %f, 128
  %f_hi = icmp ule i32 %f, 191
  %f_ok = and i1 %f_lo, %f_hi
  br i1 %f_ok, label %advance, label %invalid
advance:
  %step = phi i64 [ 1, %one ], [ %needed, %third_check ], [ %needed, %fourth_check ], [ %needed, %fourth ]
  %next = add i64 %i, %step
  br label %loop
invalid:
  ret i32 1
valid:
  ret i32 0
}

; Copy validated text, or lower-case hexadecimal for raw bytes. Negative returns
; distinguish invalid input (-1) from an insufficient destination budget (-2).
define internal i64 @loom_sql_text_copy(ptr %dst, i64 %cap, ptr %src, i64 %n, i64 %encoding) {
entry:
  %valid = call i32 @loom_sql_text_validate(ptr %src, i64 %n, i64 %encoding)
  %invalid = icmp ne i32 %valid, 0
  br i1 %invalid, label %bad_text, label %size
size:
  %raw = icmp eq i64 %encoding, 2
  %too_large = icmp ugt i64 %n, 4611686018427387903
  %overflow = and i1 %raw, %too_large
  br i1 %overflow, label %bad_budget, label %capacity
capacity:
  %double = mul i64 %n, 2
  %encoded = select i1 %raw, i64 %double, i64 %n
  %small = icmp slt i64 %cap, %encoded
  br i1 %small, label %bad_budget, label %loop
loop:
  %i = phi i64 [ 0, %capacity ], [ %next, %body ]
  %done = icmp uge i64 %i, %n
  br i1 %done, label %finish, label %read
read:
  %src_ptr = getelementptr i8, ptr %src, i64 %i
  %byte = load i8, ptr %src_ptr, align 1
  br i1 %raw, label %hex, label %plain
plain:
  %plain_ptr = getelementptr i8, ptr %dst, i64 %i
  store i8 %byte, ptr %plain_ptr, align 1
  br label %body
hex:
  %b = zext i8 %byte to i32
  %high = lshr i32 %b, 4
  %low = and i32 %b, 15
  %high_alpha = icmp ugt i32 %high, 9
  %low_alpha = icmp ugt i32 %low, 9
  %high_base = select i1 %high_alpha, i32 87, i32 48
  %low_base = select i1 %low_alpha, i32 87, i32 48
  %high_char = add i32 %high, %high_base
  %low_char = add i32 %low, %low_base
  %out_index = mul i64 %i, 2
  %out_next = add i64 %out_index, 1
  %high_ptr = getelementptr i8, ptr %dst, i64 %out_index
  %low_ptr = getelementptr i8, ptr %dst, i64 %out_next
  %high_store = trunc i32 %high_char to i8
  %low_store = trunc i32 %low_char to i8
  store i8 %high_store, ptr %high_ptr, align 1
  store i8 %low_store, ptr %low_ptr, align 1
  br label %body
body:
  %next = add i64 %i, 1
  br label %loop
finish:
  ret i64 %encoded
bad_text:
  ret i64 -1
bad_budget:
  ret i64 -2
}

; Compare the SQL text representation, including hexadecimal expansion of raw
; bytes. Invalid text compares unequal; record scans reject it before this call.
define internal i1 @loom_sql_text_equal(ptr %a, i64 %an, i64 %ae, ptr %b, i64 %bn, i64 %be) {
entry:
  %a_status = call i32 @loom_sql_text_validate(ptr %a, i64 %an, i64 %ae)
  %b_status = call i32 @loom_sql_text_validate(ptr %b, i64 %bn, i64 %be)
  %a_invalid = icmp ne i32 %a_status, 0
  %b_invalid = icmp ne i32 %b_status, 0
  %invalid = or i1 %a_invalid, %b_invalid
  br i1 %invalid, label %different, label %size
size:
  %ar = icmp eq i64 %ae, 2
  %br = icmp eq i64 %be, 2
  %a_over = icmp ugt i64 %an, 4611686018427387903
  %b_over = icmp ugt i64 %bn, 4611686018427387903
  %a_bad = and i1 %ar, %a_over
  %b_bad = and i1 %br, %b_over
  %overflow = or i1 %a_bad, %b_bad
  br i1 %overflow, label %different, label %length
length:
  %ad = mul i64 %an, 2
  %bd = mul i64 %bn, 2
  %al = select i1 %ar, i64 %ad, i64 %an
  %bl = select i1 %br, i64 %bd, i64 %bn
  %same_length = icmp eq i64 %al, %bl
  br i1 %same_length, label %loop, label %different
loop:
  %i = phi i64 [ 0, %length ], [ %next, %next_block ]
  %done = icmp uge i64 %i, %al
  br i1 %done, label %same, label %read_a
read_a:
  %ai_raw = lshr i64 %i, 1
  %ai_plain = add i64 %i, 0
  %ai = select i1 %ar, i64 %ai_raw, i64 %ai_plain
  %ap = getelementptr i8, ptr %a, i64 %ai
  %av = load i8, ptr %ap, align 1
  %a_byte = zext i8 %av to i32
  br label %encode_a
encode_a:
  %a_odd = trunc i64 %i to i1
  %a_shift = select i1 %a_odd, i32 0, i32 4
  %a_shifted = lshr i32 %a_byte, %a_shift
  %a_nibble = and i32 %a_shifted, 15
  %a_alpha = icmp ugt i32 %a_nibble, 9
  %a_base = select i1 %a_alpha, i32 87, i32 48
  %a_hex = add i32 %a_nibble, %a_base
  %a_encoded = select i1 %ar, i32 %a_hex, i32 %a_byte
  br label %read_b
read_b:
  %bi_raw = lshr i64 %i, 1
  %bi_plain = add i64 %i, 0
  %bi = select i1 %br, i64 %bi_raw, i64 %bi_plain
  %bp = getelementptr i8, ptr %b, i64 %bi
  %bv = load i8, ptr %bp, align 1
  %b_byte = zext i8 %bv to i32
  %b_odd = trunc i64 %i to i1
  %b_shift = select i1 %b_odd, i32 0, i32 4
  %b_shifted = lshr i32 %b_byte, %b_shift
  %b_nibble = and i32 %b_shifted, 15
  %b_alpha = icmp ugt i32 %b_nibble, 9
  %b_base = select i1 %b_alpha, i32 87, i32 48
  %b_hex = add i32 %b_nibble, %b_base
  %b_encoded = select i1 %br, i32 %b_hex, i32 %b_byte
  %same_byte = icmp eq i32 %a_encoded, %b_encoded
  br i1 %same_byte, label %next_block, label %different
next_block:
  %next = add i64 %i, 1
  br label %loop
same:
  ret i1 true
different:
  ret i1 false
}
"#;

// Status 0 is success, 1 is SQL overflow. Other statuses identify a field
// by its one-based index plus one, negated for an unsigned conversion error.
// On failure the first output word is available to report the row index.
pub(super) fn guard(e: &mut Emitter, bad: &str, code: i32) {
    let unique = e.unique();
    e.body.push_str(&format!(
        "  br i1 {bad}, label %invalid{code}_{unique}, label %valid{code}_{unique}\n\
         invalid{code}_{unique}:\n  store i64 %i, ptr %out, align 8\n  ret i32 {code}\n\
         valid{code}_{unique}:\n"
    ));
}

pub(super) fn failure(layout: &FixedLayout, code: i32, row: usize) -> Result<()> {
    let index = code.unsigned_abs() as usize;
    let field = index
        .checked_sub(2)
        .and_then(|i| layout.fields.get(i))
        .context("invalid JIT status")?;
    let reason = if code < 0 {
        "unsigned value exceeds i64"
    } else {
        "record validation failed"
    };
    bail!("record {row} field {}: {reason}", field.name)
}

pub(super) fn scan(layout: &FixedLayout, e: &mut Emitter) -> Result<Vec<Slot>> {
    let mut fields = Vec::new();
    let base = e.temp(format!("mul i64 %i, {}", layout.stride));
    for (i, field) in layout.fields.iter().enumerate() {
        ensure_extent(field.offset, field.width, layout.stride)?;
        let offset = e.temp(format!("add i64 {base}, {}", field.offset));
        let value = integer(e, field, &offset, i32::try_from(i)? + 2);
        if let Some(output) = field.output {
            ensure!(output == fields.len(), "invalid fixed record column");
            let ty = if field.wide {
                SlotType::RequiredBigInt
            } else {
                SlotType::Integer
            };
            fields.push(Slot {
                value,
                ty,
                required: true,
            });
        }
    }
    Ok(fields)
}

fn ensure_extent(offset: usize, width: usize, stride: usize) -> Result<()> {
    ensure!(
        (width == 0 || matches!(width, 1 | 2 | 4 | 8))
            && offset.checked_add(width).is_some_and(|end| end <= stride),
        "invalid fixed record extent"
    );
    Ok(())
}

// The caller proves the entire extent, statically or via a dominating guard.
pub(super) fn integer(e: &mut Emitter, field: &FixedField, offset: &str, code: i32) -> String {
    let ty = format!("i{}", field.width * 8);
    let addr = e.temp(format!("getelementptr i8, ptr %data, i64 {offset}"));
    let mut value = e.temp(format!("load {ty}, ptr {addr}, align 1"));
    if field.width > 1 && field.big_endian != cfg!(target_endian = "big") {
        value = e.temp(format!("call {ty} @llvm.bswap.{ty}({ty} {value})"));
    }
    if field.width < 8 {
        let extend = if field.signed { "sext" } else { "zext" };
        value = e.temp(format!("{extend} {ty} {value} to i64"));
    } else if !field.signed {
        let high_bit = e.test("slt", &value, "0");
        guard(e, &high_bit, -code);
    }
    // Validate even hidden and unselected fields before any SQL filter.
    let below = field.min.map(|n| e.test("slt", &value, &n.to_string()));
    let above = field.max.map(|n| e.test("sgt", &value, &n.to_string()));
    let bad = match (below, above) {
        (Some(lo), Some(hi)) => Some(e.temp(format!("or i1 {lo}, {hi}"))),
        (one, other) => one.or(other),
    };
    if let Some(bad) = bad {
        guard(e, &bad, code);
    }
    value
}

#[derive(Clone, Debug)]
pub(super) struct TypedLayout {
    pub stride: usize,
    pub fields: Vec<TypedField>,
    pub row_steps: usize,
    pub text_bytes: usize,
    pub max_bytes: usize,
}

#[derive(Clone, Debug)]
pub(super) struct TypedField {
    offset: usize,
    output: Option<usize>,
    name: String,
    kind: TypedKind,
}

#[derive(Clone, Debug)]
enum TypedKind {
    Integer(FixedField),
    Float { width: usize, big_endian: bool },
    Text { len: usize, encoding: TextEncoding },
}

impl TypedLayout {
    pub fn rows(&self, data_len: usize, max_steps: usize) -> Result<usize, String> {
        if data_len > self.max_bytes {
            return Err("record input exceeds byte budget".into());
        }
        if data_len == 0 {
            return Err("incomplete input row".into());
        }
        if self.stride == 0 || !data_len.is_multiple_of(self.stride) {
            return Err("truncated record".into());
        }
        let rows = data_len / self.stride;
        let max_rows = (program::MAX_ROWS as usize).min(self.max_bytes / self.stride);
        if rows > max_rows {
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

    pub fn failure(&self, code: i32, row: usize) -> Result<()> {
        if code == TEXT_INVALID {
            bail!("record {row}: invalid UTF-8 or ASCII text")
        }
        if code == TEXT_LIMIT {
            bail!("record text or materialization byte budget exceeded")
        }
        let index = code.unsigned_abs() as usize;
        let field = index
            .checked_sub(2)
            .and_then(|i| self.fields.get(i))
            .context("invalid JIT status")?;
        let reason = if code < 0 {
            "unsigned value exceeds i64"
        } else if matches!(field.kind, TypedKind::Float { .. }) {
            "non-finite floating-point value"
        } else {
            "record validation failed"
        };
        bail!("record {row} field {}: {reason}", field.name)
    }
}

pub(super) fn typed_layout(input: &Input) -> Option<TypedLayout> {
    let layout = input.layout();
    if !layout.prefix.is_empty() || layout.repeat() != Repeat::Eos {
        return None;
    }
    let mut fields = Vec::with_capacity(layout.row.len());
    let mut stride = 0usize;
    let mut text_bytes = 0usize;
    let mut outputs = 0usize;
    for (index, wire) in layout.row.iter().enumerate() {
        if wire.kind() == Kind::Group
            && wire.when.is_none()
            && wire.size.is_none()
            && !wire.size_eos
        {
            continue;
        }
        if wire.when.is_some() {
            return None;
        }
        let output = (!wire.hidden).then_some(outputs);
        outputs += usize::from(!wire.hidden);
        if let Some(mut field) = input.integer_field(index) {
            field.offset = stride;
            field.output = output;
            stride = stride.checked_add(field.width)?;
            fields.push(TypedField {
                offset: field.offset,
                output,
                name: field.name.clone(),
                kind: TypedKind::Integer(field),
            });
            continue;
        }
        // Predicates that integer_field could not lower must be evaluated
        // in the cursor loop, including hidden text and float predicates.
        if wire.valid.is_some() {
            return None;
        }
        let (kind, width) = match wire.kind() {
            Kind::F4le => (
                TypedKind::Float {
                    width: 4,
                    big_endian: false,
                },
                4,
            ),
            Kind::F4be => (
                TypedKind::Float {
                    width: 4,
                    big_endian: true,
                },
                4,
            ),
            Kind::F8le => (
                TypedKind::Float {
                    width: 8,
                    big_endian: false,
                },
                8,
            ),
            Kind::F8be => (
                TypedKind::Float {
                    width: 8,
                    big_endian: true,
                },
                8,
            ),
            Kind::Bytes | Kind::Utf8 | Kind::Ascii => {
                if !wire.contents.is_empty()
                    || wire.terminator.is_some()
                    || wire.pad_right.is_some()
                    || wire.size_eos
                {
                    return None;
                }
                let [term] = wire.size.as_ref()?.terms.as_slice() else {
                    return None;
                };
                let Some(Term::Integer(len)) = term.kind else {
                    return None;
                };
                let len = usize::try_from(len).ok()?;
                let encoding = match wire.kind() {
                    Kind::Bytes => TextEncoding::Bytes,
                    Kind::Ascii => TextEncoding::Ascii,
                    _ => TextEncoding::Utf8,
                };
                if !wire.hidden {
                    text_bytes = text_bytes.checked_add(encoding.cost(len)?)?;
                }
                (TypedKind::Text { len, encoding }, len)
            }
            _ => return None,
        };
        stride = stride.checked_add(width)?;
        fields.push(TypedField {
            offset: stride - width,
            output,
            name: wire.name.clone(),
            kind,
        });
    }
    if stride == 0 {
        return None;
    }
    Some(TypedLayout {
        stride,
        text_bytes,
        fields,
        row_steps: input.step_cost().1,
        max_bytes: input.max_bytes(),
    })
}

pub(super) fn scan_typed(layout: &TypedLayout, e: &mut Emitter) -> Result<Vec<Slot>> {
    let mut fields = Vec::new();
    let base = e.temp(format!("mul i64 %i, {}", layout.stride));
    for (i, field) in layout.fields.iter().enumerate() {
        let code = i32::try_from(i)? + 2;
        let offset = e.temp(format!("add i64 {base}, {}", field.offset));
        let slot = match &field.kind {
            TypedKind::Integer(integer_field) => {
                ensure_extent(field.offset, integer_field.width, layout.stride)?;
                let value = integer(e, integer_field, &offset, code);
                Some(Slot {
                    ty: if integer_field.wide {
                        SlotType::RequiredBigInt
                    } else {
                        SlotType::Integer
                    },
                    value,
                    required: true,
                })
            }
            TypedKind::Float { width, big_endian } => {
                ensure_extent(field.offset, *width, layout.stride)?;
                let native = format!("i{}", width * 8);
                let address = e.temp(format!("getelementptr i8, ptr %data, i64 {offset}"));
                let mut bits = e.temp(format!("load {native}, ptr {address}, align 1"));
                if *big_endian != cfg!(target_endian = "big") {
                    bits = e.temp(format!(
                        "call {native} @llvm.bswap.{native}({native} {bits})"
                    ));
                }
                let value = if *width == 4 {
                    e.temp(format!("zext i32 {bits} to i64"))
                } else {
                    bits
                };
                let (exponent, magnitude) = if *width == 4 {
                    (2_139_095_040, 2_147_483_647)
                } else {
                    (9_218_868_437_227_405_312_u64 as i64, i64::MAX)
                };
                let exponent_bits = e.temp(format!("and i64 {value}, {exponent}"));
                let finite = e.test("ne", &exponent_bits, &exponent.to_string());
                let non_finite = e.temp(format!("xor i1 {finite}, true"));
                guard(e, &non_finite, code);
                let magnitude_bits = e.temp(format!("and i64 {value}, {magnitude}"));
                let nonzero = e.test("ne", &magnitude_bits, "0");
                let value = e.choose(&nonzero, &value, "0");
                Some(Slot {
                    value,
                    ty: if *width == 4 {
                        SlotType::Float32
                    } else {
                        SlotType::Float64
                    },
                    required: true,
                })
            }
            TypedKind::Text { len, encoding } => {
                ensure!(
                    field
                        .offset
                        .checked_add(*len)
                        .is_some_and(|end| end <= layout.stride),
                    "invalid fixed text extent"
                );
                let address = e.temp(format!("getelementptr i8, ptr %data, i64 {offset}"));
                let status = e.temp(format!(
                    "call i32 @loom_sql_text_validate(ptr {address}, i64 {len}, i64 {})",
                    encoding.code()
                ));
                let invalid = e.temp(format!("icmp ne i32 {status}, 0"));
                guard(e, &invalid, code);
                let ty = if *encoding == TextEncoding::Bytes {
                    SlotType::Bytes
                } else {
                    SlotType::Text
                };
                Some(e.text(
                    address,
                    len.to_string(),
                    *encoding,
                    encoding.cost(*len).context("record text size overflow")?,
                    ty,
                ))
            }
        };
        if let Some(output) = field.output {
            ensure!(output == fields.len(), "invalid typed record column");
            fields.push(slot.context("missing typed record value")?);
        }
    }
    Ok(fields)
}
