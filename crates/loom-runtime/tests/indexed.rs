use loom_ir::{
    indexed::{Field, Group, Kind, Plan as IndexedPlan, Span},
    sidecar::compute_chunk_hash,
};
use loom_runtime::{
    builder::{self, field, literal, PlanBuilder},
    proto::{
        expression::literal::LiteralType,
        plan_rel,
        r#type::{self as ty, Nullability},
        read_rel::ReadType,
        rel::RelType,
        Plan, Rel, Type,
    },
    Backend, Capability, HostCatalog, IndexedInput, IndexedSource, Program,
};
#[cfg(feature = "jit")]
use loom_runtime::{Cell, RunLimits};
use prost::Message;

fn i64_type() -> Type {
    Type {
        kind: Some(ty::Kind::I64(ty::I64 {
            nullability: Nullability::Required as i32,
            ..Default::default()
        })),
    }
}

fn physical_plan() -> IndexedPlan {
    IndexedPlan {
        version: None,
        sources: vec![String::new()],
        fields: vec![
            Field {
                name: "k".into(),
                kind: Kind::I32,
                dimension: 0,
                nullable: false,
            },
            Field {
                name: "v".into(),
                kind: Kind::I64,
                dimension: 0,
                nullable: false,
            },
        ],
        groups: vec![
            Group {
                file: 0,
                rows: 2,
                columns: vec![
                    vec![Span(Some(0), 4, 1, None), Span(Some(4), 4, 1, None)],
                    vec![Span(Some(8), 8, 2, None)],
                ],
            },
            Group {
                file: 0,
                rows: 2,
                columns: vec![
                    vec![Span(Some(24), 4, 2, None)],
                    vec![Span(Some(32), 8, 2, None)],
                ],
            },
        ],
    }
}

fn source_bytes() -> Vec<u8> {
    let mut bytes = vec![];
    for value in [1_i32, 3] {
        bytes.extend(value.to_le_bytes());
    }
    for value in [10_i64, 30, 5_i64, 7, 50, 70] {
        if value == 5 || value == 7 {
            bytes.extend((value as i32).to_le_bytes());
        } else {
            bytes.extend(value.to_le_bytes());
        }
    }
    bytes
}

fn duplicate(plan: &IndexedPlan) -> IndexedPlan {
    IndexedPlan {
        version: plan.version,
        sources: plan.sources.clone(),
        fields: plan.fields.clone(),
        groups: plan
            .groups
            .iter()
            .map(|group| Group {
                file: group.file,
                rows: group.rows,
                columns: group.columns.clone(),
            })
            .collect(),
    }
}

fn indexed_input(plan: &IndexedPlan, bytes: Vec<u8>) -> IndexedInput {
    IndexedInput::new(duplicate(plan), vec![IndexedSource::from_bytes(bytes)]).unwrap()
}

fn program(plan: &IndexedPlan, bytes: &[u8], threshold: i32) -> Program {
    let overlay = plan
        .overlay(vec![(bytes.len() as u64, compute_chunk_hash(bytes))])
        .unwrap();
    let leaf = Plan::decode(overlay.ir_bytes.as_slice()).unwrap();
    let Some(plan_rel::RelType::Root(root)) = &leaf.relations[0].rel_type else {
        unreachable!()
    };
    let read = root.input.as_ref().unwrap().clone();
    let mut builder = PlanBuilder::new();
    let predicate = builder.function(
        "comparison",
        "gt:any_any",
        vec![field(0), literal(LiteralType::I32(threshold))],
        Type {
            kind: Some(ty::Kind::Bool(ty::Boolean {
                nullability: Nullability::Required as i32,
                ..Default::default()
            })),
        },
    );
    let add = builder.function(
        "arithmetic",
        "add:i64_i64",
        vec![field(1), literal(LiteralType::I64(1))],
        i64_type(),
    );
    let filtered = builder::filter(read, predicate);
    let projected = builder::project(filtered, vec![add]).unwrap();
    let plan = builder.root(projected, vec!["v".into()]);
    Program::load(&plan.encode_to_vec()).unwrap()
}

