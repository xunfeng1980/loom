//! Deterministic fixtures using the standard typed Indexed physical plan.

use loom_ir_core::indexed::{Field, Group, Kind, Plan, Span};
use loom_ir_core::sidecar::{compute_chunk_hash, SidecarOverlay};

pub const INDEXED_TYPED_FIXTURE_BASENAME: &str = "typed-columns.bin";

#[derive(Debug)]
pub struct IndexedTypedFixture {
    pub plan: Plan,
    pub rows: u64,
    pub input: Vec<u8>,
    pub sidecar: Vec<u8>,
}

pub fn generate_indexed_typed_fixture() -> Result<IndexedTypedFixture, String> {
    let mut input = Vec::new();

    let id_offset = input.len() as u64;
    for value in [1i32, 2, 3, 4, 5] {
        input.extend_from_slice(&value.to_le_bytes());
    }

    let amount_offset = input.len() as u64;
    for value in [10i64, 20, 30, 40, 50] {
        input.extend_from_slice(&value.to_le_bytes());
    }

    let ratio_offset = input.len() as u64;
    for value in [1.5f64, 2.5, 3.5, 4.5, 5.5] {
        input.extend_from_slice(&value.to_le_bytes());
    }

    let score_offset = input.len() as u64;
    for value in [0.5f32, 1.5, 2.5, 3.5, 4.5] {
        input.extend_from_slice(&value.to_le_bytes());
    }

    let label_offset = input.len() as u64;
    input.extend_from_slice(b"alphagammadelta");

    let payload_offset = input.len() as u64;
    input.extend_from_slice(&[0, 1, 2, 3, 4, 5]);

    let plan = Plan {
        version: None,
        sources: vec![String::new()],
        fields: vec![
            field("id", Kind::I32, false),
            field("label", Kind::Utf8, true),
            field("amount", Kind::I64, false),
            field("ratio", Kind::F64, false),
            field("score", Kind::F32, false),
            field("payload", Kind::Binary, true),
        ],
        groups: vec![Group {
            file: 0,
            rows: 5,
            columns: vec![
                vec![Span(Some(id_offset), 4, 5, None)],
                vec![
                    Span(Some(label_offset), 5, 1, None),
                    Span(None, 0, 1, None),
                    Span(Some(label_offset + 5), 5, 2, None),
                    Span(None, 0, 1, None),
                ],
                vec![Span(Some(amount_offset), 8, 5, None)],
                vec![Span(Some(ratio_offset), 8, 5, None)],
                vec![Span(Some(score_offset), 4, 5, None)],
                vec![
                    Span(Some(payload_offset), 2, 1, None),
                    Span(None, 0, 1, None),
                    Span(Some(payload_offset + 2), 3, 1, None),
                    Span(Some(payload_offset + 5), 1, 1, None),
                    Span(None, 0, 1, None),
                ],
            ],
        }],
    };

    let overlay = plan.overlay(vec![(input.len() as u64, compute_chunk_hash(&input))])?;
    let sidecar = overlay.encode().map_err(|error| error.to_string())?;
    let decoded = SidecarOverlay::decode(&sidecar).map_err(|error| error.to_string())?;
    let (plan, rows) = Plan::verified(&decoded)?;

    Ok(IndexedTypedFixture {
        plan,
        rows,
        input,
        sidecar,
    })
}

fn field(name: &str, kind: Kind, nullable: bool) -> Field {
    Field {
        name: name.to_string(),
        kind,
        dimension: 0,
        nullable,
    }
}
