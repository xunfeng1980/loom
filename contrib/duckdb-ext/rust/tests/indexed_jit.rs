use std::ffi::{c_void, CString};
use std::path::Path;

use arrow_array::ffi::FFI_ArrowSchema;
#[cfg(feature = "jit")]
use arrow_array::ffi::{from_ffi, FFI_ArrowArray};
#[cfg(feature = "jit")]
use arrow_array::{Int32Array, Int64Array};
#[cfg(feature = "jit")]
use arrow_schema::DataType;
#[cfg(feature = "jit")]
use loom_duckdb::indexed_scan::{
    loom_index_close, loom_index_open, loom_index_read, loom_index_read_jit,
    loom_index_read_jit_usage, loom_index_read_jit_usage_progress, LoomIndexJitUsage,
};
use loom_duckdb::indexed_scan::{loom_index_open_jit, LoomIndex};
#[cfg(feature = "jit")]
use loom_ffi::l2s1::l2s1_carray::loom_l2s1_free_carray;
#[cfg(feature = "jit")]
use loom_ffi::l2s1::{LoomPublicationProgress, LoomRunLimits};
use loom_ir_core::indexed::{Field, Group, Kind, Plan, Span};
use loom_ir_core::sidecar::{compute_chunk_hash, SidecarOverlay};
#[cfg(feature = "jit")]
use prost::Message;
#[cfg(feature = "jit")]
use substrait_l2core::builder::{self, field, literal, PlanBuilder};
#[cfg(feature = "jit")]
use substrait_l2core::proto::expression::literal::LiteralType;
#[cfg(feature = "jit")]
use substrait_l2core::proto::r#type::{self as ty, Nullability};
#[cfg(feature = "jit")]
use substrait_l2core::proto::{Plan as SubstraitPlan, Rel, Type};
#[cfg(feature = "jit")]
use substrait_l2core::RunLimits;

const BACKEND_UNAVAILABLE: i32 = 7;
#[cfg(feature = "jit")]
const EXECUTION_FAILED: i32 = 8;

#[cfg(feature = "jit")]
fn names(names: &[&str]) -> Vec<String> {
    names.iter().map(|name| (*name).into()).collect()
}

#[cfg(feature = "jit")]
fn scalar_type(kind: ty::Kind) -> Type {
    Type { kind: Some(kind) }
}

#[cfg(feature = "jit")]
fn i32_type() -> Type {
    scalar_type(ty::Kind::I32(ty::I32 {
        nullability: Nullability::Required as i32,
        ..Default::default()
    }))
}

#[cfg(feature = "jit")]
fn bool_type() -> Type {
    scalar_type(ty::Kind::Bool(ty::Boolean {
        nullability: Nullability::Required as i32,
        ..Default::default()
    }))
}

fn identity_execution(encoded: &[u8]) -> Vec<u8> {
    SidecarOverlay::decode(encoded).unwrap().ir_bytes
}

#[cfg(feature = "jit")]
fn indexed_relation(encoded: &[u8]) -> Rel {
    let plan = SubstraitPlan::decode(identity_execution(encoded).as_slice()).unwrap();
    let [relation] = plan.relations.as_slice() else {
        panic!("fixture must have one root")
    };
    let Some(substrait_l2core::proto::plan_rel::RelType::Root(root)) = &relation.rel_type else {
        panic!("fixture must have a root relation")
    };
    root.input.clone().unwrap()
}

#[cfg(feature = "jit")]
fn filter_project_execution(encoded: &[u8]) -> Vec<u8> {
    let mut plan = PlanBuilder::new();
    let predicate = plan.function(
        "comparison",
        "gt:any_any",
        vec![field(0), literal(LiteralType::I32(6))],
        bool_type(),
    );
    let filtered = builder::filter(indexed_relation(encoded), predicate);
    let projected = builder::project(filtered, vec![field(1), field(0)]).unwrap();
    plan.root(projected, names(&["score", "id"]))
        .encode_to_vec()
}

#[cfg(feature = "jit")]
fn pruned_filter_project_execution(encoded: &[u8]) -> Vec<u8> {
    let mut plan = PlanBuilder::new();
    let predicate = plan.function(
        "comparison",
        "gt:any_any",
        vec![field(0), literal(LiteralType::I32(6))],
        bool_type(),
    );
    let filtered = builder::filter(indexed_relation(encoded), predicate);
    let projected = builder::project(filtered, vec![field(3), field(0)]).unwrap();
    plan.root(projected, names(&["score", "id"]))
        .encode_to_vec()
}

