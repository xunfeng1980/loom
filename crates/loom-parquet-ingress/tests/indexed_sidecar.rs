use std::sync::Arc;

use arrow_array::{
    ArrayRef, BooleanArray, Float32Array, Float64Array, Int32Array, Int64Array, LargeStringArray,
    RecordBatch, StringArray,
};
use arrow_schema::{DataType, Field as ArrowField, Schema};
use loom_ir_core::{
    indexed::{Kind, Plan, Span},
    sidecar::{compute_chunk_hash, SidecarOverlay},
};
use loom_parquet_ingress::{generate_indexed_sidecar, generate_physical_sidecar};
use parquet::{
    arrow::ArrowWriter,
    basic::{Compression, Encoding},
    file::properties::{WriterProperties, WriterPropertiesBuilder, WriterVersion},
};

fn batch() -> RecordBatch {
    RecordBatch::try_new(
        Arc::new(Schema::new(vec![
            ArrowField::new("id", DataType::Int32, false),
            ArrowField::new("amount", DataType::Int64, false),
            ArrowField::new("ratio32", DataType::Float32, false),
            ArrowField::new("ratio64", DataType::Float64, false),
        ])),
        vec![
            Arc::new(Int32Array::from(vec![i32::MIN, -1, 0, 7, i32::MAX])),
            Arc::new(Int64Array::from(vec![i64::MAX, 0, -1, 1 << 40, i64::MIN])),
            Arc::new(Float32Array::from(vec![1.25, -2.5, 0.0, 3.75, -0.0])),
            Arc::new(Float64Array::from(vec![1.5, 2.5, -0.0, 3.5, f64::MIN])),
        ],
    )
    .unwrap()
}

fn plain() -> WriterPropertiesBuilder {
    WriterProperties::builder()
        .set_dictionary_enabled(false)
        .set_encoding(Encoding::PLAIN)
        .set_writer_version(WriterVersion::PARQUET_1_0)
}

fn parquet(batch: &RecordBatch, props: WriterPropertiesBuilder) -> Vec<u8> {
    let mut buf = vec![];
    let mut writer = ArrowWriter::try_new(&mut buf, batch.schema(), Some(props.build())).unwrap();
    writer.write(batch).unwrap();
    writer.close().unwrap();
    buf
}

fn verify(overlay: &SidecarOverlay, file: &[u8], rows: u64) -> Plan {
    assert_eq!(overlay.bindings.len(), 1);
    let binding = &overlay.bindings[0];
    assert_eq!(binding.granule_id, "input.0");
    assert_eq!(binding.host_data_range, (0, file.len() as u64));
    assert_eq!(binding.content_hash, compute_chunk_hash(file));
    assert_eq!(binding.ir_identity, overlay.plan_hash());
    let (plan, actual_rows) = Plan::verified(overlay).expect("valid Indexed overlay");
    assert_eq!(actual_rows, rows);
    assert_eq!(plan.version, None);
    assert_eq!(plan.sources, [""]);
    plan
}

#[test]
fn physical_sidecar_indexes_projections_without_l2_loops() {
    for projection in [vec![0], vec![0, 1, 2, 3], vec![3, 1, 0]] {
        let original = batch().project(&projection).unwrap();
        let file = parquet(&original, plain());
        let overlay = generate_physical_sidecar(&file).unwrap();
        let plan = verify(&overlay, &file, 5);

        let expected = [
            ("id", Kind::I32),
            ("amount", Kind::I64),
            ("ratio32", Kind::F32),
            ("ratio64", Kind::F64),
        ];
        assert_eq!(plan.groups.len(), 1);
        assert_eq!(plan.fields.len(), projection.len());
        for (field, &index) in plan.fields.iter().zip(&projection) {
            assert_eq!(field.name, expected[index].0);
            assert_eq!(field.kind, expected[index].1);
            assert_eq!(field.dimension, 0);
            assert!(!field.nullable);
        }
        for group in &plan.groups {
            for spans in &group.columns {
                for &Span(offset, width, count, ref extra) in spans {
                    assert!(extra.is_none());
                    let offset = offset.expect("required value");
                    assert!(offset + width * count <= file.len() as u64);
                }
            }
        }
    }
}

