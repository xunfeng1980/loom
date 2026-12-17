use super::*;
use loom_ffi::{
    ffi::{loom_free_bytes, loom_free_cstr},
    plan::validate_plan,
};
use prost::Message;
use serde_json::{json, Value};
use std::{ffi::CString, ptr};
use substrait_prost::{plan_rel, rel::RelType, Plan, ProjectRel, RelRoot};

fn inspect(request: &Value, expected: i32) -> Vec<u8> {
    let input = CString::new(request.to_string()).unwrap();
    let mut out = LoomSqlResult::default();
    unsafe {
        let status = loom_duckdb_audit(input.as_ptr(), &mut out);
        let diagnostic = if out.text.is_null() {
            String::new()
        } else {
            let s = CStr::from_ptr(out.text).to_str().unwrap().to_owned();
            assert_eq!(loom_free_cstr(out.text), 0);
            s
        };
        assert_eq!(status, expected, "{diagnostic}");
        assert_eq!(diagnostic.is_empty(), status == 0);
        assert!(!diagnostic.contains("secret"));
        assert_eq!(!out.bytes.is_null(), matches!(status, 0 | 2));
        if out.bytes.is_null() {
            assert_eq!(out.len, 0);
            return vec![];
        }
        let bytes = std::slice::from_raw_parts(out.bytes, out.len).to_vec();
        assert_eq!(loom_free_bytes(out.bytes, out.len), 0);
        bytes
    }
}

fn decode_root(bytes: &[u8]) -> RelRoot {
    let mut plan = Plan::decode(bytes).unwrap();
    assert_eq!(plan.version.unwrap().minor_number, 110);
    assert_eq!(plan.relations.len(), 1);
    let Some(plan_rel::RelType::Root(root)) = plan.relations.pop().unwrap().rel_type else {
        panic!("missing root")
    };
    root
}

fn project(request: &Value) -> ProjectRel {
    let root = decode_root(&inspect(request, 0));
    let Some(RelType::Project(project)) = root.input.unwrap().rel_type else {
        panic!("missing project")
    };
    *project
}

fn read(table: &str) -> Value {
    json!({"op":"read","table":["temp","main",table],
        "columns":[{"name":"id","ty":"INTEGER","nullable":false},
                   {"name":"amount","ty":"DOUBLE","nullable":true}]})
}

fn col(index: usize) -> Value {
    json!({"op":"col","index":index})
}

fn lit(ty: &str, value: &str) -> Value {
    json!({"op":"lit","ty":ty,"value":value})
}

#[test]
fn portable_exports_require_exact_grants_and_complete_identifiers() {
    let mut request = json!({"names":["id","amount"],"types":["INTEGER","DOUBLE"],
        "grants":[],"root": read("orders")});
    for parts in [
        vec!["orders"],
        vec!["main", "orders"],
        vec!["temp", "main", "orders"],
    ] {
        request["root"]["table"] = json!(parts);
        request["grants"] = json!([]);
        let denied = inspect(&request, 2);
        request["grants"] = json!([parts.join(".")]);
        assert_eq!(denied, inspect(&request, 0));
    }
    for parts in [
        json!([]),
        json!(["main.orders"]),
        json!(["temp", "", "orders"]),
        json!(["remote", "temp", "main", "orders"]),
    ] {
        request["root"]["table"] = parts;
        inspect(&request, 1);
    }
}

