use super::*;
use crate::indexed::{Extra, Group, Plan as Ranges, Span};

fn sample(width: u64) -> Ranges {
    Ranges {
        version: None,
        sources: vec![String::new()],
        fields: vec![Field {
            name: "payload".into(),
            kind: Kind::Binary,
            dimension: 0,
            nullable: false,
        }],
        groups: vec![Group {
            file: 0,
            rows: 1,
            columns: vec![vec![Span(Some(0), width, 1, None)]],
        }],
    }
}

fn legacy_plan() -> Plan {
    read_plan(
        std::iter::empty::<(String, Type)>(),
        vec![0],
        "legacy".into(),
        LEGACY_KERNEL,
    )
}

fn add_empty_bindings(plan: &mut Plan) {
    plan.advanced_extensions = Some(substrait_prost::extensions::AdvancedExtension {
        enhancement: Some(Any {
            type_url: BINDINGS.into(),
            value: wire::Bindings { inputs: vec![] }.encode_to_vec(),
        }),
        ..Default::default()
    });
    plan.expected_type_urls.push(BINDINGS.into());
}

fn edit_read(plan: &mut Plan) -> &mut ReadRel {
    let Some(plan_rel::RelType::Root(root)) = &mut plan.relations[0].rel_type else {
        unreachable!()
    };
    let Some(rel::RelType::Read(read)) = &mut root.input.as_mut().unwrap().rel_type else {
        unreachable!()
    };
    read
}

#[test]
fn rejects_old_wire_and_partial_plans() {
    let bytes = encode_indexed(&sample(3)).unwrap();
    for len in 0..bytes.len() {
        assert!(decode_indexed(&bytes[..len]).is_err(), "prefix {len}");
    }
    for legacy in [b"L2IR\x01\0".as_slice(), b"LIX1{}", b"\x06\0\0\0LIX1{}\0\0"] {
        assert!(decode_indexed(legacy).is_err());
        assert!(unbind(legacy).is_err());
        assert!(bind(legacy, &[]).is_err());
    }
}

#[test]
fn bare_and_bound_kernel_are_legacy_kernel() {
    let bare = legacy_plan().encode_to_vec();
    assert_eq!(decode_indexed(&bare).unwrap_err(), "legacy_kernel");
    assert_eq!(bind(&bare, &[]).unwrap_err(), "legacy_kernel");
    assert_eq!(
        crate::sidecar::SidecarOverlay {
            ir_bytes: bare.clone(),
            bindings: vec![],
        }
        .encode()
        .unwrap_err(),
        crate::sidecar::SidecarCodecError::Malformed("legacy_kernel".into())
    );
    assert!(plan::validate(&bare, 0, |_| Ok(()))
        .unwrap_err()
        .contains("legacy_kernel"));

    let mut bound = legacy_plan();
    add_empty_bindings(&mut bound);
    let bound = bound.encode_to_vec();
    assert!(is_bound(&bound));
    assert_eq!(unbind(&bound).unwrap_err(), "legacy_kernel");
    assert_eq!(
        crate::sidecar::SidecarOverlay::decode(&bound).unwrap_err(),
        crate::sidecar::SidecarCodecError::Malformed("legacy_kernel".into())
    );
    assert!(plan::validate(&bound, 0, |_| Ok(()))
        .unwrap_err()
        .contains("legacy_kernel"));
}

#[test]
fn bindings_are_mandatory_for_bound_reads_only() {
    let bare = encode_indexed(&sample(3)).unwrap();
    let bound = bind(&bare, &[]).unwrap();
    assert!(!is_bound(&bare));
    assert!(is_bound(&bound));
    assert!(unbind(&bare).is_err());
    assert!(decode_indexed(&bound).is_err());
    assert!(bind(&bound, &[]).is_err());
    assert_eq!(unbind(&bound).unwrap().0, bare);
    let mut p = Plan::decode(bound.as_slice()).unwrap();
    p.advanced_extensions
        .as_mut()
        .unwrap()
        .enhancement
        .as_mut()
        .unwrap()
        .type_url = "other".into();
    assert!(unbind(&p.encode_to_vec()).is_err());
}

#[test]
fn indexed_wire_preserves_nulls_split_vectors_and_fsst() {
    let mut ranges = Ranges {
        version: Some(6),
        sources: vec!["_versions/6.manifest".into(), "data/a.lance".into()],
        fields: vec![
            Field {
                name: "vector".into(),
                kind: Kind::F32,
                dimension: 2,
                nullable: true,
            },
            Field {
                name: "text".into(),
                kind: Kind::Utf8,
                dimension: 0,
                nullable: true,
            },
        ],
        groups: vec![Group {
            file: 1,
            rows: 2,
            columns: vec![
                vec![
                    Span(Some(0), 4, 1, Some(Extra::Tail(vec![(8, 4)]))),
                    Span(None, 0, 1, None),
                ],
                vec![Span(
                    Some(4000),
                    4,
                    2,
                    Some(Extra::Fsst {
                        table: 100,
                        ends: vec![1, 4],
                    }),
                )],
            ],
        }],
    };
    let bytes = encode_indexed(&ranges).unwrap();
    assert!(is_indexed(&bytes));
    assert_eq!(
        encode_indexed(&decode_indexed(&bytes).unwrap()).unwrap(),
        bytes
    );
    ranges.fields[0].nullable = false;
    let mut mismatched = index::plan(&ranges);
    edit_read(&mut mismatched).base_schema = read_table(&Plan::decode(bytes.as_slice()).unwrap())
        .unwrap()
        .base_schema
        .clone();
    assert!(decode_indexed(&mismatched.encode_to_vec()).is_err());
}

#[test]
fn rejects_inconsistent_schema_version_and_ignored_features() {
    let original = index::plan(&sample(3));
    let mut p = original.clone();
    p.version.as_mut().unwrap().minor_number += 1;
    assert!(decode_indexed(&p.encode_to_vec()).is_err());
    let mut p = original.clone();
    edit_read(&mut p).filter = Some(Default::default());
    assert!(decode_indexed(&p.encode_to_vec()).is_err());
    let mut p = original.clone();
    p.relations.push(original.relations[0].clone());
    assert!(decode_indexed(&p.encode_to_vec()).is_err());
}