#[cfg(feature = "jit")]
fn projection_program(plan: &IndexedPlan, bytes: &[u8], column: usize) -> Program {
    let overlay = plan
        .overlay(vec![(bytes.len() as u64, compute_chunk_hash(bytes))])
        .unwrap();
    let leaf = Plan::decode(overlay.ir_bytes.as_slice()).unwrap();
    let Some(plan_rel::RelType::Root(root)) = &leaf.relations[0].rel_type else {
        unreachable!()
    };
    let read = root.input.as_ref().unwrap().clone();
    let projected = builder::project(read, vec![field(column)]).unwrap();
    let plan = PlanBuilder::new().root(projected, vec!["output".into()]);
    Program::load(&plan.encode_to_vec()).unwrap()
}

fn setup(threshold: i32) -> (Program, HostCatalog, IndexedPlan) {
    let indexed = physical_plan();
    let bytes = source_bytes();
    let program = program(&indexed, &bytes, threshold);
    let catalog = HostCatalog::new().with_indexed(indexed_input(&indexed, bytes));
    (program, catalog, indexed)
}

fn read(mut rel: &Rel) -> &loom_runtime::proto::ReadRel {
    loop {
        match rel.rel_type.as_ref().unwrap() {
            RelType::Read(read) => return read,
            RelType::Filter(filter) => rel = filter.input.as_deref().unwrap(),
            RelType::Project(project) => rel = project.input.as_deref().unwrap(),
            _ => panic!("unexpected relation"),
        }
    }
}

#[test]
fn typed_indexed_loads_directly_and_no_jit_fails_closed() {
    let (program, catalog, _) = setup(0);
    let Some(plan_rel::RelType::Root(root)) = &program.plan().relations[0].rel_type else {
        unreachable!()
    };
    let read = read(root.input.as_ref().unwrap());
    let Some(ReadType::ExtensionTable(table)) = &read.read_type else {
        panic!("Indexed read was rewritten")
    };
    assert_eq!(
        table.detail.as_ref().unwrap().type_url,
        loom_runtime::indexed::URL
    );
    assert!(program.indexed_plan().is_some());
    assert!(program
        .requirements()
        .capabilities
        .contains(&Capability::Decode));
    assert_eq!(program.schema().names, ["v"]);
    let denied = catalog
        .clone()
        .with_policy(loom_runtime::HostPolicy::default());
    assert_eq!(program.bind(&denied).err().unwrap().code(), "policy_denied");
    let bound = program.bind(&catalog).unwrap();
    #[cfg(not(feature = "jit"))]
    assert_eq!(
        bound.preflight(Backend::Jit).unwrap_err().code(),
        "backend_unavailable"
    );
    #[cfg(feature = "jit")]
    assert_eq!(bound.preflight(Backend::Jit).unwrap(), Backend::Jit);
}

#[cfg(feature = "jit")]
#[test]
fn fixed_spans_match_host_rows_across_independent_windows() {
    // Use a distinct predicate so parallel tests cannot prewarm this kernel.
    let (program, catalog, _) = setup(-11);
    let bound = program.bind(&catalog).unwrap();
    let mut session = bound.indexed_windows(RunLimits::default()).unwrap();
    let first = session.run(0, 2).unwrap();
    assert_eq!(first.execution.rows, [[Cell::Int(11)], [Cell::Int(31)]]);
    assert_eq!(first.execution.cache_hit, Some(false));
    assert_eq!(first.usage.steps, 2);
    assert_eq!(first.usage.input_bytes, 24);
    assert_eq!(first.usage.output_cells, 2);
    assert_eq!(first.usage.scratch_bytes, 0);

    let second = session.run(1, 3).unwrap();
    assert_eq!(
        second.execution.rows,
        [[Cell::Int(31)], [Cell::Int(51)], [Cell::Int(71)]]
    );
    assert_eq!(second.execution.cache_hit, Some(true));
    assert_eq!(second.usage.steps, 3);
    assert_eq!(second.usage.input_bytes, 36);
    assert_eq!(second.usage.output_cells, 3);
    assert_eq!(session.progress().published_input_rows, 5);
    assert_eq!(session.progress().published_output_rows, 5);
    assert_eq!(session.usage().steps, 5);
    assert_eq!(session.usage().input_bytes, 60);
    assert_eq!(session.usage().output_cells, 5);

    let empty = session.run(4, 0).unwrap();
    assert!(empty.execution.rows.is_empty());
    assert_eq!(empty.usage.steps, 0);
    assert_eq!(empty.usage.input_bytes, 0);
    assert_eq!(empty.usage.output_bytes, 8);
}

