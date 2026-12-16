use super::*;
use crate::l2_core::L2DataType;
use crate::l2_core::{OutputBuilderCapability, ResourceBudget, ScalarExpr, ScalarValue};

fn minimal_program() -> L2CoreProgram {
    L2CoreProgram {
        artifact_version: 1,
        required_features: vec!["feat-a".to_string()],
        optional_features: vec!["feat-b".to_string()],
        capabilities: vec![Capability::OutputBuilder(OutputBuilderCapability {
            id: "out0".to_string(),
            arrow_type: L2DataType::Int32,
            nullable: false,
            max_events: 10,
        })],
        resource_budget: ResourceBudget {
            max_steps: 100,
            max_input_bytes_read: 0,
            max_scratch_bytes: 0,
            max_builder_events: 10,
            max_rows: 10,
            max_constraint_count: 64,
        },
        body: vec![L2CoreStmt::AppendValue {
            builder: "out0".to_string(),
            value: ScalarExpr::Const(ScalarValue::Int32(42)),
        }],
    }
}

#[test]
fn roundtrip_minimal() {
    let original = minimal_program();
    let bytes = encode_l2core_program(&original);
    let decoded = decode_l2core_program(&bytes).expect("decode must succeed");
    assert_eq!(original, decoded);
}

#[test]
fn reencode_stability() {
    let original = minimal_program();
    let bytes1 = encode_l2core_program(&original);
    let decoded = decode_l2core_program(&bytes1).unwrap();
    let bytes2 = encode_l2core_program(&decoded);
    assert_eq!(
        bytes1, bytes2,
        "encode-decode-reencode must be byte-identical"
    );
}

#[test]
fn hash_stability() {
    let p = minimal_program();
    let h1 = l2core_program_hash(&p);
    let h2 = l2core_program_hash(&p);
    assert_eq!(h1, h2, "same program must yield same hash");
    assert!(h1.starts_with("blake3:"));
}

#[test]
fn hash_distinguishes_different_programs() {
    let p1 = minimal_program();
    let mut p2 = minimal_program();
    p2.artifact_version = 2;
    assert_ne!(
        l2core_program_hash(&p1),
        l2core_program_hash(&p2),
        "different programs must yield different hashes"
    );
}

#[test]
fn complex_program_roundtrip() {
    let program = L2CoreProgram {
        artifact_version: 3,
        required_features: vec!["simd".to_string(), "wide".to_string()],
        optional_features: vec![],
        capabilities: vec![
            Capability::InputSlice(InputSliceCapability {
                id: "input0".to_string(),
                offset: 0,
                length: 1024,
            }),
            Capability::Scratch(ScratchCapability {
                id: "scratch0".to_string(),
                max_bytes: 256,
            }),
            Capability::OutputBuilder(OutputBuilderCapability {
                id: "out0".to_string(),
                arrow_type: L2DataType::Float64,
                nullable: true,
                max_events: 100,
            }),
        ],
        resource_budget: ResourceBudget::bounded_rows(100),
        body: vec![
            L2CoreStmt::LetScalar {
                name: "x".to_string(),
                expr: ScalarExpr::Add(
                    Box::new(ScalarExpr::Const(ScalarValue::UInt64(1))),
                    Box::new(ScalarExpr::Var("y".to_string())),
                ),
            },
            L2CoreStmt::ForRange {
                index: "i".to_string(),
                start: ScalarExpr::Const(ScalarValue::UInt64(0)),
                end: ScalarExpr::Const(ScalarValue::UInt64(10)),
                body: vec![
                    L2CoreStmt::ReadInput {
                        capability: "input0".to_string(),
                        offset: ScalarExpr::Var("i".to_string()),
                        width: ScalarExpr::Const(ScalarValue::UInt64(8)),
                        bind: "chunk".to_string(),
                    },
                    L2CoreStmt::AppendValue {
                        builder: "out0".to_string(),
                        value: ScalarExpr::Min(
                            Box::new(ScalarExpr::Var("chunk".to_string())),
                            Box::new(ScalarExpr::Const(ScalarValue::Float64Bits(
                                1.0f64.to_bits(),
                            ))),
                        ),
                    },
                    L2CoreStmt::AppendNull {
                        builder: "out0".to_string(),
                    },
                ],
            },
            L2CoreStmt::FailClosed {
                code: "UNREACHABLE".to_string(),
            },
        ],
    };
    let bytes = encode_l2core_program(&program);
    let decoded = decode_l2core_program(&bytes).expect("decode must succeed");
    assert_eq!(program, decoded);
    let re_bytes = encode_l2core_program(&decoded);
    assert_eq!(bytes, re_bytes);
}

