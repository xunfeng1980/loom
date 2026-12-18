use loom_ir_core::{
    indexed::{Field, Group, Kind, Plan as IndexedPlan, Span},
    sidecar::{compute_chunk_hash, SidecarOverlay},
    substrait::{is_indexed, read_table},
};
use loom_substrait_scan::{
    record::{self, record_field, record_input, RecordField, RecordInput, Value},
    validate_portable_plan, PortableInput,
};
use prost::Message;
use substrait_prost::{r#type as ty, Plan};

#[test]
fn indexed_public_api_binds_schema_and_validates_ranges() {
    let host = 7_i32.to_le_bytes();
    let indexed = IndexedPlan {
        version: None,
        sources: vec![String::new()],
        fields: vec![Field {
            name: "id".into(),
            kind: Kind::I32,
            dimension: 0,
            nullable: false,
        }],
        groups: vec![Group {
            file: 0,
            rows: 1,
            columns: vec![vec![Span(Some(0), 4, 1, None)]],
        }],
    };
    assert_eq!(indexed.validate(&[host.len() as u64]), Ok(1));

    let overlay = indexed
        .overlay(vec![(host.len() as u64, compute_chunk_hash(&host))])
        .unwrap();
    assert!(is_indexed(&overlay.ir_bytes));
    let plan = Plan::decode(overlay.ir_bytes.as_slice()).unwrap();
    let schema = read_table(&plan).unwrap().base_schema.as_ref().unwrap();
    assert_eq!(schema.names, ["id"]);
    assert!(matches!(
        schema.r#struct.as_ref().unwrap().types[0].kind.as_ref(),
        Some(ty::Kind::I32(_))
    ));

    let encoded = overlay.encode().unwrap();
    let decoded = SidecarOverlay::decode(&encoded).unwrap();
    let (checked, rows) = IndexedPlan::verified(&decoded).unwrap();
    assert_eq!(rows, 1);
    assert_eq!(checked.fields[0].name, "id");
    assert_eq!(checked.groups[0].columns[0][0].0, Some(0));
}

#[test]
fn record_public_api_verifies_schema_and_decodes_input() {
    let layout = RecordInput {
        row: vec![RecordField {
            name: "id".into(),
            kind: record_field::Kind::S4le as i32,
            ..Default::default()
        }],
        repeat: record_input::Repeat::Once as i32,
        ..Default::default()
    };
    let bytes = record::encode(&layout).unwrap();
    let input = record::verify_input(&bytes).unwrap();
    assert_eq!(input.layout(), &layout);
    assert_eq!(input.columns().len(), 1);
    assert_eq!(input.columns()[0].0, "id");
    assert!(matches!(
        input.columns()[0].1.kind.as_ref(),
        Some(ty::Kind::I32(_))
    ));

    let mut rows = Vec::new();
    input
        .visit(&7_i32.to_le_bytes(), 1, 64, |row| {
            rows.push(row.to_vec());
            Ok(())
        })
        .unwrap();
    assert_eq!(rows, [vec![Value::Int(7)]]);

    let (_, portable) = validate_portable_plan(&bytes).unwrap();
    assert!(matches!(portable, Some(PortableInput::Record(_))));
}
