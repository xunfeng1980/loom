#![cfg(feature = "physical")]

use loom_ffi::{
    interp::physical::{
        Encoding::{self, *},
        VerifiedKernel,
    },
    jit::physical::{duckdb::DuckDbCache, UNSUPPORTED},
};

#[test]
fn duckdb_execution_engine_reports_unsupported_for_every_template() {
    for encoding in [RunEnds, PackedStatus, Fsst3] {
        assert_unsupported(&mut DuckDbCache::default(), encoding);
    }
}

fn assert_unsupported(cache: &mut DuckDbCache, encoding: Encoding) {
    match cache.get(&VerifiedKernel::verify(encoding).unwrap()) {
        Ok(_) => panic!("experimental DuckDB physical MLIR unexpectedly compiled"),
        Err(error) => assert_eq!(error, UNSUPPORTED),
    }
    assert_eq!(cache.compilations(), 0);
}