#[test]
fn diverse_programs_no_hash_collisions() {
    // Generate a small equivalence-class corpus inline and assert all hashes are unique.
    let mut programs: Vec<L2CoreProgram> = Vec::new();
    let base_types = [
        L2DataType::Int32,
        L2DataType::Int64,
        L2DataType::Float32,
        L2DataType::Float64,
        L2DataType::Boolean,
        L2DataType::Utf8,
    ];

    for (idx, arrow_type) in base_types.iter().enumerate() {
        for nullable in [false, true] {
            for depth in 0..=2 {
                let mut body = Vec::new();
                let expr = mk_expr(depth, arrow_type);
                body.push(L2CoreStmt::AppendValue {
                    builder: "out0".to_string(),
                    value: expr,
                });
                if nullable {
                    body.push(L2CoreStmt::AppendNull {
                        builder: "out0".to_string(),
                    });
                }
                programs.push(L2CoreProgram {
                    artifact_version: 1,
                    required_features: if idx % 2 == 0 {
                        vec!["simd".to_string()]
                    } else {
                        vec![]
                    },
                    optional_features: vec![],
                    capabilities: vec![Capability::OutputBuilder(OutputBuilderCapability {
                        id: "out0".to_string(),
                        arrow_type: arrow_type.clone(),
                        nullable,
                        max_events: 10,
                    })],
                    resource_budget: ResourceBudget::bounded_rows(10),
                    body,
                });
            }
        }
    }

    // Add programs with loops and input capabilities.
    programs.push(L2CoreProgram {
        artifact_version: 1,
        required_features: vec![],
        optional_features: vec![],
        capabilities: vec![
            Capability::InputSlice(InputSliceCapability {
                id: "inp0".to_string(),
                offset: 0,
                length: 256,
            }),
            Capability::OutputBuilder(OutputBuilderCapability {
                id: "out0".to_string(),
                arrow_type: L2DataType::Int32,
                nullable: false,
                max_events: 4,
            }),
        ],
        resource_budget: ResourceBudget::bounded_rows(4),
        body: vec![L2CoreStmt::ForRange {
            index: "i".to_string(),
            start: ScalarExpr::Const(ScalarValue::UInt64(0)),
            end: ScalarExpr::Const(ScalarValue::UInt64(4)),
            body: vec![
                L2CoreStmt::ReadInput {
                    capability: "inp0".to_string(),
                    offset: ScalarExpr::Var("i".to_string()),
                    width: ScalarExpr::Const(ScalarValue::UInt64(4)),
                    bind: "v".to_string(),
                },
                L2CoreStmt::AppendValue {
                    builder: "out0".to_string(),
                    value: ScalarExpr::Var("v".to_string()),
                },
            ],
        }],
    });

    programs.push(L2CoreProgram {
        artifact_version: 1,
        required_features: vec![],
        optional_features: vec![],
        capabilities: vec![
            Capability::Scratch(ScratchCapability {
                id: "scratch0".to_string(),
                max_bytes: 128,
            }),
            Capability::OutputBuilder(OutputBuilderCapability {
                id: "out0".to_string(),
                arrow_type: L2DataType::Int64,
                nullable: false,
                max_events: 4,
            }),
        ],
        resource_budget: ResourceBudget::bounded_rows(4),
        body: vec![L2CoreStmt::CursorLoop {
            cursor: "c".to_string(),
            limit: ScalarExpr::Const(ScalarValue::UInt64(4)),
            progress: ScalarExpr::Add(
                Box::new(ScalarExpr::Var("c".to_string())),
                Box::new(ScalarExpr::Const(ScalarValue::UInt64(1))),
            ),
            body: vec![L2CoreStmt::AppendValue {
                builder: "out0".to_string(),
                value: ScalarExpr::Var("c".to_string()),
            }],
        }],
    });

    let mut hashes = std::collections::HashSet::new();
    for (idx, prog) in programs.iter().enumerate() {
        let bytes = encode_l2core_program(prog);
        let decoded = decode_l2core_program(&bytes).expect("decode must succeed");
        assert_eq!(*prog, decoded, "roundtrip failed for program {idx}");
        let hash = l2core_program_hash(prog);
        assert!(
            hashes.insert(hash.clone()),
            "hash collision at program {idx}: {hash}"
        );
    }
    assert!(
        hashes.len() > 10,
        "corpus must contain more than 10 distinct programs"
    );
}

