use super::*;
use crate::audit::{audit, Outcome};
use prost::Message;
use serde_json::{json, Value};
use substrait_prost::{expression::RexType, plan_rel};

fn read(name: &str) -> Value {
    json!({"op":"read","table":["temp","main",name],
           "columns":[{"name":"id","ty":"INTEGER","nullable":false}]})
}

fn col(index: usize) -> Value {
    json!({"op":"col","index":index})
}

fn equal(a: Value, b: Value) -> Value {
    json!({"op":"call","name":"equal","args":[a,b],"ty":"BOOLEAN"})
}

fn join(op: &str) -> Value {
    json!({"op":op,"left":read("a"),"right":read("b"),"condition":equal(col(0),col(1))})
}

fn check(root: &Value, types: &[&str], grants: &[&str]) -> Outcome {
    let names = (0..types.len())
        .map(|i| format!("f{i}"))
        .collect::<Vec<_>>();
    audit(
        json!({"root":root,"names":names,"types":types,"grants":grants})
            .to_string()
            .as_bytes(),
    )
}

fn verified(root: &Value, types: &[&str]) -> Plan {
    match check(root, types, &["temp.main.a", "temp.main.b"]) {
        Outcome::Verified(bytes) => Plan::decode(bytes.as_slice()).unwrap(),
        Outcome::Unsupported(reason) => panic!("unsupported: {reason:?}"),
        _ => panic!("expected verified plan for {root}"),
    }
}

fn lower(root: Value) -> Result<(Rel, Vec<Field>)> {
    serde_json::from_value::<Node>(root)
        .unwrap()
        .lower(&mut Plan::default(), 0)
}

