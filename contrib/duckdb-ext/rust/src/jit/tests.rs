use super::*;
use crate::audit::loom_duckdb_audit;
use loom_ffi::ffi::{loom_free_bytes, loom_free_cstr};
use loom_substrait_scan::validate_portable_plan;
use serde_json::{json, Value};
use std::{ffi::CStr, ptr};

fn read(table: &str, columns: &[(&str, bool)]) -> Value {
    json!({
        "op": "read",
        "table": ["temp", "main", table],
        "columns": columns.iter().map(|(name, nullable)| json!({
            "name": name,
            "ty": "INTEGER",
            "nullable": nullable,
        })).collect::<Vec<_>>(),
    })
}

fn col(index: usize) -> Value {
    json!({"op": "col", "index": index})
}

fn int(value: i32) -> Value {
    json!({"op": "lit", "ty": "INTEGER", "value": value.to_string()})
}

fn call(name: &str, ty: &str, args: Vec<Value>) -> Value {
    json!({"op": "call", "name": name, "ty": ty, "args": args})
}

fn audited(request: Value) -> Vec<u8> {
    let request = CString::new(request.to_string()).unwrap();
    let mut out = LoomSqlResult::default();
    unsafe {
        assert_eq!(loom_duckdb_audit(request.as_ptr(), &mut out), 0);
        assert!(!out.bytes.is_null() && out.text.is_null());
        let bytes = std::slice::from_raw_parts(out.bytes, out.len).to_vec();
        assert_eq!(loom_free_bytes(out.bytes, out.len), 0);
        bytes
    }
}

fn prepared(source: &[u8]) -> (i32, Vec<u8>, String) {
    let mut out = LoomSqlResult::default();
    unsafe {
        let status = loom_duckdb_jit_prepare(source.as_ptr(), source.len(), &mut out);
        let plan = if out.bytes.is_null() {
            assert_eq!(out.len, 0);
            Vec::new()
        } else {
            let bytes = std::slice::from_raw_parts(out.bytes, out.len).to_vec();
            assert_eq!(loom_free_bytes(out.bytes, out.len), 0);
            bytes
        };
        let sql = if out.text.is_null() {
            String::new()
        } else {
            let text = CStr::from_ptr(out.text).to_str().unwrap().to_owned();
            assert_eq!(loom_free_cstr(out.text), 0);
            text
        };
        assert_eq!(status == 0, !plan.is_empty() && !sql.is_empty());
        (status, plan, sql)
    }
}

fn root(plan: &Plan) -> &RelRoot {
    let [relation] = plan.relations.as_slice() else {
        panic!("expected one root")
    };
    let Some(plan_rel::RelType::Root(root)) = &relation.rel_type else {
        panic!("expected root")
    };
    root
}

fn normalized(plan: &[u8]) -> Plan {
    assert!((1..=MAX_PLAN_BYTES).contains(&plan.len()));
    let decoded = Plan::decode(plan).unwrap();
    assert_eq!(decoded.encode_to_vec(), plan);
    assert_eq!(decoded.version.as_ref().unwrap().producer, PRODUCER);
    assert_eq!(decoded.expected_type_urls, [record::URL]);
    validate_portable_plan(plan).unwrap();
    decoded
}

