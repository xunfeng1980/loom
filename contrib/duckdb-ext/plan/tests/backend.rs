use loom_duckdb_plan::{self as duckdb, DuckDbPlan};
use loom_substrait_scan::{program, validate_plan};
use program::Op::ReadI32Le;
use prost::Message;
use substrait_prost::{plan_rel, Plan};

#[test]
fn rebinding_never_caches_a_path_or_grant() {
    let data = program::encode(&[3, 0, 0, 0], &[ReadI32Le], &[ReadI32Le]).unwrap();
    let plan = validate_plan(&data, 0).unwrap();
    assert_eq!(plan.plan().encode_to_vec(), data);
    assert_eq!(plan.root().names, ["value"]);
    assert_eq!(plan.output_types().len(), 1);
    let a = duckdb::bind(&plan, &[], Some("a'b.bin")).unwrap();
    assert!(a.contains("'a''b.bin'"));
    assert!(duckdb::bind(&plan, &[], None)
        .unwrap_err()
        .contains("denied"));
    assert!(duckdb::bind_decoded(&plan, &[3]).is_err());
    let b = plan.bind(&[], Some("other.bin")).unwrap();
    assert!(b.contains("'other.bin'") && !b.contains("a''b.bin"));
    assert_eq!(plan.plan().encode_to_vec(), data);
}

#[test]
fn buffer_does_not_authorize_unselected_catalog_reads() {
    let data = program::encode_input(&[ReadI32Le], &[ReadI32Le]).unwrap();
    let mut p = Plan::decode(data.as_slice()).unwrap();
    let mut other =
        Plan::decode(&include_bytes!("../../../../assets/plans/orders.substrait")[..]).unwrap();
    assert!(matches!(
        other.relations[0].rel_type,
        Some(plan_rel::RelType::Root(_))
    ));
    p.relations.append(&mut other.relations);
    p.extensions = other.extensions;
    p.extension_urns = other.extension_urns;
    p.execution_behavior = other.execution_behavior;
    let bytes = p.encode_to_vec();
    for root in [0, 1] {
        let checked = validate_plan(&bytes, root).unwrap();
        assert!(checked.authorize_buffer(true).is_err());
        assert!(checked.authorize(&[], Some("sensor.bin")).is_err());
        assert!(duckdb::bind_decoded(&checked, &[3]).is_err());
        assert!(checked.bind(&[], Some("sensor.bin")).is_err());
    }
}
