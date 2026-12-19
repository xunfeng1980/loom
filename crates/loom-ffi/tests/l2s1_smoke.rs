use std::ffi::{CStr, CString};
use std::path::{Path, PathBuf};
use std::process::Command;

use arrow_array::{
    Array, BooleanArray, Float32Array, Float64Array, Int32Array, Int64Array, RecordBatch,
    StringArray,
};
use arrow_ipc::reader::StreamReader;
use loom_ffi::l2s1::{
    loom_l2s1_abi_version, loom_l2s1_close, loom_l2s1_free_bytes, loom_l2s1_last_error,
    loom_l2s1_load, loom_l2s1_run, LoomRunLimits, LOOM_L2S1_ABI_VERSION,
    LOOM_L2S1_INVALID_ARGUMENT, LOOM_L2S1_INVALID_BUFFER, LOOM_L2S1_INVALID_HANDLE, LOOM_L2S1_OK,
    LOOM_L2S1_RUN_ERROR,
};
use prost::Message;
use substrait_l2core::builder::{self, literal, PlanBuilder};
use substrait_l2core::proto::expression::literal::LiteralType;
use substrait_l2core::proto::r#type::{self as ty, Nullability};
use substrait_l2core::proto::{Rel, Type};
use substrait_l2core::record::{record_field, record_input, RecordField, RecordInput};
use substrait_l2core::RunLimits;

fn names(names: &[&str]) -> Vec<String> {
    names.iter().map(|name| (*name).into()).collect()
}

fn boolean(nullable: bool) -> Type {
    Type {
        kind: Some(ty::Kind::Bool(ty::Boolean {
            nullability: nullability(nullable),
            ..Default::default()
        })),
    }
}

fn i32_type(nullable: bool) -> Type {
    Type {
        kind: Some(ty::Kind::I32(ty::I32 {
            nullability: nullability(nullable),
            ..Default::default()
        })),
    }
}

fn i64_type(nullable: bool) -> Type {
    Type {
        kind: Some(ty::Kind::I64(ty::I64 {
            nullability: nullability(nullable),
            ..Default::default()
        })),
    }
}

fn fp32_type(nullable: bool) -> Type {
    Type {
        kind: Some(ty::Kind::Fp32(ty::Fp32 {
            nullability: nullability(nullable),
            ..Default::default()
        })),
    }
}

fn fp64_type(nullable: bool) -> Type {
    Type {
        kind: Some(ty::Kind::Fp64(ty::Fp64 {
            nullability: nullability(nullable),
            ..Default::default()
        })),
    }
}

fn string_type(nullable: bool) -> Type {
    Type {
        kind: Some(ty::Kind::String(ty::String {
            nullability: nullability(nullable),
            ..Default::default()
        })),
    }
}

fn nullability(nullable: bool) -> i32 {
    (if nullable {
        Nullability::Nullable
    } else {
        Nullability::Required
    }) as i32
}

fn encode(rel: Rel, columns: &[&str]) -> Vec<u8> {
    PlanBuilder::new().root(rel, names(columns)).encode_to_vec()
}

fn virtual_plan() -> Vec<u8> {
    encode(
        builder::values(
            builder::schema(names(&["n"]), vec![i32_type(false)]),
            vec![
                vec![literal(LiteralType::I32(7))],
                vec![literal(LiteralType::I32(9))],
            ],
        ),
        &["n"],
    )
}

fn all_types_plan() -> Vec<u8> {
    let types = vec![
        boolean(true),
        i32_type(true),
        i64_type(true),
        fp32_type(true),
        fp64_type(true),
        string_type(true),
    ];
    let columns = ["b", "i32", "i64", "f32", "f64", "s"];
    let rows = vec![
        vec![
            literal(LiteralType::Boolean(true)),
            literal(LiteralType::I32(-42)),
            literal(LiteralType::I64(9_000_000_000)),
            literal(LiteralType::Fp32(0.25)),
            literal(LiteralType::Fp64(-8.5)),
            literal(LiteralType::String("loom".into())),
        ],
        types.iter().cloned().map(builder::null).collect(),
    ];
    encode(
        builder::values(builder::schema(names(&columns), types), rows),
        &columns,
    )
}