#[cfg(feature = "jit")]
fn ratio_execution(encoded: &[u8]) -> Vec<u8> {
    let plan = PlanBuilder::new();
    let projected = builder::project(indexed_relation(encoded), vec![field(2)]).unwrap();
    plan.root(projected, names(&["ratio"])).encode_to_vec()
}

#[cfg(feature = "jit")]
fn id_execution(encoded: &[u8]) -> Vec<u8> {
    let plan = PlanBuilder::new();
    let projected = builder::project(indexed_relation(encoded), vec![field(0)]).unwrap();
    plan.root(projected, names(&["id"])).encode_to_vec()
}

#[cfg(feature = "jit")]
fn overflowing_execution(encoded: &[u8]) -> Vec<u8> {
    let mut plan = PlanBuilder::new();
    let add = plan.function(
        "arithmetic",
        "add:i32_i32",
        vec![field(0), literal(LiteralType::I32(1))],
        i32_type(),
    );
    let projected = builder::project(indexed_relation(encoded), vec![add]).unwrap();
    plan.root(projected, names(&["next"])).encode_to_vec()
}

fn encoded_plan(plan: &Plan, host: &[u8]) -> Vec<u8> {
    plan.overlay(vec![(host.len() as u64, compute_chunk_hash(host))])
        .unwrap()
        .encode()
        .unwrap()
}

unsafe fn open_jit(
    path: &Path,
    version: u64,
    encoded: &[u8],
    execution: &[u8],
) -> (i32, *mut LoomIndex, u64, FFI_ArrowSchema) {
    let path = CString::new(path.to_str().unwrap()).unwrap();
    let mut index = std::ptr::null_mut();
    let mut rows = 0;
    let mut schema = FFI_ArrowSchema::empty();
    let status = loom_index_open_jit(
        path.as_ptr(),
        version,
        encoded.as_ptr(),
        encoded.len(),
        execution.as_ptr(),
        execution.len(),
        &mut index,
        &mut rows,
        std::ptr::from_mut(&mut schema).cast::<c_void>(),
    );
    (status, index, rows, schema)
}

#[cfg(feature = "jit")]
fn limits() -> LoomRunLimits {
    LoomRunLimits::from(RunLimits::default())
}

#[cfg(feature = "jit")]
unsafe fn run_jit(
    index: *const LoomIndex,
    row: u64,
    count: u64,
) -> (i32, FFI_ArrowArray, FFI_ArrowSchema) {
    let mut array = FFI_ArrowArray::empty();
    let mut schema = FFI_ArrowSchema::empty();
    let status = loom_index_read_jit(index, row, count, &limits(), &mut array, &mut schema);
    (status, array, schema)
}

#[cfg(feature = "jit")]
unsafe fn run_jit_usage(
    index: *const LoomIndex,
    row: u64,
    count: u64,
    limits: &LoomRunLimits,
) -> (i32, FFI_ArrowArray, FFI_ArrowSchema, LoomIndexJitUsage) {
    let mut array = FFI_ArrowArray::empty();
    let mut schema = FFI_ArrowSchema::empty();
    let mut usage = LoomIndexJitUsage::default();
    let status = loom_index_read_jit_usage(
        index,
        row,
        count,
        limits,
        &mut array,
        &mut schema,
        &mut usage,
    );
    (status, array, schema, usage)
}

#[cfg(feature = "jit")]
unsafe fn child_values<T: Copy>(
    array: &FFI_ArrowArray,
    schema: &FFI_ArrowSchema,
    column: usize,
    format: &str,
) -> Vec<T> {
    assert_eq!(array.offset, 0);
    let child = &**array.children.add(column);
    let child_schema = &**schema.children.add(column);
    assert_eq!(
        std::ffi::CStr::from_ptr(child_schema.format)
            .to_str()
            .unwrap(),
        format
    );
    assert_eq!(child.offset, 0);
    assert_eq!(child.null_count, 0);
    std::slice::from_raw_parts(
        child.buffers.add(1).read() as *const T,
        array.length as usize,
    )
    .to_vec()
}

