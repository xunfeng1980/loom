//! Generate an Indexed fixture for the DuckDB extension.
//!
//! Usage: cargo run -p loom-ffi --example make_fixture -- <host_path>
//!
//! Writes ten little-endian i32 values and an adjacent bound Substrait plan.

use loom_ir_core::indexed::{Field, Group, Kind, Plan, Span};
use loom_ir_core::sidecar::compute_chunk_hash;

fn main() {
    let host_path = std::env::args()
        .nth(1)
        .expect("usage: make_fixture <host_path>");
    let host: Vec<u8> = std::iter::repeat_n(42i32.to_le_bytes(), 10)
        .flatten()
        .collect();
    let plan = Plan {
        version: None,
        sources: vec![String::new()],
        fields: vec![Field {
            name: "id".into(),
            kind: Kind::I32,
            nullable: false,
            dimension: 0,
        }],
        groups: vec![Group {
            file: 0,
            rows: 10,
            columns: vec![vec![Span(Some(0), 4, 10, None)]],
        }],
    };
    let overlay = plan
        .overlay(vec![(host.len() as u64, compute_chunk_hash(&host))])
        .expect("valid Indexed fixture");

    std::fs::write(&host_path, &host).expect("write host");
    std::fs::write(
        format!("{host_path}.substrait"),
        overlay.encode().expect("encode Indexed sidecar"),
    )
    .expect("write sidecar");
    println!(
        "wrote {host_path} ({} bytes) + {host_path}.substrait",
        host.len()
    );
}