#[cfg(feature = "jit")]
#[test]
fn empty_filter_charges_steps_and_later_errors_preserve_progress() {
    let (program, catalog, _) = setup(100);
    let bound = program.bind(&catalog).unwrap();
    let mut session = bound.indexed_windows(RunLimits::default()).unwrap();
    let empty = session.run(0, 2).unwrap();
    assert!(empty.execution.rows.is_empty());
    assert_eq!(empty.usage.steps, 2);
    assert_eq!(empty.usage.input_bytes, 24);
    assert_eq!(empty.usage.output_cells, 0);
    assert_eq!(empty.usage.output_bytes, 32);
    assert_eq!(empty.usage.scratch_bytes, 0);
    assert_eq!(session.progress().published_input_rows, 2);
    assert_eq!(session.progress().published_output_rows, 0);

    let error = session.run(4, 1).err().unwrap();
    assert_eq!(error.progress().published_input_rows, 2);
    assert_eq!(error.progress().published_output_rows, 0);
    assert!(session.is_poisoned());
    let poisoned = session.run(0, 1).err().unwrap();
    assert_eq!(poisoned.error().code(), "window_poisoned");
    assert_eq!(poisoned.progress().published_input_rows, 2);
}

#[cfg(feature = "jit")]
#[test]
fn five_budget_dimensions_are_cumulative_and_scratch_is_zero() {
    let (program, catalog, _) = setup(0);
    let bound = program.bind(&catalog).unwrap();
    let limits = RunLimits {
        max_steps: 3,
        ..Default::default()
    };
    let mut session = bound.indexed_windows(limits).unwrap();
    assert_eq!(session.run(0, 2).unwrap().usage.steps, 2);
    assert!(session.run(2, 2).is_err());
    assert_eq!(session.progress().published_input_rows, 2);
    assert_eq!(session.usage().steps, 2);
    assert!(session.is_poisoned());

    for (limit, expected) in [
        (0, "step_budget"),
        (1, "input_budget"),
        (2, "output_cell_budget"),
        (3, "output_byte_budget"),
    ] {
        let bound = program.bind(&catalog).unwrap();
        let mut limits = RunLimits::default();
        match limit {
            0 => limits.max_steps = 1,
            1 => limits.max_input_bytes = 23,
            2 => limits.max_output_cells = 0,
            3 => limits.max_output_bytes = 16,
            _ => unreachable!(),
        }
        let mut session = bound.indexed_windows(limits).unwrap();
        let error = session.run(0, 2).err().unwrap();
        assert_eq!(error.error().code(), expected, "limit {limit}: {error}");
        assert_eq!(error.progress().published_input_rows, 0);
    }

    let limits = RunLimits {
        max_scratch_bytes: 0,
        ..Default::default()
    };
    let mut session = bound.indexed_windows(limits).unwrap();
    assert_eq!(session.run(0, 2).unwrap().usage.scratch_bytes, 0);
}

#[cfg(feature = "jit")]
#[test]
fn native_cache_identity_depends_on_plan_not_host_storage() {
    // Use a distinct predicate so parallel tests cannot prewarm this kernel.
    let (program, catalog, _) = setup(-13);
    let first = program.bind(&catalog).unwrap();
    let first = first.indexed_window(0, 1, RunLimits::default()).unwrap();
    assert_eq!(first.execution.cache_hit, Some(false));

    let mut changed = source_bytes();
    changed[8..16].copy_from_slice(&100_i64.to_le_bytes());
    let second_input = program
        .indexed_input(vec![IndexedSource::from_bytes(changed)])
        .unwrap();
    let second_catalog = HostCatalog::new().with_indexed(second_input);
    let second = program.bind(&second_catalog).unwrap();
    let second = second.indexed_window(0, 1, RunLimits::default()).unwrap();
    assert_eq!(second.execution.rows, [[Cell::Int(101)]]);
    assert_eq!(second.execution.cache_hit, Some(true));
}