#[test]
fn physical_sidecar_preserves_groups_pages_and_v2_order() {
    let cases = [
        (plain().set_max_row_group_row_count(Some(2)), 3, false),
        (
            plain()
                .set_write_batch_size(1)
                .set_data_page_row_count_limit(2),
            1,
            true,
        ),
        (
            plain().set_writer_version(WriterVersion::PARQUET_2_0),
            1,
            false,
        ),
    ];
    for (props, expected_groups, multiple_pages) in cases {
        let file = parquet(&batch(), props);
        let overlay = generate_physical_sidecar(&file).unwrap();
        let plan = verify(&overlay, &file, 5);
        assert_eq!(plan.groups.len(), expected_groups);
        assert_eq!(plan.groups.iter().map(|g| g.rows).sum::<u64>(), 5);
        if multiple_pages {
            assert!(plan.groups[0].columns.iter().any(|c| c.len() > 1));
        }
    }
}

#[test]
fn nullable_and_utf8_use_indexed_value_spans() {
    let schema = Arc::new(Schema::new(vec![
        ArrowField::new("id", DataType::Int32, true),
        ArrowField::new("name", DataType::Utf8, true),
    ]));
    let original = RecordBatch::try_new(
        schema,
        vec![
            Arc::new(Int32Array::from(vec![
                Some(1),
                None,
                Some(3),
                Some(4),
                None,
            ])) as ArrayRef,
            Arc::new(StringArray::from(vec![
                Some("a"),
                None,
                Some(""),
                Some("hello"),
                Some("a"),
            ])) as ArrayRef,
        ],
    )
    .unwrap();
    let file = parquet(&original, plain().set_data_page_row_count_limit(2));
    let overlay = generate_indexed_sidecar(file.clone()).unwrap();
    let plan = verify(&overlay, &file, 5);
    assert_eq!(plan.fields[0].kind, Kind::I32);
    assert_eq!(plan.fields[1].kind, Kind::Utf8);
    assert!(plan.fields.iter().all(|f| f.nullable));
    assert!(plan
        .groups
        .iter()
        .flat_map(|g| &g.columns[0])
        .any(|s| s.0.is_none()));

    let text = plan
        .groups
        .iter()
        .flat_map(|g| &g.columns[1])
        .flat_map(|&Span(offset, width, count, ref extra)| {
            assert!(extra.is_none());
            match offset {
                None => (0..count).map(|_| None).collect::<Vec<_>>(),
                Some(start) => (0..count)
                    .map(|row| {
                        let begin = (start + row * width) as usize;
                        Some(
                            std::str::from_utf8(&file[begin..begin + width as usize])
                                .unwrap()
                                .to_owned(),
                        )
                    })
                    .collect(),
            }
        })
        .collect::<Vec<_>>();
    assert_eq!(
        text,
        [
            Some("a".into()),
            None,
            Some("".into()),
            Some("hello".into()),
            Some("a".into()),
        ]
    );
}

#[test]
fn unsupported_layouts_and_invalid_ranges_fail_closed() {
    for props in [
        plain().set_dictionary_enabled(true),
        plain().set_compression(Compression::SNAPPY),
    ] {
        let file = parquet(&batch(), props);
        assert!(generate_physical_sidecar(&file)
            .unwrap_err()
            .0
            .contains("unsupported"));
    }

    let nullable = RecordBatch::try_from_iter(vec![(
        "id",
        Arc::new(Int32Array::from(vec![Some(1), None])) as ArrayRef,
    )])
    .unwrap();
    let nullable_file = parquet(&nullable, plain());
    assert!(generate_physical_sidecar(&nullable_file)
        .unwrap_err()
        .0
        .contains("flat REQUIRED"));
    generate_indexed_sidecar(nullable_file).unwrap();

    let large = RecordBatch::try_from_iter(vec![(
        "name",
        Arc::new(LargeStringArray::from(vec!["a", "b"])) as ArrayRef,
    )])
    .unwrap();
    let error = generate_indexed_sidecar(parquet(&large, plain())).unwrap_err();
    assert!(error.contains("unsupported Parquet field"), "{error}");

    let boolean = RecordBatch::try_from_iter(vec![(
        "flag",
        Arc::new(BooleanArray::from(vec![Some(true), None])) as ArrayRef,
    )])
    .unwrap();
    let error = generate_indexed_sidecar(parquet(&boolean, plain())).unwrap_err();
    assert!(error.contains("nullable Boolean"), "{error}");

    let mut malformed = parquet(&batch(), plain());
    malformed[4] = 0;
    assert!(generate_physical_sidecar(&malformed).is_err());
    assert!(generate_physical_sidecar(b"PAR1").is_err());

    let file = parquet(&batch(), plain());
    let mut overlay = generate_physical_sidecar(&file).unwrap();
    overlay.bindings[0].host_data_range.1 = 4;
    assert!(Plan::verified(&overlay).is_err());
}