#[test]
fn normalizes_customer_filter_project_and_prunes_input() {
    let source = audited(json!({
        "names": ["customer"],
        "types": ["INTEGER"],
        "grants": ["temp.main.orders"],
        "root": {
            "op": "project",
            "input": {
                "op": "filter",
                "input": read("orders", &[("unused", false), ("customer", false), ("tail", false)]),
                "condition": call("gt", "BOOLEAN", vec![col(1), json!({
                    "op": "cast",
                    "ty": "INTEGER",
                    "safe": false,
                    "input": int(1),
                })]),
            },
            "exprs": [col(1)],
        },
    }));
    let (status, bytes, sql) = prepared(&source);
    assert_eq!(status, 0);
    let plan = normalized(&bytes);
    let root = root(&plan);
    assert_eq!(root.names, ["customer"]);
    let Some(RelType::Project(project)) = &root.input.as_ref().unwrap().rel_type else {
        panic!("expected project")
    };
    assert_eq!(project.expressions.len(), 1);
    assert_eq!(direct_field(&project.expressions[0]), Some(0));
    let Some(EmitKind::Emit(emit)) = &project.common.as_ref().unwrap().emit_kind else {
        panic!("expected emit")
    };
    assert_eq!(emit.output_mapping, [1]);
    let Some(RelType::Filter(filter)) = &project.input.as_ref().unwrap().rel_type else {
        panic!("expected filter")
    };
    let Some(RexType::ScalarFunction(condition)) = &filter.condition.as_ref().unwrap().rex_type
    else {
        panic!("expected comparison")
    };
    let Some(ArgType::Value(customer)) = &condition.arguments[0].arg_type else {
        panic!("expected customer argument")
    };
    assert_eq!(direct_field(customer), Some(0));
    let Some(ArgType::Value(one)) = &condition.arguments[1].arg_type else {
        panic!("expected literal argument")
    };
    assert_eq!(one, &lit(LiteralType::I32(1)));
    let Some(RelType::Read(read)) = &filter.input.as_ref().unwrap().rel_type else {
        panic!("expected record read")
    };
    let schema = read.base_schema.as_ref().unwrap();
    assert_eq!(schema.names, ["customer"]);
    assert_eq!(
        schema.r#struct.as_ref().unwrap().types,
        [ScalarType::Integer.ty()]
    );
    let Some(ReadType::ExtensionTable(table)) = &read.read_type else {
        panic!("expected extension table")
    };
    let detail = table.detail.as_ref().unwrap();
    assert_eq!(detail.type_url, record::URL);
    let layout = RecordInput::decode(detail.value.as_slice()).unwrap();
    assert_eq!(layout.repeat, record_input::Repeat::Eos as i32);
    assert_eq!(layout.row.len(), 1);
    assert_eq!(layout.row[0].name, "customer");
    assert_eq!(layout.row[0].kind, record_field::Kind::S4le as i32);
    assert!(sql.contains("typeof(") && sql.contains(" IS NULL"));
    assert!(sql.contains("\"customer\""));
    assert!(sql.contains("\"temp\".\"main\".\"orders\""));
    assert!(!sql.contains("unused") && !sql.contains("tail") && !sql.contains("WHERE"));
}

#[test]
fn non_literal_identity_cast_still_falls_back() {
    let source = audited(json!({
        "names": ["customer"],
        "types": ["INTEGER"],
        "grants": ["temp.main.orders"],
        "root": {
            "op": "project",
            "input": read("orders", &[("customer", false)]),
            "exprs": [{
                "op": "cast",
                "ty": "INTEGER",
                "safe": false,
                "input": col(0),
            }],
        },
    }));
    assert_eq!(prepared(&source).0, 1);
}

#[test]
fn integer_arithmetic_is_always_checked() {
    for operation in ["add", "subtract", "multiply"] {
        let source = audited(json!({
            "names": ["result"],
            "types": ["INTEGER"],
            "grants": ["temp.main.orders"],
            "root": {
                "op": "project",
                "input": read("orders", &[("customer", false)]),
                "exprs": [call(operation, "INTEGER", vec![col(0), int(2)])],
            },
        }));
        let (status, bytes, _) = prepared(&source);
        assert_eq!(status, 0, "{operation}");
        let plan = normalized(&bytes);
        let Some(RelType::Project(project)) = &root(&plan).input.as_ref().unwrap().rel_type else {
            panic!("expected project")
        };
        let Some(RexType::ScalarFunction(function)) = &project.expressions[0].rex_type else {
            panic!("expected arithmetic")
        };
        assert_eq!(function.options, checked_overflow(), "{operation}");
    }
}