#[cfg(feature = "jit")]
#[test]
fn unsupported_indexed_layout_has_no_native_fallback() {
    let (base_program, catalog, _) = setup(0);
    let error = base_program
        .bind(&catalog)
        .unwrap()
        .run_with_backend(Backend::Jit, &RunLimits::default())
        .unwrap_err();
    assert_eq!(error.code(), "indexed_window_required");

    let mut nullable = physical_plan();
    nullable.fields.push(Field {
        name: "hidden".into(),
        kind: Kind::I32,
        dimension: 0,
        nullable: true,
    });
    nullable.groups[0]
        .columns
        .push(vec![Span(Some(48), 4, 2, None)]);
    nullable.groups[1]
        .columns
        .push(vec![Span(Some(56), 4, 2, None)]);
    let mut bytes = source_bytes();
    bytes.extend([0; 16]);
    let nullable_program = program(&nullable, &bytes, 0);
    let catalog = HostCatalog::new().with_indexed(indexed_input(&nullable, bytes.clone()));
    let bound = nullable_program.bind(&catalog).unwrap();
    assert_eq!(bound.preflight(Backend::Jit).unwrap(), Backend::Jit);
    assert_eq!(
        bound
            .indexed_window(0, 1, RunLimits::default())
            .unwrap()
            .usage
            .input_bytes,
        12
    );

    let referenced = projection_program(&nullable, &bytes, 2);
    let error = referenced.preflight(&catalog, Backend::Jit).unwrap_err();
    assert_eq!(error.code(), "backend_unavailable");
}

#[test]
fn binding_checks_plan_identity_source_hash_and_hidden_spans() {
    let indexed = physical_plan();
    let bytes = source_bytes();
    let wrong_hash = IndexedInput::new(
        duplicate(&indexed),
        vec![IndexedSource::new(bytes.clone(), "blake3:wrong")],
    );
    assert!(wrong_hash.is_err());

    let mut wrong = duplicate(&indexed);
    wrong.fields[0].name = "other".into();
    let input = indexed_input(&wrong, bytes.clone());
    let program = program(&indexed, &bytes, 0);
    let error = program
        .bind(&HostCatalog::new().with_indexed(input))
        .unwrap_err();
    assert_eq!(error.code(), "invalid_indexed_input");

    let mut hidden = indexed;
    hidden.groups[0].columns[1][0].0 = Some(u64::MAX);
    assert!(IndexedInput::new(hidden, vec![IndexedSource::from_bytes(bytes)]).is_err());
}

#[cfg(feature = "jit")]
#[test]
fn indexed_execution_error_never_falls_back_and_poisons_the_session() {
    let indexed = physical_plan();
    let mut bytes = source_bytes();
    bytes[8..16].copy_from_slice(&i64::MAX.to_le_bytes());
    let program = program(&indexed, &bytes, 0);
    let catalog = HostCatalog::new().with_indexed(indexed_input(&indexed, bytes));
    let bound = program.bind(&catalog).unwrap();
    let mut session = bound.indexed_windows(RunLimits::default()).unwrap();
    let error = session.run(0, 1).err().unwrap();
    assert_eq!(error.error().code(), "execution");
    assert!(error.error().detail().contains("INTEGER overflow"));
    assert_eq!(error.progress().published_input_rows, 0);
    assert!(session.is_poisoned());
    let error = session.run(1, 1).err().unwrap();
    assert_eq!(error.error().code(), "window_poisoned");
}

#[cfg(feature = "jit")]
fn four_column_plan() -> IndexedPlan {
    IndexedPlan {
        version: None,
        sources: vec![String::new()],
        fields: vec![
            Field {
                name: "id".into(),
                kind: Kind::I32,
                dimension: 0,
                nullable: false,
            },
            Field {
                name: "unused".into(),
                kind: Kind::I32,
                dimension: 0,
                nullable: false,
            },
            Field {
                name: "ratio".into(),
                kind: Kind::F32,
                dimension: 0,
                nullable: false,
            },
            Field {
                name: "score".into(),
                kind: Kind::I64,
                dimension: 0,
                nullable: false,
            },
        ],
        groups: vec![Group {
            file: 0,
            rows: 2,
            columns: vec![
                vec![Span(Some(0), 4, 2, None)],
                vec![Span(Some(8), 4, 2, None)],
                vec![Span(Some(16), 4, 2, None)],
                vec![Span(Some(24), 8, 2, None)],
            ],
        }],
    }
}

