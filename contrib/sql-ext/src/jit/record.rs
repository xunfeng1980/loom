//! Lower the verifier's integer fields directly into the SQL loop. Field
//! names are used only in host diagnostics, never as LLVM identifiers.
use super::*;

pub(super) const INTRINSICS: &str = "\
declare i16 @llvm.bswap.i16(i16)
declare i32 @llvm.bswap.i32(i32)
declare i64 @llvm.bswap.i64(i64)
";

// Status 0 is success, 1 is SQL overflow. Other statuses identify a field
// by its one-based index plus one, negated for an unsigned conversion error.
// On failure the first output word is available to report the row index.
pub(super) fn guard(e: &mut Emitter, bad: &str, code: i32) {
    e.body.push_str(&format!(
        "  br i1 {bad}, label %invalid{code}, label %valid{code}\n\
         invalid{code}:\n  store i64 %i, ptr %out, align 8\n  ret i32 {code}\n\
         valid{code}:\n"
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
        // bind() proves n * stride == input.len() on every invocation.
        // Each unaligned load lies wholly within one such record.
        ensure!(
            matches!(field.width, 1 | 2 | 4 | 8)
                && field
                    .offset
                    .checked_add(field.width)
                    .is_some_and(|end| end <= layout.stride),
            "invalid fixed record extent"
        );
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

// The caller proves the entire extent, statically or via a dominating guard.
pub(super) fn integer(
    e: &mut Emitter,
    field: &loom_substrait_scan::record::FixedField,
    offset: &str,
    code: i32,
) -> String {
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
