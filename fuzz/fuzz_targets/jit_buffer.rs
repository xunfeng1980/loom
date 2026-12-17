#![no_main]

use libfuzzer_sys::fuzz_target;
use loom_jit_fuzz::{case::Case, decode, dump, oracle::run_buffer};

fuzz_target!(|bytes: &[u8]| {
    let Some(case) = decode::<Case>(bytes) else {
        return;
    };
    if let Err(error) = run_buffer(&case) {
        panic!("JIT buffer differential: {error:#}\n{}", dump(&case));
    }
});