#[test]
fn nested_project_prunes_unused_overflow_and_remaps_sparse_outputs() {
    let source = audited(json!({
        "names": ["b_again", "b_plus", "b_duplicate", "a", "a_times"],
        "types": ["INTEGER", "INTEGER", "INTEGER", "INTEGER", "INTEGER"],
        "grants": ["temp.main.orders"],
        "root": {
            "op": "project",
            "input": {
                "op": "project",
                "input": read("orders", &[("a", false), ("b", false), ("c", false)]),
                "exprs": [
                    col(0),
                    call("add", "INTEGER", vec![col(1), int(10)]),
                    col(2),
                    call("add", "INTEGER", vec![col(2), int(i32::MAX)]),
                    col(1),
                    call("multiply", "INTEGER", vec![col(0), int(2)]),
                ],
            },
            "exprs": [col(4), col(1), col(4), col(0), col(5)],
        },
    }));
    let (status, bytes, sql) = prepared(&source);
    assert_eq!(status, 0);
    let plan = normalized(&bytes);
    let Some(RelType::Project(outer)) = &root(&plan).input.as_ref().unwrap().rel_type else {
        panic!("expected outer project")
    };
    assert_eq!(
        outer
            .expressions
            .iter()
            .map(|expression| direct_field(expression).unwrap())
            .collect::<Vec<_>>(),
        [2, 1, 2, 0, 3]
    );
    let Some(EmitKind::Emit(outer_emit)) = &outer.common.as_ref().unwrap().emit_kind else {
        panic!("expected outer emit")
    };
    assert_eq!(outer_emit.output_mapping, [4, 5, 6, 7, 8]);

    let Some(RelType::Project(inner)) = &outer.input.as_ref().unwrap().rel_type else {
        panic!("expected inner project")
    };
    assert_eq!(inner.expressions.len(), 4);
    assert_eq!(direct_field(&inner.expressions[0]), Some(0));
    assert_eq!(direct_field(&inner.expressions[2]), Some(1));
    let Some(RexType::ScalarFunction(add)) = &inner.expressions[1].rex_type else {
        panic!("expected used add")
    };
    let Some(ArgType::Value(ten)) = &add.arguments[1].arg_type else {
        panic!("expected add literal")
    };
    assert_eq!(ten, &lit(LiteralType::I32(10)));
    let Some(RexType::ScalarFunction(multiply)) = &inner.expressions[3].rex_type else {
        panic!("expected used multiply")
    };
    let Some(ArgType::Value(two)) = &multiply.arguments[1].arg_type else {
        panic!("expected multiply literal")
    };
    assert_eq!(two, &lit(LiteralType::I32(2)));
    let Some(EmitKind::Emit(inner_emit)) = &inner.common.as_ref().unwrap().emit_kind else {
        panic!("expected inner emit")
    };
    assert_eq!(inner_emit.output_mapping, [2, 3, 4, 5]);

    let Some(RelType::Read(read)) = &inner.input.as_ref().unwrap().rel_type else {
        panic!("expected pruned read")
    };
    assert_eq!(read.base_schema.as_ref().unwrap().names, ["a", "b"]);
    assert!(!sql.contains("\"c\""));
}

#[test]
fn aggregate_join_and_nullable_plans_fall_back() {
    let sum = audited(json!({
        "names": ["total"],
        "types": ["HUGEINT"],
        "grants": ["temp.main.orders"],
        "root": {
            "op": "aggregate",
            "input": read("orders", &[("customer", false)]),
            "groups": [],
            "measures": [{
                "op": "measure",
                "name": "sum",
                "ty": "HUGEINT",
                "distinct": false,
                "args": [col(0)],
            }],
        },
    }));
    assert_eq!(prepared(&sum).0, 1);

    let join = audited(json!({
        "names": ["order_id", "customer_id"],
        "types": ["INTEGER", "INTEGER"],
        "grants": ["temp.main.orders", "temp.main.customers"],
        "root": {
            "op": "join",
            "left": read("orders", &[("id", false)]),
            "right": read("customers", &[("id", false)]),
            "condition": call("equal", "BOOLEAN", vec![col(0), col(1)]),
        },
    }));
    assert_eq!(prepared(&join).0, 1);

    let nullable = audited(json!({
        "names": ["customer"],
        "types": ["INTEGER"],
        "grants": ["temp.main.orders"],
        "root": {
            "op": "project",
            "input": read("orders", &[("customer", true)]),
            "exprs": [col(0)],
        },
    }));
    assert_eq!(prepared(&nullable).0, 1);
}

#[test]
fn ffi_rejects_null_and_unverified_inputs() {
    let mut out = LoomSqlResult::default();
    unsafe {
        assert_eq!(loom_duckdb_jit_prepare(ptr::null(), 0, ptr::null_mut()), 2);
        assert_eq!(loom_duckdb_jit_prepare(ptr::null(), 0, &mut out), 2);
        assert!(out.bytes.is_null() && out.text.is_null());
        let invalid = [0xff];
        assert_eq!(loom_duckdb_jit_prepare(invalid.as_ptr(), 1, &mut out), 2);
        assert!(out.bytes.is_null() && out.text.is_null());
        assert_eq!(
            loom_duckdb_jit_prepare(invalid.as_ptr(), LOOM_PLAN_MAX_BYTES + 1, &mut out),
            2
        );
    }
}
