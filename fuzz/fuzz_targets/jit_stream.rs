#![no_main]

use libfuzzer_sys::fuzz_target;
use loom_jit_fuzz::{case::StreamCase, decode, dump, oracle::run_stream};

fuzz_target!(|bytes: &[u8]| {
    let Some(case) = decode::<StreamCase>(bytes) else {
        return;
    };
    if let Err(error) = run_stream(&case) {
        panic!("JIT stream differential: {error:#}\n{}", dump(&case));
    }
});
