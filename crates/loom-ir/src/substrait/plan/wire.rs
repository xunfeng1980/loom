//! Inspect the official descriptors before prost discards unknown wire fields.
//! Resolve detached trees by moving each reachable entry at most once.
use super::Result;
use prost_reflect::{DescriptorPool, DynamicMessage, Kind, ReflectMessage, Value};
use std::{collections::HashSet, sync::LazyLock};
use substrait_prost::Plan;

static DESCRIPTORS: LazyLock<DescriptorPool> = LazyLock::new(|| {
    DescriptorPool::decode(substrait_prost::FILE_DESCRIPTOR_SET)
        .expect("pinned Substrait descriptors")
});

#[derive(Default)]
struct Detached {
    relations: Vec<Value>,
    expressions: Vec<Value>,
}

#[derive(Default)]
struct Walk {
    anchors: HashSet<u32>,
    nodes: usize,
    uses_context: bool,
}

fn table(msg: &mut DynamicMessage, field: &str) -> Vec<Value> {
    match msg.take_field_by_name(field) {
        Some(Value::List(items)) => items,
        _ => vec![],
    }
}

impl Walk {
    fn visit(
        &mut self,
        msg: &mut DynamicMessage,
        scope: &mut Detached,
        depth: usize,
    ) -> Result<()> {
        self.nodes += 1;
        if self.nodes > 65_536 || depth > 88 {
            return Err("Substrait node or depth budget exceeded".into());
        }
        let desc = msg.descriptor();
        let name = desc.full_name();
        self.uses_context |= name == "substrait.Expression.ExecutionContextVariable";
        if msg.unknown_fields().next().is_some() {
            return Err(format!("unsupported field in {name}"));
        }
        let mut local;
        let scope = if name == "substrait.PlanRel" {
            local = Detached {
                relations: table(msg, "detached_rels"),
                expressions: table(msg, "detached_expressions"),
            };
            &mut local
        } else {
            scope
        };
        if name == "substrait.Rel" || name == "substrait.Expression" {
            let (key, entries) = if name == "substrait.Rel" {
                ("detached_rel_ordinal", &mut scope.relations)
            } else {
                ("detached_expression_ordinal", &mut scope.expressions)
            };
            if let Some(Value::U32(idx)) = msg.take_field_by_name(key) {
                let slot = entries
                    .get_mut(idx as usize)
                    .ok_or_else(|| format!("{key} {idx} out of range"))?;
                let Value::Message(child) = std::mem::replace(slot, Value::Bool(false)) else {
                    return Err(format!("reused or cyclic {key} {idx}"));
                };
                if child.has_field_by_name(key) || child.fields().next().is_none() {
                    return Err(format!("invalid target for {key} {idx}"));
                }
                *msg = child;
                return self.visit(msg, scope, depth);
            }
        }
        if name == "substrait.RelCommon" && msg.has_field_by_name("rel_anchor") {
            let anchor = msg
                .get_field_by_name("rel_anchor")
                .unwrap()
                .as_u32()
                .unwrap();
            if anchor == 0 || !self.anchors.insert(anchor) {
                return Err(format!("invalid or duplicate rel_anchor {anchor}"));
            }
        }
        for (field, value) in msg.fields_mut() {
            // Optimization payloads may be ignored. Every semantic enhancement
            // except the plan-level Loom binding must be understood here.
            if let Value::Message(child) = value {
                if child.descriptor().full_name() == "substrait.extensions.AdvancedExtension"
                    && child.has_field_by_name("enhancement")
                    && name != "substrait.Plan"
                {
                    return Err(format!("unsupported enhancement on {name}"));
                }
            }
            let values = match value {
                Value::List(items) => items.as_mut_slice(),
                other => std::slice::from_mut(other),
            };
            for (index, item) in values.iter_mut().enumerate() {
                if let Value::Message(nested) = item {
                    self.visit(nested, scope, depth + 1).map_err(|e| {
                        if field.is_list() {
                            format!("{}[{index}].{e}", field.name())
                        } else {
                            format!("{}.{e}", field.name())
                        }
                    })?;
                } else if let Value::EnumNumber(n) = item {
                    if let Kind::Enum(en) = field.kind() {
                        if en.get_value(*n).is_none() {
                            return Err(format!("invalid {} value {n}", field.full_name()));
                        }
                    }
                }
            }
        }
        Ok(())
    }
}

pub(super) fn decode(bytes: &[u8]) -> Result<Plan> {
    if bytes.is_empty() || bytes.len() > super::LOOM_PLAN_MAX_BYTES {
        return Err("expected a non-empty binary Plan of at most 1 MiB".into());
    }
    let desc = DESCRIPTORS.get_message_by_name("substrait.Plan").unwrap();
    let mut msg = DynamicMessage::decode(desc, bytes)
        .map_err(|e| format!("invalid Substrait protobuf: {e}"))?;
    let mut walk = Walk::default();
    walk.visit(&mut msg, &mut Detached::default(), 0)?;
    let plan: Plan = msg
        .transcode_to()
        .map_err(|e| format!("invalid Plan: {e}"))?;
    if walk.uses_context
        && plan
            .execution_behavior
            .is_none_or(|x| x.variable_eval_mode != 1)
    {
        return Err("execution context variables require per-plan evaluation".into());
    }
    Ok(plan)
}

#[cfg(test)]
mod tests {
    use super::*;
    use prost::Message;
    use substrait_prost::{expression::RexType, plan_rel, rel::RelType, Expression, Rel};

    fn fixture() -> Plan {
        Plan::decode(&include_bytes!("../../../../../assets/plans/orders.substrait")[..]).unwrap()
    }

    #[test]
    fn enforces_size_and_does_not_strip_unknown_extensions() {
        assert!(decode(&[]).is_err());
        assert!(decode(&vec![0; (1 << 20) + 1]).is_err());
        let mut encoded = fixture().encode_to_vec();
        encoded.extend([0x98, 0x06, 0x01]); // field 99, varint
        assert!(decode(&encoded).unwrap_err().contains("unsupported field"));
    }

    #[test]
    fn detached_entries_belong_to_their_container() {
        let mut p = fixture();
        let item = &mut p.relations[0];
        let Some(plan_rel::RelType::Root(root)) = &mut item.rel_type else {
            unreachable!()
        };
        let inline = root.input.take().unwrap();
        let placeholder = Rel {
            rel_type: Some(RelType::DetachedRelOrdinal(0)),
        };
        root.input = Some(placeholder.clone());
        item.detached_rels.push(inline);
        item.detached_expressions.push(Expression {
            rex_type: Some(RexType::DetachedExpressionOrdinal(5)),
        });
        // Unreachable entries need not resolve. They cannot inject a root.
        assert_eq!(decode(&p.encode_to_vec()).unwrap(), fixture());
        p.relations[0].detached_rels[0] = placeholder;
        assert!(decode(&p.encode_to_vec())
            .unwrap_err()
            .contains("invalid target"));
    }

    #[test]
    fn validates_every_branch_and_the_host_grant() {
        let p = fixture();
        let compile = |p: &Plan, tables: &[String]| {
            super::super::validate(&p.encode_to_vec(), 0, |_| {
                panic!("unexpected physical read")
            })
            .and_then(|checked| checked.authorize(tables, None))
        };
        assert!(compile(&p, &["orders".into()])
            .unwrap_err()
            .contains("denied"));
        let tables = ["orders".into(), "customers".into()];
        assert!(compile(&p, &tables).is_ok());
        let mut extra = p;
        extra.relations.push(Default::default());
        assert!(compile(&extra, &tables)
            .unwrap_err()
            .contains("relations[1]"));
    }
}
