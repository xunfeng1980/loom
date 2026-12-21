use super::*;
use prost::Message;
use substrait_prost::{
    expression::{
        self as e, field_reference::ReferenceType::DirectReference,
        reference_segment::ReferenceType::StructField,
    },
    plan_rel,
    r#type::{Struct, I64},
    read_rel::VirtualTable,
    rel_common::Emit,
    ExecutionBehavior, NamedStruct, Plan, PlanRel, ReadRel, RelCommon, RelRoot, Version,
};

fn field(field: i32) -> Expression {
    Expression {
        rex_type: Some(RexType::Selection(Box::new(e::FieldReference {
            root_type: Some(RootType::RootReference(Default::default())),
            reference_type: Some(DirectReference(e::ReferenceSegment {
                reference_type: Some(StructField(Box::new(e::reference_segment::StructField {
                    field,
                    child: None,
                }))),
            })),
        }))),
    }
}

fn plan(count: usize, input: i64, emit: [i32; 2]) -> Vec<u8> {
    let required = Nullability::Required as i32;
    let ty = Type {
        kind: Some(Kind::I64(I64 {
            nullability: required,
            ..Default::default()
        })),
    };
    let names = vec!["a".to_owned(), "b".to_owned()];
    let zero = Expression {
        rex_type: Some(RexType::Literal(Literal {
            literal_type: Some(LiteralType::I64(input)),
            ..Default::default()
        })),
    };
    let mut rel = Rel {
        rel_type: Some(R::Read(Box::new(ReadRel {
            base_schema: Some(NamedStruct {
                names: names.clone(),
                r#struct: Some(Struct {
                    types: vec![ty; 2],
                    nullability: required,
                    ..Default::default()
                }),
            }),
            read_type: Some(ReadType::VirtualTable(VirtualTable {
                expressions: vec![e::nested::Struct {
                    fields: vec![zero; 2],
                }],
            })),
            ..Default::default()
        }))),
    };
    for _ in 0..count {
        rel = Rel {
            rel_type: Some(R::Project(Box::new(ProjectRel {
                input: Some(Box::new(rel)),
                expressions: vec![field(1), field(0)],
                common: Some(RelCommon {
                    emit_kind: Some(EmitKind::Emit(Emit {
                        output_mapping: emit.to_vec(),
                    })),
                    ..Default::default()
                }),
                ..Default::default()
            }))),
        };
    }
    Plan {
        version: Some(Version {
            minor_number: 110,
            producer: "substrait-l2core/1".into(),
            ..Default::default()
        }),
        execution_behavior: Some(ExecutionBehavior {
            variable_eval_mode: 1,
        }),
        relations: vec![PlanRel {
            rel_type: Some(plan_rel::RelType::Root(RelRoot {
                input: Some(rel),
                names,
            })),
            ..Default::default()
        }],
        ..Default::default()
    }
    .encode_to_vec()
}

#[test]
fn projects_multiple_words_without_sentinel_collisions() {
    for (stages, expected) in [(1, [7, i64::MIN]), (24, [i64::MIN, 7])] {
        let kernel = TransitionKernel::lower(&plan(stages, 0, [2, 3])).unwrap();
        assert_eq!(
            (kernel.arity(), kernel.width(), kernel.scratch_bytes()),
            (2, 2, 40)
        );
        let mut out = [41, 42];
        assert!(kernel.run(&[7], &mut out).is_err());
        assert!(kernel.run(&[7, 8], &mut out[..1]).is_err());
        assert_eq!(out, [41, 42]);
        kernel.run(&[i64::MIN, 7], &mut out).unwrap();
        assert_eq!(out, expected);
    }
}

#[test]
fn rejects_noncanonical_transition_plans() {
    for malformed in [
        plan(0, 0, [2, 3]),
        plan(25, 0, [2, 3]),
        plan(1, 1, [2, 3]),
        plan(1, 0, [3, 2]),
        plan(1, 0, [0, 1]),
    ] {
        assert!(TransitionKernel::lower(&malformed).is_err());
    }
}

#[test]
fn rejects_embedded_read_filters_before_replacing_values() {
    let mut p = Plan::decode(plan(1, 0, [2, 3]).as_slice()).unwrap();
    let Some(plan_rel::RelType::Root(root)) = &mut p.relations[0].rel_type else {
        unreachable!()
    };
    let Some(R::Project(project)) = &mut root.input.as_mut().unwrap().rel_type else {
        unreachable!()
    };
    let Some(R::Read(read)) = &mut project.input.as_mut().unwrap().rel_type else {
        unreachable!()
    };
    read.filter = Some(Box::new(Expression {
        rex_type: Some(RexType::Literal(Literal {
            literal_type: Some(LiteralType::Boolean(false)),
            ..Default::default()
        })),
    }));
    assert!(TransitionKernel::lower(&p.encode_to_vec()).is_err());
}