#[test]
fn whole_tree_preserves_join_group_projection_and_grant_boundaries() {
    let join = json!({"op":"join","left":read("orders"),"right":read("customers"),
        "condition":{"op":"call","name":"equal","ty":"BOOLEAN","args":[col(0),col(2)]}});
    let filter = json!({"op":"filter","input":join,"condition":{
        "op":"call","name":"gt","ty":"BOOLEAN","args":[col(1),lit("DOUBLE","10.5")]}});
    let group = json!({"op":"aggregate","input":filter,"groups":[col(2)],"measures":[
        {"op":"measure","name":"count_star","ty":"BIGINT","args":[],"distinct":false},
        {"op":"measure","name":"count","ty":"BIGINT","args":[col(0)],"distinct":true},
        {"op":"measure","name":"avg","ty":"DOUBLE","args":[col(1)],"distinct":false},
        {"op":"measure","name":"sum","ty":"DOUBLE","args":[col(3)],"distinct":false},
        {"op":"measure","name":"min","ty":"INTEGER","args":[col(0)],"distinct":false},
        {"op":"measure","name":"max","ty":"DOUBLE","args":[col(1)],"distinct":false}
    ]});
    let project = json!({"op":"project","input":group,
        "exprs":[col(1),col(0),col(2),col(3),col(4),col(5),col(6)]});
    let sort = json!({"op":"sort","input":project,
        "keys":[{"expr":col(0),"asc":false,"nulls_first":true}]});
    let mut request = json!({"names":["n","id","unique","mean","total","lo","hi"],
        "types":["BIGINT","INTEGER","BIGINT","DOUBLE","DOUBLE","INTEGER","DOUBLE"],
        "grants":["temp.main.orders"],"root":{"op":"fetch","input":sort,"offset":1,"count":3}});
    let bytes = inspect(&request, 2);
    request["grants"] = json!(["temp.main.orders", "temp.main.customers"]);
    assert_eq!(bytes, inspect(&request, 0));
    let root = decode_root(&bytes);
    assert_eq!(
        root.names,
        ["n", "id", "unique", "mean", "total", "lo", "hi"]
    );
    assert!(matches!(
        root.input.as_ref().unwrap().rel_type,
        Some(RelType::Fetch(_))
    ));
    let checked = validate_plan(&bytes, 0).unwrap();
    checked.check_capabilities().unwrap();
    for only in ["temp.main.orders", "temp.main.customers"] {
        assert!(checked.authorize(&[only.into()], None).is_err());
    }
}

#[test]
fn empty_schema_still_requires_both_cross_join_grants() {
    let mut left = read("orders");
    left["columns"] = json!([]);
    let mut request = json!({"names":["n"],"types":["BIGINT"],"grants":["orders","temp.main.customers"],
        "root":{"op":"aggregate","groups":[],"measures":[
            {"op":"measure","name":"count_star","ty":"BIGINT","args":[],"distinct":false}
        ],"input":{"op":"cross","left":left,"right":read("customers")}}});
    inspect(&request, 2);
    request["grants"][0] = json!("temp.main.orders");
    inspect(&request, 0);
}

#[test]
fn rejects_unknown_children_lossy_types_and_incomplete_metadata() {
    for expr in [
        json!({"op":"call","name":"secret","args":[col(0)],"ty":"INTEGER"}),
        json!({"op":"call","name":"add","args":[col(0),col(1)],"ty":"DOUBLE"}),
        json!({"op":"call","name":"equal","args":[col(0),col(0)],"ty":"INTEGER"}),
        json!({"op":"col","index":0,"secret":"ignored?"}),
        json!({"op":"call","name":"add","args":[col(0),{"op":"secret"}],"ty":"INTEGER"}),
        col(2),
        lit("DOUBLE", "NaN"),
        lit("BIGINT", "secret"),
        lit("INTEGER", "2147483648"),
    ] {
        let ty = expr["ty"].as_str().unwrap_or("INTEGER");
        inspect(
            &json!({"names":["a"],"types":[ty],"grants":[],"root":{
            "op":"project","input":read("orders"),"exprs":[expr]}}),
            1,
        );
    }
    for (name, ty) in [("sum", "BIGINT"), ("avg", "DOUBLE")] {
        inspect(
            &json!({"names":["s"],"types":[ty],"grants":[],"root":{
            "op":"aggregate","groups":[],"input":read("orders"),"measures":[
                {"op":"measure","name":name,"ty":ty,"args":[col(0)],"distinct":false}
            ]}}),
            1,
        );
    }
    // The verifier rejects duplicate root names before the policy checks grants.
    inspect(
        &json!({"names":["secret","SECRET"],"types":["INTEGER","DOUBLE"],"grants":[],"root":read("orders")}),
        3,
    );
}

