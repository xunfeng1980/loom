use prost::Message;
use std::{
    fs,
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
};
use substrait_l2core::{
    builder::{self, aggregate, field, literal, local_file, sort, values, PlanBuilder},
    proto::{
        expression::literal::LiteralType,
        plan_rel,
        r#type::{self as ty, Nullability},
        read_rel::{
            local_files::file_or_files::{FileFormat, ParquetReadOptions, PathType},
            LocalFiles, ReadType,
        },
        rel::RelType,
        sort_field::SortDirection,
        Plan, ReadRel, Rel, Type,
    },
    Backend, Cell, HostCatalog, HostPolicy, LocalFile, PhysicalInput, Program, RunLimits, Stage,
    StreamOptions,
};

fn integer32(nullable: bool) -> Type {
    Type {
        kind: Some(ty::Kind::I32(ty::I32 {
            nullability: nullability(nullable),
            ..Default::default()
        })),
    }
}

fn integer64(nullable: bool) -> Type {
    Type {
        kind: Some(ty::Kind::I64(ty::I64 {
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

fn int(value: i32) -> substrait_l2core::proto::Expression {
    literal(LiteralType::I32(value))
}

fn names(items: &[&str]) -> Vec<String> {
    items.iter().map(|name| (*name).into()).collect()
}

fn load(plan: &Plan) -> Program {
    Program::load(&plan.encode_to_vec()).unwrap()
}

fn root_rel_mut(plan: &mut Plan) -> &mut Rel {
    let Some(plan_rel::RelType::Root(root)) = &mut plan.relations[0].rel_type else {
        panic!("missing root")
    };
    root.input.as_mut().unwrap()
}

fn read_mut(rel: &mut Rel) -> &mut ReadRel {
    match &mut rel.rel_type {
        Some(RelType::Read(read)) => read,
        Some(RelType::Aggregate(aggregate)) => read_mut(aggregate.input.as_mut().unwrap()),
        Some(RelType::Sort(sort)) => read_mut(sort.input.as_mut().unwrap()),
        _ => panic!("missing read"),
    }
}

fn grouped_plan() -> Plan {
    let input = values(
        builder::schema(names(&["k", "x"]), vec![integer32(false), integer32(true)]),
        vec![
            vec![int(2), int(20)],
            vec![int(1), builder::null(integer32(true))],
            vec![int(2), int(10)],
            vec![int(1), int(5)],
            vec![int(1), builder::null(integer32(true))],
        ],
    );
    let mut builder = PlanBuilder::new();
    let count = builder.measure("aggregate_generic", "count:", vec![], integer64(false));
    let sum = builder.measure("arithmetic", "sum:i32", vec![field(1)], integer64(true));
    builder.root(
        aggregate(input, vec![field(0)], vec![count, sum]).unwrap(),
        names(&["k", "count", "sum"]),
    )
}

fn global_plan(rows: Vec<Vec<substrait_l2core::proto::Expression>>) -> Plan {
    let input = values(builder::schema(names(&["x"]), vec![integer32(true)]), rows);
    let mut builder = PlanBuilder::new();
    let count = builder.measure("aggregate_generic", "count:", vec![], integer64(false));
    let sum = builder.measure("arithmetic", "sum:i32", vec![field(0)], integer64(true));
    builder.root(
        aggregate(input, vec![], vec![count, sum]).unwrap(),
        names(&["count", "sum"]),
    )
}

#[test]
fn standard_global_and_grouped_aggregates_execute_with_nulls() {
    let grouped = load(&grouped_plan());
    assert!(grouped
        .requirements()
        .capabilities
        .contains(&substrait_l2core::Capability::Aggregate));
    assert_eq!(grouped.schema().names, ["k", "count", "sum"]);
    assert_eq!(
        grouped
            .run(&HostCatalog::new(), &RunLimits::default())
            .unwrap(),
        [
            [Cell::Int(2), Cell::Int(2), Cell::Int(30)],
            [Cell::Int(1), Cell::Int(3), Cell::Int(5)],
        ]
    );
    let error = grouped
        .run(
            &HostCatalog::new(),
            &RunLimits {
                max_output_cells: 1,
                ..RunLimits::default()
            },
        )
        .unwrap_err();
    assert_eq!(error.stage(), Stage::ResourceLimit);
    assert!(error.detail().contains("group budget exceeded"));

    let empty = load(&global_plan(vec![]));
    assert_eq!(empty.static_bounds().max_output_cells, Some(2));
    assert_eq!(empty.static_bounds().max_scratch_bytes, None);
    assert_eq!(
        empty
            .run(&HostCatalog::new(), &RunLimits::default())
            .unwrap(),
        [[Cell::Int(0), Cell::Null]]
    );
}

#[test]
fn sort_honors_direction_null_placement_and_stability() {
    let input = || {
        values(
            builder::schema(names(&["k", "id"]), vec![integer32(true), integer32(false)]),
            vec![
                vec![int(2), int(0)],
                vec![builder::null(integer32(true)), int(1)],
                vec![int(1), int(2)],
                vec![builder::null(integer32(true)), int(3)],
                vec![int(2), int(4)],
            ],
        )
    };
    for (direction, expected) in [
        (
            SortDirection::AscNullsLast,
            vec![
                [Cell::Int(1), Cell::Int(2)],
                [Cell::Int(2), Cell::Int(0)],
                [Cell::Int(2), Cell::Int(4)],
                [Cell::Null, Cell::Int(1)],
                [Cell::Null, Cell::Int(3)],
            ],
        ),
        (
            SortDirection::DescNullsFirst,
            vec![
                [Cell::Null, Cell::Int(1)],
                [Cell::Null, Cell::Int(3)],
                [Cell::Int(2), Cell::Int(0)],
                [Cell::Int(2), Cell::Int(4)],
                [Cell::Int(1), Cell::Int(2)],
            ],
        ),
    ] {
        let plan = PlanBuilder::new().root(
            sort(input(), vec![(field(0), direction)]),
            names(&["k", "id"]),
        );
        let program = load(&plan);
        assert_eq!(program.schema().names, ["k", "id"]);
        assert_eq!(program.static_bounds().max_scratch_bytes, None);
        assert_eq!(
            program
                .run(&HostCatalog::new(), &RunLimits::default())
                .unwrap(),
            expected
        );
        let error = program
            .run(
                &HostCatalog::new(),
                &RunLimits {
                    max_output_cells: 4,
                    ..RunLimits::default()
                },
            )
            .unwrap_err();
        assert_eq!(error.stage(), Stage::ResourceLimit);
        assert!(error.detail().contains("sort row budget exceeded"));
    }
}

fn jit_plan() -> Plan {
    let input = values(
        builder::schema(names(&["x"]), vec![integer32(false)]),
        vec![vec![int(1)], vec![int(2)], vec![int(3)]],
    );
    let mut builder = PlanBuilder::new();
    let sum = builder.measure("arithmetic", "sum:i32", vec![field(0)], integer64(true));
    builder.root(
        aggregate(input, vec![], vec![sum]).unwrap(),
        names(&["sum"]),
    )
}

#[test]
fn bound_program_selects_interpreter_jit_or_auto_without_fallback() {
    let program = load(&jit_plan());
    let catalog = HostCatalog::new();
    let bound = program.bind(&catalog).unwrap();
    let interpreted = bound
        .run_with_backend(Backend::Interpreter, &RunLimits::default())
        .unwrap();
    assert_eq!(interpreted.backend, Backend::Interpreter);
    assert_eq!(interpreted.rows, [[Cell::Int(6)]]);

    let automatic = bound
        .run_with_backend(Backend::Auto, &RunLimits::default())
        .unwrap();
    assert_eq!(automatic.rows, interpreted.rows);
    #[cfg(not(feature = "jit"))]
    {
        assert_eq!(automatic.backend, Backend::Interpreter);
        let error = bound
            .run_with_backend(Backend::Jit, &RunLimits::default())
            .unwrap_err();
        assert_eq!(error.code(), "backend_unavailable");
    }
    #[cfg(feature = "jit")]
    {
        assert_eq!(automatic.backend, Backend::Jit);
        let explicit = bound
            .run_with_backend(Backend::Jit, &RunLimits::default())
            .unwrap();
        assert_eq!(explicit.backend, Backend::Jit);
        assert_eq!(explicit.rows, interpreted.rows);

        let grouped = load(&grouped_plan());
        let bound = grouped.bind(&catalog).unwrap();
        assert!(bound
            .run_with_backend(Backend::Jit, &RunLimits::default())
            .is_err());
        assert_eq!(
            bound
                .run_with_backend(Backend::Auto, &RunLimits::default())
                .unwrap()
                .backend,
            Backend::Interpreter
        );
    }
}

fn record_layout() -> substrait_l2core::record::RecordInput {
    use substrait_l2core::record::{record_field::Kind, record_input::Repeat, RecordField};
    substrait_l2core::record::RecordInput {
        row: vec![RecordField {
            name: "x".into(),
            kind: Kind::S4le as i32,
            ..Default::default()
        }],
        repeat: Repeat::Eos as i32,
        ..Default::default()
    }
}

fn local_plan(uri: &str) -> Plan {
    let physical = builder::record(&record_layout()).unwrap();
    let schema = match &physical.rel_type {
        Some(RelType::Read(read)) => read.base_schema.clone().unwrap(),
        _ => unreachable!(),
    };
    PlanBuilder::new().root(local_file(uri, schema, &physical).unwrap(), names(&["x"]))
}

fn physical(data: &[u8]) -> PhysicalInput {
    PhysicalInput::record(&record_layout(), data.to_vec()).unwrap()
}

struct TempDir(PathBuf);

impl TempDir {
    fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "loom_l2core_extended_{}_{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&path).unwrap();
        Self(path)
    }

    fn join(&self, name: &str) -> PathBuf {
        self.0.join(name)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn uri(path: &Path) -> String {
    format!("file://{}", path.display())
}

fn grant(path: &Path, data: &[u8]) -> LocalFile {
    LocalFile::new(path, data.len() as u64, blake3::hash(data), physical(data))
}

#[test]
fn local_file_binding_defers_io_and_checks_regular_file_length_and_digest() {
    let temp = TempDir::new();
    let path = temp.join("input.bin");
    let uri = uri(&path);
    let data = [3_i32, 1, 2].map(i32::to_le_bytes).concat();
    let program = load(&local_plan(&uri));

    assert!(program
        .bind(&HostCatalog::new().with_local_file(&uri, grant(&path, &data)))
        .is_ok());
    let catalog = HostCatalog::new().with_local_file(&uri, grant(&path, &data));
    let error = program.run(&catalog, &RunLimits::default()).unwrap_err();
    assert_eq!(error.code(), "local_file_open");

    let denied = program
        .run_authorized(
            &catalog,
            Backend::Interpreter,
            &RunLimits::default(),
            &HostPolicy::default(),
        )
        .unwrap_err();
    assert_eq!(denied.code(), "policy_denied");

    fs::write(&path, &data).unwrap();
    let bound = program.bind(&catalog).unwrap();
    assert_eq!(
        bound.run(&RunLimits::default()).unwrap(),
        [[Cell::Int(3)], [Cell::Int(1)], [Cell::Int(2)]]
    );
    assert!(!bound.supports_streaming(Backend::Interpreter));
    assert_eq!(
        bound
            .stream(
                Backend::Interpreter,
                &RunLimits::default(),
                StreamOptions::default(),
            )
            .err()
            .unwrap()
            .code(),
        "unsupported_streaming"
    );
    assert_eq!(
        bound
            .run_authorized(
                Backend::Interpreter,
                &RunLimits::default(),
                &HostPolicy::portable(),
            )
            .unwrap()
            .rows,
        [[Cell::Int(3)], [Cell::Int(1)], [Cell::Int(2)]]
    );

    fs::write(&path, 9_i32.to_le_bytes()).unwrap();
    assert_eq!(
        bound.run(&RunLimits::default()).unwrap_err().code(),
        "local_file_length"
    );
    let wrong_length = HostCatalog::new().with_local_file(
        &uri,
        LocalFile::new(&path, 4, blake3::hash(&data), physical(&data)),
    );
    assert_eq!(
        program
            .run(&wrong_length, &RunLimits::default())
            .unwrap_err()
            .code(),
        "local_file_digest"
    );

    let directory = temp.join("directory");
    fs::create_dir(&directory).unwrap();
    let directory_uri = self::uri(&directory);
    let directory_program = load(&local_plan(&directory_uri));
    let catalog = HostCatalog::new().with_local_file(
        &directory_uri,
        LocalFile::new(&directory, 0, blake3::hash(&[]), physical(&[])),
    );
    assert_eq!(
        directory_program
            .run(&catalog, &RunLimits::default())
            .unwrap_err()
            .code(),
        "local_file_not_regular"
    );
}

#[test]
fn local_files_reject_extra_files_globs_directories_schemes_and_formats() {
    let temp = TempDir::new();
    let path = temp.join("input.bin");
    let uri = uri(&path);
    let original = local_plan(&uri);
    assert_eq!(
        Program::load(&original.encode_to_vec())
            .unwrap()
            .run(&HostCatalog::new(), &RunLimits::default())
            .unwrap_err()
            .code(),
        "missing_local_file"
    );

    let reject = |mut plan: Plan, edit: &dyn Fn(&mut LocalFiles)| {
        let Some(ReadType::LocalFiles(files)) = &mut read_mut(root_rel_mut(&mut plan)).read_type
        else {
            panic!("missing local files")
        };
        edit(files);
        assert!(Program::load(&plan.encode_to_vec()).is_err());
    };
    reject(original.clone(), &|files| {
        files.items.push(files.items[0].clone());
    });
    for path_type in [
        PathType::UriPath(uri.clone()),
        PathType::UriPathGlob(format!("{}/*", temp.0.display())),
        PathType::UriFolder(format!("file://{}/", temp.0.display())),
    ] {
        reject(original.clone(), &|files| {
            files.items[0].path_type = Some(path_type.clone());
        });
    }
    for invalid in [
        "https://example.com/input.bin".to_owned(),
        "/tmp/input.bin".to_owned(),
        "file://relative.bin".to_owned(),
        "file:///tmp/*.bin".to_owned(),
        "file:///tmp/".to_owned(),
    ] {
        reject(original.clone(), &|files| {
            files.items[0].path_type = Some(PathType::UriFile(invalid.clone()));
        });
    }
    reject(original.clone(), &|files| {
        files.items[0].file_format = Some(FileFormat::Parquet(ParquetReadOptions {}));
    });
    reject(original, &|files| {
        files.items[0].start = 1;
    });
}

#[test]
fn streaming_and_unsupported_relation_boundaries_are_explicit() {
    let physical = builder::record(&record_layout()).unwrap();
    let global = {
        let mut builder = PlanBuilder::new();
        let count = builder.measure("aggregate_generic", "count:", vec![], integer64(false));
        builder.root(
            aggregate(physical.clone(), vec![], vec![count]).unwrap(),
            names(&["count"]),
        )
    };
    let program = load(&global);
    let catalog = HostCatalog::new().with_input(1_i32.to_le_bytes());
    let bound = program.bind(&catalog).unwrap();
    assert!(bound.supports_streaming(Backend::Interpreter));
    assert_eq!(bound.run(&RunLimits::default()).unwrap(), [[Cell::Int(1)]]);

    let grouped = {
        let mut builder = PlanBuilder::new();
        let count = builder.measure("aggregate_generic", "count:", vec![], integer64(false));
        builder.root(
            aggregate(physical.clone(), vec![field(0)], vec![count]).unwrap(),
            names(&["x", "count"]),
        )
    };
    let grouped_program = load(&grouped);
    let grouped_bound = grouped_program.bind(&catalog).unwrap();
    assert!(!grouped_bound.supports_streaming(Backend::Interpreter));
    assert!(grouped_bound
        .stream(
            Backend::Interpreter,
            &RunLimits::default(),
            StreamOptions::default(),
        )
        .is_err());
    assert_eq!(
        grouped_bound.run(&RunLimits::default()).unwrap(),
        [[Cell::Int(1), Cell::Int(1)]]
    );

    let sort_plan = PlanBuilder::new().root(
        sort(physical, vec![(field(0), SortDirection::AscNullsLast)]),
        names(&["x"]),
    );
    let sort_program = load(&sort_plan);
    let bound = sort_program.bind(&catalog).unwrap();
    assert!(!bound.supports_streaming(Backend::Interpreter));
    assert!(bound
        .stream(
            Backend::Interpreter,
            &RunLimits::default(),
            StreamOptions::default(),
        )
        .is_err());
    assert_eq!(bound.run(&RunLimits::default()).unwrap(), [[Cell::Int(1)]]);

    for relation in [
        RelType::Join(Default::default()),
        RelType::Fetch(Default::default()),
        RelType::Set(Default::default()),
        RelType::Window(Default::default()),
    ] {
        let mut plan = global_plan(vec![vec![int(1)]]);
        root_rel_mut(&mut plan).rel_type = Some(relation);
        assert_eq!(
            Program::load(&plan.encode_to_vec()).err().unwrap().code(),
            "unsupported_relation"
        );
    }
}