fn two_column_fixture() -> (tempfile::NamedTempFile, Vec<u8>) {
    let ids = [5i32, 6, 7, 8];
    let scores = [50i64, 60, 70, 80];
    let mut host: Vec<u8> = ids.iter().flat_map(|value| value.to_le_bytes()).collect();
    let score_offset = host.len() as u64;
    host.extend(scores.iter().flat_map(|value| value.to_le_bytes()));
    let plan = Plan {
        version: None,
        sources: vec![String::new()],
        fields: vec![
            Field {
                name: "id".into(),
                kind: Kind::I32,
                nullable: false,
                dimension: 0,
            },
            Field {
                name: "score".into(),
                kind: Kind::I64,
                nullable: false,
                dimension: 0,
            },
        ],
        groups: vec![Group {
            file: 0,
            rows: 4,
            columns: vec![
                vec![Span(Some(0), 4, 2, None), Span(Some(8), 4, 2, None)],
                vec![
                    Span(Some(score_offset), 8, 2, None),
                    Span(Some(score_offset + 16), 8, 2, None),
                ],
            ],
        }],
    };
    let encoded = encoded_plan(&plan, &host);
    let file = tempfile::NamedTempFile::new().unwrap();
    std::fs::write(file.path(), host).unwrap();
    (file, encoded)
}

fn pruned_fixture() -> (tempfile::NamedTempFile, Vec<u8>) {
    let ids = [5i32, 6, 7, 8];
    let unused = [100i32, 200, 300, 400];
    let ratios = [0.5f32, 1.5, 2.5, 3.5];
    let scores = [50i64, 60, 70, 80];
    let mut host = Vec::new();
    let mut offsets = Vec::new();
    for values in [
        ids.iter()
            .flat_map(|value| value.to_le_bytes())
            .collect::<Vec<_>>(),
        unused
            .iter()
            .flat_map(|value| value.to_le_bytes())
            .collect::<Vec<_>>(),
        ratios
            .iter()
            .flat_map(|value| value.to_le_bytes())
            .collect::<Vec<_>>(),
        scores
            .iter()
            .flat_map(|value| value.to_le_bytes())
            .collect::<Vec<_>>(),
    ] {
        offsets.push(host.len() as u64);
        host.extend(values);
    }
    let field = |name: &str, kind| Field {
        name: name.into(),
        kind,
        nullable: false,
        dimension: 0,
    };
    let plan = Plan {
        version: None,
        sources: vec![String::new()],
        fields: vec![
            field("id", Kind::I32),
            field("unused", Kind::I32),
            field("ratio", Kind::F32),
            field("score", Kind::I64),
        ],
        groups: vec![Group {
            file: 0,
            rows: 4,
            columns: [4, 4, 4, 8]
                .into_iter()
                .zip(offsets)
                .map(|(width, offset)| vec![Span(Some(offset), width, 4, None)])
                .collect(),
        }],
    };
    let encoded = encoded_plan(&plan, &host);
    let file = tempfile::NamedTempFile::new().unwrap();
    std::fs::write(file.path(), host).unwrap();
    (file, encoded)
}

#[cfg(feature = "jit")]
#[test]
fn indexed_jit_read_rel_lowering_preserves_original_field_identity() {
    let (file, encoded) = pruned_fixture();
    let execution = pruned_filter_project_execution(&encoded);
    let (status, index, rows, mut output_schema) =
        unsafe { open_jit(file.path(), 0, &encoded, &execution) };
    assert_eq!(status, 0);
    assert_eq!(rows, 4);
    assert_eq!(output_schema.n_children, 2);

    let (status, mut array, mut schema) = unsafe { run_jit(index, 0, 4) };
    assert_eq!(status, 0);
    assert_eq!(array.length, 2);
    assert_eq!(
        unsafe { child_values::<i64>(&array, &schema, 0, "l") },
        [70, 80]
    );
    assert_eq!(
        unsafe { child_values::<i32>(&array, &schema, 1, "i") },
        [7, 8]
    );

    unsafe {
        assert_eq!(loom_l2s1_free_carray(&mut array, &mut schema), 0);
        assert_eq!(
            loom_l2s1_free_carray(std::ptr::null_mut(), &mut output_schema),
            0
        );
        loom_index_close(index);
    }
}

