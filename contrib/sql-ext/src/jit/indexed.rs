use super::*;
use loom_ir_core::indexed::{Kind, Plan};

pub(super) fn scan(
    plan: &Plan,
    columns: &[usize],
    read: &substrait_prost::ReadRel,
    e: &mut Emitter,
) -> Result<(usize, Vec<Slot>)> {
    let types = &read
        .base_schema
        .as_ref()
        .and_then(|schema| schema.r#struct.as_ref())
        .context("missing Indexed schema")?
        .types;
    ensure!(
        types.len() == plan.fields.len() && !columns.is_empty(),
        "Indexed JIT requires at least one referenced column"
    );
    let mut required = vec![false; plan.fields.len()];
    for &column in columns {
        *required.get_mut(column).ok_or(Unsupported)? = true;
    }
    let stride = row_width(plan, columns)?;
    let base = e.temp(format!("mul i64 %i, {stride}"));
    let mut offset = 0usize;
    let mut fields = Vec::with_capacity(plan.fields.len());
    for (index, (field, ty)) in plan.fields.iter().zip(types).enumerate() {
        if !required[index] {
            fields.push(Slot {
                value: "0".into(),
                ty: SlotType::SkippedBytes,
                required: true,
            });
            continue;
        }
        ensure!(
            !field.nullable && field.dimension == 0,
            "Indexed JIT requires required scalar fields"
        );
        let width = match field.kind {
            Kind::I32 => 4,
            Kind::I64 => 8,
            _ => return Err(Unsupported.into()),
        };
        let position = e.temp(format!("add i64 {base}, {offset}"));
        let address = e.temp(format!("getelementptr i8, ptr %data, i64 {position}"));
        let native = format!("i{}", width * 8);
        let mut value = e.temp(format!("load {native}, ptr {address}, align 1"));
        if cfg!(target_endian = "big") {
            value = e.temp(format!(
                "call {native} @llvm.bswap.{native}({native} {value})"
            ));
        }
        if width == 4 {
            value = e.temp(format!("sext i32 {value} to i64"));
        }
        fields.push(Slot {
            value,
            ty: e.narrow_type(ty)?,
            required: e.required_type(ty),
        });
        offset += width;
    }
    ensure!(offset == stride, "Indexed packed stride mismatch");
    Ok((offset, fields))
}

fn row_width(plan: &Plan, columns: &[usize]) -> Result<usize> {
    columns.iter().try_fold(0usize, |total, &column| {
        let field = plan.fields.get(column).ok_or(Unsupported)?;
        let width = match field.kind {
            Kind::I32 => 4,
            Kind::I64 => 8,
            _ => return Err(Unsupported.into()),
        };
        total
            .checked_add(width)
            .context("Indexed row width overflow")
    })
}
