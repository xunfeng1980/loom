use loom_sql::{
    distribution::{Capability, HostPolicy, Program},
    Backend, Limits,
};
const PLAN: &[u8] = include_bytes!("fixtures/analyze.substrait");
const DATA: &[u8] = include_bytes!("../../../assets/program-distribution/sensor.bin");

#[cfg(feature = "jit")]
#[test]
fn grants_and_exact_overloads_are_host_owned_and_rechecked() {
    let p = Program::load(PLAN).unwrap();
    let invoke = |policy: &HostPolicy| {
        p.run_authorized(Some(DATA), Backend::Auto, &Limits::default(), policy)
    };
    let policy = HostPolicy::only(&["decode", "compare", "aggregate"]).unwrap();
    let signatures = [
        "gte:any_any",
        "count:",
        "sum:i32",
        "avg:fp64",
        "min:i32",
        "max:i32",
    ];
    let granted = policy.clone().with_functions(&signatures).unwrap();
    let r = invoke(&granted).unwrap();
    assert!(invoke(&HostPolicy::default()).is_err());
    assert!(invoke(&policy.clone().reject_fallible()).is_err());
    assert!(invoke(&policy.clone().reject_nullable()).is_err());
    let mut changed = signatures;
    changed[2] = "sum:i64";
    let denied = policy.with_functions(&changed).unwrap();
    assert_eq!(
        invoke(&denied).unwrap_err().to_string(),
        "function denied: sum:i32"
    );
    assert_eq!(invoke(&granted).unwrap().rows, r.rows);
    assert_eq!(p.requirements().functions["sum:i32"], Capability::Aggregate);
    assert!(HostPolicy::only(&["*"]).is_err());
}

#[cfg(feature = "frontend")]
#[test]
fn conditional_calls_and_decoding_math_cannot_bypass_requirements() {
    use loom_sql::distribution::compile;
    let plan = |sql: &str| Program::load(&compile(sql).unwrap()).unwrap();
    let pure = plan("SELECT 1 AS n");
    let empty = HostPolicy::only(&[])
        .unwrap()
        .reject_fallible()
        .reject_nullable();
    empty.authorize(&pure).unwrap();
    let conditional = plan("SELECT CASE WHEN TRUE THEN 7 ELSE 2147483647 + 1 END AS n");
    assert_eq!(
        empty.authorize(&conditional).unwrap_err().to_string(),
        "capability denied: arithmetic"
    );
    let foo = plan(include_str!("../examples/foozip.sql"));
    let limited = HostPolicy::only(&["decode", "compare", "aggregate"]).unwrap();
    assert_eq!(
        limited.authorize(&foo).unwrap_err().to_string(),
        "capability denied: arithmetic"
    );
    let nullable = plan("SELECT min(x) AS x FROM (VALUES (1)) AS a(x) WHERE FALSE");
    let strict = HostPolicy::portable().reject_fallible();
    strict.authorize(&nullable).unwrap();
    assert!(strict.reject_nullable().authorize(&nullable).is_err());
}