#[cfg(feature = "jit")]
#[test]
fn window_usage_exhausts_each_budget_only_on_the_second_window() {
    let (file, encoded) = two_column_fixture();
    let execution = id_execution(&encoded);
    let (status, probe, _, mut probe_schema) =
        unsafe { open_jit(file.path(), 0, &encoded, &execution) };
    assert_eq!(status, 0);
    let (status, mut array, mut schema, first) = unsafe { run_jit_usage(probe, 0, 2, &limits()) };
    assert_eq!(status, 0);
    assert_eq!(array.length, 2);
    assert_eq!(first.input_bytes, 8);
    assert_eq!(first.output_cells, 2);
    assert!(first.steps > 0 && first.output_bytes > 0);
    assert_eq!(first.scratch_bytes, 0);
    unsafe {
        assert_eq!(loom_l2s1_free_carray(&mut array, &mut schema), 0);
        assert_eq!(
            loom_l2s1_free_carray(std::ptr::null_mut(), &mut probe_schema),
            0
        );
        loom_index_close(probe);
    }

    for dimension in 0..4 {
        let (status, index, _, mut output_schema) =
            unsafe { open_jit(file.path(), 0, &encoded, &execution) };
        assert_eq!(status, 0);
        let mut remaining = limits();
        match dimension {
            0 => remaining.max_steps = first.steps,
            1 => remaining.max_input_bytes = first.input_bytes,
            2 => remaining.max_output_cells = first.output_cells,
            3 => remaining.max_output_bytes = first.output_bytes,
            _ => unreachable!(),
        }
        let (status, mut array, mut schema, usage) =
            unsafe { run_jit_usage(index, 0, 2, &remaining) };
        assert_eq!(status, 0, "dimension {dimension}");
        assert_eq!(usage, first, "dimension {dimension}");
        unsafe {
            assert_eq!(loom_l2s1_free_carray(&mut array, &mut schema), 0);
        }
        remaining.max_steps -= usage.steps;
        remaining.max_input_bytes -= usage.input_bytes;
        remaining.max_output_cells -= usage.output_cells;
        remaining.max_output_bytes -= usage.output_bytes;
        remaining.max_scratch_bytes -= usage.scratch_bytes;

        let (status, array, schema, usage) = unsafe { run_jit_usage(index, 2, 2, &remaining) };
        assert_eq!(status, EXECUTION_FAILED, "dimension {dimension}");
        assert!(array.release.is_none());
        assert!(schema.release.is_none());
        assert_eq!(usage, LoomIndexJitUsage::default());
        unsafe {
            assert_eq!(
                loom_l2s1_free_carray(std::ptr::null_mut(), &mut output_schema),
                0
            );
            loom_index_close(index);
        }
    }
}

#[cfg(feature = "jit")]
#[test]
fn empty_window_still_consumes_the_shared_step_budget() {
    let (file, encoded) = two_column_fixture();
    let execution = filter_project_execution(&encoded);
    let (status, probe, _, mut probe_schema) =
        unsafe { open_jit(file.path(), 0, &encoded, &execution) };
    assert_eq!(status, 0);
    let (status, mut array, mut schema, empty) = unsafe { run_jit_usage(probe, 0, 2, &limits()) };
    assert_eq!(status, 0);
    assert_eq!(array.length, 0);
    assert!(empty.steps > 0 && empty.input_bytes > 0 && empty.output_bytes > 0);
    assert_eq!(empty.output_cells, 0);
    unsafe {
        assert_eq!(loom_l2s1_free_carray(&mut array, &mut schema), 0);
    }
    let (status, mut array, mut schema, nonempty) =
        unsafe { run_jit_usage(probe, 2, 2, &limits()) };
    assert_eq!(status, 0);
    assert_eq!(array.length, 2);
    assert_eq!(nonempty.steps, empty.steps);
    unsafe {
        assert_eq!(loom_l2s1_free_carray(&mut array, &mut schema), 0);
        assert_eq!(
            loom_l2s1_free_carray(std::ptr::null_mut(), &mut probe_schema),
            0
        );
        loom_index_close(probe);
    }

    let total_steps = empty.steps + nonempty.steps - 1;
    let (status, index, _, mut output_schema) =
        unsafe { open_jit(file.path(), 0, &encoded, &execution) };
    assert_eq!(status, 0);
    let mut remaining = limits();
    remaining.max_steps = total_steps;
    let (status, mut array, mut schema, usage) = unsafe { run_jit_usage(index, 0, 2, &remaining) };
    assert_eq!(status, 0);
    assert_eq!(array.length, 0);
    unsafe {
        assert_eq!(loom_l2s1_free_carray(&mut array, &mut schema), 0);
    }
    remaining.max_steps -= usage.steps;
    remaining.max_input_bytes -= usage.input_bytes;
    remaining.max_output_cells -= usage.output_cells;
    remaining.max_output_bytes -= usage.output_bytes;
    remaining.max_scratch_bytes -= usage.scratch_bytes;
    let (status, array, schema, _) = unsafe { run_jit_usage(index, 2, 2, &remaining) };
    assert_eq!(status, EXECUTION_FAILED);
    assert!(array.release.is_none());
    assert!(schema.release.is_none());
    unsafe {
        assert_eq!(
            loom_l2s1_free_carray(std::ptr::null_mut(), &mut output_schema),
            0
        );
        loom_index_close(index);
    }
}

