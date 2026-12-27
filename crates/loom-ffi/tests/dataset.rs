#![cfg(feature = "jit")]

use arrow_array::ffi::{FFI_ArrowArray, FFI_ArrowSchema};
use loom_ffi::l2s1::{
    l2s1_carray::loom_l2s1_free_carray, l2s1_dataset::*, loom_l2s1_last_error, LoomStreamOptions,
    LOOM_L2S1_INVALID_ARGUMENT, LOOM_L2S1_OK,
};
use loom_runtime::{dataset::pack, HostPolicy, RunLimits, StreamOptions};
use std::{
    ffi::{c_void, CStr},
    io::Cursor,
    ptr,
};

const EXAMPLE: &[u8] = include_bytes!("../../../assets/neware/first.loom.tar");

struct Input {
    bytes: Vec<u8>,
    position: usize,
    // Simulate a host read error without returning an invalid buffer.
    stop: usize,
    bad_count: bool,
}

impl Input {
    fn new(bytes: &[u8]) -> Self {
        Self {
            bytes: bytes.to_vec(),
            position: 0,
            stop: usize::MAX,
            bad_count: false,
        }
    }

    fn source(&mut self) -> LoomDatasetSource {
        LoomDatasetSource {
            read: Some(read),
            context: ptr::from_mut(self).cast(),
            limits: RunLimits::default().into(),
            stream: ptr::null(),
            policy_bytes: ptr::null(),
            policy_len: 0,
        }
    }
}

// SAFETY: tests pass a live, exclusively accessed Input until each call
// returns. The ABI supplies exactly capacity writable bytes.
unsafe extern "C" fn read(context: *mut c_void, dest: *mut u8, capacity: usize) -> isize {
    let src = unsafe { &mut *context.cast::<Input>() };
    if src.bad_count {
        return capacity as isize + 1;
    }
    if src.position >= src.stop {
        return -1;
    }
    let n = capacity
        .min(17)
        .min(src.bytes.len() - src.position)
        .min(src.stop - src.position);
    unsafe { ptr::copy_nonoverlapping(src.bytes[src.position..].as_ptr(), dest, n) };
    src.position += n;
    n as isize
}

fn last_error() -> String {
    unsafe { CStr::from_ptr(loom_l2s1_last_error()) }
        .to_string_lossy()
        .into_owned()
}

fn execute(
    source: &LoomDatasetSource,
    binding: Option<&LoomDatasetBinding>,
    expected: Result<i64, &str>,
) {
    let mut array = FFI_ArrowArray::empty();
    let mut schema = FFI_ArrowSchema::empty();
    let rc = unsafe {
        loom_l2s1_dataset_run_carray(
            source,
            binding.map_or(ptr::null(), ptr::from_ref),
            &mut array,
            &mut schema,
        )
    };
    match expected {
        Ok(n) => {
            assert_eq!(rc, LOOM_L2S1_OK, "{}", last_error());
            assert_eq!(array.length, n);
            assert!(array.release.is_some() && schema.release.is_some());
            assert_eq!(
                unsafe { loom_l2s1_free_carray(&mut array, &mut schema) },
                LOOM_L2S1_OK
            );
        }
        Err(key) => {
            assert_ne!(rc, LOOM_L2S1_OK);
            assert!(last_error().contains(key), "{}", last_error());
        }
    }
    assert!(array.release.is_none() && schema.release.is_none());
}

#[test]
fn schema_is_metadata_only_and_fresh_limits_policy_and_bindings_precede_payload() {
    let mut input = Input::new(EXAMPLE);
    let mut schema = FFI_ArrowSchema::empty();
    let mut binding = LoomDatasetBinding::default();
    assert_eq!(
        unsafe { loom_l2s1_dataset_schema(&input.source(), &mut binding, &mut schema) },
        LOOM_L2S1_OK
    );
    assert_eq!(binding.input_bytes, 1616);
    assert_eq!(schema.n_children, 6);
    let offset = input.position;
    assert_eq!(
        offset + binding.input_bytes.next_multiple_of(512) as usize + 1024,
        EXAMPLE.len()
    );
    unsafe { loom_l2s1_free_carray(ptr::null_mut(), &mut schema) };
    let mut changed = binding;
    changed.input_blake3[0] ^= 1;
    input.position = 0;
    execute(
        &input.source(),
        Some(&changed),
        Err("changed after binding"),
    );
    assert_eq!(input.position, offset);
    input.position = 0;
    let mut limited = input.source();
    limited.limits.max_input_bytes = binding.input_bytes - 1;
    execute(&limited, Some(&binding), Err("input_budget"));
    assert_eq!(input.position, offset);
    input.position = 0;
    let mut deny = input.source();
    let policy = br#"{"capabilities":[]}"#;
    deny.policy_bytes = policy.as_ptr();
    deny.policy_len = policy.len();
    execute(&deny, Some(&binding), Err("policy_denied"));
    assert_eq!(input.position, offset);
    input.position = 0;
    execute(&input.source(), Some(&binding), Ok(3));
    assert_eq!(input.position, EXAMPLE.len());
}

#[test]
fn invalid_callbacks_and_last_byte_errors_leave_no_arrow_result() {
    let mut input = Input::new(EXAMPLE);
    let mut schema = FFI_ArrowSchema::empty();
    let mut source = input.source();
    source.read = None;
    let mut binding = LoomDatasetBinding::default();
    assert_eq!(
        unsafe { loom_l2s1_dataset_schema(&source, &mut binding, &mut schema) },
        LOOM_L2S1_INVALID_ARGUMENT
    );
    assert!(schema.release.is_none());
    input.bad_count = true;
    execute(&input.source(), None, Err("host dataset read failed"));
    input.bad_count = false;
    input.stop = EXAMPLE.len() - 1;
    execute(&input.source(), None, Err("host dataset read failed"));
    assert_eq!(input.position, input.stop);
    let mut corrupt = Input::new(EXAMPLE);
    *corrupt.bytes.last_mut().unwrap() = 1;
    execute(&corrupt.source(), None, Err("invalid_dataset"));
}

#[test]
fn streaming_dataset_keeps_the_aggregate_private_until_eof() {
    let plan = include_bytes!("../../../conformance/v1/plans/packets.substrait");
    let data = include_bytes!("../../../assets/program-distribution/kaitai/packets.bin");
    let mut bytes = Cursor::new(vec![]);
    pack(
        plan,
        Cursor::new(data),
        &mut bytes,
        &HostPolicy::portable(),
        &RunLimits::default(),
        None,
    )
    .unwrap();
    let mut opts = LoomStreamOptions::from(StreamOptions {
        chunk_bytes: 1,
        ..Default::default()
    });
    let mut input = Input::new(bytes.get_ref());
    let mut source = input.source();
    source.stream = &opts;
    execute(&source, None, Ok(1));
    let mut bad = Input::new(bytes.get_ref());
    *bad.bytes.last_mut().unwrap() = 1;
    let mut source = bad.source();
    source.stream = &opts;
    execute(&source, None, Err("invalid_dataset"));
    let mut unsupported = Input::new(bytes.get_ref());
    opts.window_rows = 1;
    let mut source = unsupported.source();
    source.stream = &opts;
    execute(&source, None, Err("unsupported_streaming"));
}
