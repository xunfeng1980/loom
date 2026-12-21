//! Validation only. Exchange destinations and extension payloads stay inert.
use super::*;
use exchange_rel::{exchange_target::TargetType, ExchangeKind};
use expression::{literal::LiteralType, nested::NestedType};

// Check URI characters and escapes without resolving or normalizing a destination.
fn uri_bytes(s: &str) -> bool {
    let mut bytes = s.bytes();
    while let Some(b) = bytes.next() {
        if b == b'%' {
            if !(0..2).all(|_| bytes.next().is_some_and(|c| c.is_ascii_hexdigit())) {
                return false;
            }
        } else if !b.is_ascii_alphanumeric() && !b"-._~:/?#[]@!$&'()*+,;=".contains(&b) {
            return false;
        }
    }
    true
}

fn target_uri(uri: &str) -> bool {
    let Some((scheme, destination)) = uri.split_once(':') else {
        return false;
    };
    let path = destination.split(['?', '#']).next().unwrap_or_default();
    scheme.starts_with(|c: char| c.is_ascii_alphabetic())
        && scheme
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"+-.".contains(&c))
        && !path.is_empty()
        && path != "//"
        && uri_bytes(destination)
}

/// Any identifies a protobuf type by the canonical name after the last slash.
/// Prost can emit just "/package.Type". The bytes, including empty payloads,
/// belong to the extension's own message contract.
pub(super) fn any_url(detail: Option<&prost_types::Any>) -> Result<&str> {
    let url = detail.ok_or("missing extension detail")?.type_url.as_str();
    let (_, name) = url.rsplit_once('/').ok_or("invalid Any.type_url")?;
    if !uri_bytes(url)
        || url.contains(['?', '#'])
        || !name.split('.').all(|part| {
            part.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_')
                && part.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
        })
    {
        return Err("invalid Any.type_url".into());
    }
    Ok(url)
}

// Check statically visible bucket numbers in both literal and constructed
// lists. Dynamic values must be checked by the distributing backend.
fn constrained_buckets(e: &Expression, count: i32) -> Result<()> {
    if count == 0 {
        return Err(
            "ExchangeRel.multi_target.constrained_to_count requires partition_count".into(),
        );
    }
    let check = |v: &expression::Literal| match v.literal_type {
        Some(LiteralType::I32(n)) if (0..count).contains(&n) => Ok(()),
        _ => Err("ExchangeRel.multi_target bucket out of range".to_string()),
    };
    match &e.rex_type {
        Some(RexType::Literal(l)) => match &l.literal_type {
            Some(LiteralType::List(list)) => list.values.iter().try_for_each(check)?,
            Some(LiteralType::EmptyList(_)) => (),
            _ => return Err("invalid ExchangeRel.multi_target bucket list".into()),
        },
        Some(RexType::Nested(n)) => {
            if let Some(NestedType::List(list)) = &n.nested_type {
                for item in &list.values {
                    if let Some(RexType::Literal(l)) = &item.rex_type {
                        check(l)?;
                    }
                }
            }
        }
        _ => (),
    }
    Ok(())
}