#[cfg(feature = "jit")]
#[test]
fn indexed_i32_i64_spans_match_native_reader_with_filter_and_projection() {
    let (file, encoded) = two_column_fixture();
    let execution = filter_project_execution(&encoded);
    let (status, index, rows, mut output_schema) =
        unsafe { open_jit(file.path(), 0, &encoded, &execution) };
    assert_eq!(status, 0);
    assert_eq!(rows, 4);
    assert_eq!(output_schema.n_children, 2);

    let path = CString::new(file.path().to_str().unwrap()).unwrap();
    let mut native = std::ptr::null_mut();
    let mut native_rows = 0;
    let mut native_schema = FFI_ArrowSchema::empty();
    let mut native_ids = FFI_ArrowArray::empty();
    let mut native_scores = FFI_ArrowArray::empty();
    unsafe {
        assert_eq!(
            loom_index_open(
                path.as_ptr(),
                0,
                encoded.as_ptr(),
                encoded.len(),
                &mut native,
                &mut native_rows,
                std::ptr::from_mut(&mut native_schema).cast::<c_void>(),
            ),
            0
        );
        assert_eq!(native_rows, rows);
        let mut rejected = FFI_ArrowArray::empty();
        assert_eq!(
            loom_index_read(index, 0, 0, 1, std::ptr::from_mut(&mut rejected).cast()),
            BACKEND_UNAVAILABLE
        );
        assert!(rejected.release.is_none());
        assert_eq!(
            loom_index_read(
                native,
                0,
                1,
                3,
                std::ptr::from_mut(&mut native_ids).cast::<c_void>(),
            ),
            0
        );
        assert_eq!(
            loom_index_read(
                native,
                1,
                1,
                3,
                std::ptr::from_mut(&mut native_scores).cast::<c_void>(),
            ),
            0
        );
    }
    let id_schema = FFI_ArrowSchema::try_from(&DataType::Int32).unwrap();
    let score_schema = FFI_ArrowSchema::try_from(&DataType::Int64).unwrap();
    let native_ids = Int32Array::from(unsafe { from_ffi(native_ids, &id_schema) }.unwrap());
    let native_scores =
        Int64Array::from(unsafe { from_ffi(native_scores, &score_schema) }.unwrap());
    let expected: Vec<(i64, i32)> = native_ids
        .values()
        .iter()
        .zip(native_scores.values())
        .filter(|(id, _)| **id > 6)
        .map(|(id, score)| (*score, *id))
        .collect();

    let (status, mut array, mut schema) = unsafe { run_jit(index, 1, 3) };
    assert_eq!(status, 0);
    assert_eq!(array.length, expected.len() as i64);
    let actual_scores: Vec<i64> = unsafe { child_values(&array, &schema, 0, "l") };
    let actual_ids: Vec<i32> = unsafe { child_values(&array, &schema, 1, "i") };
    assert_eq!(
        actual_scores
            .into_iter()
            .zip(actual_ids)
            .collect::<Vec<_>>(),
        expected
    );

    let (status, array_after_error, schema_after_error) = unsafe { run_jit(index, 3, 2) };
    assert_eq!(status, 6);
    assert!(array_after_error.release.is_none());
    assert!(schema_after_error.release.is_none());

    unsafe {
        assert_eq!(loom_l2s1_free_carray(&mut array, &mut schema), 0);
        assert_eq!(
            loom_l2s1_free_carray(std::ptr::null_mut(), &mut output_schema),
            0
        );
        assert_eq!(
            loom_l2s1_free_carray(std::ptr::null_mut(), &mut native_schema),
            0
        );
        loom_index_close(native);
        loom_index_close(index);
    }
}