#[cfg(feature = "jit")]
fn four_column_bytes() -> Vec<u8> {
    let mut bytes = vec![];
    for value in [1_i32, 2, 100, 200] {
        bytes.extend(value.to_le_bytes());
    }
    for value in [1.5_f32, 2.5] {
        bytes.extend(value.to_le_bytes());
    }
    for value in [10_i64, 20] {
        bytes.extend(value.to_le_bytes());
    }
    bytes
}

#[cfg(feature = "jit")]
fn four_column_program(plan: &IndexedPlan, bytes: &[u8]) -> Program {
    let overlay = plan
        .overlay(vec![(bytes.len() as u64, compute_chunk_hash(bytes))])
        .unwrap();
    let leaf = Plan::decode(overlay.ir_bytes.as_slice()).unwrap();
    let Some(plan_rel::RelType::Root(root)) = &leaf.relations[0].rel_type else {
        unreachable!()
    };
    let read = root.input.as_ref().unwrap().clone();
    let mut builder = PlanBuilder::new();
    let predicate = builder.function(
        "comparison",
        "gt:any_any",
        vec![field(0), literal(LiteralType::I32(0))],
        Type {
            kind: Some(ty::Kind::Bool(ty::Boolean {
                nullability: Nullability::Required as i32,
                ..Default::default()
            })),
        },
    );
    let add = builder.function(
        "arithmetic",
        "add:i64_i64",
        vec![field(3), literal(LiteralType::I64(1))],
        i64_type(),
    );
    let filtered = builder::filter(read, predicate);
    let projected = builder::project(filtered, vec![add]).unwrap();
    let plan = builder.root(projected, vec!["score".into()]);
    Program::load(&plan.encode_to_vec()).unwrap()
}

#[cfg(feature = "jit")]
#[test]
fn hidden_f32_is_pruned_but_its_span_remains_fully_validated() {
    let indexed = four_column_plan();
    let bytes = four_column_bytes();
    let program = four_column_program(&indexed, &bytes);
    let catalog = HostCatalog::new().with_indexed(indexed_input(&indexed, bytes.clone()));
    let bound = program.bind(&catalog).unwrap();
    let window = bound.indexed_window(0, 2, RunLimits::default()).unwrap();
    assert_eq!(window.execution.rows, [[Cell::Int(11)], [Cell::Int(21)]]);
    assert_eq!(window.usage.input_bytes, 24);
    assert_eq!(window.usage.steps, 2);

    let mut invalid = duplicate(&indexed);
    invalid.groups[0].columns[2][0].0 = Some(u64::MAX);
    assert!(IndexedInput::new(invalid, vec![IndexedSource::from_bytes(bytes)]).is_err());
}

#[cfg(feature = "jit")]
#[test]
fn packed_stride_charges_only_the_referenced_i32_column() {
    let mut indexed = four_column_plan();
    indexed.fields.truncate(3);
    indexed.fields[2].kind = Kind::I32;
    indexed.groups[0].columns.truncate(3);
    let mut bytes = four_column_bytes();
    bytes.truncate(24);
    let program = projection_program(&indexed, &bytes, 0);
    let catalog = HostCatalog::new().with_indexed(indexed_input(&indexed, bytes));
    let bound = program.bind(&catalog).unwrap();
    let window = bound.indexed_window(0, 2, RunLimits::default()).unwrap();
    assert_eq!(window.execution.rows, [[Cell::Int(1)], [Cell::Int(2)]]);
    assert_eq!(window.usage.input_bytes, 8);
    assert_eq!(window.usage.steps, 2);
}

#[cfg(feature = "jit")]
#[test]
fn literal_only_indexed_projection_is_explicitly_unsupported() {
    let indexed = physical_plan();
    let bytes = source_bytes();
    let overlay = indexed
        .overlay(vec![(bytes.len() as u64, compute_chunk_hash(&bytes))])
        .unwrap();
    let leaf = Plan::decode(overlay.ir_bytes.as_slice()).unwrap();
    let Some(plan_rel::RelType::Root(root)) = &leaf.relations[0].rel_type else {
        unreachable!()
    };
    let read = root.input.as_ref().unwrap().clone();
    let projected = builder::project(read, vec![literal(LiteralType::I64(1))]).unwrap();
    let plan = PlanBuilder::new().root(projected, vec!["constant".into()]);
    let program = Program::load(&plan.encode_to_vec()).unwrap();
    let catalog = HostCatalog::new().with_indexed(indexed_input(&indexed, bytes));
    let error = program.preflight(&catalog, Backend::Jit).unwrap_err();
    assert_eq!(error.code(), "backend_unavailable");
    assert!(!error.detail().contains("stride"));
}