fn record_layout() -> RecordInput {
    RecordInput {
        row: vec![RecordField {
            name: "n".into(),
            kind: record_field::Kind::S4le as i32,
            ..Default::default()
        }],
        repeat: record_input::Repeat::Eos as i32,
        ..Default::default()
    }
}

fn anonymous_plan() -> Vec<u8> {
    encode(builder::record(&record_layout()).unwrap(), &["n"])
}

fn named_plan() -> Vec<u8> {
    encode(
        builder::named(
            names(&["db", "sensor"]),
            builder::schema(names(&["n"]), vec![i32_type(false)]),
        ),
        &["n"],
    )
}

fn limits() -> LoomRunLimits {
    LoomRunLimits::from(RunLimits::default())
}

fn last_error() -> String {
    unsafe { CStr::from_ptr(loom_l2s1_last_error()) }
        .to_string_lossy()
        .into_owned()
}

fn decode_ipc(bytes: &[u8]) -> Vec<RecordBatch> {
    let reader = StreamReader::try_new(bytes, None).unwrap();
    reader.map(|batch| batch.unwrap()).collect()
}

unsafe fn load(bytes: &[u8]) -> *mut loom_ffi::l2s1::LoomL2S1Handle {
    let handle = unsafe { loom_l2s1_load(bytes.as_ptr(), bytes.len()) };
    assert!(!handle.is_null(), "{}", last_error());
    handle
}

unsafe fn run(
    handle: *const loom_ffi::l2s1::LoomL2S1Handle,
    table_name: Option<&CStr>,
    input: Option<&[u8]>,
) -> Vec<u8> {
    let mut out = std::ptr::null_mut();
    let mut out_len = 0;
    let table_name = table_name.map_or(std::ptr::null(), CStr::as_ptr);
    let input_ptr = input.map_or(std::ptr::null(), |bytes| bytes.as_ptr());
    let input_len = input.map_or(0, |bytes| bytes.len());
    let status = unsafe {
        loom_l2s1_run(
            handle,
            table_name,
            input_ptr,
            input_len,
            &limits(),
            &mut out,
            &mut out_len,
        )
    };
    assert_eq!(status, LOOM_L2S1_OK, "{}", last_error());
    assert!(!out.is_null());
    assert!(out_len > 0);
    assert_eq!(last_error(), "");
    let bytes = unsafe { std::slice::from_raw_parts(out, out_len) }.to_vec();
    assert_eq!(loom_l2s1_free_bytes(out, out_len), LOOM_L2S1_OK);
    bytes
}

fn assert_i32_batches(batches: &[RecordBatch], expected: &[i32]) {
    assert_eq!(batches.len(), 1);
    let batch = &batches[0];
    assert_eq!(batch.num_rows(), expected.len());
    assert_eq!(batch.schema().field(0).name(), "n");
    let values = batch
        .column(0)
        .as_any()
        .downcast_ref::<Int32Array>()
        .unwrap();
    assert_eq!(values.iter().flatten().collect::<Vec<_>>(), expected);
}