#[cfg(feature = "jit")]
#[test]
fn lance_dataset_span_uses_versioned_host_binding() {
    let temp = tempfile::TempDir::new().unwrap();
    let root = temp.path().join("fixture.lance");
    std::fs::create_dir_all(root.join("_versions")).unwrap();
    std::fs::create_dir_all(root.join("data")).unwrap();
    let manifest = root.join("_versions/1.manifest");
    let data = root.join("data/part.lance");
    std::fs::write(&manifest, []).unwrap();
    let values = [11i32, -4, 37];
    let bytes: Vec<u8> = values
        .iter()
        .flat_map(|value| value.to_le_bytes())
        .collect();
    std::fs::write(&data, &bytes).unwrap();
    let plan = Plan {
        version: Some(1),
        sources: vec!["_versions/1.manifest".into(), "data/part.lance".into()],
        fields: vec![Field {
            name: "id".into(),
            kind: Kind::I32,
            nullable: false,
            dimension: 0,
        }],
        groups: vec![Group {
            file: 1,
            rows: 3,
            columns: vec![vec![Span(Some(0), 4, 3, None)]],
        }],
    };
    let encoded = plan
        .overlay(vec![
            (0, compute_chunk_hash(&[])),
            (bytes.len() as u64, compute_chunk_hash(&bytes)),
        ])
        .unwrap()
        .encode()
        .unwrap();
    let execution = identity_execution(&encoded);
    let (status, index, rows, mut output_schema) =
        unsafe { open_jit(&root, 1, &encoded, &execution) };
    assert_eq!(status, 0);
    assert_eq!(rows, 3);
    let (status, mut array, mut schema) = unsafe { run_jit(index, 0, 3) };
    assert_eq!(status, 0);
    assert_eq!(
        unsafe { child_values::<i32>(&array, &schema, 0, "i") },
        values
    );
    unsafe {
        assert_eq!(loom_l2s1_free_carray(&mut array, &mut schema), 0);
        assert_eq!(
            loom_l2s1_free_carray(std::ptr::null_mut(), &mut output_schema),
            0
        );
        loom_index_close(index);
    }
}

#[cfg(feature = "jit")]
#[test]
fn jit_execution_overflow_publishes_no_native_fallback_rows() {
    let values = [1i32, i32::MAX, 3];
    let host: Vec<u8> = values
        .iter()
        .flat_map(|value| value.to_le_bytes())
        .collect();
    let plan = Plan {
        version: None,
        sources: vec![String::new()],
        fields: vec![Field {
            name: "id".into(),
            kind: Kind::I32,
            nullable: false,
            dimension: 0,
        }],
        groups: vec![Group {
            file: 0,
            rows: 3,
            columns: vec![vec![Span(Some(0), 4, 3, None)]],
        }],
    };
    let encoded = encoded_plan(&plan, &host);
    let file = tempfile::NamedTempFile::new().unwrap();
    std::fs::write(file.path(), host).unwrap();
    let execution = overflowing_execution(&encoded);
    let (status, index, _, mut output_schema) =
        unsafe { open_jit(file.path(), 0, &encoded, &execution) };
    assert_eq!(status, 0);

    let (status, mut array, mut schema) = unsafe { run_jit(index, 0, 1) };
    assert_eq!(status, 0);
    assert_eq!(unsafe { child_values::<i32>(&array, &schema, 0, "i") }, [2]);
    unsafe {
        assert_eq!(loom_l2s1_free_carray(&mut array, &mut schema), 0);
    }

    let mut array = FFI_ArrowArray::empty();
    let mut schema = FFI_ArrowSchema::empty();
    let mut usage = LoomIndexJitUsage::default();
    let mut progress = LoomPublicationProgress::default();
    let status = unsafe {
        loom_index_read_jit_usage_progress(
            index,
            1,
            1,
            &limits(),
            &mut array,
            &mut schema,
            &mut usage,
            &mut progress,
        )
    };
    assert_eq!(status, EXECUTION_FAILED);
    assert!(array.release.is_none());
    assert!(schema.release.is_none());
    assert_eq!(usage, LoomIndexJitUsage::default());
    assert_eq!(progress.published_input_rows, 1);
    assert_eq!(progress.published_output_rows, 1);
    assert!(progress.current_window_input_known);
    assert_eq!(progress.current_window_input_rows, 1);
    assert!(!progress.current_window_output_known);

    let status = unsafe {
        loom_index_read_jit_usage_progress(
            index,
            0,
            1,
            &limits(),
            &mut array,
            &mut schema,
            &mut usage,
            &mut progress,
        )
    };
    assert_eq!(status, EXECUTION_FAILED);
    assert!(array.release.is_none());
    assert!(schema.release.is_none());
    assert_eq!(usage, LoomIndexJitUsage::default());
    assert_eq!(progress.published_input_rows, 1);
    assert_eq!(progress.published_output_rows, 1);
    assert!(progress.current_window_input_known);
    assert!(!progress.current_window_output_known);
    unsafe {
        assert_eq!(
            loom_l2s1_free_carray(std::ptr::null_mut(), &mut output_schema),
            0
        );
        loom_index_close(index);
    }
}