fn mk_expr(depth: usize, arrow_type: &L2DataType) -> ScalarExpr {
    if depth == 0 {
        return match arrow_type {
            L2DataType::Boolean => ScalarExpr::Const(ScalarValue::Bool(true)),
            L2DataType::Int32 => ScalarExpr::Const(ScalarValue::Int32(42)),
            L2DataType::Int64 => ScalarExpr::Const(ScalarValue::Int64(42)),
            L2DataType::Float32 => {
                ScalarExpr::Const(ScalarValue::Float32Bits(std::f32::consts::PI.to_bits()))
            }
            L2DataType::Float64 => {
                ScalarExpr::Const(ScalarValue::Float64Bits(std::f64::consts::PI.to_bits()))
            }
            L2DataType::Utf8 => ScalarExpr::Const(ScalarValue::Bytes(vec![0xAB, 0xCD])),
        };
    }
    let inner = mk_expr(depth - 1, arrow_type);
    match depth % 4 {
        0 => ScalarExpr::Add(Box::new(inner.clone()), Box::new(inner)),
        1 => ScalarExpr::Sub(Box::new(inner.clone()), Box::new(inner)),
        2 => ScalarExpr::Mul(Box::new(inner.clone()), Box::new(inner)),
        _ => ScalarExpr::Min(Box::new(inner.clone()), Box::new(inner)),
    }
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
    let bytes = encode_l2core_program(&minimal_program());
    for len in 0..bytes.len() {
        assert!(
            decode_l2core_program(&bytes[..len]).is_err(),
            "prefix {len}"
        );
    }
    for legacy in [b"L2IR\x01\0".as_slice(), b"LIX1{}", b"\x06\0\0\0LIX1{}\0\0"] {
        assert!(decode_l2core_program(legacy).is_err());
        assert!(decode_indexed(legacy).is_err());
        assert!(unbind(legacy).is_err());
        assert!(bind(legacy, &[]).is_err());
    }
}

#[test]
fn rejects_inconsistent_schema_version_and_ignored_features() {
    let original = kernel::plan(&minimal_program());
    let mut p = original.clone();
    p.version.as_mut().unwrap().minor_number += 1;
    assert!(decode_l2core_program(&p.encode_to_vec()).is_err());
    let mut p = original.clone();
    edit_read(&mut p)
        .base_schema
        .as_mut()
        .unwrap()
        .r#struct
        .as_mut()
        .unwrap()
        .types[0] = primitive(wire::DataType::F32, REQUIRED);
    assert!(decode_l2core_program(&p.encode_to_vec()).is_err());
    let mut p = original.clone();
    edit_read(&mut p).filter = Some(Default::default());
    assert!(decode_l2core_program(&p.encode_to_vec()).is_err());
    let mut p = original.clone();
    p.relations.push(original.relations[0].clone());
    assert!(decode_l2core_program(&p.encode_to_vec()).is_err());
}

#[test]
fn rejects_unknown_opcode_missing_operands_and_budget() {
    use wire::{expr::Kind as E, statement::Kind as S};
    let mut p = minimal_program();
    p.body = vec![L2CoreStmt::AppendValue {
        builder: "out0".into(),
        value: ScalarExpr::Add(Box::new(ScalarExpr::u64(1)), Box::new(ScalarExpr::u64(2))),
    }];
    let plan = kernel::plan(&p);
    let kernel: wire::Kernel = parse(payload(&plan, KERNEL).unwrap()).unwrap();
    for defect in 0..4 {
        let mut k = kernel.clone();
        let Some(S::AppendValue(append)) = &mut k.body[0].kind else {
            unreachable!()
        };
        let Some(E::Binary(b)) = &mut append.value.as_mut().unwrap().kind else {
            unreachable!()
        };
        match defect {
            0 => b.op = 123,
            1 => b.right = None,
            2 => k.budget = None,
            _ => k.capabilities[0].kind = None,
        }
        let mut bad = plan.clone();
        let Some(ReadType::ExtensionTable(table)) = &mut edit_read(&mut bad).read_type else {
            unreachable!()
        };
        table.detail.as_mut().unwrap().value = k.encode_to_vec();
        assert!(decode_l2core_program(&bad.encode_to_vec()).is_err());
    }
}

#[test]
fn bindings_are_mandatory_for_bound_reads_only() {
    let bare = encode_l2core_program(&minimal_program());
    let bound = bind(&bare, &[]).unwrap();
    assert!(!is_bound(&bare));
    assert!(is_bound(&bound));
    assert!(unbind(&bare).is_err());
    assert!(decode_l2core_program(&bound).is_err());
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
    use crate::indexed::{Extra, Group, Plan as Ranges, Span};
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
    assert!(decode_l2core_program(&bytes).is_err());
    ranges.fields[0].nullable = false;
    let mut mismatched = index::plan(&ranges);
    edit_read(&mut mismatched).base_schema = read_table(&Plan::decode(bytes.as_slice()).unwrap())
        .unwrap()
        .base_schema
        .clone();
    assert!(decode_indexed(&mismatched.encode_to_vec()).is_err());
}
