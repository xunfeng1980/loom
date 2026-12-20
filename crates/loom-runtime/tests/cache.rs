#![cfg(feature = "jit")]

use serde_json::json;
use std::{sync::Barrier, thread};
use substrait_l2core::{Backend, HostCatalog, Program, RunLimits};

const PLAN: &[u8] = include_bytes!("../../../conformance/v1/plans/sensor.substrait");

#[test]
fn concurrent_cold_start_compiles_once_and_never_reuses_bindings() {
    let start = Barrier::new(8);
    let misses = thread::scope(|scope| {
        let jobs: Vec<_> = (20i32..28)
            .map(|value| {
                let start = &start;
                scope.spawn(move || {
                    let plan = Program::load(PLAN).unwrap();
                    let catalog = HostCatalog::new().with_input(value.to_le_bytes().to_vec());
                    start.wait();
                    let result = plan
                        .run_with_backend(&catalog, Backend::Jit, &RunLimits::default())
                        .unwrap();
                    assert_eq!(
                        json!(result.rows),
                        json!([[1, value, value, value, f64::from(value)]])
                    );
                    let denied = RunLimits {
                        max_steps: 0,
                        ..Default::default()
                    };
                    assert_eq!(
                        plan.run(&catalog, &denied).unwrap_err().code(),
                        "step_budget"
                    );
                    assert_eq!(
                        plan.run(&HostCatalog::new(), &RunLimits::default())
                            .unwrap_err()
                            .code(),
                        "missing_input"
                    );
                    !result.cache_hit.unwrap()
                })
            })
            .collect();
        jobs.into_iter()
            .map(|job| job.join().unwrap())
            .filter(|miss| *miss)
            .count()
    });
    assert_eq!(misses, 1);
}