#[cfg(feature = "jit")]
#[test]
fn versioned_multi_source_binding_executes_the_data_group() {
    let bytes = [11_i32, -4, 37].map(i32::to_le_bytes).concat();
    let indexed = IndexedPlan {
        version: Some(1),
        sources: vec!["_versions/1.manifest".into(), "data/part.lance".into()],
        fields: vec![Field {
            name: "id".into(),
            kind: Kind::I32,
            dimension: 0,
            nullable: false,
        }],
        groups: vec![Group {
            file: 1,
            rows: 3,
            columns: vec![vec![Span(Some(0), 4, 3, None)]],
        }],
    };
    let overlay = indexed
        .overlay(vec![
            (0, compute_chunk_hash(&[])),
            (bytes.len() as u64, compute_chunk_hash(&bytes)),
        ])
        .unwrap();
    let mut plan = Plan::decode(overlay.ir_bytes.as_slice()).unwrap();
    plan.version.as_mut().unwrap().producer = builder::PRODUCER.into();
    plan.execution_behavior = Some(loom_runtime::proto::ExecutionBehavior {
        variable_eval_mode: loom_runtime::proto::execution_behavior::VariableEvaluationMode::PerPlan
            as i32,
    });
    let program = Program::load(&plan.encode_to_vec()).unwrap();
    let input = program
        .indexed_input(vec![
            IndexedSource::from_bytes(Vec::new()),
            IndexedSource::from_bytes(bytes),
        ])
        .unwrap();
    let catalog = HostCatalog::new().with_indexed(input);
    let bound = program.bind(&catalog).unwrap();
    let window = bound.indexed_window(0, 3, RunLimits::default()).unwrap();
    assert_eq!(
        window.execution.rows,
        [[Cell::Int(11)], [Cell::Int(-4)], [Cell::Int(37)]]
    );
    assert_eq!(window.usage.input_bytes, 12);
}

#[test]
fn file_import_is_explicit_and_checks_binding_identity() {
    use loom_runtime::FileProgram;
    let data = source_bytes();
    let mut overlay = physical_plan()
        .overlay(vec![(data.len() as u64, compute_chunk_hash(&data))])
        .unwrap();
    let bytes = overlay.encode().unwrap();
    assert!(Program::load(&bytes).is_err());
    let file = FileProgram::parse(&bytes).unwrap().unwrap();
    assert_eq!(file.hash(), &blake3::hash(&bytes));
    assert_eq!(file.input_size(), data.len());
    assert_eq!(file.schema().names, ["k", "v"]);
    assert!(
        FileProgram::parse(include_bytes!("../../../assets/int32-pair.substrait"))
            .unwrap()
            .is_none()
    );
    overlay.bindings[0].ir_identity = compute_chunk_hash(b"other");
    assert!(FileProgram::parse(&overlay.encode().unwrap()).is_err());
    let mut malformed = bytes;
    malformed.extend([0xf8, 0x07, 0x01]);
    assert!(FileProgram::parse(&malformed).is_err());
}

#[cfg(feature = "jit")]
#[test]
fn standalone_file_preserves_group_order_and_rechecks_policy() {
    use loom_runtime::{FileProgram, HostPolicy};
    let data = source_bytes();
    let bytes = physical_plan()
        .overlay(vec![(data.len() as u64, compute_chunk_hash(&data))])
        .unwrap()
        .encode()
        .unwrap();
    let file = FileProgram::parse(&bytes).unwrap().unwrap();
    let limits = RunLimits::default();
    let rows = file
        .run(data.clone(), &HostPolicy::portable(), &limits)
        .unwrap();
    assert_eq!(
        rows,
        [1, 3, 5, 7].map(|k| [Cell::Int(k), Cell::Int(k * 10)])
    );
    assert_eq!(
        file.run(data, &HostPolicy::only(&[]).unwrap(), &limits)
            .unwrap_err()
            .code(),
        "policy_denied"
    );
}