#[test]
fn integer_sums_share_one_declared_i128_and_still_require_grants() {
    let sum = |index| {
        json!({"op":"measure","name":"sum","ty":"HUGEINT",
        "args":[col(index)],"distinct":false})
    };
    let mut input = read("orders");
    input["columns"][1]["ty"] = json!("BIGINT");
    let mut request = json!({"names":["a","b"],"types":["HUGEINT","HUGEINT"],
        "grants":[],"root":{"op":"aggregate","input":input,"groups":[],
        "measures":[sum(0),sum(1)]}});
    let denied = inspect(&request, 2);
    request["grants"] = json!(["temp.main.orders"]);
    let bytes = inspect(&request, 0);
    assert_eq!(denied, bytes);
    let plan = Plan::decode(bytes.as_slice()).unwrap();
    assert_eq!(plan.extensions.len(), 3);
    assert!(validate_plan(&bytes, 0).unwrap().bind(&[], None).is_err());
    let sql = validate_plan(&bytes, 0)
        .unwrap()
        .bind(&["temp.main.orders".into()], None)
        .unwrap();
    assert!(sql.contains(" AS HUGEINT)"));
    request["types"][1] = json!("BIGINT");
    inspect(&request, 1);
}

#[test]
fn ffi_handles_invalid_inputs_and_nesting_budget() {
    let mut out = LoomSqlResult::default();
    unsafe {
        assert_eq!(loom_duckdb_audit(ptr::null(), ptr::null_mut()), 4);
        for input in [ptr::null(), c"{".as_ptr()] {
            assert_eq!(loom_duckdb_audit(input, &mut out), 4);
            assert!(out.bytes.is_null() && !out.text.is_null());
            assert_eq!(loom_free_cstr(out.text), 0);
        }
    }
    let mut input = read("orders");
    for _ in 0..21 {
        input = json!({"op":"project","input":input,"exprs":[col(0)]});
    }
    inspect(
        &json!({"names":["id"],"types":["INTEGER"],"grants":["temp.main.orders"],"root":input}),
        1,
    );
}

#[test]
fn rejects_excessive_work_and_inconsistent_bridge_shapes() {
    let project = r#"{"op":"project","exprs":[{"op":"col","index":0}],"input":"#;
    let deep = format!(
        r#"{{"names":["id"],"types":["INTEGER"],"grants":[],"root":{}{}{}}}"#,
        project.repeat(100),
        read("orders"),
        "}".repeat(100)
    );
    assert!(matches!(audit(deep.as_bytes()), Outcome::Unsupported(_)));
    assert!(matches!(
        audit(&vec![b' '; LOOM_PLAN_MAX_BYTES + 1]),
        Outcome::Unsupported(_)
    ));
    let request = json!({"names":["id","amount"],"types":["INTEGER","DOUBLE"],"grants":vec!["temp.main.orders";2049],"root":read("orders")});
    inspect(&request, 1);
    inspect(
        &json!({"names":["id"],"types":["INTEGER"],"grants":[],"root":{
        "op":"read","columns":[["id","INTEGER",false]],"table":["temp","main","orders"]}}),
        1,
    );
    inspect(
        &json!([["id", "amount"], ["INTEGER", "DOUBLE"], [], read("orders")]),
        1,
    );
}