impl Planner<'_> {
    pub(super) fn exchange(&mut self, x: &ExchangeRel) -> Result<Query> {
        let input = self
            .rel(x.input.as_deref())
            .map_err(|e| format!("ExchangeRel.input: {e}"))?;
        // A zero count leaves the number of partitions to the implementation.
        // A partition can be sent to any number of targets, including none.
        if x.partition_count < 0 {
            return Err("negative ExchangeRel.partition_count".into());
        }
        for (i, target) in x.targets.iter().enumerate() {
            for &id in &target.partition_id {
                if id < 0 || (x.partition_count > 0 && id >= x.partition_count) {
                    return Err(format!(
                        "ExchangeRel.targets[{i}].partition_id {id} out of range"
                    ));
                }
            }
            match &target.target_type {
                Some(TargetType::Uri(uri)) if target_uri(uri) => (),
                Some(TargetType::Uri(_)) => {
                    return Err(format!("invalid ExchangeRel.targets[{i}].uri"))
                }
                Some(TargetType::Extended(any)) => {
                    let url = any_url(Some(any))
                        .map_err(|e| format!("ExchangeRel.targets[{i}].extended: {e}"))?;
                    self.require(Need::Extension(url.to_owned()));
                }
                None => return Err(format!("missing ExchangeRel.targets[{i}].target_type")),
            }
        }
        let cols = input.cols("exchange_input", self.functions.emit)?;
        match x
            .exchange_kind
            .as_ref()
            .ok_or("missing ExchangeRel.exchange_kind")?
        {
            ExchangeKind::ScatterByFields(s) => {
                if s.fields.is_empty() {
                    return Err("missing ExchangeRel.scatter_by_fields.fields".into());
                }
                check_width(s.fields.len())?;
                for (i, field) in s.fields.iter().enumerate() {
                    let e = Expression {
                        rex_type: Some(RexType::Selection(Box::new(field.clone()))),
                    };
                    self.eval(&e, &cols, &x.common)
                        .map_err(|e| format!("ExchangeRel.scatter_by_fields.fields[{i}]: {e}"))?;
                }
            }
            ExchangeKind::SingleTarget(s) => {
                let e = s
                    .expression
                    .as_deref()
                    .ok_or("missing ExchangeRel.single_target.expression")?;
                let value = self
                    .eval(e, &cols, &x.common)
                    .map_err(|e| format!("ExchangeRel.single_target.expression: {e}"))?;
                if !matches!(value.ty.kind, Some(ty::Kind::I32(_))) {
                    return Err("ExchangeRel.single_target requires i32".into());
                }
            }
            ExchangeKind::MultiTarget(m) => {
                let e = m
                    .expression
                    .as_deref()
                    .ok_or("missing ExchangeRel.multi_target.expression")?;
                let value = self
                    .eval(e, &cols, &x.common)
                    .map_err(|e| format!("ExchangeRel.multi_target.expression: {e}"))?;
                let element = match value.ty.kind {
                    Some(ty::Kind::List(list)) => list.r#type.and_then(|t| t.kind),
                    _ => None,
                };
                if !matches!(element, Some(ty::Kind::I32(_))) {
                    return Err("ExchangeRel.multi_target requires list<i32>".into());
                }
                if m.constrained_to_count {
                    constrained_buckets(e, x.partition_count)?;
                }
            }
            ExchangeKind::RoundRobin(_) | ExchangeKind::Broadcast(_) => (),
        }
        Ok(Query::schema(input.types))
    }

    pub(super) fn extension(&mut self, r: &R) -> Result<Query> {
        let detail = match r {
            R::ExtensionLeaf(x) => &x.detail,
            R::ExtensionSingle(x) => {
                self.envelope(x.input.as_deref())
                    .map_err(|e| format!("ExtensionSingleRel.input: {e}"))?;
                &x.detail
            }
            R::ExtensionMulti(x) => {
                if x.inputs.len() < 2 {
                    return Err("ExtensionMultiRel requires at least two inputs".into());
                }
                for (i, input) in x.inputs.iter().enumerate() {
                    self.envelope(Some(input))
                        .map_err(|e| format!("ExtensionMultiRel.inputs[{i}]: {e}"))?;
                }
                &x.detail
            }
            _ => unreachable!(),
        };
        self.opaque(any_url(detail.as_ref())?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use exchange_rel::{
        ExchangeTarget, MultiBucketExpression, ScatterFields, SingleBucketExpression,
    };
    use expression::{field_reference, reference_segment, FieldReference};
    use prost::Message;
    use prost_types::Any;

    fn input() -> Rel {
        let required = ty::Nullability::Required as i32;
        let read = ReadRel {
            base_schema: Some(NamedStruct {
                names: vec!["value".into()],
                r#struct: Some(ty::Struct {
                    types: vec![Type {
                        kind: Some(ty::Kind::I32(ty::I32 {
                            nullability: required,
                            ..Default::default()
                        })),
                    }],
                    nullability: required,
                    ..Default::default()
                }),
            }),
            read_type: Some(read_rel::ReadType::VirtualTable(Default::default())),
            ..Default::default()
        };
        Rel {
            rel_type: Some(R::Read(Box::new(read))),
        }
    }

    fn check(root: R) -> Result<bool> {
        let plan = Plan {
            version: Some(Version {
                minor_number: 110,
                ..Default::default()
            }),
            execution_behavior: Some(ExecutionBehavior {
                variable_eval_mode: 1,
            }),
            relations: vec![PlanRel {
                rel_type: Some(plan_rel::RelType::Root(RelRoot {
                    input: Some(Rel {
                        rel_type: Some(root),
                    }),
                    names: vec!["result".into()],
                })),
                ..Default::default()
            }],
            ..Default::default()
        };
        let checked = crate::substrait::plan::validate(&plan.encode_to_vec(), 0, |_| Ok(()))?;
        assert!(checked
            .requirements()
            .iter()
            .any(|r| matches!(r.need, Need::Exchange | Need::Extension(_))));
        assert!(checked.authorize(&[], None).is_err());
        Ok(checked.has_opaque_extensions())
    }

    fn field(field: i32) -> FieldReference {
        let segment = reference_segment::StructField { field, child: None };
        FieldReference {
            root_type: Some(field_reference::RootType::RootReference(Default::default())),
            reference_type: Some(field_reference::ReferenceType::DirectReference(
                expression::ReferenceSegment {
                    reference_type: Some(reference_segment::ReferenceType::StructField(Box::new(
                        segment,
                    ))),
                },
            )),
        }
    }

    fn exchange(kind: ExchangeKind) -> ExchangeRel {
        ExchangeRel {
            input: Some(Box::new(input())),
            exchange_kind: Some(kind),
            ..Default::default()
        }
    }

    fn validate_exchange(x: ExchangeRel) -> Result<()> {
        check(R::Exchange(Box::new(x))).map(|_| ())
    }

    fn detail() -> Any {
        Any {
            type_url: "type.googleapis.com/example.Transform".into(),
            value: vec![0xff],
        }
    }

    #[test]
    fn exchange_preserves_schema_and_checks_each_scatter_field_and_emit() {
        let scatter = |fields| exchange(ExchangeKind::ScatterByFields(ScatterFields { fields }));
        validate_exchange(scatter(vec![field(0)])).unwrap();
        assert!(validate_exchange(scatter(vec![])).is_err());
        assert!(validate_exchange(scatter(vec![field(0), field(1)]))
            .unwrap_err()
            .contains("fields[1]"));
        let mut x = exchange(ExchangeKind::RoundRobin(exchange_rel::RoundRobin {
            exact: true,
        }));
        assert!(!check(R::Exchange(Box::new(x.clone()))).unwrap());
        x.common = Some(RelCommon {
            emit_kind: Some(rel_common::EmitKind::Emit(rel_common::Emit {
                output_mapping: vec![1],
            })),
            ..Default::default()
        });
        assert!(validate_exchange(x).unwrap_err().contains("emit"));
        let mut missing = exchange(ExchangeKind::Broadcast(Default::default()));
        missing.input = None;
        assert!(validate_exchange(missing).unwrap_err().contains("input"));
        assert!(validate_exchange(ExchangeRel {
            input: Some(Box::new(input())),
            ..Default::default()
        })
        .unwrap_err()
        .contains("exchange_kind"));
    }

    #[test]
    fn bucket_types_and_constraint_are_checked_before_dispatch() {
        let literal = |v| expression::Literal {
            literal_type: Some(v),
            ..Default::default()
        };
        let expr = |v| {
            Box::new(Expression {
                rex_type: Some(RexType::Literal(literal(v))),
            })
        };
        let single = |expression| {
            exchange(ExchangeKind::SingleTarget(Box::new(
                SingleBucketExpression { expression },
            )))
        };
        validate_exchange(single(Some(Box::new(Expression {
            rex_type: Some(RexType::Selection(Box::new(field(0)))),
        }))))
        .unwrap();
        assert!(validate_exchange(single(None)).is_err());
        assert!(validate_exchange(single(Some(expr(LiteralType::I64(0))))).is_err());

        let many = |expression, constrained_to_count, partition_count| ExchangeRel {
            partition_count,
            ..exchange(ExchangeKind::MultiTarget(Box::new(MultiBucketExpression {
                expression,
                constrained_to_count,
            })))
        };
        let bucket = |value| {
            Some(expr(LiteralType::List(expression::literal::List {
                values: vec![literal(value)],
            })))
        };
        let ids = || bucket(LiteralType::I32(3));
        validate_exchange(many(ids(), false, 0)).unwrap();
        validate_exchange(many(ids(), false, 2)).unwrap();
        validate_exchange(many(ids(), true, 4)).unwrap();
        assert!(validate_exchange(many(ids(), true, 0)).is_err());
        assert!(validate_exchange(many(ids(), true, 3)).is_err());
        assert!(validate_exchange(many(None, false, 0)).is_err());
        assert!(validate_exchange(many(Some(expr(LiteralType::I32(0))), false, 0)).is_err());
        assert!(validate_exchange(many(bucket(LiteralType::I64(0)), false, 0)).is_err());

        let constructed = |id| {
            let list = expression::nested::List {
                values: vec![
                    Expression {
                        rex_type: Some(RexType::Selection(Box::new(field(0)))),
                    },
                    *expr(LiteralType::I32(id)),
                ],
            };
            Some(Box::new(Expression {
                rex_type: Some(RexType::Nested(expression::Nested {
                    nested_type: Some(NestedType::List(list)),
                    ..Default::default()
                })),
            }))
        };
        validate_exchange(many(constructed(0), true, 1)).unwrap();
        assert!(validate_exchange(many(constructed(-1), true, 1))
            .unwrap_err()
            .contains("bucket out of range"));
    }

    #[test]
    fn exchange_targets_allow_fanout_and_catch_all_without_opening_destinations() {
        let target = |uri: &str| ExchangeTarget {
            partition_id: vec![0, 1],
            target_type: Some(TargetType::Uri(uri.into())),
        };
        let mut x = exchange(ExchangeKind::Broadcast(Default::default()));
        validate_exchange(x.clone()).unwrap();
        x.partition_count = 2;
        x.targets = vec![
            target("grpc://example.invalid:1234/worker"),
            target("urn:example:worker"),
            ExchangeTarget {
                partition_id: vec![],
                target_type: Some(TargetType::Extended(detail())),
            },
        ];
        assert!(check(R::Exchange(Box::new(x.clone()))).unwrap());
        for id in [-1, 2] {
            x.targets[2].partition_id = vec![id];
            assert!(validate_exchange(x.clone())
                .unwrap_err()
                .contains("partition_id"));
        }
        x.targets[2] = ExchangeTarget::default();
        assert!(validate_exchange(x.clone()).is_err());
        x.targets[2].target_type = Some(TargetType::Extended(Any::default()));
        assert!(validate_exchange(x.clone())
            .unwrap_err()
            .contains("type_url"));
        for uri in [
            "",
            "relative",
            "1://x",
            "grpc://",
            "grpc://?worker=1",
            "urn:bad path",
            "file:///%xx",
        ] {
            x.targets[2] = target(uri);
            assert!(validate_exchange(x.clone()).is_err(), "{uri:?}");
        }
        x.targets.clear();
        x.partition_count = -1;
        assert!(validate_exchange(x)
            .unwrap_err()
            .contains("partition_count"));
    }

    #[test]
    fn extension_details_require_a_canonical_message_name_but_no_registry() {
        let leaf = |detail| {
            R::ExtensionLeaf(ExtensionLeafRel {
                detail,
                ..Default::default()
            })
        };
        assert!(check(leaf(Some(detail()))).unwrap());
        assert!(check(leaf(None)).unwrap_err().contains("detail"));
        for bad in [
            "",
            "no_slash",
            "prefix/",
            "/.Message",
            "/a..b",
            "/pkg.1Thing",
            "bad prefix/Type",
        ] {
            let any = Any {
                type_url: bad.into(),
                ..Default::default()
            };
            assert!(
                check(leaf(Some(any))).unwrap_err().contains("type_url"),
                "{bad:?}"
            );
        }
        let any = Any {
            type_url: "/example.Empty".into(),
            ..Default::default()
        };
        assert!(check(leaf(Some(any))).unwrap());
    }

    #[test]
    fn opaque_extensions_still_require_every_input() {
        let single = |input| {
            R::ExtensionSingle(Box::new(ExtensionSingleRel {
                input,
                detail: Some(detail()),
                ..Default::default()
            }))
        };
        assert!(check(single(Some(Box::new(input())))).unwrap());
        assert!(check(single(None)).unwrap_err().contains("input"));
        let multi = |inputs| {
            R::ExtensionMulti(ExtensionMultiRel {
                inputs,
                detail: Some(detail()),
                ..Default::default()
            })
        };
        assert!(check(multi(vec![])).is_err());
        assert!(check(multi(vec![input()])).is_err());
        let opaque = Rel {
            rel_type: Some(single(Some(Box::new(input())))),
        };
        assert!(check(multi(vec![opaque.clone(), input()])).unwrap());
        assert!(check(multi(vec![opaque, input(), Rel::default()]))
            .unwrap_err()
            .contains("inputs[2]"));
    }
}