#[cfg(feature = "jit")]
#[test]
fn referenced_unsupported_field_fails_during_pruned_preflight() {
    let (file, encoded) = pruned_fixture();
    let execution = ratio_execution(&encoded);
    let (status, index, _, schema) = unsafe { open_jit(file.path(), 0, &encoded, &execution) };
    assert_eq!(status, BACKEND_UNAVAILABLE);
    assert!(index.is_null());
    assert!(schema.release.is_none());
}

#[test]
fn unsupported_indexed_physical_shapes_fail_during_open() {
    for (kind, nullable, span) in [
        (Kind::I32, true, Span(Some(0), 4, 2, None)),
        (Kind::F32, false, Span(Some(0), 4, 2, None)),
        (Kind::I32, true, Span(None, 0, 2, None)),
    ] {
        let host = [1i32, 2]
            .into_iter()
            .flat_map(|value| value.to_le_bytes())
            .collect::<Vec<_>>();
        let plan = Plan {
            version: None,
            sources: vec![String::new()],
            fields: vec![Field {
                name: "value".into(),
                kind,
                nullable,
                dimension: 0,
            }],
            groups: vec![Group {
                file: 0,
                rows: 2,
                columns: vec![vec![span]],
            }],
        };
        let encoded = encoded_plan(&plan, &host);
        let file = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(file.path(), host).unwrap();
        let execution = identity_execution(&encoded);
        let (status, index, _, schema) = unsafe { open_jit(file.path(), 0, &encoded, &execution) };
        assert_eq!(status, BACKEND_UNAVAILABLE);
        assert!(index.is_null());
        assert!(schema.release.is_none());
    }
}

#[test]
fn jit_open_rechecks_the_whole_host_hash_including_hidden_fields() {
    let (file, encoded) = pruned_fixture();
    let mut host = std::fs::read(file.path()).unwrap();
    host[32] ^= 0x80;
    std::fs::write(file.path(), host).unwrap();
    let execution = identity_execution(&encoded);
    let (status, index, _, schema) = unsafe { open_jit(file.path(), 0, &encoded, &execution) };
    assert_eq!(status, 6);
    assert!(index.is_null());
    assert!(schema.release.is_none());
}

#[test]
fn execution_plan_must_use_the_verified_indexed_read() {
    let (file, encoded) = two_column_fixture();
    let other = Plan {
        version: None,
        sources: vec![String::new()],
        fields: vec![Field {
            name: "other".into(),
            kind: Kind::I32,
            nullable: false,
            dimension: 0,
        }],
        groups: vec![Group {
            file: 0,
            rows: 4,
            columns: vec![vec![Span(Some(0), 4, 4, None)]],
        }],
    };
    let other_encoded = encoded_plan(&other, &[0; 16]);
    let execution = identity_execution(&other_encoded);
    let (status, index, _, schema) = unsafe { open_jit(file.path(), 0, &encoded, &execution) };
    assert_eq!(status, 6);
    assert!(index.is_null());
    assert!(schema.release.is_none());
}

#[cfg(not(feature = "jit"))]
#[test]
fn explicit_indexed_jit_requires_the_jit_backend() {
    let (file, encoded) = two_column_fixture();
    let execution = identity_execution(&encoded);
    let (status, index, _, schema) = unsafe { open_jit(file.path(), 0, &encoded, &execution) };
    assert_eq!(status, BACKEND_UNAVAILABLE);
    assert!(index.is_null());
    assert!(schema.release.is_none());
}