#[test]
fn join_predicates_see_both_original_sides_and_outputs_match_the_join_kind() {
    use JoinType::*;
    for (op, kind, nullable) in [
        ("join", Inner, vec![false, false]),
        ("left_join", Left, vec![false, true]),
        ("right_join", Right, vec![true, false]),
        ("full_join", Outer, vec![true, true]),
        ("single_join", LeftSingle, vec![false, true]),
        ("semi_join", LeftSemi, vec![false]),
        ("anti_join", LeftAnti, vec![false]),
        ("right_semi_join", RightSemi, vec![false]),
        ("right_anti_join", RightAnti, vec![false]),
    ] {
        let mut root = join(op);
        // Distinguish the retained right side by type without changing the key.
        root["right"]["columns"]
            .as_array_mut()
            .unwrap()
            .push(json!({"name":"label","ty":"VARCHAR","nullable":true}));
        let (rel, fields) = lower(root.clone()).unwrap();
        let Some(RelType::Join(j)) = rel.rel_type else {
            panic!("missing join")
        };
        assert_eq!(j.r#type(), kind);
        let Some(RexType::ScalarFunction(f)) = j.expression.unwrap().rex_type else {
            panic!("missing predicate")
        };
        assert_eq!(f.output_type, Some(Kind::Bool.ty(false)));
        let mut types = vec!["INTEGER"; nullable.len()];
        let mut expected = nullable;
        if !matches!(kind, LeftSemi | LeftAnti) {
            types.push("VARCHAR");
            expected.push(true);
        }
        assert_eq!(
            fields.iter().map(|f| f.nullable).collect::<Vec<_>>(),
            expected,
            "{op}"
        );
        verified(&root, &types);
        for grant in ["temp.main.a", "temp.main.b"] {
            assert!(matches!(check(&root, &types, &[grant]), Outcome::Denied(_)));
        }
    }
}

#[test]
fn nullable_in_and_not_in_keep_a_three_valued_marker() {
    let mut input = join("mark_join");
    input["right"]["columns"][0]["nullable"] = json!(true);
    let root = json!({"op":"project","input":input,"exprs":[col(1),
                {"op":"call","name":"not","ty":"BOOLEAN","args":[col(1)]}]});
    verified(&root, &["BOOLEAN", "BOOLEAN"]);
    let (rel, fields) = lower(root).unwrap();
    assert!(fields.iter().all(|f| f.kind == Kind::Bool && f.nullable));
    let Some(RelType::Project(p)) = rel.rel_type else {
        panic!()
    };
    let Some(RelType::Join(j)) = p.input.unwrap().rel_type else {
        panic!()
    };
    assert_eq!(j.r#type(), JoinType::LeftMark);
}

#[test]
fn join_rejects_missing_bindings_wrong_predicate_types_and_hidden_output() {
    for condition in [col(0), equal(col(0), col(2))] {
        let mut root = join("semi_join");
        root["condition"] = condition;
        assert!(lower(root).is_err());
    }
    assert!(lower(json!({"op":"project","input":join("anti_join"),"exprs":[col(1)]})).is_err());
    let mut root = join("full_join");
    root["extra"] = json!("unrecognized");
    assert!(matches!(
        check(&root, &["INTEGER", "INTEGER"], &[]),
        Outcome::Unsupported(_)
    ));
}

fn outer(depth: usize, index: usize) -> Value {
    json!({"op":"outer_col","depth":depth,"index":index})
}

fn correlated(column: Value) -> Value {
    json!({"op":"filter","input":read("b"),"condition":equal(col(0),column)})
}

#[test]
fn nested_dependent_joins_preserve_scopes_cardinality_and_grants() {
    let filter = json!({"op":"filter","input":correlated(outer(1,0)),
                        "condition":equal(col(0),outer(2,0))});
    let scalar = json!({"op":"scalar_join","left":read("b"),"right":filter});
    let root = json!({"op":"exists_join","left":read("a"),"right":scalar});
    verified(&root, &["INTEGER", "BOOLEAN"]);
    assert!(matches!(
        check(&root, &["INTEGER", "BOOLEAN"], &["temp.main.a"]),
        Outcome::Denied(_)
    ));
    let (rel, fields) = lower(root).unwrap();
    assert!(fields[1].nullable && fields[1].kind == Kind::Bool);
    let Some(RelType::LateralJoin(a)) = rel.rel_type else {
        panic!()
    };
    assert_eq!(a.r#type(), JoinType::LeftMark);
    let Some(RelType::LateralJoin(b)) = a.right.unwrap().rel_type else {
        panic!()
    };
    assert_eq!(b.r#type(), JoinType::LeftSingle);
    assert_ne!(a.common.unwrap().rel_anchor, b.common.unwrap().rel_anchor);
    assert_eq!(
        a.expression,
        Some(Box::new(lit(LiteralType::Boolean(true))))
    );
    let scalar = json!({"op":"scalar_join","left":read("a"),"right":correlated(outer(1,0))});
    verified(&scalar, &["INTEGER", "INTEGER"]);
    let (_, fields) = lower(scalar).unwrap();
    assert!(!fields[0].nullable && fields[1].nullable);
}

#[test]
fn reject_out_of_scope_correlation_and_multicolumn_scalar_subqueries() {
    assert!(lower(correlated(outer(1, 0))).is_err());
    for right in [
        correlated(outer(0, 0)),
        correlated(outer(2, 0)),
        correlated(outer(1, 1)),
        join("join"),
    ] {
        assert!(lower(json!({"op":"scalar_join","left":read("a"),"right":right})).is_err());
    }
    let cte = json!({"op":"cte","index":7,"input":correlated(outer(1,0)),"body":read("a")});
    assert!(lower(json!({"op":"exists_join","left":read("a"),"right":cte})).is_err());
}

fn cte_ref(index: u64) -> Value {
    json!({"op":"cte_ref","index":index,"types":["INTEGER"]})
}

#[test]
fn distinct_groups_all_fields_and_nested_ctes_reuse_verified_definitions() {
    let mut body = join("join");
    body["left"] = cte_ref(91);
    body["right"] = cte_ref(91);
    let nested = json!({"op":"cte","index":91,"input":cte_ref(7),
                        "body":{"op":"distinct","input":body}});
    let root = json!({"op":"cte","index":7,"input":read("a"),"body":nested});
    let plan = verified(&root, &["INTEGER", "INTEGER"]);
    assert!(matches!(
        check(&root, &["INTEGER", "INTEGER"], &[]),
        Outcome::Denied(_)
    ));
    assert_eq!(plan.relations.len(), 3);
    assert!(matches!(
        plan.relations[0].rel_type,
        Some(plan_rel::RelType::Rel(_))
    ));
    let Some(plan_rel::RelType::Rel(nested)) = &plan.relations[1].rel_type else {
        panic!()
    };
    let Some(RelType::Reference(first)) = &nested.rel_type else {
        panic!()
    };
    assert_eq!(first.subtree_ordinal, 0);
    let Some(plan_rel::RelType::Root(r)) = &plan.relations[2].rel_type else {
        panic!()
    };
    let Some(RelType::Aggregate(group)) = &r.input.as_ref().unwrap().rel_type else {
        panic!()
    };
    assert_eq!(group.groupings[0].expression_references, vec![0, 1]);
    assert_eq!(
        group.grouping_expressions,
        (0..2).map(crate::sql::wire::col).collect::<Vec<_>>()
    );
    assert!(group.measures.is_empty());
    let Some(RelType::Join(j)) = &group.input.as_ref().unwrap().rel_type else {
        panic!()
    };
    for input in [&j.left, &j.right] {
        let Some(RelType::Reference(reference)) = &input.as_ref().unwrap().rel_type else {
            panic!()
        };
        assert_eq!(reference.subtree_ordinal, 1);
    }
}

#[test]
fn cte_definition_is_audited_even_if_unused_and_refs_are_lexically_scoped() {
    let unused = json!({"op":"cte","index":7,"input":read("a"),"body":read("b")});
    assert!(matches!(
        check(&unused, &["INTEGER"], &["temp.main.b"]),
        Outcome::Denied(_)
    ));
    for body in [
        cte_ref(8),
        json!({"op":"cte_ref","index":7,"types":["VARCHAR"]}),
        unused,
    ] {
        assert!(lower(json!({"op":"cte","index":7,"input":read("a"),"body":body})).is_err());
    }
    let left = json!({"op":"cte","index":7,"input":read("a"),"body":cte_ref(7)});
    assert!(lower(json!({"op":"cross","left":left,"right":cte_ref(7)})).is_err());
    assert!(lower(json!({"op":"cte","index":7,"input":cte_ref(7),"body":read("a")})).is_err());
}