#[test]
fn abi_virtual_arrow_ipc_all_types_and_repeated_release() {
    assert_eq!(loom_l2s1_abi_version(), LOOM_L2S1_ABI_VERSION);
    assert_eq!(loom_l2s1_abi_version(), 1);
    let handle = unsafe { load(&all_types_plan()) };
    let mut out = std::ptr::null_mut();
    let mut out_len = 0;
    assert_eq!(
        unsafe {
            loom_l2s1_run(
                handle,
                std::ptr::null(),
                std::ptr::null(),
                0,
                &limits(),
                &mut out,
                &mut out_len,
            )
        },
        LOOM_L2S1_OK
    );
    let ipc = unsafe { std::slice::from_raw_parts(out, out_len) }.to_vec();
    assert_eq!(
        loom_l2s1_free_bytes(out, out_len + 1),
        LOOM_L2S1_INVALID_BUFFER
    );
    assert!(last_error().contains("length mismatch"));
    assert_eq!(loom_l2s1_free_bytes(out, out_len), LOOM_L2S1_OK);
    assert_eq!(loom_l2s1_free_bytes(out, out_len), LOOM_L2S1_INVALID_BUFFER);
    assert!(last_error().contains("already freed"));

    let batches = decode_ipc(&ipc);
    assert_eq!(batches.len(), 1);
    let batch = &batches[0];
    assert_eq!(batch.num_rows(), 2);
    assert_eq!(batch.num_columns(), 6);
    assert!(batch
        .schema()
        .fields()
        .iter()
        .all(|field| field.is_nullable()));
    let b = batch
        .column(0)
        .as_any()
        .downcast_ref::<BooleanArray>()
        .unwrap();
    assert_eq!(b.value(0), true);
    assert!(b.is_null(1));
    let i32s = batch
        .column(1)
        .as_any()
        .downcast_ref::<Int32Array>()
        .unwrap();
    assert_eq!(i32s.value(0), -42);
    assert!(i32s.is_null(1));
    let i64s = batch
        .column(2)
        .as_any()
        .downcast_ref::<Int64Array>()
        .unwrap();
    assert_eq!(i64s.value(0), 9_000_000_000);
    assert!(i64s.is_null(1));
    let f32s = batch
        .column(3)
        .as_any()
        .downcast_ref::<Float32Array>()
        .unwrap();
    assert_eq!(f32s.value(0), 0.25);
    assert!(f32s.is_null(1));
    let f64s = batch
        .column(4)
        .as_any()
        .downcast_ref::<Float64Array>()
        .unwrap();
    assert_eq!(f64s.value(0), -8.5);
    assert!(f64s.is_null(1));
    let strings = batch
        .column(5)
        .as_any()
        .downcast_ref::<StringArray>()
        .unwrap();
    assert_eq!(strings.value(0), "loom");
    assert!(strings.is_null(1));

    loom_l2s1_close(handle);
    assert_eq!(last_error(), "");
    loom_l2s1_close(handle);
    assert!(last_error().contains("closed or invalid"));
    loom_l2s1_close(std::ptr::null_mut());
    assert_eq!(last_error(), "");
}

#[test]
fn anonymous_and_named_direct_inputs_execute() {
    let input = [4_i32, 8].map(|value| value.to_le_bytes()).concat();

    let anonymous = unsafe { load(&anonymous_plan()) };
    let bytes = unsafe { run(anonymous, None, Some(&input)) };
    assert_i32_batches(&decode_ipc(&bytes), &[4, 8]);
    loom_l2s1_close(anonymous);

    let named = unsafe { load(&named_plan()) };
    let table = CString::new("db.sensor").unwrap();
    let bytes = unsafe { run(named, Some(&table), Some(&input)) };
    assert_i32_batches(&decode_ipc(&bytes), &[4, 8]);
    loom_l2s1_close(named);
}

