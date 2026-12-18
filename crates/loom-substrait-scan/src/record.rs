//! A portable, path-free record reader. The device accepts only the checked
//! physical layout, never a schema document or executable decoder.
pub use super::wire::{
    record_field, record_input, record_term, RecordExpr, RecordField, RecordInput, RecordOp,
    RecordTerm,
};
pub use loom_ir_core::substrait::plan::RECORD_INPUT as URL;
use loom_ir_core::substrait::{detail, read_plan, read_table};
use prost::Message;
use substrait_prost::Type;

mod decode;
pub mod expression;
mod fixed;
pub use decode::RecordStream;
pub use fixed::{FixedField, FixedLayout};

const MAX_BYTES: usize = 64 << 20;

#[derive(Clone, Debug, PartialEq)]
pub enum Value {
    Null,
    Int(i64),
    Float(f32),
    Double(f64),
    Text(String),
    Bool(bool),
}

pub struct Input {
    layout: RecordInput,
    checked: decode::Checked,
}

pub fn encode(layout: &RecordInput) -> Result<Vec<u8>, String> {
    if layout.encoded_len() > super::MAX_BYTES {
        return Err("record layout exceeds 64 KiB".into());
    }
    let columns = decode::validate(layout)?.columns;
    let plan = read_plan(
        columns.into_iter(),
        layout.encode_to_vec(),
        "loom".into(),
        URL,
    );
    if plan.encoded_len() > super::MAX_BYTES {
        return Err("record plan exceeds 64 KiB".into());
    }
    Ok(plan.encode_to_vec())
}

pub fn verify_input(bytes: &[u8]) -> Result<Input, String> {
    verify_input_plan(&super::parse(bytes)?)
}

pub(super) fn verify_input_plan(plan: &substrait_prost::Plan) -> Result<Input, String> {
    let read = read_table(plan).ok_or("expected a single root read")?;
    let payload = &detail(read, URL)?.value;
    let layout = RecordInput::decode(payload.as_slice()).map_err(|e| e.to_string())?;
    if layout.encode_to_vec() != *payload {
        return Err("noncanonical or unknown record fields".into());
    }
    let checked = decode::validate(&layout)?;
    let producer = plan
        .version
        .as_ref()
        .ok_or("missing version")?
        .producer
        .clone();
    let expected = read_plan(
        checked.columns.iter().cloned(),
        payload.clone(),
        producer,
        URL,
    );
    if *plan != expected {
        return Err("record input schema differs from its verified layout".into());
    }
    Ok(Input { layout, checked })
}

impl Input {
    pub fn columns(&self) -> &[(String, Type)] {
        &self.checked.columns
    }
    pub fn layout(&self) -> &RecordInput {
        &self.layout
    }
    pub fn max_bytes(&self) -> usize {
        MAX_BYTES
    }
    /// Conservative costs for the header and each row. Count every field and
    /// term, including skipped branches, so bounds do not depend on predicates.
    pub fn step_cost(&self) -> (usize, usize) {
        self.checked.step_cost
    }
    pub fn operations(&self) -> impl Iterator<Item = RecordOp> + '_ {
        self.checked.operations()
    }
    /// Stream checked rows. Callers must discard partial output on any error.
    pub fn visit(
        &self,
        data: &[u8],
        max_rows: usize,
        max_text_bytes: usize,
        mut emit: impl FnMut(&[Value]) -> Result<(), String>,
    ) -> Result<(), String> {
        if data.len() > self.max_bytes() {
            return Err("record input exceeds byte budget".into());
        }
        decode::visit(
            &self.checked,
            data,
            max_rows.min(super::program::MAX_ROWS as usize),
            max_text_bytes.min(MAX_BYTES),
            &mut emit,
        )
    }
}