#[test]
fn casts_preserve_failure_behavior_nullability_and_root_schema() {
    use substrait_prost::expression::{cast::FailureBehavior, RexType};
    let mut request = json!({"names":["amount","try_id","id64"],
    "types":["BIGINT","INTEGER","BIGINT"],"grants":["temp.main.orders"],"root":{
        "op":"project","input":read("orders"),"exprs":[
            {"op":"cast","ty":"BIGINT","safe":false,"input":col(1)},
            {"op":"cast","ty":"INTEGER","safe":true,"input":lit("VARCHAR","secret")},
            {"op":"cast","ty":"BIGINT","safe":false,"input":col(0)}
        ]}});
    let project = project(&request);
    for (i, mode, target) in [
        (0, FailureBehavior::ThrowException, Kind::I64.ty(true)),
        (1, FailureBehavior::ReturnNull, Kind::I32.ty(true)),
        (2, FailureBehavior::ThrowException, Kind::I64.ty(false)),
    ] {
        let Some(RexType::Cast(cast)) = &project.expressions[i].rex_type else {
            panic!("missing cast")
        };
        assert_eq!(cast.failure_behavior(), mode);
        assert_eq!(cast.r#type, Some(target));
    }
    request["types"][0] = json!("HUGEINT");
    inspect(&request, 1);
    request["types"] = json!(["BIGINT"]);
    inspect(&request, 1);
}

#[test]
fn left_join_preserves_predicate_types_and_makes_only_right_output_nullable() {
    let mut right = read("orders");
    right["columns"][1] = json!({"name":"comment","ty":"VARCHAR","nullable":false});
    let on = json!({"op":"call","name":"and","ty":"BOOLEAN","args":[
        {"op":"call","name":"equal","ty":"BOOLEAN","args":[col(0),col(2)]},
        {"op":"call","name":"not_like","ty":"BOOLEAN","args":[col(3),lit("VARCHAR","%secret%")]}
    ]});
    let join = json!({"op":"left_join","left":read("customers"),"right":right,"condition":on});
    let request = json!({"names":["customer","order","flag"],"types":["INTEGER","INTEGER","BOOLEAN"],
    "grants":["temp.main.customers","temp.main.orders"],"root":{
        "op":"project","input":join,"exprs":[
            {"op":"call","name":"add","ty":"INTEGER","args":[col(0),lit("INTEGER","1")]},
            {"op":"call","name":"add","ty":"INTEGER","args":[col(2),lit("INTEGER","1")]},
            {"op":"call","name":"like","ty":"BOOLEAN","args":[col(3),lit("VARCHAR","%x%")]}
        ]}});
    let project = project(&request);
    let Some(RelType::Join(join)) = &project.input.as_ref().unwrap().rel_type else {
        panic!("missing join")
    };
    assert_eq!(join.r#type(), substrait_prost::join_rel::JoinType::Left);
    let output = |e: &substrait_prost::Expression| {
        let Some(substrait_prost::expression::RexType::ScalarFunction(f)) = &e.rex_type else {
            panic!("missing function")
        };
        f.output_type.clone().unwrap()
    };
    assert_eq!(
        output(join.expression.as_ref().unwrap()),
        Kind::Bool.ty(false)
    );
    assert_eq!(output(&project.expressions[0]), Kind::I32.ty(false));
    assert_eq!(output(&project.expressions[1]), Kind::I32.ty(true));
    assert_eq!(output(&project.expressions[2]), Kind::Bool.ty(true));
}

#[test]
fn literal_types_come_from_duckdb_even_when_values_fit_narrower_types() {
    use substrait_prost::expression::{literal::LiteralType as L, RexType};
    let request = json!({"names":["ok","small","wide","number","label"],
    "types":["BOOLEAN","INTEGER","BIGINT","DOUBLE","VARCHAR"],
    "grants":["temp.main.orders"],"root":{
        "op":"project","input":read("orders"),"exprs":[
            lit("BOOLEAN","true"),lit("INTEGER","-2147483648"),lit("BIGINT","1"),
            lit("DOUBLE","1.0000000000000002"),lit("VARCHAR","O'Hara\n東京")
        ]}});
    let expressions = project(&request).expressions;
    let values = expressions
        .iter()
        .map(|e| {
            let Some(RexType::Literal(value)) = &e.rex_type else {
                panic!("missing literal")
            };
            value.literal_type.clone().unwrap()
        })
        .collect::<Vec<_>>();
    assert_eq!(
        values,
        [
            L::Boolean(true),
            L::I32(i32::MIN),
            L::I64(1),
            L::Fp64(1.0 + f64::EPSILON),
            L::String("O'Hara\n東京".into())
        ]
    );
}
