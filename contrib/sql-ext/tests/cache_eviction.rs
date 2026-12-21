#![cfg(all(feature = "frontend", feature = "jit"))]
// LRU order is process-wide. Use a separate test executable so no query
// in a parallel integration test inserts entries between these calls.
mod support;
use loom_jit::Limits;
use support::compile;

#[test]
fn bounded_native_cache_evicts_oldest_entry() {
    let hit = |n| {
        compile(&format!("SELECT {n}"), None)
            .unwrap()
            .run(&Limits::default())
            .unwrap()
            .cache_hit
    };
    for n in 1..=16 {
        assert_eq!(hit(n), Some(false))
    }
    assert_eq!(hit(1), Some(true));
    assert_eq!(hit(17), Some(false));
    assert_eq!(hit(2), Some(false));
    assert_eq!(hit(1), Some(true));
}