#[test]
fn failures_clear_outputs_and_errors_are_thread_local() {
    assert!(unsafe { loom_l2s1_load(std::ptr::null(), 1) }.is_null());
    assert_eq!(last_error(), "plan_bytes is NULL");
    assert!(unsafe { loom_l2s1_load([0xff].as_ptr(), 1) }.is_null());
    assert!(last_error().contains("load/"));

    let handle = unsafe { load(&virtual_plan()) };
    let mut out = 1_usize as *mut u8;
    let mut out_len = 1;
    assert_eq!(
        unsafe {
            loom_l2s1_run(
                handle,
                std::ptr::null(),
                std::ptr::null(),
                0,
                &limits(),
                std::ptr::null_mut(),
                &mut out_len,
            )
        },
        LOOM_L2S1_INVALID_ARGUMENT
    );
    assert_eq!(out_len, 0);
    assert_eq!(
        unsafe {
            loom_l2s1_run(
                handle,
                std::ptr::null(),
                std::ptr::null(),
                0,
                &limits(),
                &mut out,
                std::ptr::null_mut(),
            )
        },
        LOOM_L2S1_INVALID_ARGUMENT
    );
    assert!(out.is_null());

    assert_eq!(
        unsafe {
            loom_l2s1_run(
                handle,
                std::ptr::null(),
                [1_u8].as_ptr(),
                1,
                &limits(),
                &mut out,
                &mut out_len,
            )
        },
        LOOM_L2S1_RUN_ERROR
    );
    assert!(out.is_null());
    assert_eq!(out_len, 0);
    assert!(last_error().contains("unexpected_input"));

    let other_thread = std::thread::spawn(last_error).join().unwrap();
    assert_eq!(other_thread, "");
    assert!(last_error().contains("unexpected_input"));
    loom_l2s1_close(handle);

    out = 1_usize as *mut u8;
    out_len = 1;
    assert_eq!(
        unsafe {
            loom_l2s1_run(
                handle,
                std::ptr::null(),
                std::ptr::null(),
                0,
                &limits(),
                &mut out,
                &mut out_len,
            )
        },
        LOOM_L2S1_INVALID_HANDLE
    );
    assert!(out.is_null());
    assert_eq!(out_len, 0);
    assert!(last_error().contains("closed or invalid"));

    assert_eq!(
        loom_l2s1_free_bytes(std::ptr::null_mut(), 1),
        LOOM_L2S1_INVALID_BUFFER
    );
    assert!(last_error().contains("length is nonzero"));
}

#[cfg(unix)]
fn compile_c_smoke(manifest: &Path, target_debug: &Path, output: &Path) {
    let workspace = manifest.join("../..");
    let status = Command::new(env!("CARGO"))
        .current_dir(&workspace)
        .args([
            "build",
            "--locked",
            "-p",
            "loom-ffi",
            "--no-default-features",
        ])
        .status()
        .unwrap();
    assert!(status.success());
    let dylib = target_debug.join(format!(
        "{}loom_ffi{}",
        std::env::consts::DLL_PREFIX,
        std::env::consts::DLL_SUFFIX
    ));
    assert!(dylib.is_file(), "missing {}", dylib.display());
    let status = Command::new("cc")
        .arg("-std=c11")
        .arg("-Wall")
        .arg("-Wextra")
        .arg("-Werror")
        .arg("-I")
        .arg(manifest.join("include"))
        .arg(manifest.join("tests/l2s1_c_smoke.c"))
        .arg("-L")
        .arg(target_debug)
        .arg("-lloom_ffi")
        .arg(format!("-Wl,-rpath,{}", target_debug.display()))
        .arg("-o")
        .arg(output)
        .status()
        .unwrap();
    assert!(status.success());
}

#[cfg(unix)]
fn run_c_smoke(executable: &Path, target_debug: &Path, plan: &Path, named: Option<(&str, &Path)>) {
    let mut command = Command::new(executable);
    command.arg(plan);
    if let Some((table, input)) = named {
        command.arg(table).arg(input);
    }
    command.env("DYLD_LIBRARY_PATH", target_debug);
    command.env("LD_LIBRARY_PATH", target_debug);
    let output = command.output().unwrap();
    assert!(
        output.status.success(),
        "stdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

#[cfg(unix)]
#[test]
fn generated_header_and_cdylib_pass_c_smoke() {
    let manifest = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let current_exe = std::env::current_exe().unwrap();
    let target_debug = current_exe.parent().and_then(Path::parent).unwrap();
    let temp = tempfile::tempdir().unwrap();
    let executable = temp.path().join("l2s1_c_smoke");
    compile_c_smoke(&manifest, target_debug, &executable);

    let virtual_file = temp.path().join("virtual.substrait");
    std::fs::write(&virtual_file, virtual_plan()).unwrap();
    run_c_smoke(&executable, target_debug, &virtual_file, None);

    let named_file = temp.path().join("named.substrait");
    let input_file = temp.path().join("named.bin");
    std::fs::write(&named_file, named_plan()).unwrap();
    std::fs::write(
        &input_file,
        [4_i32, 8].map(|value| value.to_le_bytes()).concat(),
    )
    .unwrap();
    run_c_smoke(
        &executable,
        target_debug,
        &named_file,
        Some(("db.sensor", &input_file)),
    );
}
